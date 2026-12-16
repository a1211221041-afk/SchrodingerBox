//! Disconnect recovery & native-history reconciliation (`M1-09`).
//!
//! When an in-flight turn suffers an unexpected Codex disconnect (process crash or stdio EOF),
//! `CoreRuntime` records a [`PendingDisconnectCheck`] and **never** silently resends the prompt.
//! On reconnect/check, `CoreRuntime` queries Codex's native session history via `thread/read`
//! (`includeTurns: true`) and reconciles via [`reconcile_disconnect_against_native_turns`]:
//! - If native history already accepted/completed the turn (matched by `expected_turn_id` or a
//!   new tail turn whose user message matches `prompt_text`), returns
//!   [`DisconnectReconcileOutcome::AlreadyAccepted`] with any missing transcript items to sync
//!   so duplicate sending is skipped.
//! - Otherwise returns [`DisconnectReconcileOutcome::NotFound`] so the UI prompts the user
//!   explicitly with "重试发送 / 放弃".

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::codex::{CodexThreadItem, CodexTurnStatus, parse_thread_item};
use crate::model::{ImageAttachment, ThinkingLevel, TranscriptItem, sha256_hex_file};

/// Unconfirmed in-flight turn recorded when Codex disconnects abnormally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDisconnectCheck {
    pub thread_id: String,
    pub native_session_id: String,
    pub prompt_text: String,
    /// Ordered SHA-256 digests of attached local images sent in this turn (`V3-14`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_sha256s: Vec<String>,
    /// Original local image attachment metadata retained so manual retry can resend them (`V3-14`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    pub expected_turn_id: Option<String>,
    /// Last confirmed native turn ID before this turn began (prevents false-matching an
    /// earlier round that happened to share identical prompt text).
    #[serde(default)]
    pub prior_turn_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub disconnect_reason: String,
}

impl PendingDisconnectCheck {
    pub fn new(
        thread_id: impl Into<String>,
        native_session_id: impl Into<String>,
        prompt_text: impl Into<String>,
        expected_turn_id: Option<String>,
    ) -> Self {
        Self {
            thread_id: thread_id.into(),
            native_session_id: native_session_id.into(),
            prompt_text: prompt_text.into(),
            image_sha256s: Vec::new(),
            images: Vec::new(),
            expected_turn_id,
            prior_turn_id: None,
            model_id: None,
            thinking_level: None,
            disconnect_reason: String::new(),
        }
    }
}

/// One parsed user message inside a native Codex turn, carrying both text and image references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeUserMessageRecord {
    pub text: String,
    pub local_image_paths: Vec<String>,
    /// SHA-256 digests computed from existing `local_image_paths` on disk (if readable).
    pub image_sha256s: Vec<String>,
}

/// One native turn parsed from Codex `thread/read(includeTurns: true)` (`ThreadReadResponse`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTurnRecord {
    pub turn_id: String,
    pub status: CodexTurnStatus,
    pub user_prompt_texts: Vec<String>,
    pub user_messages: Vec<NativeUserMessageRecord>,
    pub items: Vec<CodexThreadItem>,
    pub duration_ms: Option<u64>,
    pub error_message: Option<String>,
}

impl NativeTurnRecord {
    /// Returns `true` if any `userMessage` in this turn matches `prompt_text` after trimming.
    pub fn matches_user_prompt(&self, prompt_text: &str) -> bool {
        self.matches_user_prompt_and_images(prompt_text, &[])
    }

    /// Returns `true` if any `userMessage` in this turn matches both `prompt_text` and
    /// `expected_image_sha256s` (`V3-14`, preventing false positives on image-only or
    /// same-text-different-image turns).
    pub fn matches_user_prompt_and_images(
        &self,
        prompt_text: &str,
        expected_image_sha256s: &[String],
    ) -> bool {
        let needle = prompt_text.trim();
        if needle.is_empty() && expected_image_sha256s.is_empty() {
            return false;
        }
        if expected_image_sha256s.is_empty() {
            return self.user_messages.iter().any(|msg| {
                msg.local_image_paths.is_empty() && msg.text.trim() == needle
            }) || (self.user_messages.is_empty()
                && self
                    .user_prompt_texts
                    .iter()
                    .any(|candidate| candidate.trim() == needle));
        }

        self.user_messages.iter().any(|msg| {
            if msg.text.trim() != needle {
                return false;
            }
            if msg.local_image_paths.len() != expected_image_sha256s.len() {
                return false;
            }
            // Prefer exact on-disk SHA-256 comparison when every file was readable.
            if msg.image_sha256s.len() == expected_image_sha256s.len() {
                return msg
                    .image_sha256s
                    .iter()
                    .zip(expected_image_sha256s.iter())
                    .all(|(actual, expected)| actual.eq_ignore_ascii_case(expected));
            }
            // Fallback when file moved/cleaned: match canonical `img-<sha24>` filename prefix.
            msg.local_image_paths
                .iter()
                .zip(expected_image_sha256s.iter())
                .all(|(path, expected)| {
                    let prefix = &expected[..expected.len().min(24)];
                    !prefix.is_empty() && path.to_ascii_lowercase().contains(&prefix.to_ascii_lowercase())
                })
        })
    }

