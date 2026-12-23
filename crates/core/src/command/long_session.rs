//! Long-session safe-point draining, legal proactive compaction, and bounded workspace fact
//! snapshot extraction (`WO-125`, disabled by default via [`LongSessionPolicyConfig::enabled`]).

use std::path::Path;

use super::*;

/// Cooldown window (60 seconds) preventing repeated back-to-back auto-compactions on one thread.
pub const LONG_SESSION_COMPACT_COOLDOWN_MS: i64 = 60_000;
/// Strict UTF-8 byte ceiling for the wrapped `<workspace_fact_snapshot>` block.
pub const MAX_WORKSPACE_FACT_SNAPSHOT_BYTES: usize = 4096;

const FACT_SNAPSHOT_OPEN_TAG: &str = "<workspace_fact_snapshot>\n";
const FACT_SNAPSHOT_CLOSE_TAG: &str = "\n</workspace_fact_snapshot>";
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
    pub last_compact_at_ms: Option<i64>,
    pub last_usage_permille: Option<u16>,
    /// True while a WO-125 automated safe-point `/compact` turn is in flight.
    pub auto_compacting: bool,
    /// One-shot `<workspace_fact_snapshot>` injected once into the next outgoing prompt.
    pub pending_fact_snapshot: Option<String>,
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

impl CoreWorker {
    pub(super) fn is_long_session_auto_compacting(&self, thread_id: &str) -> bool {
        self.long_session_states
            .get(thread_id)
            .is_some_and(|st| st.auto_compacting)
    }

    /// Consumes and returns the one-shot workspace fact snapshot prepared for `thread_id`,
    /// clearing it immediately so it is never injected twice.
    pub(super) fn take_pending_fact_snapshot(&mut self, thread_id: &str) -> Option<String> {
        self.long_session_states
            .get_mut(thread_id)
            .and_then(|st| st.pending_fact_snapshot.take())
    }

    /// Records fresh context utilization telemetry and advances the safe-point state machine.
    ///
    /// Strict zero-overhead guard: returns immediately when `long_session_policy.enabled == false`.
    pub(super) fn on_long_session_usage_updated(
        &mut self,
        thread_id: &str,
        usage_permille: Option<u16>,
        now: i64,
    ) {
        if !self.long_session_policy.enabled {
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

    /// Evaluates whether `thread_id` should enter `Draining`, trigger legal `/compact`, or signal
    /// `ReadyForSeamlessRelay` (falling back to safe-point compaction in WO-125).
    ///
    /// Strictly no-ops with zero DB reads or side effects when `long_session_policy.enabled == false`.
    pub(super) fn maybe_advance_long_session(&mut self, thread_id: &str, now: i64) {
        if !self.long_session_policy.enabled {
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

        let decision = evaluate_safe_point_action(
            &self.long_session_policy,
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
            SafePointDecision::TriggerCompact | SafePointDecision::TriggerSeamlessRelay => {
                if !self.has_harness_factory(meta.harness) {
                    return;
                }
                if decision == SafePointDecision::TriggerSeamlessRelay {
                    // WO-125 records seamless relay readiness and falls back to legal safe-point
                    // compaction; WO-126 will hook actual seamless thread handover here.
                    let relay_phase = LongSessionPhase::ReadyForSeamlessRelay { compaction_count };
                    self.emit(CoreEvent::LongSessionPhaseUpdated {
                        thread_id: thread_id.to_string(),
                        phase: relay_phase,
                        compaction_count,
                    });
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
                    self.long_session_policy.enabled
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
}
