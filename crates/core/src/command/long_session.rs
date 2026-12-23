//! Long-session safe-point draining, legal proactive compaction, bounded workspace fact
//! snapshot extraction (`WO-125`), in-place seamless native session relay, and non-preemptive
//! FIFO thread mailbox (`WO-126`, disabled by default via [`LongSessionPolicyConfig::enabled`]).

use std::path::Path;

use super::*;

/// Cooldown window (60 seconds) preventing repeated back-to-back auto-compactions on one thread.
pub const LONG_SESSION_COMPACT_COOLDOWN_MS: i64 = 60_000;
/// Strict UTF-8 byte ceiling for the wrapped `<workspace_fact_snapshot>` block.
pub const MAX_WORKSPACE_FACT_SNAPSHOT_BYTES: usize = 4096;
/// Strict UTF-8 byte ceiling for the recent user/assistant conversation summary inside a
/// seamless relay handover brief (`WO-126`).
pub const MAX_RELAY_TRANSCRIPT_EXCERPT_BYTES: usize = 6144;
/// Strict UTF-8 byte ceiling for the complete `<seamless_context_handover>` brief (`WO-126`).
pub const MAX_SEAMLESS_RELAY_BRIEF_BYTES: usize = 10 * 1024;
/// Maximum queued messages retained per thread in [`ThreadMailbox`] (`WO-126`).
pub const MAX_THREAD_MAILBOX_MESSAGES: usize = 32;
/// Maximum UTF-8 bytes merged into a single idle-drain batch from [`ThreadMailbox`] (`WO-126`).
pub const MAX_THREAD_MAILBOX_BATCH_BYTES: usize = 32 * 1024;

const RELAY_RECENT_MESSAGE_LIMIT: usize = 6;
const FACT_SNAPSHOT_OPEN_TAG: &str = "<workspace_fact_snapshot>\n";
const FACT_SNAPSHOT_CLOSE_TAG: &str = "\n</workspace_fact_snapshot>";
const RELAY_HANDOVER_OPEN_TAG: &str = "<seamless_context_handover>\n";
const RELAY_HANDOVER_CLOSE_TAG: &str = "\n</seamless_context_handover>";
const AUTO_STATUS_START_MARKER: &str = "<!-- AUTO_STATUS_START -->";
const AUTO_STATUS_END_MARKER: &str = "<!-- AUTO_STATUS_END -->";

/// Pure input snapshot evaluated by [`evaluate_safe_point_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafePointEvalInput {
    pub usage_permille: u16,
    pub active_child_count: usize,
    pub thread_is_idle: bool,
    pub already_compacting: bool,
    pub in_cooldown: bool,
    pub compaction_count: u32,
}

/// Deterministic action emitted by [`evaluate_safe_point_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafePointDecision {
    Noop,
    EnterDraining,
    TriggerCompact,
    TriggerSeamlessRelay,
}

/// Pure safe-point evaluation state machine (`WO-125`).
///
/// Rules:
/// 1. `!policy.enabled` or `already_compacting` or `in_cooldown` -> `Noop`.
/// 2. `usage_permille < policy.compact_threshold_permille` -> `Noop`.
/// 3. `compact_threshold_permille <= usage_permille < hard_threshold_permille && active_child_count > 0`
///    -> `EnterDraining` (wait for active children to settle).
/// 4. `thread_is_idle && (active_child_count == 0 || usage_permille >= hard_threshold_permille)`:
///    - if `compaction_count >= policy.seamless_relay_after_compactions` -> `TriggerSeamlessRelay`
///    - else -> `TriggerCompact`.
pub fn evaluate_safe_point_action(
    policy: &LongSessionPolicyConfig,
    input: SafePointEvalInput,
) -> SafePointDecision {
    let policy = policy.clone().normalized();
    if !policy.enabled || input.already_compacting || input.in_cooldown {
        return SafePointDecision::Noop;
    }
    if input.usage_permille < policy.compact_threshold_permille {
        return SafePointDecision::Noop;
    }
    if input.usage_permille < policy.hard_threshold_permille && input.active_child_count > 0 {
        return SafePointDecision::EnterDraining;
    }
    if input.thread_is_idle
        && (input.active_child_count == 0 || input.usage_permille >= policy.hard_threshold_permille)
    {
        if input.compaction_count >= policy.seamless_relay_after_compactions {
            return SafePointDecision::TriggerSeamlessRelay;
        }
        return SafePointDecision::TriggerCompact;
    }
    SafePointDecision::Noop
}

/// Per-thread runtime tracking for long-session safe-point maintenance inside [`CoreWorker`].
#[derive(Debug, Clone, Default)]
pub(super) struct LongSessionRuntimeState {
    pub phase: LongSessionPhase,
    pub compaction_count: u32,
    /// Monotonically incremented each time this logical thread performs a seamless native session
    /// relay (`WO-126`).
    pub session_epoch: u64,
    pub last_compact_at_ms: Option<i64>,
    pub last_usage_permille: Option<u16>,
    /// True while a WO-125 automated safe-point `/compact` or WO-126 seamless relay is in flight.
    pub auto_compacting: bool,
    /// One-shot `<workspace_fact_snapshot>` or `<seamless_context_handover>` injected once into
    /// the next outgoing prompt.
    pub pending_fact_snapshot: Option<String>,
}

/// One queued inbound message stored inside [`ThreadMailbox`] (`WO-126`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMailboxMessage {
    pub sender_label: String,
    pub message: String,
    pub enqueued_at_ms: i64,
}

/// Result returned by [`ThreadMailbox::enqueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxEnqueueOutcome {
    /// Current queued message count for `thread_id` after enqueueing (`<= MAX_THREAD_MAILBOX_MESSAGES`).
    pub queue_len: usize,
    /// True when the per-thread queue was full and the oldest message was evicted to stay bounded.
    pub evicted_oldest: bool,
}

/// Bounded per-thread FIFO inbox preventing mid-turn preemption when control-plane `thread_send`
/// messages arrive while a local thread is busy (`WO-126`).
#[derive(Debug, Default)]
pub struct ThreadMailbox {
    queues: HashMap<String, VecDeque<QueuedMailboxMessage>>,
}

impl ThreadMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a message to `thread_id`'s bounded FIFO queue (max [`MAX_THREAD_MAILBOX_MESSAGES`]).
    /// When the queue is already full, evicts the oldest entry first so memory remains bounded.
    pub fn enqueue(
        &mut self,
        thread_id: impl Into<String>,
        sender_label: impl Into<String>,
        message: impl Into<String>,
        now_ms: i64,
    ) -> MailboxEnqueueOutcome {
        let tid = thread_id.into();
        let queue = self.queues.entry(tid).or_default();
        let mut evicted_oldest = false;
        while queue.len() >= MAX_THREAD_MAILBOX_MESSAGES {
            let _ = queue.pop_front();
            evicted_oldest = true;
        }
        queue.push_back(QueuedMailboxMessage {
            sender_label: sender_label.into(),
            message: message.into(),
            enqueued_at_ms: now_ms,
        });
        MailboxEnqueueOutcome {
            queue_len: queue.len(),
            evicted_oldest,
        }
    }

    /// Drains as many leading FIFO messages as fit within `max_bytes` (strict UTF-8 boundary),
    /// leaving any overflow queued for subsequent idle turns.
    pub fn drain_next_batch(&mut self, thread_id: &str, max_bytes: usize) -> Option<String> {
        let queue = self.queues.get_mut(thread_id)?;
        if queue.is_empty() {
            self.queues.remove(thread_id);
            return None;
        }
        let budget = max_bytes.max(1);
        const SEP: &str = "\n\n---\n\n";
        let mut out = String::new();

        while let Some(front) = queue.front() {
            let formatted = format_mailbox_entry(front);
            if out.is_empty() {
                let _ = queue.pop_front();
                if formatted.len() <= budget {
                    out.push_str(&formatted);
                } else {
                    out.push_str(&truncate_utf8_with_ellipsis(&formatted, budget));
                    break;
                }
            } else if out.len() + SEP.len() + formatted.len() <= budget {
                let _ = queue.pop_front();
                out.push_str(SEP);
                out.push_str(&formatted);
            } else {
                break;
            }
        }

        if queue.is_empty() {
            self.queues.remove(thread_id);
        }

        if out.is_empty() {
            None
        } else {
            debug_assert!(out.len() <= budget);
            Some(out)
        }
    }

    pub fn pending_len(&self, thread_id: &str) -> usize {
        self.queues.get(thread_id).map_or(0, VecDeque::len)
    }

    pub fn has_pending(&self, thread_id: &str) -> bool {
        self.pending_len(thread_id) > 0
    }

    pub fn remove_thread(&mut self, thread_id: &str) {
        self.queues.remove(thread_id);
    }

    pub fn clear(&mut self) {
        self.queues.clear();
    }
}

fn format_mailbox_entry(entry: &QueuedMailboxMessage) -> String {
    let sender = entry.sender_label.trim();
    if sender.is_empty() {
        format!("[mailbox]\n{}", entry.message.trim())
    } else {
        format!("[mailbox from {sender}]\n{}", entry.message.trim())
    }
}

fn truncate_utf8_with_ellipsis(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    const SUFFIX: &str = "\n…(truncated)";
    if max_bytes <= SUFFIX.len() {
        return truncate_utf8_bytes(raw, max_bytes).0.to_string();
    }
    let prefix = truncate_utf8_bytes(raw, max_bytes - SUFFIX.len())
        .0
        .trim_end();
    format!("{prefix}{SUFFIX}")
}

/// Extracts Section 1 (iron rules) from `.workorders/SUPERVISOR_MEMORY.md`.
fn extract_supervisor_section_1(markdown: &str) -> Option<String> {
    let mut lines = Vec::new();
    let mut in_section_1 = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        let is_h2 = trimmed.starts_with("## ");
        let is_h1_numbered = trimmed.starts_with("# 1.") || trimmed.starts_with("# 一");
        if !in_section_1 {
            if is_h2
                && (trimmed.starts_with("## 1.")
                    || trimmed.starts_with("## 1 ")
                    || trimmed.starts_with("## 一")
                    || trimmed.contains("铁律"))
                || is_h1_numbered
            {
                in_section_1 = true;
                lines.push(line);
            }
        } else {
            if is_h2 || trimmed.starts_with(AUTO_STATUS_START_MARKER) {
                break;
            }
            lines.push(line);
        }
    }
    let body = lines.join("\n");
    let trimmed = body.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Extracts Section 3 (`<!-- AUTO_STATUS_START -->...<!-- AUTO_STATUS_END -->`) from