    /// Projects non-user native items from this turn into local [`TranscriptItem`]s for
    /// idempotent SQLite upsert sync.
    pub fn syncable_transcript_items(&self) -> Vec<TranscriptItem> {
        let completed = self.status != CodexTurnStatus::InProgress;
        self.items
            .iter()
            .filter_map(|item| item.to_transcript_item(completed, None))
            .collect()
    }
}

/// Result of reconciling a [`PendingDisconnectCheck`] against native Codex `thread/read` turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectReconcileOutcome {
    /// Native Codex history already accepted or completed this turn; do not resend.
    AlreadyAccepted {
        matched_turn_id: String,
        turn_status: CodexTurnStatus,
        missing_items: Vec<TranscriptItem>,
        duration_ms: Option<u64>,
        error_message: Option<String>,
    },
    /// Native Codex history does not contain this turn; prompt the user to retry or dismiss.
    NotFound { reason: String },
}

/// UI-facing disconnect recovery banner state for a single thread (shown above the composer dock).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisconnectBannerState {
    /// Disconnect occurred during an in-flight turn; awaiting `thread/read` native check.
    PendingCheck {
        native_session_id: String,
        prompt_text: String,
        expected_turn_id: Option<String>,
        reason: String,
    },
    /// Native `thread/read` confirmed the turn was not recorded; user must choose Retry or Dismiss.
    RetryPrompt {
        prompt_text: String,
        reason: String,
    },
}

/// Parses `thread.turns[]` from a `codex-cli 0.177` `thread/read(includeTurns: true)` JSON payload.
pub fn parse_codex_thread_read_turns(raw: &Value) -> Vec<NativeTurnRecord> {
    let turns_arr = raw
        .get("thread")
        .and_then(|t| t.get("turns"))
        .or_else(|| raw.get("turns"))
        .and_then(Value::as_array);
    let Some(turns_arr) = turns_arr else {
        return Vec::new();
    };

    let mut parsed = Vec::with_capacity(turns_arr.len());
    for turn_val in turns_arr {
        let Some(turn_id) = turn_val
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let status = turn_val
            .get("status")
            .and_then(Value::as_str)
            .map(CodexTurnStatus::from_wire)
            .unwrap_or(CodexTurnStatus::Completed);
        let duration_ms = turn_val
            .get("durationMs")
            .and_then(Value::as_i64)
            .and_then(|v| u64::try_from(v).ok());
        let error_message = turn_val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let mut user_prompt_texts = Vec::new();
        let mut user_messages = Vec::new();
        let mut items = Vec::new();
        if let Some(raw_items) = turn_val.get("items").and_then(Value::as_array) {
            for raw_item in raw_items {
                if let Some(item) = parse_thread_item(raw_item) {
                    if let CodexThreadItem::UserMessage {
                        ref text,
                        ref local_image_paths,
                        ..
                    } = item
                    {
                        if !text.trim().is_empty() {
                            user_prompt_texts.push(text.clone());
                        }
                        let mut image_sha256s = Vec::new();
                        for path_str in local_image_paths {
                            if let Ok(hash) = sha256_hex_file(Path::new(path_str)) {
                                image_sha256s.push(hash);
                            }
                        }
                        user_messages.push(NativeUserMessageRecord {
                            text: text.clone(),
                            local_image_paths: local_image_paths.clone(),
                            image_sha256s,
                        });
                    }
                    items.push(item);
                }
            }
        }

        parsed.push(NativeTurnRecord {
            turn_id,
            status,
            user_prompt_texts,
            user_messages,
            items,
            duration_ms,
            error_message,
        });
    }

    parsed
}

