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

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::codex::{CodexThreadItem, CodexTurnStatus, parse_thread_item};
use crate::model::{ThinkingLevel, TranscriptItem};

/// Unconfirmed in-flight turn recorded when Codex disconnects abnormally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDisconnectCheck {
    pub thread_id: String,
    pub native_session_id: String,
    pub prompt_text: String,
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
            expected_turn_id,
            prior_turn_id: None,
            model_id: None,
            thinking_level: None,
            disconnect_reason: String::new(),
        }
    }
}

/// One native turn parsed from Codex `thread/read(includeTurns: true)` (`ThreadReadResponse`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTurnRecord {
    pub turn_id: String,
    pub status: CodexTurnStatus,
    pub user_prompt_texts: Vec<String>,
    pub items: Vec<CodexThreadItem>,
    pub duration_ms: Option<u64>,
    pub error_message: Option<String>,
}

impl NativeTurnRecord {
    /// Returns `true` if any `userMessage` in this turn matches `prompt_text` after trimming.
    pub fn matches_user_prompt(&self, prompt_text: &str) -> bool {
        let needle = prompt_text.trim();
        if needle.is_empty() {
            return false;
        }
        self.user_prompt_texts
            .iter()
            .any(|candidate| candidate.trim() == needle)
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
        let mut items = Vec::new();
        if let Some(raw_items) = turn_val.get("items").and_then(Value::as_array) {
            for raw_item in raw_items {
                if let Some(item) = parse_thread_item(raw_item) {
                    if let CodexThreadItem::UserMessage { ref text, .. } = item
                        && !text.trim().is_empty()
                    {
                        user_prompt_texts.push(text.clone());
                    }
                    items.push(item);
                }
            }
        }

        parsed.push(NativeTurnRecord {
            turn_id,
            status,
            user_prompt_texts,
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
            !is_prior_turn && tail.matches_user_prompt(&check.prompt_text)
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
}