/// `.workorders/SUPERVISOR_MEMORY.md`.
fn extract_supervisor_auto_status(markdown: &str) -> Option<String> {
    let start_idx = markdown.find(AUTO_STATUS_START_MARKER)?;
    let after_start = &markdown[start_idx + AUTO_STATUS_START_MARKER.len()..];
    let inner = match after_start.find(AUTO_STATUS_END_MARKER) {
        Some(end_idx) => &after_start[..end_idx],
        None => after_start,
    };
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(format!(
        "{AUTO_STATUS_START_MARKER}\n{trimmed}\n{AUTO_STATUS_END_MARKER}"
    ))
}

/// Formats a compact, human-readable summary of `.workorders/BOARD.json`.
fn summarize_board_json(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let mut lines = Vec::new();

    if let Some(obj) = value.as_object() {
        let mut header_parts = Vec::new();
        for key in ["project", "repo", "updated_at", "updatedAt", "version"] {
            if let Some(v) = obj.get(key).and_then(serde_json::Value::as_str)
                && !v.trim().is_empty()
            {
                header_parts.push(format!("{key}={}", v.trim()));
            }
        }
        if !header_parts.is_empty() {
            lines.push(header_parts.join(" | "));
        }
    }

    let entries: Option<&Vec<serde_json::Value>> = if let Some(arr) = value.as_array() {
        Some(arr)
    } else if let Some(obj) = value.as_object() {
        ["workorders", "tickets", "items", "tasks", "cards"]
            .iter()
            .find_map(|key| obj.get(*key).and_then(serde_json::Value::as_array))
    } else {
        None
    };

    if let Some(arr) = entries {
        for item in arr.iter().take(24) {
            if let Some(obj) = item.as_object() {
                let id = obj
                    .get("id")
                    .or_else(|| obj.get("code"))
                    .or_else(|| obj.get("wo"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let status = obj
                    .get("status")
                    .or_else(|| obj.get("state"))
                    .or_else(|| obj.get("phase"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let title = obj
                    .get("title")
                    .or_else(|| obj.get("name"))
                    .or_else(|| obj.get("summary"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match (id, status, title) {
                    (Some(i), Some(s), Some(t)) => lines.push(format!("- {i} [{s}]: {t}")),
                    (Some(i), Some(s), None) => lines.push(format!("- {i} [{s}]")),
                    (Some(i), None, Some(t)) => lines.push(format!("- {i}: {t}")),
                    (None, Some(s), Some(t)) => lines.push(format!("- [{s}] {t}")),
                    _ => {
                        if let Ok(compact) = serde_json::to_string(item) {
                            lines.push(format!("- {compact}"));
                        }
                    }
                }
            } else if let Ok(compact) = serde_json::to_string(item) {
                lines.push(format!("- {compact}"));
            }
        }
    }

    if lines.is_empty() {
        let compact = serde_json::to_string(&value).ok()?;
        let compact_trimmed = compact.trim();
        if compact_trimmed.is_empty() || compact_trimmed == "{}" || compact_trimmed == "[]" {
            return None;
        }
        return Some(compact_trimmed.to_string());
    }

    Some(lines.join("\n"))
}

/// Read-only scanner assembling a strictly UTF-8 bounded (`<= 4096` bytes) authoritative fact
/// snapshot from `.workorders/SUPERVISOR_MEMORY.md` (prioritizing Section 1 iron rules + Section 3
/// `<!-- AUTO_STATUS_START -->...<!-- AUTO_STATUS_END -->`) and `.workorders/BOARD.json`.
///
/// Silently returns `None` when `.workorders/` does not exist or contains no usable content.
pub fn build_workspace_fact_snapshot(workspace_path: &Path) -> Option<String> {
    let workorders_dir = workspace_path.join(".workorders");
    if !workorders_dir.is_dir() {
        return None;
    }

    let memory_raw = std::fs::read_to_string(workorders_dir.join("SUPERVISOR_MEMORY.md")).ok();
    let (section_1, section_3, memory_fallback) = match memory_raw.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let s1 = extract_supervisor_section_1(raw);
            let s3 = extract_supervisor_auto_status(raw);
            let fallback = if s1.is_none() && s3.is_none() {
                Some(raw.trim().to_string())
            } else {
                None
            };
            (s1, s3, fallback)
        }
        _ => (None, None, None),
    };

    let board_summary = std::fs::read_to_string(workorders_dir.join("BOARD.json"))
        .ok()
        .and_then(|raw| summarize_board_json(&raw));

    let mut sections: Vec<(&'static str, String)> = Vec::new();
    if let Some(s1) = section_1 {
        sections.push(("### SUPERVISOR_MEMORY (Section 1)", s1));
    }
    if let Some(s3) = section_3 {
        sections.push(("### SUPERVISOR_MEMORY (Auto Status)", s3));
    }
    if let Some(fb) = memory_fallback {
        sections.push(("### SUPERVISOR_MEMORY", fb));
    }
    if let Some(board) = board_summary {
        sections.push(("### BOARD.json", board));
    }

    if sections.is_empty() {
        return None;
    }

    let inner_budget = MAX_WORKSPACE_FACT_SNAPSHOT_BYTES
        .saturating_sub(FACT_SNAPSHOT_OPEN_TAG.len() + FACT_SNAPSHOT_CLOSE_TAG.len());

    let assembled_full: String = sections
        .iter()
        .map(|(header, body)| format!("{header}\n{body}"))
        .collect::<Vec<_>>()
        .join("\n\n");

    let inner = if assembled_full.len() <= inner_budget {
        assembled_full
    } else {
        // Allocate fair bounded slices per present section so an oversized Section 1 never
        // starves Section 3 (`AUTO_STATUS`) or `BOARD.json`.
        let count = sections.len().max(1);
        let separator_overhead = count.saturating_sub(1) * 2;
        let per_section = inner_budget.saturating_sub(separator_overhead) / count;
        let bounded: String = sections
            .iter()
            .map(|(header, body)| {
                let header_budget = header.len().saturating_add(1);
                let body_budget = per_section.saturating_sub(header_budget);
                let clipped = truncate_utf8_with_ellipsis(body, body_budget);
                format!("{header}\n{clipped}")
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        truncate_utf8_with_ellipsis(&bounded, inner_budget)
    };

    let wrapped = format!("{FACT_SNAPSHOT_OPEN_TAG}{inner}{FACT_SNAPSHOT_CLOSE_TAG}");
    debug_assert!(wrapped.len() <= MAX_WORKSPACE_FACT_SNAPSHOT_BYTES);
    Some(wrapped)
}

fn format_recent_transcript_excerpt(
    db: &WorkbenchDb,
    thread_id: &str,
    max_bytes: usize,
) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let budget = max_bytes.min(MAX_RELAY_TRANSCRIPT_EXCERPT_BYTES);
    let view = db
        .read_thread_messages(
            thread_id,
            None,
            None,
            RELAY_RECENT_MESSAGE_LIMIT,
            RELAY_RECENT_MESSAGE_LIMIT * 4096,
        )
        .ok()?;
    if view.messages.is_empty() {
        return None;
    }

    let formatted_entries: Vec<String> = view
        .messages
        .iter()
        .map(|msg| format!("[{}] {}", msg.role, msg.content.trim()))
        .collect();
    let joined_full = formatted_entries.join("\n\n");
    if joined_full.len() <= budget {
        return Some(joined_full);
    }

    let count = formatted_entries.len().max(1);
    let sep_overhead = count.saturating_sub(1) * 2;
    let per_entry_budget = budget.saturating_sub(sep_overhead) / count;
    let bounded = formatted_entries
        .iter()
        .map(|entry| truncate_utf8_with_ellipsis(entry, per_entry_budget.max(1)))
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(truncate_utf8_with_ellipsis(&bounded, budget))
}

/// Read-only builder assembling a strictly UTF-8 bounded (`<= 10 KiB`)
/// `<seamless_context_handover>...</seamless_context_handover>` brief for in-place native session
/// rotation (`WO-126`).
///
/// Combines up to the 6 most recent key user/assistant `transcript_items` (`<= 6144` bytes) with
/// the optional authoritative `.workorders/` workspace fact snapshot (`<= 4096` bytes).
pub fn build_seamless_relay_brief(
    db: &WorkbenchDb,
    thread_id: &str,
    workspace_path: Option<&Path>,
) -> String {
    const INTRO: &str =
        "以下为当前逻辑会话上下文整理后的精炼交接摘要，请无缝延续既有任务、约束与对话语境：";
    const TRANSCRIPT_HEADER: &str = "### 近期关键对话摘录\n";

    let inner_budget = MAX_SEAMLESS_RELAY_BRIEF_BYTES
        .saturating_sub(RELAY_HANDOVER_OPEN_TAG.len() + RELAY_HANDOVER_CLOSE_TAG.len());
    let fact_snapshot = workspace_path.and_then(build_workspace_fact_snapshot);

    let reserved_for_intro_and_facts = INTRO.len()
        + fact_snapshot
            .as_ref()
            .map_or(0, |fact| fact.len().saturating_add(2));
    let transcript_section_budget = inner_budget
        .saturating_sub(reserved_for_intro_and_facts)
        .saturating_sub(2);
    let transcript_body_budget = transcript_section_budget
        .saturating_sub(TRANSCRIPT_HEADER.len())
        .min(MAX_RELAY_TRANSCRIPT_EXCERPT_BYTES);

    let mut sections: Vec<String> = vec![INTRO.to_string()];
    if let Some(excerpt) = format_recent_transcript_excerpt(db, thread_id, transcript_body_budget) {
        sections.push(format!("{TRANSCRIPT_HEADER}{excerpt}"));
    }
    if let Some(fact) = fact_snapshot {
        sections.push(fact);
    }

    let assembled = sections.join("\n\n");
    let inner = truncate_utf8_with_ellipsis(&assembled, inner_budget);
    let wrapped = format!("{RELAY_HANDOVER_OPEN_TAG}{inner}{RELAY_HANDOVER_CLOSE_TAG}");
    debug_assert!(wrapped.len() <= MAX_SEAMLESS_RELAY_BRIEF_BYTES);
    wrapped
}

impl CoreWorker {
    /// Returns whether long-session auto-maintenance is enabled for `thread_id` (`WO-127`).
    pub(super) fn is_long_session_enabled_for_thread(&self, thread_id: &str) -> bool {
        self.long_session_enabled_threads.contains(thread_id)
    }

    /// Builds an effective policy snapshot for `thread_id` whose `enabled` flag reflects the
    /// per-thread opt-in set (`WO-127`).
    fn effective_long_session_policy_for_thread(&self, thread_id: &str) -> LongSessionPolicyConfig {
        let mut policy = self.long_session_policy.clone().normalized();
        policy.enabled = self.is_long_session_enabled_for_thread(thread_id);
        policy
    }

    pub(super) fn is_long_session_auto_compacting(&self, thread_id: &str) -> bool {
        self.long_session_states
            .get(thread_id)
            .is_some_and(|st| st.auto_compacting)
    }

    /// Consumes and returns the one-shot workspace fact snapshot or seamless relay handover brief
    /// prepared for `thread_id`, clearing it immediately so it is never injected twice.
    pub(super) fn take_pending_fact_snapshot(&mut self, thread_id: &str) -> Option<String> {
        self.long_session_states
            .get_mut(thread_id)
            .and_then(|st| st.pending_fact_snapshot.take())
    }

    /// Consumes `pending_fact_snapshot` for prompt dispatch: allowed whenever per-thread
    /// auto-maintenance is enabled for `thread_id`, or when an explicit manual `SeamlessRelayThread`
    /// staged a `<seamless_context_handover>` brief.
    pub(super) fn take_pending_fact_snapshot_for_dispatch(
        &mut self,
        thread_id: &str,
        policy_enabled: bool,
    ) -> Option<String> {
        let allow = policy_enabled
            || self
                .long_session_states
                .get(thread_id)
                .and_then(|st| st.pending_fact_snapshot.as_deref())
                .is_some_and(|snapshot| snapshot.starts_with(RELAY_HANDOVER_OPEN_TAG));
        if !allow {
            return None;
        }
        self.take_pending_fact_snapshot(thread_id)
    }

    /// Performs an in-place seamless native session relay for an idle local thread (`WO-126`).
    ///
    /// Preserves the logical `thread_id`, sidebar entry, full `transcript_items`, and armed
    /// `delegation_watches`, while gracefully detaching the bloated native session, resetting
    /// `native_session_id = NULL` and `context_used_tokens = NULL`, incrementing `session_epoch`,
    /// staging a one-shot `<seamless_context_handover>` brief, and presenting a clean
    /// 「正在压缩整理上下文…」→「上下文压缩已完成」UX transition.
    pub(super) fn execute_seamless_session_relay(&mut self, thread_id: &str, now: i64) -> bool {
        if self
            .db
            .get_thread_archived_at_ms(thread_id)
            .ok()
            .flatten()
            .is_some()
        {
            return false;
        }
        let Some(meta) = self.db.get_thread_metadata(thread_id, now).ok().flatten() else {
            return false;
        };
        let thread_is_idle = matches!(meta.state, ThreadRunState::Idle | ThreadRunState::Completed)
            && !meta.has_pending_interactions()
            && !self.is_thread_busy_for_watch_wake(thread_id, meta.harness);
        if !thread_is_idle {
            return false;
        }

        let usage_permille = self
            .long_session_states
            .get(thread_id)
            .and_then(|st| st.last_usage_permille)
            .or_else(|| {
                self.db
                    .load_thread_usage_metrics(thread_id)
                    .ok()
                    .flatten()
                    .and_then(|u| u.context_usage_permille)
            })
            .unwrap_or(0);
        let prev_compaction_count = self
            .long_session_states
            .get(thread_id)
            .map_or(0, |st| st.compaction_count);

        // 1. Emit the seamless "Compacting" status so the UI shows the same clean experience.
        let compacting_state = ThreadRunState::Running {
            action_summary: "正在压缩整理上下文…".to_string(),
        };
        let _ = self.db.update_thread_state_and_metrics(
            thread_id,
            &compacting_state,
            &meta.turn_metrics,
            now,
        );
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: thread_id.to_string(),
            state: compacting_state,
            turn_metrics: meta.turn_metrics.clone(),
        });
        let compacting_phase = LongSessionPhase::Compacting { usage_permille };
        {
            let st = self
                .long_session_states
                .entry(thread_id.to_string())
                .or_default();
            st.auto_compacting = true;
            st.phase = compacting_phase.clone();
        }
        self.emit(CoreEvent::LongSessionPhaseUpdated {
            thread_id: thread_id.to_string(),
            phase: compacting_phase,
            compaction_count: prev_compaction_count,
        });

        // 2. Build bounded `<seamless_context_handover>` brief (recent transcript + workspace facts).
        let workspace_path = if self.long_session_policy.inject_fact_files {
            self.db
                .get_thread_working_dir(thread_id)
                .ok()
                .flatten()
                .or_else(|| self.db.get_project_path(&meta.workspace_id).ok().flatten())
        } else {
            None
        };
        let handover_brief =
            build_seamless_relay_brief(&self.db, thread_id, workspace_path.as_deref().map(Path::new));

        // 3. Increment monotonic `session_epoch`.
        let new_epoch = {
            let st = self
                .long_session_states
                .entry(thread_id.to_string())
                .or_default();
            st.session_epoch = st.session_epoch.saturating_add(1);
            st.session_epoch
        };

        // 4. Gracefully detach / tear down ONLY this thread's old native engine session.
        match meta.harness {
            HarnessKind::Codex => {
                self.detach_codex_session_for_relay(
                    thread_id,
                    meta.native_session_id.as_deref(),
                    now,
                );
            }
            HarnessKind::Pi => {
                self.shutdown_pi_session_for_relay(thread_id, now);
            }
            HarnessKind::Agy => {
                self.shutdown_agy_session_for_relay(thread_id, now);
            }
        }

        // 5. Reset `native_session_id = NULL` and context watermark in SQLite while preserving
        //    all transcript history, watches, title, workspace, and model/thinking settings.
        if let Err(err) = self.db.clear_thread_native_session_for_relay(thread_id, now) {
            if let Some(st) = self.long_session_states.get_mut(thread_id) {
                st.auto_compacting = false;
                st.phase = LongSessionPhase::Normal;
            }
            let _ = self.db.update_thread_state_and_metrics(
                thread_id,
                &ThreadRunState::Idle,
                &meta.turn_metrics,
                now,
            );
            self.emit(CoreEvent::ThreadStateUpdated {
                thread_id: thread_id.to_string(),
                state: ThreadRunState::Idle,
                turn_metrics: meta.turn_metrics,
            });
            self.emit(CoreEvent::LongSessionPhaseUpdated {
                thread_id: thread_id.to_string(),
                phase: LongSessionPhase::Normal,
                compaction_count: prev_compaction_count,
            });
            self.emit(CoreEvent::Error {
                operation: "SeamlessRelayThread".into(),
                message: format!("无感换棒清空底层会话绑定失败：{err}"),
            });
            return false;
        }
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: thread_id.to_string(),
            native_session_id: None,
        });
        self.emit(CoreEvent::NativeSessionFileUpdated {
            thread_id: thread_id.to_string(),
            native_session_file: None,
        });

        // 6. Reset long-session compaction counters and stage one-shot handover brief.
        {
            let st = self
                .long_session_states
                .entry(thread_id.to_string())
                .or_default();
            st.compaction_count = 0;
            st.auto_compacting = false;
            st.last_usage_permille = None;
            st.last_compact_at_ms = Some(now);
            st.phase = LongSessionPhase::Normal;
            st.pending_fact_snapshot = Some(handover_brief);
        }

        // 7. Restore `Idle`, append clean `SystemNotice`, broadcast phase `Normal`, and drain
        //    any queued watches/mailbox messages into the freshly rotated session.
        let mut cleared_metrics = meta.turn_metrics;
        cleared_metrics.context_used_tokens = None;
        cleared_metrics.elapsed_secs = None;
        let _ = self.db.update_thread_state_and_metrics(
            thread_id,
            &ThreadRunState::Idle,
            &cleared_metrics,
            now,
        );
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: thread_id.to_string(),
            state: ThreadRunState::Idle,
            turn_metrics: cleared_metrics,
        });
        self.persist_and_emit_notice(
            thread_id,
            "long-session-compact",
            "上下文压缩已完成".to_string(),
            now,
        );
        let _ = self.db.append_journal_event(
            Some(thread_id),
            "long_session.seamless_relay.completed",
            &serde_json::json!({
                "session_epoch": new_epoch,
                "harness": meta.harness.code(),
            })
            .to_string(),
            now,
        );
        self.emit(CoreEvent::LongSessionPhaseUpdated {
            thread_id: thread_id.to_string(),
            phase: LongSessionPhase::Normal,
            compaction_count: 0,
        });
        self.drain_pending_watches_for_parent(thread_id, now);
        self.drain_thread_mailbox_on_idle(thread_id, now);
        true
    }

    /// Dispatches the next bounded FIFO batch from [`ThreadMailbox`] once `thread_id` is idle
    /// (`WO-126`/`WO-127`). Strictly no-ops when auto-maintenance is disabled for `thread_id`
    /// or the queue is empty.
    pub(super) fn drain_thread_mailbox_on_idle(&mut self, thread_id: &str, now: i64) -> bool {
        if !self.is_long_session_enabled_for_thread(thread_id)
            || !self.thread_mailbox.has_pending(thread_id)
        {
            return false;
        }
        if self
            .db
            .get_thread_archived_at_ms(thread_id)
            .ok()
            .flatten()
            .is_some()
        {
            self.thread_mailbox.remove_thread(thread_id);
            return false;
        }
        let Some(meta) = self.db.get_thread_metadata(thread_id, now).ok().flatten() else {
            self.thread_mailbox.remove_thread(thread_id);
            return false;
        };
        let is_idle = matches!(meta.state, ThreadRunState::Idle | ThreadRunState::Completed)
            && !meta.has_pending_interactions()
            && !self.is_thread_busy_for_watch_wake(thread_id, meta.harness);
        if !is_idle {
            return false;
        }
        let Some(batch) = self
            .thread_mailbox
            .drain_next_batch(thread_id, MAX_THREAD_MAILBOX_BATCH_BYTES)
        else {
            return false;
        };
        let origin = SubmitOrigin::Delegation {
            request_id: meta
                .delegation_request_id
                .clone()
                .unwrap_or_else(|| format!("thread-mailbox-{thread_id}-{now}")),
            parent_thread_id: meta
                .parent_thread_id
                .clone()
                .unwrap_or_else(|| thread_id.to_string()),
        };
        self.handle_command(UiCommand::SubmitPrompt {
            workspace_id: meta.workspace_id,
            thread_id: Some(meta.id),
            content: batch,
            harness: meta.harness,
            model_id: meta.model_id,
            thinking_level: meta.thinking_level,
            origin,
            references: Vec::new(),
        });
        true
    }

    /// Records fresh context utilization telemetry and advances the safe-point state machine.
    ///
    /// Strict zero-overhead guard: returns immediately when auto-maintenance is disabled for `thread_id`.
    pub(super) fn on_long_session_usage_updated(
        &mut self,
        thread_id: &str,
        usage_permille: Option<u16>,
        now: i64,
    ) {
        if !self.is_long_session_enabled_for_thread(thread_id) {
            return;
        }
        if let Some(permille) = usage_permille {
            self.long_session_states
                .entry(thread_id.to_string())
                .or_default()
                .last_usage_permille = Some(permille);
        }
        self.maybe_advance_long_session(thread_id, now);
    }

    fn count_active_children_for_long_session(&self, thread_id: &str) -> usize {
        let armed_watches = list_watches(
            &self.db,
            &WatchListFilter {
                target_thread_id: None,
                notify_thread_id: Some(thread_id.to_string()),
                delegation_request_id: None,
                state: Some(WatchState::Armed),
                include_terminal: false,
                limit: Some(100),
            },
        )
        .map_or(0, |watches| watches.len());
        let agy_bg = self
            .agy_background_trackers
            .get(thread_id)
            .map_or(0, |t| t.active_task_count() + t.running_subagent_count());
        armed_watches.saturating_add(agy_bg)
    }

    /// Evaluates whether `thread_id` should enter `Draining`, trigger legal `/compact`, or perform
    /// an in-place seamless native session relay (`WO-126`/`WO-127`).
    ///
    /// Strictly no-ops with zero DB reads or side effects when auto-maintenance is disabled for `thread_id`.
    pub(super) fn maybe_advance_long_session(&mut self, thread_id: &str, now: i64) {
        if !self.is_long_session_enabled_for_thread(thread_id) {
            return;
        }
        if self
            .db
            .get_thread_archived_at_ms(thread_id)
            .ok()
            .flatten()
            .is_some()
        {
            return;
        }
        let Some(meta) = self.db.get_thread_metadata(thread_id, now).ok().flatten() else {
            return;
        };

        let usage_permille = self
            .long_session_states
            .get(thread_id)
            .and_then(|st| st.last_usage_permille)
            .or_else(|| {
                self.db
                    .load_thread_usage_metrics(thread_id)
                    .ok()
                    .flatten()
                    .and_then(|u| u.context_usage_permille)
            });
        let Some(usage_permille) = usage_permille else {
            return;
        };

        let active_child_count = self.count_active_children_for_long_session(thread_id);
        let thread_is_idle = matches!(meta.state, ThreadRunState::Idle | ThreadRunState::Completed)
            && !meta.has_pending_interactions()
            && !self.is_thread_busy_for_watch_wake(thread_id, meta.harness);

        let (already_compacting, in_cooldown, compaction_count) = {
            let st = self.long_session_states.get(thread_id);
            let auto_compacting = st.is_some_and(|s| s.auto_compacting);
            let already = auto_compacting
                || self.compacting_threads.contains(thread_id)
                || self.pi_compacting_threads.contains(thread_id);
            let cooldown = st
                .and_then(|s| s.last_compact_at_ms)
                .is_some_and(|last| now.saturating_sub(last) < LONG_SESSION_COMPACT_COOLDOWN_MS);
            let count = st.map_or(0, |s| s.compaction_count);
            (already, cooldown, count)
        };

        let effective_policy = self.effective_long_session_policy_for_thread(thread_id);
        let decision = evaluate_safe_point_action(
            &effective_policy,
            SafePointEvalInput {
                usage_permille,
                active_child_count,
                thread_is_idle,
                already_compacting,
                in_cooldown,
                compaction_count,
            },
        );

        match decision {
            SafePointDecision::Noop => {
                let cleared_count = if usage_permille
                    < self.long_session_policy.compact_threshold_permille
                    && !already_compacting
                {
                    self.long_session_states.get_mut(thread_id).and_then(|st| {
                        if matches!(st.phase, LongSessionPhase::Draining { .. }) {
                            st.phase = LongSessionPhase::Normal;
                            Some(st.compaction_count)
                        } else {
                            None
                        }
                    })
                } else {
                    None
                };
                if let Some(count) = cleared_count {
                    self.emit(CoreEvent::LongSessionPhaseUpdated {
                        thread_id: thread_id.to_string(),
                        phase: LongSessionPhase::Normal,
                        compaction_count: count,
                    });
                }
            }
            SafePointDecision::EnterDraining => {
                let next_phase = LongSessionPhase::Draining {
                    usage_permille,
                    active_children: active_child_count,
                };
                let (changed, count) = {
                    let st = self
                        .long_session_states
                        .entry(thread_id.to_string())
                        .or_default();
                    if st.phase != next_phase {
                        st.phase = next_phase.clone();
                        (true, st.compaction_count)
                    } else {
                        (false, st.compaction_count)
                    }
                };
                if changed {
                    self.emit(CoreEvent::LongSessionPhaseUpdated {
                        thread_id: thread_id.to_string(),
                        phase: next_phase,
                        compaction_count: count,
                    });
                }
            }
            SafePointDecision::TriggerSeamlessRelay => {
                let _ = self.execute_seamless_session_relay(thread_id, now);
            }
            SafePointDecision::TriggerCompact => {
                if !self.has_harness_factory(meta.harness) {
                    return;
                }
                let compacting_phase = LongSessionPhase::Compacting { usage_permille };
                {
                    let st = self
                        .long_session_states
                        .entry(thread_id.to_string())
                        .or_default();
                    st.auto_compacting = true;
                    st.last_compact_at_ms = Some(now);
                    st.phase = compacting_phase.clone();
                }
                self.emit(CoreEvent::LongSessionPhaseUpdated {
                    thread_id: thread_id.to_string(),
                    phase: compacting_phase,
                    compaction_count,
                });

                let model_id = meta.model_id.clone();
                let thinking_level = meta.thinking_level;
                self.enqueue_and_dispatch_prompt(
                    meta,
                    "/compact".to_string(),
                    model_id,
                    thinking_level,
                    now,
                );
            }
        }
    }

    /// Finalizes an in-flight automated safe-point compaction for `thread_id`.
    ///
    /// Idempotent: returns immediately if no automated safe-point compaction is active on `thread_id`.
    pub(super) fn on_long_session_compaction_finished(
        &mut self,
        thread_id: &str,
        succeeded: bool,
        now: i64,
    ) {
        if !self.is_long_session_auto_compacting(thread_id) {
            return;
        }

        let (next_phase, compaction_count, should_prepare_snapshot) = {
            let st = self
                .long_session_states
                .entry(thread_id.to_string())
                .or_default();
            st.auto_compacting = false;
            st.last_compact_at_ms = Some(now);
            if succeeded {
                st.compaction_count = st.compaction_count.saturating_add(1);
                st.last_usage_permille = None;
                let phase = if st.compaction_count
                    >= self.long_session_policy.seamless_relay_after_compactions
                {
                    LongSessionPhase::ReadyForSeamlessRelay {
                        compaction_count: st.compaction_count,
                    }
                } else {
                    LongSessionPhase::Normal
                };
                st.phase = phase.clone();
                (
                    phase,
                    st.compaction_count,
                    self.long_session_enabled_threads.contains(thread_id)
                        && self.long_session_policy.inject_fact_files,
                )
            } else {
                st.phase = LongSessionPhase::Normal;
                (LongSessionPhase::Normal, st.compaction_count, false)
            }
        };

        if should_prepare_snapshot {
            let workspace_path = self
                .db
                .get_thread_metadata(thread_id, now)
                .ok()
                .flatten()
                .and_then(|meta| self.db.get_project_path(&meta.workspace_id).ok().flatten());
            let snapshot = workspace_path
                .as_deref()
                .and_then(|path| build_workspace_fact_snapshot(Path::new(path)));
            if let Some(st) = self.long_session_states.get_mut(thread_id) {
                st.pending_fact_snapshot = snapshot;
            }
        }

        self.emit(CoreEvent::LongSessionPhaseUpdated {
            thread_id: thread_id.to_string(),
            phase: next_phase,
            compaction_count,
        });

        if succeeded {
            let has_fact_snapshot = self
                .long_session_states
                .get(thread_id)
                .is_some_and(|st| st.pending_fact_snapshot.is_some());
            let notice_text = if has_fact_snapshot {
                format!(
                    "安全点上下文压缩已完成（累计第 {compaction_count} 次，已准备权威工作区事实摘要并将在下条提示前缀自动注入一次）。"
                )
            } else {
                format!("安全点上下文压缩已完成（累计第 {compaction_count} 次）。")
            };
            self.persist_and_emit_notice(thread_id, "long-session-compact", notice_text, now);
            self.drain_pending_watches_for_parent(thread_id, now);
            self.drain_thread_mailbox_on_idle(thread_id, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wo_125_policy_defaults_disabled_and_clamps_bounds() {
        let default_policy = LongSessionPolicyConfig::default();
        assert!(!default_policy.enabled, "WO-125 must default to disabled");
        assert_eq!(default_policy.compact_threshold_permille, 750);
        assert_eq!(default_policy.hard_threshold_permille, 850);
        assert_eq!(default_policy.seamless_relay_after_compactions, 3);
        assert!(default_policy.inject_fact_files);

        // Lower-bound clamping: compact >= 500, hard >= compact + 50, relay >= 1.
        let low = LongSessionPolicyConfig {
            enabled: true,
            compact_threshold_permille: 120,
            hard_threshold_permille: 200,
            seamless_relay_after_compactions: 0,
            inject_fact_files: false,
        }
        .normalized();
        assert!(low.enabled);
        assert_eq!(low.compact_threshold_permille, 500);
        assert_eq!(low.hard_threshold_permille, 550);
        assert_eq!(low.seamless_relay_after_compactions, 1);
        assert!(!low.inject_fact_files);

        // Upper-bound clamping: compact <= 900, hard <= 950, relay <= 10.
        let high = LongSessionPolicyConfig {
            enabled: true,
            compact_threshold_permille: 999,
            hard_threshold_permille: 1000,
            seamless_relay_after_compactions: 42,
            inject_fact_files: true,
        }
        .normalized();
        assert_eq!(high.compact_threshold_permille, 900);
        assert_eq!(high.hard_threshold_permille, 950);
        assert_eq!(high.seamless_relay_after_compactions, 10);

        // SQLite preference persistence: missing & malformed JSON safely fall back to disabled default.
        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        assert_eq!(
            db.get_long_session_policy().expect("default policy"),
            LongSessionPolicyConfig::default()
        );
        db.set_preference(
            crate::store::PREF_LONG_SESSION_POLICY_JSON,
            "{not-valid-json",
            1000,
        )
        .expect("write malformed pref");
        let recovered = db.get_long_session_policy().expect("fallback on bad json");
        assert!(!recovered.enabled);
        assert_eq!(recovered, LongSessionPolicyConfig::default());

        let saved = db
            .set_long_session_policy(
                LongSessionPolicyConfig {
                    enabled: true,
                    compact_threshold_permille: 800,
                    hard_threshold_permille: 820,
                    seamless_relay_after_compactions: 5,
                    inject_fact_files: true,
                },
                2000,
            )
            .expect("save policy");
        assert!(saved.enabled);
        assert_eq!(saved.compact_threshold_permille, 800);
        assert_eq!(saved.hard_threshold_permille, 850);
        assert_eq!(saved.seamless_relay_after_compactions, 5);
        assert_eq!(
            db.get_long_session_policy().expect("reload saved policy"),
            saved
        );
    }

    #[test]
    fn wo_125_safe_point_state_machine_drains_compacts_respects_cooldown_and_signals_relay() {
        let disabled = LongSessionPolicyConfig::default();
        assert_eq!(
            evaluate_safe_point_action(
                &disabled,
                SafePointEvalInput {
                    usage_permille: 920,
                    active_child_count: 0,
                    thread_is_idle: true,
                    already_compacting: false,
                    in_cooldown: false,
                    compaction_count: 0,
                },
            ),
            SafePointDecision::Noop,
            "disabled policy must always Noop"
        );

        let policy = LongSessionPolicyConfig {
            enabled: true,
            compact_threshold_permille: 750,
            hard_threshold_permille: 850,
            seamless_relay_after_compactions: 3,
            inject_fact_files: true,
        };

        // Below soft threshold -> Noop.
        assert_eq!(
            evaluate_safe_point_action(
                &policy,
                SafePointEvalInput {
                    usage_permille: 749,
                    active_child_count: 0,
                    thread_is_idle: true,
                    already_compacting: false,
                    in_cooldown: false,
                    compaction_count: 0,
                },
            ),
            SafePointDecision::Noop
        );

        // Between 75% and 85% with active children -> EnterDraining.
        assert_eq!(
            evaluate_safe_point_action(
                &policy,
                SafePointEvalInput {
                    usage_permille: 760,
                    active_child_count: 2,
                    thread_is_idle: true,
                    already_compacting: false,
                    in_cooldown: false,
                    compaction_count: 0,
                },
            ),
            SafePointDecision::EnterDraining
        );

        // Active children drained to 0, but main thread still running -> Noop until idle.
        assert_eq!(
            evaluate_safe_point_action(
                &policy,
                SafePointEvalInput {
                    usage_permille: 760,
                    active_child_count: 0,
                    thread_is_idle: false,
                    already_compacting: false,
                    in_cooldown: false,
                    compaction_count: 0,
                },
            ),
            SafePointDecision::Noop
        );

        // Idle + 0 active children + >= 75% -> TriggerCompact.
        assert_eq!(
            evaluate_safe_point_action(
                &policy,
                SafePointEvalInput {
                    usage_permille: 760,
                    active_child_count: 0,
                    thread_is_idle: true,
                    already_compacting: false,
                    in_cooldown: false,
                    compaction_count: 1,
                },
            ),
            SafePointDecision::TriggerCompact
        );

        // Hard threshold (>= 85%) triggers compact on idle even with active children.
        assert_eq!(
            evaluate_safe_point_action(
                &policy,
                SafePointEvalInput {
                    usage_permille: 850,
                    active_child_count: 3,
                    thread_is_idle: true,
                    already_compacting: false,
                    in_cooldown: false,
                    compaction_count: 2,
                },
            ),
            SafePointDecision::TriggerCompact
        );

        // Already compacting or in cooldown -> Noop.
        assert_eq!(
            evaluate_safe_point_action(
                &policy,
                SafePointEvalInput {
                    usage_permille: 900,
                    active_child_count: 0,
                    thread_is_idle: true,
                    already_compacting: true,
                    in_cooldown: false,
                    compaction_count: 0,
                },
            ),
            SafePointDecision::Noop
        );
        assert_eq!(
            evaluate_safe_point_action(
                &policy,
                SafePointEvalInput {
                    usage_permille: 900,
                    active_child_count: 0,
                    thread_is_idle: true,
                    already_compacting: false,
                    in_cooldown: true,
                    compaction_count: 0,
                },
            ),
            SafePointDecision::Noop
        );

        // Compaction count >= seamless_relay_after_compactions -> TriggerSeamlessRelay.
        assert_eq!(
            evaluate_safe_point_action(
                &policy,
                SafePointEvalInput {
                    usage_permille: 780,
                    active_child_count: 0,
                    thread_is_idle: true,
                    already_compacting: false,
                    in_cooldown: false,
                    compaction_count: 3,
                },
            ),
            SafePointDecision::TriggerSeamlessRelay
        );
    }

    #[test]
    fn wo_125_workspace_fact_snapshot_reads_bounded_section3_and_skips_non_workorder_dirs() {
        let unique = format!(
            "sb-wo125-facts-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        );
        let root = std::env::temp_dir().join(unique);
        let plain_dir = root.join("plain-repo");
        let wo_dir = root.join("workorder-repo");
        std::fs::create_dir_all(&plain_dir).expect("create plain dir");
        std::fs::create_dir_all(wo_dir.join(".workorders")).expect("create .workorders dir");

        // Non-workorder directory silently returns None.
        assert_eq!(build_workspace_fact_snapshot(&plain_dir), None);

        // Empty .workorders directory silently returns None.
        assert_eq!(build_workspace_fact_snapshot(&wo_dir), None);

        // Populate oversized Section 1 (multi-byte Chinese text) + Section 3 AUTO_STATUS + BOARD.json.
        let repeated_rule = "严禁越界修改非白名单文件并坚持最小有效改动。".repeat(120);
        let memory_md = format!(
            "# Supervisor Memory\n\n\
             ## 1. 铁律\n\
             - 保持默认关闭与合法原生压缩\n\
             - {repeated_rule}\n\n\
             ## 2. 历史流水\n\
             ignored verbose middle section\n\n\
             ## 3. 自动状态\n\
             <!-- AUTO_STATUS_START -->\n\
             - active_wo: WO-125\n\
             - branch: wo/125-safe-point-compaction\n\
             <!-- AUTO_STATUS_END -->\n"
        );
        std::fs::write(wo_dir.join(".workorders").join("SUPERVISOR_MEMORY.md"), memory_md)
            .expect("write SUPERVISOR_MEMORY.md");
        let board_json = serde_json::json!({
            "project": "gpui-harness-workbench",
            "workorders": [
                { "id": "WO-125", "status": "in_progress", "title": "超长会话自动保养阶段一" },
                { "id": "WO-126", "status": "queued", "title": "无感换棒阶段二" }
            ]
        });
        std::fs::write(
            wo_dir.join(".workorders").join("BOARD.json"),
            serde_json::to_string_pretty(&board_json).expect("serialize board"),
        )
        .expect("write BOARD.json");

        let snapshot = build_workspace_fact_snapshot(&wo_dir).expect("must build snapshot");
        assert!(snapshot.starts_with("<workspace_fact_snapshot>\n"));
        assert!(snapshot.ends_with("\n</workspace_fact_snapshot>"));
        assert!(
            snapshot.len() <= MAX_WORKSPACE_FACT_SNAPSHOT_BYTES,
            "snapshot must stay <= 4096 bytes, got {}",
            snapshot.len()
        );
        assert!(snapshot.contains("保持默认关闭与合法原生压缩"));
        assert!(snapshot.contains("active_wo: WO-125"));
        assert!(snapshot.contains("WO-125 [in_progress]: 超长会话自动保养阶段一"));
        assert!(
            !snapshot.contains("ignored verbose middle section"),
            "Section 2 should not crowd out Section 1 / Section 3"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn build_test_worker(
        db: WorkbenchDb,
        policy: LongSessionPolicyConfig,
    ) -> (CoreWorker, EventSubscription<SequencedEvent>) {
        let subscriptions = EventSubscriptionRegistry::new();
        let sub = subscriptions.subscribe(128);
        let (async_tx, async_rx) = flume::bounded(8);
        let (ctrl_tx, _ctrl_rx) = flume::bounded(8);
        let worker = CoreWorker {
            db,
            seq_gen: SeqGenerator::new(),
            subscriptions,
            shared: Arc::new(SharedChannelState::default()),
            async_result_tx: async_tx,
            async_result_rx: Some(async_rx),
            pending_turn_launches: PendingTurnLaunchGuard::new(),
            codex_dispatch_workers: Vec::new(),
            codex_factory: None,
            codex_client: None,
            codex_catalog: Vec::new(),
            pi_factory: None,
            agy_factory: None,
            agy_native_home: None,
            codex_mode: CoreCodexMode::Disabled,
            pi_mode: CorePiMode::Disabled,
            agy_quota_mode: CoreAgyMode::Disabled,
            btw_tasks: HashMap::new(),
            btw_finished_workers: Vec::new(),
            agy_quota: None,
            agy_quota_in_flight: false,
            agy_quota_worker: None,
            agy_quota_done_rx: None,
            agy_quota_last_fetched_at: None,
            agy_quota_failure_count: 0,
            price_catalog: Arc::new(ModelPriceCatalog::builtin()),
            agy_usage_generations: HashMap::new(),
            agy_usage_in_flight: HashSet::new(),
            agy_usage_queued: HashMap::new(),
            codex_last_billed_totals: HashMap::new(),
            agy_native_reader: Arc::new(FsAgyNativeStateReader::new(None)),
            agy_idle_reclaim_timeout: None,
            agy_wake_poll_interval: crate::harness::agy_background::DEFAULT_AGY_WAKE_POLL_INTERVAL,
            agy_wake_expect_timeout: crate::harness::agy_background::DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
            agy_clients: HashMap::new(),
            agy_session_ids: HashMap::new(),
            agy_config_options: HashMap::new(),
            agy_available_models: HashMap::new(),
            agy_prompt_image_support: HashMap::new(),
            agy_current_modes: HashMap::new(),
            agy_pending_mode_restore: HashMap::new(),
            active_agy_turns: HashMap::new(),
            agy_inflight_tools_by_wire_id: HashMap::new(),
            agy_aborted_prompt_ids: HashMap::new(),
            pending_agy_interactions: HashMap::new(),
            agy_lifecycles: HashMap::new(),
            agy_last_activity_at: HashMap::new(),
            agy_auto_reclaim_blocked_kinds: HashMap::new(),
            agy_reclaim_done_rxs: HashMap::new(),
            agy_reclaim_workers: HashMap::new(),
            last_agy_resume_latency_ms: None,
            last_agy_resumed_session_id: None,
            agy_background_trackers: HashMap::new(),
            agy_wake_observers: HashMap::new(),
            agy_last_emitted_bg_status: HashMap::new(),
            pi_idle_reclaim_timeout: None,
            pi_clients: HashMap::new(),
            pi_catalog: Vec::new(),
            pi_thinking_levels: Vec::new(),
            active_pi_turns: HashMap::new(),
            next_pi_turn_token: 1,
            pi_aborted_turn_tokens: HashMap::new(),
            pi_compacting_threads: HashSet::new(),
            pi_lifecycles: HashMap::new(),
            pi_last_activity_at: HashMap::new(),
            pi_auto_reclaim_blocked_kinds: HashMap::new(),
            pi_reclaim_done_rxs: HashMap::new(),
            pi_reclaim_workers: HashMap::new(),
            last_pi_resume_latency_ms: None,
            last_pi_resumed_session_id: None,
            pending_pi_interactions: HashMap::new(),
            codex_lifecycle: ProcessLifecycleQueue::new(),
            codex_hosted_threads: HashSet::new(),
            compacting_threads: HashSet::new(),
            interrupting_turns: HashMap::new(),
            active_background_tasks: HashMap::new(),
            reclaim_done_rx: None,
            reclaim_worker: None,
            last_resume_latency_ms: None,
            last_resumed_session_id: None,
            native_to_local_thread: HashMap::new(),
            attached_native_threads: HashSet::new(),
            active_turns: HashMap::new(),
            cancelled_codex_turns: HashMap::new(),
            codex_cancelled_unconfirmed_launches: HashMap::new(),
            pending_server_requests: HashMap::new(),
            pending_disconnect_checks: HashMap::new(),
            pending_disconnect_retries: HashMap::new(),
            last_completed_turn_ids: HashMap::new(),
            memory_sampler: ProcessTreeSampler::new(),
            last_memory_sample_at: Instant::now(),
            notice_seq: 0,
            control_pipe_name: None,
            session_credentials: SessionCredentialRegistry::new(),
            active_delegations_by_child: HashMap::new(),
            in_flight_watch_wakes: HashMap::new(),
            watchdog: Watchdog::from_runtime(&CoreRuntimeConfig::default()),
            child_turn_last_activity_at: HashMap::new(),
            host_identity: HostIdentity::generate_ephemeral().expect("ephemeral host identity"),
            pairing_nonces: PairingNonceRegistry::new(),
            peer_trust_store: LivePeerTrustStore::new(),
            peer_shared: Arc::new(PeerRuntimeShared::new()),
            peer_net: Arc::new(PeerNetworkRuntime::new()),
            peer_control_client: ControlClient::new(ctrl_tx),
            remote_views: RemoteHostViewManager::new(),
            active_remote_stream: None,
            remote_stream_gen: 0,
            remote_watch_subscribers: HashMap::new(),
            peer_relay_url: None,
            peer_relay_tls: RelayTlsConfig::SystemRoots,
            peer_disable_direct_for_test: false,
            next_local_import_batch_id: 0,
            active_local_imports: HashMap::new(),
            local_session_cancel: Arc::new(AtomicBool::new(false)),
            local_session_workers: Vec::new(),
            long_session_policy: policy,
            long_session_enabled_threads: HashSet::new(),
            long_session_states: HashMap::new(),
            thread_mailbox: ThreadMailbox::new(),
        };
        (worker, sub)
    }

    #[test]
    fn wo_126_seamless_relay_rotates_native_session_preserves_thread_id_and_watches_and_stages_handover() {
        let unique = format!("sb-wo126-relay-{}-{}", std::process::id(), unix_epoch_ms());
        let root = std::env::temp_dir().join(unique);
        let wo_dir = root.join(".workorders");
        std::fs::create_dir_all(&wo_dir).expect("create .workorders dir");
        std::fs::write(
            wo_dir.join("SUPERVISOR_MEMORY.md"),
            "## 1. 铁律\n- 严禁切换逻辑会话与丢弃历史\n\n## 3. 自动状态\n<!-- AUTO_STATUS_START -->\n- active_wo: WO-126\n<!-- AUTO_STATUS_END -->\n",
        )
        .expect("write SUPERVISOR_MEMORY.md");
        std::fs::write(
            wo_dir.join("BOARD.json"),
            r#"{"workorders":[{"id":"WO-126","status":"in_progress","title":"无感换棒与非抢占收件箱"}]}"#,
        )
        .expect("write BOARD.json");

        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        let now = 1_700_000_000_000i64;
        let ws = db
            .open_or_create_project(&root.to_string_lossy(), now)
            .expect("open project");
        let thread = db
            .create_thread(
                &ws.id,
                "主监督会话",
                HarnessKind::Codex,
                Some("gpt-5.3-codex"),
                Some(ThinkingLevel::High),
                Some("old-sess-1"),
                now,
            )
            .expect("create main thread");
        let sibling = db
            .create_thread(
                &ws.id,
                "兄弟会话",
                HarnessKind::Codex,
                None,
                None,
                Some("sibling-sess-1"),
                now,
            )
            .expect("create sibling thread");
        let child = db
            .create_thread(
                &ws.id,
                "执行子会话",
                HarnessKind::Codex,
                None,
                None,
                Some("child-sess-1"),
                now,
            )
            .expect("create child thread");

        // Record inflated context watermark & transcript items on the main thread.
        let high_metrics = TurnMetrics {
            elapsed_secs: Some(12),
            context_used_tokens: Some(180_000),
            context_window_tokens: Some(200_000),
        };
        db.update_thread_state_and_metrics(&thread.id, &ThreadRunState::Idle, &high_metrics, now)
            .expect("set high context metrics");
        let usage = crate::model::SessionUsageSnapshot {
            context_used_tokens: Some(180_000),
            context_window_tokens: Some(200_000),
            context_usage_permille: Some(900),
            ..Default::default()
        };
        db.update_thread_usage_metrics(&thread.id, &usage)
            .expect("save usage metrics");

        let items = [
            TranscriptItem::user_with_attachments(
                "u1",
                "请推进 WO-126 无感换棒改造",
                "10:00",
                Vec::new(),
                Vec::new(),
            ),
            TranscriptItem::assistant("a1", "已确认 SQLite 与核心状态机边界。", "10:01", false),
            TranscriptItem::user_with_attachments(
                "u2",
                "确保保留历史与 delegation_watches",
                "10:02",
                Vec::new(),
                Vec::new(),
            ),
            TranscriptItem::assistant("a2", "已规划单线程解绑与交接包注入方案。", "10:03", false),
        ];
        for (idx, item) in items.iter().enumerate() {
            db.append_transcript_item(&thread.id, item, now + idx as i64 + 1)
                .expect("append transcript item");
        }
        let history_count_before = db
            .load_transcript_tail(&thread.id, 100)
            .expect("load tail before")
            .items
            .len();
        assert_eq!(history_count_before, 4);

        // Register an armed delegation watch pointing to this logical thread.
        let watch = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child.id.clone(),
                target_host_id: None,
                notify_thread_id: thread.id.clone(),
                timeout_ms: None,
            },
            None,
            now + 10,
        )
        .expect("register armed watch")
        .record()
        .clone();
        assert_eq!(watch.state, WatchState::Armed);

        let policy = LongSessionPolicyConfig {
            enabled: true,
            ..LongSessionPolicyConfig::default()
        };
        let (mut worker, sub) = build_test_worker(db, policy);
        worker.codex_hosted_threads.insert(thread.id.clone());
        worker.codex_hosted_threads.insert(sibling.id.clone());
        worker.attached_native_threads.insert("old-sess-1".into());
        worker.attached_native_threads.insert("sibling-sess-1".into());
        worker
            .native_to_local_thread
            .insert("old-sess-1".into(), thread.id.clone());
        worker
            .native_to_local_thread
            .insert("sibling-sess-1".into(), sibling.id.clone());
        worker.long_session_states.insert(
            thread.id.clone(),
            LongSessionRuntimeState {
                phase: LongSessionPhase::ReadyForSeamlessRelay {
                    compaction_count: 3,
                },
                compaction_count: 3,
                session_epoch: 0,
                last_compact_at_ms: Some(now - LONG_SESSION_COMPACT_COOLDOWN_MS - 1),
                last_usage_permille: Some(900),
                auto_compacting: false,
                pending_fact_snapshot: None,
            },
        );

        let relayed = worker.execute_seamless_session_relay(&thread.id, now + 100);
        assert!(relayed, "seamless relay must succeed on idle thread");

        // Same logical thread preserved; native session & context watermark cleared; title/model kept.
        let after_meta = worker
            .db
            .get_thread_metadata(&thread.id, now + 100)
            .expect("query thread after relay")
            .expect("thread must still exist with identical id");
        assert_eq!(after_meta.id, thread.id);
        assert_eq!(after_meta.title, "主监督会话");
        assert_eq!(after_meta.workspace_id, ws.id);
        assert_eq!(after_meta.model_id.as_deref(), Some("gpt-5.3-codex"));
        assert_eq!(after_meta.thinking_level, Some(ThinkingLevel::High));
        assert_eq!(after_meta.native_session_id, None);
        assert_eq!(after_meta.turn_metrics.context_used_tokens, None);
        assert_eq!(after_meta.state, ThreadRunState::Idle);
        let after_usage = worker
            .db
            .load_thread_usage_metrics(&thread.id)
            .expect("load usage after relay")
            .expect("usage row preserved");
        assert_eq!(after_usage.context_usage_permille, None);
        assert_eq!(after_usage.context_used_tokens, None);

        // Full transcript history preserved + exactly 1 clean "上下文压缩已完成" SystemNotice.
        let tail_after = worker
            .db
            .load_transcript_tail(&thread.id, 100)
            .expect("load tail after");
        assert_eq!(tail_after.items.len(), history_count_before + 1);
        match &tail_after.items.last().expect("last item").item {
            TranscriptItem::SystemNotice { content, .. } => {
                assert_eq!(content, "上下文压缩已完成");
            }
            other => panic!("expected trailing SystemNotice, got {other:?}"),
        }

        // Delegation watches preserved intact.
        let watches_after = list_watches(
            &worker.db,
            &WatchListFilter {
                target_thread_id: None,
                notify_thread_id: Some(thread.id.clone()),
                delegation_request_id: None,
                state: Some(WatchState::Armed),
                include_terminal: false,
                limit: Some(10),
            },
        )
        .expect("list watches after relay");
        assert_eq!(watches_after.len(), 1);
        assert_eq!(watches_after[0].id, watch.id);
        assert_eq!(watches_after[0].target_thread_id, child.id);

        // Only relayed thread detached from runtime engine maps; sibling thread untouched.
        assert!(!worker.codex_hosted_threads.contains(&thread.id));
        assert!(!worker.attached_native_threads.contains("old-sess-1"));
        assert!(!worker.native_to_local_thread.contains_key("old-sess-1"));
        assert!(worker.codex_hosted_threads.contains(&sibling.id));
        assert!(worker.attached_native_threads.contains("sibling-sess-1"));
        assert_eq!(
            worker
                .native_to_local_thread
                .get("sibling-sess-1")
                .map(String::as_str),
            Some(sibling.id.as_str())
        );

        // Runtime state reset & handover brief staged cleanly for one-shot consumption.
        let st = worker
            .long_session_states
            .get(&thread.id)
            .expect("runtime state exists");
        assert_eq!(st.compaction_count, 0);
        assert_eq!(st.session_epoch, 1);
        assert!(!st.auto_compacting);
        assert_eq!(st.phase, LongSessionPhase::Normal);
        assert_eq!(st.last_usage_permille, None);
        let brief = st
            .pending_fact_snapshot
            .clone()
            .expect("handover brief must be staged");
        assert!(brief.starts_with(RELAY_HANDOVER_OPEN_TAG));
        assert!(brief.ends_with(RELAY_HANDOVER_CLOSE_TAG));
        assert!(brief.len() <= MAX_SEAMLESS_RELAY_BRIEF_BYTES);
        assert!(brief.contains("请推进 WO-126 无感换棒改造"));
        assert!(brief.contains("已规划单线程解绑与交接包注入方案"));
        assert!(brief.contains("<workspace_fact_snapshot>"));
        assert!(brief.contains("active_wo: WO-126"));

        // One-shot consumption clears pending_fact_snapshot immediately.
        assert_eq!(worker.take_pending_fact_snapshot(&thread.id), Some(brief));
        assert_eq!(worker.take_pending_fact_snapshot(&thread.id), None);

        // Verify UI-facing seamless events: Compacting -> Normal, no thread creation/switch.
        let events: Vec<CoreEvent> = sub
            .drain_ready()
            .into_iter()
            .filter_map(|frame| match frame {
                SubscriberFrame::Event(ev) => Some(ev.event),
                SubscriberFrame::Lagged { .. } => None,
            })
            .collect();
        assert!(events.iter().any(|ev| matches!(
            ev,
            CoreEvent::LongSessionPhaseUpdated {
                thread_id,
                phase: LongSessionPhase::Compacting { .. },
                ..
            } if thread_id == &thread.id
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            CoreEvent::LongSessionPhaseUpdated {
                thread_id,
                phase: LongSessionPhase::Normal,
                compaction_count: 0,
            } if thread_id == &thread.id
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Running { action_summary },
                ..
            } if thread_id == &thread.id && action_summary == "正在压缩整理上下文…"
        )));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wo_126_non_preemptive_mailbox_queues_while_busy_and_drains_fifo_on_idle() {
        // 1. Pure ThreadMailbox FIFO ordering + 32 KiB per-batch ceiling + 32-message cap.
        let mut mailbox = ThreadMailbox::new();
        let out1 = mailbox.enqueue("t-fifo", "worker-1", "first message", 100);
        let out2 = mailbox.enqueue("t-fifo", "worker-2", "second message", 200);
        let out3 = mailbox.enqueue("t-fifo", "worker-3", "third message", 300);
        assert_eq!(out1.queue_len, 1);
        assert!(!out1.evicted_oldest);
        assert_eq!(out2.queue_len, 2);
        assert_eq!(out3.queue_len, 3);

        let merged = mailbox
            .drain_next_batch("t-fifo", MAX_THREAD_MAILBOX_BATCH_BYTES)
            .expect("drain merged fifo batch");
        let p1 = merged.find("first message").expect("contains first");
        let p2 = merged.find("second message").expect("contains second");
        let p3 = merged.find("third message").expect("contains third");
        assert!(p1 < p2 && p2 < p3, "must preserve strict FIFO ordering");
        assert_eq!(mailbox.pending_len("t-fifo"), 0);
        assert_eq!(
            mailbox.drain_next_batch("t-fifo", MAX_THREAD_MAILBOX_BATCH_BYTES),
            None
        );

        // Enforce 32 KiB per-batch limit: overflow stays queued for next drain.
        let payload_a = "甲".repeat(6_000); // 18,000 UTF-8 bytes
        let payload_b = "乙".repeat(6_000); // 18,000 UTF-8 bytes
        mailbox.enqueue("t-cap", "child-a", payload_a, 1000);
        mailbox.enqueue("t-cap", "child-b", payload_b, 1001);
        let batch1 = mailbox
            .drain_next_batch("t-cap", MAX_THREAD_MAILBOX_BATCH_BYTES)
            .expect("first bounded batch");
        assert!(batch1.len() <= MAX_THREAD_MAILBOX_BATCH_BYTES);
        assert!(batch1.contains("child-a"));
        assert!(!batch1.contains("child-b"));
        assert_eq!(mailbox.pending_len("t-cap"), 1);

        let batch2 = mailbox
            .drain_next_batch("t-cap", MAX_THREAD_MAILBOX_BATCH_BYTES)
            .expect("second bounded batch");
        assert!(batch2.len() <= MAX_THREAD_MAILBOX_BATCH_BYTES);
        assert!(batch2.contains("child-b"));
        assert_eq!(mailbox.pending_len("t-cap"), 0);

        // Bounded 32-message queue cap prevents unbounded growth / OOM.
        let mut evicted_count = 0usize;
        for i in 0..40usize {
            let outcome = mailbox.enqueue(
                "t-bound",
                format!("sender-{i}"),
                format!("msg-{i:02}"),
                2000 + i as i64,
            );
            assert!(outcome.queue_len <= MAX_THREAD_MAILBOX_MESSAGES);
            if outcome.evicted_oldest {
                evicted_count += 1;
            }
        }
        assert_eq!(evicted_count, 40 - MAX_THREAD_MAILBOX_MESSAGES);
        assert_eq!(mailbox.pending_len("t-bound"), MAX_THREAD_MAILBOX_MESSAGES);
        let bounded_batch = mailbox
            .drain_next_batch("t-bound", MAX_THREAD_MAILBOX_BATCH_BYTES)
            .expect("drain bounded queue");
        assert!(!bounded_batch.contains("msg-00"));
        assert!(!bounded_batch.contains("msg-07"));
        assert!(bounded_batch.contains("msg-08"));
        assert!(bounded_batch.contains("msg-39"));

        // 2. CoreWorker integration: `thread_send` queues while target is Running and drains FIFO
        //    once target returns to Idle (strictly gated by `long_session_policy.enabled`).
        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        let now = 1_700_000_050_000i64;
        let ws = db
            .open_or_create_project("/tmp/wo126-mailbox", now)
            .expect("open project");
        let parent = db
            .create_thread(&ws.id, "监督线程", HarnessKind::Codex, None, None, None, now)
            .expect("create parent");
        let child = db
            .create_thread(&ws.id, "施工线程", HarnessKind::Codex, None, None, None, now)
            .expect("create child");
        db.set_thread_lineage(&child.id, Some(&parent.id), None, now)
            .expect("set lineage");
        db.update_thread_state_and_metrics(
            &child.id,
            &ThreadRunState::Running {
                action_summary: "正在执行构建".into(),
            },
            &TurnMetrics::empty(),
            now,
        )
        .expect("mark child running");

        let (mut worker, _sub) = build_test_worker(db, LongSessionPolicyConfig::default());
        worker.long_session_enabled_threads.insert(child.id.clone());
        let reply1 = worker.handle_session_control_tool(
            &parent.id,
            HarnessKind::Codex,
            &format!("thread:{}", parent.id),
            SessionControlCommand::ThreadSend,
            &serde_json::json!({
                "thread_id": child.id,
                "message": "先完成第一步"
            }),
            now + 1,
        );
        assert!(reply1.ok);
        assert_eq!(reply1.body.get("queued").and_then(|v| v.as_bool()), Some(true));
        let reply2 = worker.handle_session_control_tool(
            &parent.id,
            HarnessKind::Codex,
            &format!("thread:{}", parent.id),
            SessionControlCommand::ThreadSend,
            &serde_json::json!({
                "thread_id": child.id,
                "message": "再补充第二步"
            }),
            now + 2,
        );
        assert!(reply2.ok);
        assert_eq!(
            reply2.body.get("mailbox_queue_len").and_then(|v| v.as_u64()),
            Some(2)
        );
        // No mid-turn preemption: transcript remains untouched while child is still Running.
        assert_eq!(
            worker
                .db
                .load_transcript_tail(&child.id, 10)
                .expect("tail while busy")
                .items
                .len(),
            0
        );
        assert!(!worker.drain_thread_mailbox_on_idle(&child.id, now + 3));

        // Return child to Idle -> mailbox drains FIFO batch into a single submitted prompt.
        worker
            .db
            .update_thread_state_and_metrics(
                &child.id,
                &ThreadRunState::Idle,
                &TurnMetrics::empty(),
                now + 4,
            )
            .expect("mark child idle");
        assert!(worker.drain_thread_mailbox_on_idle(&child.id, now + 5));
        assert_eq!(worker.thread_mailbox.pending_len(&child.id), 0);
        let tail_after_drain = worker
            .db
            .load_transcript_tail(&child.id, 10)
            .expect("tail after drain");
        assert_eq!(tail_after_drain.items.len(), 1);
        match &tail_after_drain.items[0].item {
            TranscriptItem::UserMessage { content, .. } => {
                let first_pos = content.find("先完成第一步").expect("first msg");
                let second_pos = content.find("再补充第二步").expect("second msg");
                assert!(first_pos < second_pos);
            }
            other => panic!("expected UserMessage from mailbox drain, got {other:?}"),
        }

        // Disabling per-thread auto-maintenance keeps original immediate-submit behavior with zero mailbox queuing.
        worker.long_session_enabled_threads.remove(&child.id);
        worker
            .db
            .update_thread_state_and_metrics(
                &child.id,
                &ThreadRunState::Running {
                    action_summary: "继续执行中".into(),
                },
                &TurnMetrics::empty(),
                now + 6,
            )
            .expect("mark child running again");
        let reply_disabled = worker.handle_session_control_tool(
            &parent.id,
            HarnessKind::Codex,
            &format!("thread:{}", parent.id),
            SessionControlCommand::ThreadSend,
            &serde_json::json!({
                "thread_id": child.id,
                "message": "开关关闭时直发"
            }),
            now + 7,
        );
        assert!(reply_disabled.ok);
        assert_eq!(reply_disabled.body.get("queued"), None);
        assert_eq!(worker.thread_mailbox.pending_len(&child.id), 0);
        assert_eq!(
            worker
                .db
                .load_transcript_tail(&child.id, 10)
                .expect("tail when disabled")
                .items
                .len(),
            2
        );
    }

    #[test]
    fn wo_127_per_thread_long_session_toggle_isolates_threads_and_defaults_off() {
        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        let now = 1_700_000_100_000i64;
        let ws = db
            .open_or_create_project("/tmp/wo127-per-thread", now)
            .expect("open project");
        let thread_a = db
            .create_thread(&ws.id, "会话 A", HarnessKind::Codex, None, None, Some("sess-a"), now)
            .expect("create thread A");
        let thread_b = db
            .create_thread(&ws.id, "会话 B", HarnessKind::Codex, None, None, Some("sess-b"), now)
            .expect("create thread B");
        let thread_c = db
            .create_thread(&ws.id, "会话 C", HarnessKind::Codex, None, None, Some("sess-c"), now)
            .expect("create thread C");
        let child_a = db
            .create_thread(&ws.id, "子会话 A1", HarnessKind::Codex, None, None, None, now)
            .expect("create child A1");
        let child_b = db
            .create_thread(&ws.id, "子会话 B1", HarnessKind::Codex, None, None, None, now)
            .expect("create child B1");
        let sender = db
            .create_thread(&ws.id, "监督父会话", HarnessKind::Codex, None, None, None, now)
            .expect("create sender");
        db.set_thread_lineage(&thread_a.id, Some(&sender.id), None, now)
            .expect("set lineage A");
        db.set_thread_lineage(&thread_b.id, Some(&sender.id), None, now)
            .expect("set lineage B");

        // 1. Default off in SQLite & WorkbenchStore; sorted deduplicated persistence works.
        assert!(
            db.get_long_session_enabled_threads()
                .expect("default enabled threads")
                .is_empty()
        );
        let snap_default = db.load_initial_snapshot(50, now).expect("initial snapshot");
        assert!(snap_default.long_session_enabled_threads.is_empty());

        let mut ui_store = crate::model::WorkbenchStore::empty_for_persistence();
        ui_store.apply_initial_snapshot(snap_default);
        assert!(!ui_store.is_thread_long_session_enabled(&thread_a.id));
        ui_store.apply_thread_long_session_enabled(thread_a.id.clone(), true);
        assert!(ui_store.is_thread_long_session_enabled(&thread_a.id));
        assert!(!ui_store.is_thread_long_session_enabled(&thread_b.id));
        ui_store.apply_thread_long_session_enabled(thread_a.id.clone(), false);
        assert!(!ui_store.is_thread_long_session_enabled(&thread_a.id));

        // Arm one active child watch on A and one on B so both sit in soft-threshold draining band.
        for (parent_id, target_id) in [(&thread_a.id, &child_a.id), (&thread_b.id, &child_b.id)] {
            let _ = register_watch(
                &mut db,
                &RegisterWatchRequest {
                    delegation_request_id: None,
                    target_thread_id: target_id.clone(),
                    target_host_id: None,
                    notify_thread_id: parent_id.clone(),
                    timeout_ms: None,
                },
                None,
                now + 5,
            )
            .expect("register watch");
        }

        // Legacy global `policy.enabled` stays `false`; activation is strictly per-thread!
        let (mut worker, sub) = build_test_worker(db, LongSessionPolicyConfig::default());
        assert!(!worker.long_session_policy.enabled);

        // Enable A and C via UiCommand; keep B disabled.
        worker.handle_command(UiCommand::SetThreadLongSessionEnabled {
            thread_id: thread_a.id.clone(),
            enabled: true,
        });
        worker.handle_command(UiCommand::SetThreadLongSessionEnabled {
            thread_id: thread_c.id.clone(),
            enabled: true,
        });
        assert!(worker.is_long_session_enabled_for_thread(&thread_a.id));
        assert!(!worker.is_long_session_enabled_for_thread(&thread_b.id));
        assert!(worker.is_long_session_enabled_for_thread(&thread_c.id));
        let persisted = worker
            .db
            .get_long_session_enabled_threads()
            .expect("reload enabled threads");
        let mut expected = vec![thread_a.id.clone(), thread_c.id.clone()];
        expected.sort();
        assert_eq!(persisted, expected);
        let _ = sub.drain_ready();

        // 2. High context usage (78%) with active child watch: ONLY A enters Draining; B has zero side effects.
        worker.on_long_session_usage_updated(&thread_a.id, Some(780), now + 20);
        worker.on_long_session_usage_updated(&thread_b.id, Some(780), now + 21);
        assert!(matches!(
            worker.long_session_states.get(&thread_a.id).map(|s| &s.phase),
            Some(LongSessionPhase::Draining {
                usage_permille: 780,
                active_children: 1
            })
        ));
        assert!(
            !worker.long_session_states.contains_key(&thread_b.id),
            "disabled thread B must have zero runtime state side effects"
        );

        // 3. Hard-threshold + compaction_count >= relay threshold: ONLY A triggers seamless relay; B untouched.
        if let Some(st) = worker.long_session_states.get_mut(&thread_a.id) {
            st.compaction_count = 3;
        }
        worker.on_long_session_usage_updated(&thread_a.id, Some(900), now + 30);
        worker.on_long_session_usage_updated(&thread_b.id, Some(900), now + 31);
        assert_eq!(
            worker
                .db
                .get_thread_metadata(&thread_a.id, now + 32)
                .expect("meta A")
                .expect("A exists")
                .native_session_id,
            None,
            "enabled thread A should seamlessly relay and clear native_session_id"
        );
        assert_eq!(
            worker
                .db
                .get_thread_metadata(&thread_b.id, now + 32)
                .expect("meta B")
                .expect("B exists")
                .native_session_id
                .as_deref(),
            Some("sess-b"),
            "disabled thread B must keep its native session untouched"
        );

        // 4. Busy external thread_send: A queues in mailbox (non-preemptive), B submits immediately.
        for tid in [&thread_a.id, &thread_b.id] {
            worker
                .db
                .update_thread_state_and_metrics(
                    tid,
                    &ThreadRunState::Running {
                        action_summary: "busy".into(),
                    },
                    &TurnMetrics::empty(),
                    now + 40,
                )
                .expect("mark busy");
        }
        let send_a = worker.handle_session_control_tool(
            &sender.id,
            HarnessKind::Codex,
            &format!("thread:{}", sender.id),
            SessionControlCommand::ThreadSend,
            &serde_json::json!({ "thread_id": thread_a.id, "message": "给 A 的信箱消息" }),
            now + 41,
        );
        assert!(send_a.ok);
        assert_eq!(send_a.body.get("queued").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(worker.thread_mailbox.pending_len(&thread_a.id), 1);

        let send_b = worker.handle_session_control_tool(
            &sender.id,
            HarnessKind::Codex,
            &format!("thread:{}", sender.id),
            SessionControlCommand::ThreadSend,
            &serde_json::json!({ "thread_id": thread_b.id, "message": "给 B 的直发消息" }),
            now + 42,
        );
        assert!(send_b.ok);
        assert_eq!(send_b.body.get("queued"), None);
        assert_eq!(worker.thread_mailbox.pending_len(&thread_b.id), 0);

        // 5. Stage runtime state & mailbox on BOTH A and C, then disable A -> ONLY A is cleaned, C is untouched.
        {
            let st_a = worker.long_session_states.entry(thread_a.id.clone()).or_default();
            st_a.auto_compacting = true;
            st_a.phase = LongSessionPhase::Compacting { usage_permille: 860 };
            st_a.pending_fact_snapshot = Some("<workspace_fact_snapshot>\nA\n</workspace_fact_snapshot>".into());
        }
        {
            let st_c = worker.long_session_states.entry(thread_c.id.clone()).or_default();
            st_c.auto_compacting = true;
            st_c.phase = LongSessionPhase::Draining {
                usage_permille: 770,
                active_children: 1,
            };
            st_c.pending_fact_snapshot = Some("<workspace_fact_snapshot>\nC\n</workspace_fact_snapshot>".into());
        }
        worker
            .thread_mailbox
            .enqueue(thread_c.id.clone(), "peer", "C 的排队消息", now + 45);
        let _ = sub.drain_ready();

        worker.handle_command(UiCommand::SetThreadLongSessionEnabled {
            thread_id: thread_a.id.clone(),
            enabled: false,
        });
        assert!(!worker.is_long_session_enabled_for_thread(&thread_a.id));
        let st_a = worker.long_session_states.get(&thread_a.id).expect("state A");
        assert!(!st_a.auto_compacting);
        assert_eq!(st_a.phase, LongSessionPhase::Normal);
        assert_eq!(st_a.pending_fact_snapshot, None);
        assert_eq!(worker.thread_mailbox.pending_len(&thread_a.id), 0);

        // Thread C must be 100% preserved!
        assert!(worker.is_long_session_enabled_for_thread(&thread_c.id));
        let st_c = worker.long_session_states.get(&thread_c.id).expect("state C");
        assert!(st_c.auto_compacting);
        assert_eq!(
            st_c.phase,
            LongSessionPhase::Draining {
                usage_permille: 770,
                active_children: 1,
            }
        );
        assert!(st_c.pending_fact_snapshot.is_some());
        assert_eq!(worker.thread_mailbox.pending_len(&thread_c.id), 1);

        let disable_events: Vec<CoreEvent> = sub
            .drain_ready()
            .into_iter()
            .filter_map(|f| match f {
                SubscriberFrame::Event(ev) => Some(ev.event),
                SubscriberFrame::Lagged { .. } => None,
            })
            .collect();
        assert!(disable_events.iter().any(|ev| matches!(
            ev,
            CoreEvent::ThreadLongSessionEnabledUpdated { thread_id, enabled: false }
                if thread_id == &thread_a.id
        )));

        // 6. Archiving C removes C from persisted enabled threads cleanly.
        worker.handle_command(UiCommand::ArchiveThread {
            thread_id: thread_c.id.clone(),
        });
        assert!(!worker.is_long_session_enabled_for_thread(&thread_c.id));
        assert!(
            worker
                .db
                .get_long_session_enabled_threads()
                .expect("enabled threads after archive")
                .is_empty()
        );
    }
}