/// Reconciles an unconfirmed disconnected turn against native `thread/read` history.
///
/// Matching order:
/// 1. Exact match on `check.expected_turn_id` (when known from `turn/start` response).
/// 2. Tail native turn user-message match against `check.prompt_text` (excluding `prior_turn_id`
///    so an older completed turn with identical wording is never misidentified as the new turn).
pub fn reconcile_disconnect_against_native_turns(
    check: &PendingDisconnectCheck,
    native_turns: &[NativeTurnRecord],
) -> DisconnectReconcileOutcome {
    let matched_by_id = check
        .expected_turn_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .and_then(|expected_id| {
            native_turns
                .iter()
                .rev()
                .find(|turn| turn.turn_id == expected_id)
        });

    let matched = matched_by_id.or_else(|| {
        native_turns.last().filter(|tail| {
            let is_prior_turn = check
                .prior_turn_id
                .as_deref()
                .is_some_and(|prior| prior == tail.turn_id);
            !is_prior_turn
                && tail.matches_user_prompt_and_images(&check.prompt_text, &check.image_sha256s)
        })
    });

    if let Some(turn) = matched {
        return DisconnectReconcileOutcome::AlreadyAccepted {
            matched_turn_id: turn.turn_id.clone(),
            turn_status: turn.status,
            missing_items: turn.syncable_transcript_items(),
            duration_ms: turn.duration_ms,
            error_message: turn.error_message.clone(),
        };
    }

    let reason = if check.disconnect_reason.trim().is_empty() {
        "原生记录未包含本次回合，可能未送达 Codex".to_string()
    } else {
        format!(
            "原生记录未包含本次回合（断连原因：{}）",
            check.disconnect_reason.trim()
        )
    };
    DisconnectReconcileOutcome::NotFound { reason }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn thread_read_parser_extracts_turns_user_text_and_agent_items() {
        let raw = json!({
            "thread": {
                "id": "codex-thr-1",
                "turns": [
                    {
                        "id": "turn-1",
                        "status": "completed",
                        "durationMs": 420,
                        "items": [
                            {
                                "id": "u-1",
                                "type": "userMessage",
                                "content": [
                                    { "type": "text", "text": "帮我检查断连恢复逻辑" }
                                ]
                            },
                            {
                                "id": "a-1",
                                "type": "agentMessage",
                                "text": "已核对完成，没有发现重复发送。"
                            }
                        ]
                    }
                ]
            }
        });

        let turns = parse_codex_thread_read_turns(&raw);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].turn_id, "turn-1");
        assert_eq!(turns[0].status, CodexTurnStatus::Completed);
        assert_eq!(turns[0].duration_ms, Some(420));
        assert_eq!(turns[0].user_prompt_texts, vec!["帮我检查断连恢复逻辑"]);
        let syncable = turns[0].syncable_transcript_items();
        assert_eq!(syncable.len(), 1);
        assert_eq!(syncable[0].id(), "a-1");
    }

    #[test]
    fn reconcile_matches_by_expected_turn_id_or_new_tail_user_prompt_and_ignores_prior_turn() {
        let raw = json!({
            "thread": {
                "id": "codex-thr-1",
                "turns": [
                    {
                        "id": "turn-1",
                        "status": "completed",
                        "items": [
                            {
                                "id": "u-1",
                                "type": "userMessage",
                                "content": [{ "type": "text", "text": "继续" }]
                            },
                            {
                                "id": "a-1",
                                "type": "agentMessage",
                                "text": "第一轮已完成"
                            }
                        ]
                    }
                ]
            }
        });
        let turns = parse_codex_thread_read_turns(&raw);

        // 1. Exact expected_turn_id match -> AlreadyAccepted with missing assistant item
        let check_by_id =
            PendingDisconnectCheck::new("thr-1", "codex-thr-1", "继续", Some("turn-1".into()));
        match reconcile_disconnect_against_native_turns(&check_by_id, &turns) {
            DisconnectReconcileOutcome::AlreadyAccepted {
                matched_turn_id,
                missing_items,
                ..
            } => {
                assert_eq!(matched_turn_id, "turn-1");
                assert_eq!(missing_items.len(), 1);
                assert_eq!(missing_items[0].id(), "a-1");
            }
            other => panic!("expected AlreadyAccepted, got {other:?}"),
        }

        // 2. No expected_turn_id, no prior_turn_id -> matches tail user prompt
        let check_by_tail = PendingDisconnectCheck::new("thr-1", "codex-thr-1", "  继续  ", None);
        assert!(matches!(
            reconcile_disconnect_against_native_turns(&check_by_tail, &turns),
            DisconnectReconcileOutcome::AlreadyAccepted { .. }
        ));

        // 3. Same prompt text sent in a NEW turn after turn-1 already finished -> must NOT false-match turn-1!
        let mut check_repeat_prompt =
            PendingDisconnectCheck::new("thr-1", "codex-thr-1", "继续", None);
        check_repeat_prompt.prior_turn_id = Some("turn-1".into());
        check_repeat_prompt.disconnect_reason = "stdout EOF".into();
        match reconcile_disconnect_against_native_turns(&check_repeat_prompt, &turns) {
            DisconnectReconcileOutcome::NotFound { reason } => {
                assert!(reason.contains("stdout EOF"), "{reason}");
            }
            other => panic!("expected NotFound when only prior turn exists, got {other:?}"),
        }

        // 4. Unmatched prompt text -> NotFound
        let check_missing =
            PendingDisconnectCheck::new("thr-1", "codex-thr-1", "全新的任务", Some("turn-2".into()));
        assert!(matches!(
            reconcile_disconnect_against_native_turns(&check_missing, &turns),
            DisconnectReconcileOutcome::NotFound { .. }
        ));
    }

    #[test]
    fn v3_14_disconnect_reconcile_verifies_image_sha256_digests_and_prevents_false_matches() {
        let dir = std::env::temp_dir().join(format!(
            "wb-disconnect-img-reconcile-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let img_a_path = dir.join("img-a.png");
        let img_b_path = dir.join("img-b.png");
        std::fs::write(&img_a_path, b"fake-png-bytes-alpha").unwrap();
        std::fs::write(&img_b_path, b"fake-png-bytes-beta").unwrap();
        let sha_a = crate::model::sha256_hex(b"fake-png-bytes-alpha");
        let sha_b = crate::model::sha256_hex(b"fake-png-bytes-beta");

        let raw = json!({
            "thread": {
                "id": "codex-thr-img",
                "turns": [
                    {
                        "id": "turn-img-1",
                        "status": "completed",
                        "items": [
                            {
                                "id": "u-img-1",
                                "type": "userMessage",
                                "content": [
                                    { "type": "localImage", "path": img_a_path.to_string_lossy() }
                                ]
                            },
                            {
                                "id": "a-img-1",
                                "type": "agentMessage",
                                "text": "已查看截图"
                            }
                        ]
                    }
                ]
            }
        });
        let turns = parse_codex_thread_read_turns(&raw);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].user_messages.len(), 1);
        assert_eq!(turns[0].user_messages[0].image_sha256s, vec![sha_a.clone()]);

        // 1. Image-only disconnect check with matching SHA-256 -> AlreadyAccepted.
        let mut check_match = PendingDisconnectCheck::new("thr-1", "codex-thr-img", "", None);
        check_match.image_sha256s = vec![sha_a];
        match reconcile_disconnect_against_native_turns(&check_match, &turns) {
            DisconnectReconcileOutcome::AlreadyAccepted {
                matched_turn_id,
                missing_items,
                ..
            } => {
                assert_eq!(matched_turn_id, "turn-img-1");
                assert_eq!(missing_items.len(), 1);
                assert_eq!(missing_items[0].id(), "a-img-1");
            }
            other => panic!("expected AlreadyAccepted for matching image sha256, got {other:?}"),
        }

        // 2. Image-only disconnect check with DIFFERENT SHA-256 -> MUST NOT false-match!
        let mut check_diff = PendingDisconnectCheck::new("thr-1", "codex-thr-img", "", None);
        check_diff.image_sha256s = vec![sha_b];
        assert!(matches!(
            reconcile_disconnect_against_native_turns(&check_diff, &turns),
            DisconnectReconcileOutcome::NotFound { .. }
        ));

        // 3. Text-only turn MUST NOT match an image-attached check.
        let text_only_raw = json!({
            "thread": {
                "id": "codex-thr-img",
                "turns": [
                    {
                        "id": "turn-txt-1",
                        "status": "completed",
                        "items": [
                            {
                                "id": "u-txt-1",
                                "type": "userMessage",
                                "content": [{ "type": "text", "text": "看报错" }]
                            }
                        ]
                    }
                ]
            }
        });
        let text_turns = parse_codex_thread_read_turns(&text_only_raw);
        let mut check_with_img =
            PendingDisconnectCheck::new("thr-1", "codex-thr-img", "看报错", None);
        check_with_img.image_sha256s = vec![crate::model::sha256_hex(b"fake-png-bytes-alpha")];
        assert!(matches!(
            reconcile_disconnect_against_native_turns(&check_with_img, &text_turns),
            DisconnectReconcileOutcome::NotFound { .. }
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
