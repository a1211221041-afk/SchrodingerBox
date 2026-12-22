//! Watch wake parser and the v4 collaboration deck. The raw protocol message
//! stays available for audit, independently of live request and execution state.

use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, FontWeight, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled, WeakEntity, div,
    prelude::FluentBuilder as _, pulsating_between, px, svg,
};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    InteractionResolution, PendingInteractionKind, ThreadSummary, TranscriptItem,
    WORKBENCH_CHILD_STALL_CHECK_PREFIX, WorkbenchStore, is_child_stall_check_user_message,
    is_watch_wake_user_message,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Terminal / notification outcome parsed from one `[workbench thread watch]` bullet line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WatchNoticeOutcome {
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    NeedsInput,
    Completed,
}

impl WatchNoticeOutcome {
    /// Parses a protocol outcome code (case-insensitive).
    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" | "canceled" | "interrupted" => Some(Self::Cancelled),
            "timed_out" | "timeout" => Some(Self::TimedOut),
            "needs_input" => Some(Self::NeedsInput),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }

    /// Concise Chinese status label rendered on the branch row.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Succeeded | Self::Completed => "已完成",
            Self::Failed => "失败",
            Self::TimedOut => "超时",
            Self::NeedsInput => "等待输入",
            Self::Cancelled => "已取消",
        }
    }

    /// Returns `true` when this outcome represents an abnormal / attention-requiring state.
    pub const fn is_attention(self) -> bool {
        matches!(self, Self::Failed | Self::TimedOut | Self::NeedsInput)
    }
}

/// One child-thread entry parsed from a `[workbench thread watch]` wake notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchNoticeEntry {
    /// Human-readable child thread title from `- [{label}](...)`.
    pub label: String,
    /// Canonical URI (`thread://thr-...`, `thread://<host>/<id>`, `sb://...`, `workbench://...`).
    #[allow(dead_code)]
    pub uri: String,
    /// Local `thread_id` extracted from `thread://<id>` / `thread://local/<id>` / `sb://local/threads/<id>` / `workbench://local/threads/<id>`.
    pub target_thread_id: Option<String>,
    /// Remote `(host_id, thread_id)` extracted from cross-host `thread://<host>/<id>`, `sb://<host>/threads/<id>`, or `workbench://<host>/threads/<id>`.
    pub remote_target: Option<(String, String)>,
    /// Parsed outcome for this watched child thread.
    pub outcome: WatchNoticeOutcome,
    /// Optional settled `result_cursor_seq` cursor.
    pub result_cursor_seq: Option<i64>,
    /// Optional brief failure / timeout / cancellation reason.
    pub reason: Option<String>,
}

/// Structured top-line summary produced for a [`WatchWakeNotice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchNoticeSummary {
    /// Primary summary text (e.g. `"子会话已完成"` or `"3 个子会话已回传"`).
    pub headline: String,
    /// Optional attention counter suffix for multi-entry wakes (e.g. `"· 1 项异常"`).
    pub attention_suffix: Option<String>,
}

impl WatchNoticeSummary {
    /// Joins headline and optional attention suffix into a single plain-text summary string.
    #[allow(dead_code)]
    pub fn full_text(&self) -> String {
        match &self.attention_suffix {
            Some(suffix) => format!("{} {suffix}", self.headline),
            None => self.headline.clone(),
        }
    }
}

/// Parsed `[workbench thread watch]` wake message containing one or more settled child entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchWakeNotice {
    pub entries: Vec<WatchNoticeEntry>,
}

impl WatchWakeNotice {
    /// Counts child entries that ended in an abnormal / attention-requiring outcome.
    pub fn attention_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.outcome.is_attention())
            .count()
    }

    /// Formats the concise activity summary headline and optional attention suffix.
    pub fn summary(&self) -> WatchNoticeSummary {
        if self.entries.len() == 1 {
            let headline = match self.entries[0].outcome {
                WatchNoticeOutcome::Succeeded | WatchNoticeOutcome::Completed => {
                    "子会话已完成".to_string()
                }
                WatchNoticeOutcome::Failed => "子会话执行失败".to_string(),
                WatchNoticeOutcome::TimedOut => "子会话监听超时".to_string(),
                WatchNoticeOutcome::NeedsInput => "子会话等待输入".to_string(),
                WatchNoticeOutcome::Cancelled => "子会话已取消".to_string(),
            };
            return WatchNoticeSummary {
                headline,
                attention_suffix: None,
            };
        }

        let total = self.entries.len();
        let attention = self.attention_count();
        WatchNoticeSummary {
            headline: format!("{total} 个子会话已回传"),
            attention_suffix: (attention > 0).then(|| format!("· {attention} 项异常")),
        }
    }
}

/// Snapshot passed from `RowRenderSnapshot::Single` into [`render_watch_wake_notice`].
#[derive(Debug, Clone)]
pub(crate) struct WatchNoticeRenderState {
    pub branches: Vec<WatchBranch>,
    pub raw_expanded: bool,
    pub entries_collapsed: bool,
}

struct StallCheckEntry<'a> {
    title: &'a str,
    uri: &'a str,
    seconds: Option<u64>,
}

fn parse_child_stall_check(raw: &str) -> Vec<StallCheckEntry<'_>> {
    if !is_child_stall_check_user_message(raw) {
        return Vec::new();
    }
    // Single notices put the link on the header line, batches use one bullet per child.
    raw.trim_start()[WORKBENCH_CHILD_STALL_CHECK_PREFIX.len()..]
        .lines()
        .filter_map(|line| {
            let (_, link) = line.split_once('[')?;
            let (title, target) = link.rsplit_once("](")?;
            let (uri, tail) = target.split_once(')')?;
            let uri = uri.trim();
            if !uri.starts_with("thread://")
                || uri.chars().any(char::is_whitespace)
                || parse_notice_uri_target(uri) == (None, None)
            {
                return None;
            }
            let seconds = tail
                .trim_start()
                .strip_prefix("已超过")
                .and_then(|text| text.trim_start().split_once('s'))
                .and_then(|(secs, _)| secs.parse().ok());
            Some(StallCheckEntry {
                title: title.trim(),
                uri,
                seconds,
            })
        })
        .collect()
}

pub(crate) fn render_child_stall_check(
    theme: &GpuiTheme,
    item_id: &str,
    raw: &str,
    shell: WeakEntity<WorkbenchShell>,
) -> gpui::Div {
    let entries = parse_child_stall_check(raw);
    let mut rail = div()
        .w_full()
        .flex()
        .flex_col()
        .text_size(px(theme.typo.ui_size))
        .text_color(theme.text_muted);
    if entries.is_empty() {
        return rail.child(div().pl(px(32.)).child(raw.to_owned()));
    }
    for (index, entry) in entries.iter().enumerate() {
        let uri = entry.uri.to_owned();
        let click_shell = shell.clone();
        let title = if entry.title.is_empty() {
            uri.clone()
        } else {
            clean_watch_display_title(entry.title)
        };
        let dot = div().size(px(6.)).rounded_full().bg(theme.text_faint);
        rail = rail.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .child(render_rail_gutter(
                    dot.into_any_element(),
                    index > 0,
                    index + 1 < entries.len(),
                    theme.line,
                ))
                .child(div().flex_shrink_0().child("子会话巡检"))
                .child(
                    div()
                        .id(SharedString::from(format!("stall-check-{item_id}-{index}")))
                        .mx(px(8.))
                        .min_w(px(0.))
                        .truncate()
                        .text_color(theme.accent_ink)
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            let _ = click_shell.update(cx, |this, cx| {
                                this.open_transcript_link(&uri, false, window, cx);
                            });
                        })
                        .child(title),
                )
                .when_some(entry.seconds, |row, secs| {
                    row.child(div().flex_shrink_0().child(format!("已静默 {secs} 秒")))
                }),
        );
    }
    rail
}

/// Parses a `[workbench thread watch]` wake user message into structured entries.
///
/// Returns `None` for ordinary user messages or malformed wake notices that yield zero valid
/// entries so callers can safely fall back to standard `render_user_message` rendering without
/// ever dropping message content.
pub fn parse_watch_wake_notice(raw: &str) -> Option<WatchWakeNotice> {
    if !is_watch_wake_user_message(raw) {
        return None;
    }

    let mut entries = Vec::new();
    let mut lines = raw.trim_start().lines();
    // Consume the `[workbench thread watch]` intro header line.
    let _header = lines.next()?;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(entry) = parse_watch_notice_bullet(trimmed) {
            entries.push(entry);
        }
    }

    if entries.is_empty() {
        return None;
    }

    Some(WatchWakeNotice { entries })
}

fn parse_watch_notice_bullet(line: &str) -> Option<WatchNoticeEntry> {
    let after_dash = line.strip_prefix('-')?.trim_start();
    let after_open = after_dash.strip_prefix('[')?;

    let mut search_offset = 0usize;
    while let Some(rel_mid) = after_open[search_offset..].find("](") {
        let mid = search_offset + rel_mid;
        let label = after_open[..mid].trim();
        let after_mid = &after_open[mid + 2..];
        if let Some(close_pos) = after_mid.find("):") {
            let uri = after_mid[..close_pos].trim();
            let tail = after_mid[close_pos + 2..].trim();
            if !label.is_empty()
                && !uri.is_empty()
                && !uri.chars().any(char::is_whitespace)
                && let Some((outcome, result_cursor_seq, reason)) = parse_outcome_tail(tail)
            {
                let (target_thread_id, remote_target) = parse_notice_uri_target(uri);
                return Some(WatchNoticeEntry {
                    label: label.to_string(),
                    uri: uri.to_string(),
                    target_thread_id,
                    remote_target,
                    outcome,
                    result_cursor_seq,
                    reason,
                });
            }
        }
        search_offset = mid + 2;
    }

    None
}

fn parse_outcome_tail(tail: &str) -> Option<(WatchNoticeOutcome, Option<i64>, Option<String>)> {
    let token_len = tail
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
        .count();
    if token_len == 0 {
        return None;
    }

    let outcome = WatchNoticeOutcome::from_code(&tail[..token_len])?;
    let mut rest = tail[token_len..].trim_start();

    let mut result_cursor_seq = None;
    if let Some(after_seq_prefix) = rest.strip_prefix("(result_cursor_seq=") {
        let close_paren = after_seq_prefix.find(')')?;
        let seq_raw = after_seq_prefix[..close_paren].trim();
        let seq = seq_raw.parse::<i64>().ok()?;
        result_cursor_seq = Some(seq);
        rest = after_seq_prefix[close_paren + 1..].trim_start();
    }

    let reason = if rest.is_empty() {
        None
    } else if let Some(after_dot) = rest.strip_prefix('.') {
        let trimmed_reason = after_dot.trim();
        (!trimmed_reason.is_empty()).then(|| trimmed_reason.to_string())
    } else {
        return None;
    };

    Some((outcome, result_cursor_seq, reason))
}

pub(crate) fn parse_notice_uri_target(uri: &str) -> (Option<String>, Option<(String, String)>) {
    let trimmed = uri.trim();
    if let Some(rest) = trimmed.strip_prefix("thread://") {
        let rest = rest.trim().trim_matches('/');
        if rest.is_empty() {
            return (None, None);
        }
        if let Some((host, tid)) = rest.split_once('/') {
            let host = host.trim();
            let tid = tid.trim();
            if host.is_empty() || tid.is_empty() || tid.contains('/') {
                return (None, None);
            }
            if host.eq_ignore_ascii_case("local") {
                return (Some(tid.to_string()), None);
            }
            return (None, Some((host.to_string(), tid.to_string())));
        }
        return (Some(rest.to_string()), None);
    }

    if let Some(rest) = trimmed
        .strip_prefix("sb://")
        .or_else(|| trimmed.strip_prefix("workbench://"))
    {
        let rest = rest.trim().trim_matches('/');
        if let Some((host, after_threads)) = rest.split_once("/threads/") {
            let host = host.trim();
            let tid = after_threads.trim().trim_matches('/');
            if host.is_empty() || tid.is_empty() || tid.contains('/') {
                return (None, None);
            }
            if host.eq_ignore_ascii_case("local") {
                return (Some(tid.to_string()), None);
            }
            return (None, Some((host.to_string(), tid.to_string())));
        }
    }

    (None, None)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BranchFact {
    Pending,
    Approved,
    Rejected,
    Delivered,
    Timeout,
    Waiting,
    Failed,
    Cancelled,
}

impl BranchFact {
    fn from_outcome(outcome: WatchNoticeOutcome) -> Self {
        match outcome {
            WatchNoticeOutcome::Succeeded | WatchNoticeOutcome::Completed => Self::Delivered,
            WatchNoticeOutcome::TimedOut => Self::Timeout,
            WatchNoticeOutcome::NeedsInput => Self::Waiting,
            WatchNoticeOutcome::Cancelled => Self::Cancelled,
            WatchNoticeOutcome::Failed => Self::Failed,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Pending => "待审批",
            Self::Approved => "已批准",
            Self::Rejected => "已拒绝",
            Self::Delivered => "已完成",
            Self::Timeout => "超时",
            Self::Waiting => "等待输入",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }

    #[allow(dead_code)]
    pub(crate) const fn icon(self) -> IconName {
        match self {
            Self::Delivered => IconName::CircleCheck,
            Self::Failed | Self::Rejected => IconName::CircleX,
            Self::Timeout => IconName::TimerOff,
            Self::Cancelled => IconName::CircleSlash,
            Self::Pending | Self::Waiting => IconName::CircleDot,
            Self::Approved => IconName::Check,
        }
    }

    pub(crate) fn icon_color(self, theme: &GpuiTheme) -> Hsla {
        match self {
            Self::Delivered => theme.signal_success,
            Self::Failed | Self::Rejected => theme.signal_error,
            Self::Timeout | Self::Pending | Self::Waiting => theme.signal_pending,
            Self::Cancelled => theme.signal_idle,
            Self::Approved => theme.text_muted,
        }
    }

    pub(crate) fn ink_color(self, theme: &GpuiTheme) -> Hsla {
        match self {
            Self::Delivered => theme.signal_success_ink,
            Self::Failed | Self::Rejected => theme.signal_error_ink,
            Self::Timeout | Self::Pending | Self::Waiting => theme.signal_pending_ink,
            Self::Cancelled => theme.text_faint,
            Self::Approved => theme.text_muted,
        }
    }

    pub(crate) const fn is_attention(self) -> bool {
        matches!(
            self,
            Self::Failed | Self::Rejected | Self::Timeout | Self::Pending | Self::Waiting
        )
    }

    /// Ordering priority for multi-branch rail display (anomalies first, preserving order within ties):
    /// Failed/Rejected > Timeout > Pending/Waiting > Cancelled > Approved/Delivered.
    pub(crate) const fn sort_rank(self) -> u8 {
        match self {
            Self::Failed | Self::Rejected => 0,
            Self::Timeout => 1,
            Self::Pending | Self::Waiting => 2,
            Self::Cancelled => 3,
            Self::Approved | Self::Delivered => 4,
        }
    }
}

/// Visual severity of the connecting vertical rail line across multiple child branches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RailSeverity {
    Neutral,
    Warning,
    Error,
}

pub(crate) fn rail_severity(branches: &[WatchBranch]) -> RailSeverity {
    if branches
        .iter()
        .any(|b| matches!(b.fact, BranchFact::Failed | BranchFact::Rejected))
    {
        RailSeverity::Error
    } else if branches
        .iter()
        .any(|b| matches!(b.fact, BranchFact::Timeout | BranchFact::Pending | BranchFact::Waiting))
    {
        RailSeverity::Warning
    } else {
        RailSeverity::Neutral
    }
}

pub(crate) fn rail_line_color(severity: RailSeverity, theme: &GpuiTheme) -> Hsla {
    match severity {
        RailSeverity::Error => theme.signal_error.opacity(0.40),
        RailSeverity::Warning => theme.signal_pending.opacity(0.40),
        RailSeverity::Neutral => theme.line_strong,
    }
}

/// Returns `true` when a multi-branch wake notice should be collapsed by default
/// (>= 3 branches and every branch succeeded with no anomalies or pending work).
pub(crate) fn is_default_collapsed(branches: &[WatchBranch]) -> bool {
    branches.len() >= 3 && branches.iter().all(|b| b.fact == BranchFact::Delivered)
}

/// Combines default-collapse policy with the user's per-item toggle flag.
pub(crate) fn effective_entries_collapsed(branches: &[WatchBranch], toggled: bool) -> bool {
    if branches.len() <= 1 {
        return false;
    }
    is_default_collapsed(branches) ^ toggled
}

/// Returns branch indices sorted with anomalies first while preserving relative order within ties.
pub(crate) fn ordered_branch_indices(branches: &[WatchBranch]) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..branches.len()).collect();
    indices.sort_by_key(|&idx| branches[idx].fact.sort_rank());
    indices
}

/// Dynamic summary aligned with [`WatchWakeNotice::summary`] semantics using live-projected branches.
pub(crate) fn branches_summary(branches: &[WatchBranch]) -> WatchNoticeSummary {
    if branches.len() == 1 {
        let headline = match branches[0].fact {
            BranchFact::Delivered => "子会话已完成",
            BranchFact::Failed => "子会话执行失败",
            BranchFact::Timeout => "子会话监听超时",
            BranchFact::Pending => "子会话待审批",
            BranchFact::Waiting => "子会话等待输入",
            BranchFact::Cancelled => "子会话已取消",
            BranchFact::Approved => "子会话已批准",
            BranchFact::Rejected => "子会话已拒绝",
        };
        return WatchNoticeSummary {
            headline: headline.to_string(),
            attention_suffix: None,
        };
    }

    let total = branches.len();
    if total > 0 && branches.iter().all(|b| b.fact == BranchFact::Delivered) {
        return WatchNoticeSummary {
            headline: format!("{total} 个子会话已全部完成"),
            attention_suffix: None,
        };
    }

    let attention = branches.iter().filter(|b| b.fact.is_attention()).count();
    WatchNoticeSummary {
        headline: format!("{total} 个子会话返回"),
        attention_suffix: (attention > 0).then(|| format!("· {attention} 项异常")),
    }
}

/// Strips lightweight Markdown bold markers (`**`) from a child-thread display title
/// without mutating underlying transcript data or navigation targets (`WO-063`).
pub(crate) fn clean_watch_display_title(raw: &str) -> String {
    raw.replace("**", "")
}

/// Restrained `6px` semantic dot color rendered in the left gutter for a watch branch row (`WO-063`).
fn branch_status_dot_color(branch: &WatchBranch, theme: &GpuiTheme) -> Hsla {
    if branch.is_live && branch.fact == BranchFact::Waiting {
        theme.signal_running
    } else {
        branch.fact.icon_color(theme)
    }
}

fn format_branch_tooltip(branch: &WatchBranch, timestamp: &str) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    parts.push(clean_watch_display_title(&branch.title));
    if !branch.engine.trim().is_empty() {
        parts.push(branch.engine.clone());
    }
    if let Some(host) = branch
        .target
        .as_ref()
        .and_then(|t| t.host.as_deref())
        .filter(|host| {
            let tag = format!("@{host}");
            !branch.engine.contains(&tag) && !branch.title.contains(&tag)
        })
    {
        parts.push(format!("@{host}"));
    }
    if !timestamp.trim().is_empty() {
        parts.push(timestamp.trim().to_string());
    }
    let header = parts.join(" · ");
    match branch.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        Some(reason) => format!("{header}\n{reason}"),
        None => header,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct WatchTarget {
    pub host: Option<String>,
    pub workspace: Option<String>,
    pub thread: String,
    pub interaction: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct WatchBranch {
    number: usize,
    title: String,
    engine: String,
    fact: BranchFact,
    reason: Option<String>,
    target: Option<WatchTarget>,
    is_live: bool,
}

// A decision is a receipt, never an execution result. Stop at the next
// user turn or actual tool activity rather than recycling an old approval.
fn last_receipt(thread: &ThreadSummary) -> Option<BranchFact> {
    for item in thread.transcript.iter().rev() {
        match item {
            TranscriptItem::UserMessage { .. } | TranscriptItem::ToolCall(_) => break,
            TranscriptItem::Interaction { card, .. }
                if card.kind() == PendingInteractionKind::Approval =>
            {
                return match &card.resolution {
                    Some(InteractionResolution::Approved { .. }) => Some(BranchFact::Approved),
                    Some(InteractionResolution::Rejected { .. }) => Some(BranchFact::Rejected),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn project_branches(
    store: &WorkbenchStore,
    parent: &str,
    notice: &WatchWakeNotice,
) -> Vec<WatchBranch> {
    let children: Vec<_> = store
        .threads
        .iter()
        .filter(|t| t.parent_thread_id.as_deref() == Some(parent))
        .collect();
    notice
        .entries
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let mut branch = WatchBranch {
                number: idx + 1,
                title: entry.label.clone(),
                engine: String::new(),
                fact: BranchFact::from_outcome(entry.outcome),
                reason: entry.reason.clone(),
                target: None,
                is_live: false,
            };
            if let Some((host, id)) = &entry.remote_target {
                let pending = store.remote_host_states.get(host).and_then(|state| {
                    state
                        .pending_interactions
                        .iter()
                        .filter(|p| p.host_id == *host && p.thread_id == *id)
                        .min_by_key(|p| p.kind != PendingInteractionKind::Approval)
                });
                branch.engine =
                    pending.map_or_else(|| format!("@{host}"), |p| p.harness.label().to_string());
                if let Some(p) = pending {
                    branch.fact = if p.kind == PendingInteractionKind::Approval {
                        BranchFact::Pending
                    } else {
                        BranchFact::Waiting
                    };
                }
                branch.target = Some(WatchTarget {
                    host: Some(host.clone()),
                    workspace: pending.map(|p| p.shared_workspace_id.clone()),
                    thread: id.clone(),
                    interaction: pending
                        .filter(|p| p.kind == PendingInteractionKind::Approval)
                        .map(|p| p.interaction_id.clone()),
                });
            } else if let Some(id) = &entry.target_thread_id
                && store.active_remote_thread.is_none()
            {
                let child = store.threads.iter().find(|t| t.id == *id);
                let pending = child.and_then(|t| {
                    t.pending_interactions
                        .iter()
                        .min_by_key(|p| p.kind != PendingInteractionKind::Approval)
                });
                if let Some(t) = child {
                    branch.number = children
                        .iter()
                        .position(|c| c.id == *id)
                        .map_or(idx + 1, |i| i + 1);
                    branch.engine = t.harness.label().into();
                    if !t.title.trim().is_empty() {
                        branch.title = t.title.clone();
                    }
                    if let Some(p) = pending {
                        branch.fact = if p.kind == PendingInteractionKind::Approval {
                            BranchFact::Pending
                        } else {
                            BranchFact::Waiting
                        };
                    } else if entry.outcome == WatchNoticeOutcome::NeedsInput
                        && let Some(receipt) = last_receipt(t)
                    {
                        branch.fact = receipt;
                    }
                }
                branch.target = Some(WatchTarget {
                    host: None,
                    workspace: child.map(|t| t.workspace_id.clone()),
                    thread: id.clone(),
                    interaction: pending
                        .filter(|p| p.kind == PendingInteractionKind::Approval)
                        .map(|p| p.id.clone()),
                });
            }
            branch
        })
        .collect()
}

// A watch wake is terminal. A sibling can be waiting for its first decision
// before any wake exists. Keep those rows on the current turn only.
pub(crate) fn append_live_branches(
    store: &WorkbenchStore,
    parent: &str,
    branches: &mut Vec<WatchBranch>,
) {
    if store.active_remote_thread.is_some() {
        return;
    }
    for (i, child) in store
        .threads
        .iter()
        .filter(|t| t.parent_thread_id.as_deref() == Some(parent))
        .enumerate()
    {
        if branches.iter().any(|b| {
            b.target
                .as_ref()
                .is_some_and(|t| t.host.is_none() && t.thread == child.id)
        }) {
            continue;
        }
        let pending = child
            .pending_interactions
            .iter()
            .min_by_key(|p| p.kind != PendingInteractionKind::Approval);
        let fact = match pending {
            Some(p) if p.kind == PendingInteractionKind::Approval => BranchFact::Pending,
            Some(_) => BranchFact::Waiting,
            None => match last_receipt(child) {
                Some(fact) => fact,
                None => continue,
            },
        };
        branches.push(WatchBranch {
            number: i + 1,
            title: child.title.clone(),
            engine: child.harness.label().to_string(),
            fact,
            reason: None,
            target: Some(WatchTarget {
                host: None,
                workspace: Some(child.workspace_id.clone()),
                thread: child.id.clone(),
                interaction: pending
                    .filter(|p| p.kind == PendingInteractionKind::Approval)
                    .map(|p| p.id.clone()),
            }),
            is_live: true,
        });
    }
    branches.sort_by_key(|b| b.number);
}

/// Renders a `[workbench thread watch]` wake notice using the C+A rail design:
/// - Left 32 DIP gutter aligned with tool calls, connecting multi-branch rows with a 1 DIP rail line
/// - Rail line tinted red/amber when failures or timeouts/pending items are present
/// - Auto-collapsed to a single summary line when >= 3 branches all succeeded
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_watch_wake_notice(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    raw_content: &str,
    timestamp: &str,
    state: &WatchNoticeRenderState,
    is_search_target: bool,
    copied_key: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let has_raw = !raw_content.is_empty();
    let is_multi = state.branches.len() > 1;
    let can_fold = has_raw && is_multi;
    let collapsed = can_fold && effective_entries_collapsed(&state.branches, state.entries_collapsed);

    let mut root = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(2.))
        .when(is_search_target, |el| {
            el.rounded(theme.r_shell)
                .border_1()
                .border_color(theme.search_match_border())
                .py(px(2.))
        });

    if state.branches.len() == 1 {
        let branch = &state.branches[0];
        root = root.child(render_watch_branch_row(
            theme,
            thread_id,
            item_id,
            0,
            branch,
            timestamp,
            true,
            false,
            false,
            theme.line_strong,
            has_raw,
            state.raw_expanded,
            shell.clone(),
        ));
    } else if is_multi {
        let summary = branches_summary(&state.branches);
        let severity = rail_severity(&state.branches);
        let line_color = rail_line_color(severity, theme);
        let all_succeeded = state.branches.iter().all(|b| b.fact == BranchFact::Delivered);
        let header_group = SharedString::from(format!("watch-hdr-grp-{item_id}"));

        let fold_shell = shell.clone();
        let fold_tid = thread_id.to_string();
        let fold_item_id = item_id.to_string();
        let key_fold_shell = shell.clone();
        let key_fold_tid = thread_id.to_string();
        let key_fold_item_id = item_id.to_string();

        let summary_icon = svg()
            .path(IconName::GitMerge.path())
            .size(px(14.))
            .flex_shrink_0()
            .text_color(theme.text_ghost.opacity(0.75))
            .group_hover(header_group.clone(), |s| s.text_color(theme.text_muted))
            .into_any_element();

        let suffix_color = match severity {
            RailSeverity::Error => theme.signal_error_ink,
            RailSeverity::Warning => theme.signal_pending_ink,
            RailSeverity::Neutral => theme.text_muted,
        };

        let dot_count = state.branches.len().min(6);

        let header_row = div()
            .id(SharedString::from(format!(
                "watch-notice-summary-{item_id}"
            )))
            .group(header_group.clone())
            .w_full()
            .rounded(theme.r_control)
            .flex()
            .flex_row()
            .items_stretch()
            .when(can_fold, |el| {
                el.focusable()
                    .tab_stop(true)
                    .focus_visible(|s| s.bg(theme.active))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .on_click(move |_, _window, cx| {
                        cx.stop_propagation();
                        let _ = fold_shell.update(cx, |this, cx| {
                            this.toggle_watch_notice_collapsed(
                                fold_tid.clone(),
                                fold_item_id.clone(),
                                cx,
                            );
                        });
                    })
                    .on_key_down(move |event: &KeyDownEvent, _window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            let _ = key_fold_shell.update(cx, |this, cx| {
                                this.toggle_watch_notice_collapsed(
                                    key_fold_tid.clone(),
                                    key_fold_item_id.clone(),
                                    cx,
                                );
                            });
                        }
                    })
            })
            .child(render_rail_gutter(summary_icon, false, !collapsed, line_color))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(26.))
                    .pr(px(6.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .line_height(px(theme.typo.caption_line_height))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(theme.text_faint)
                            .group_hover(header_group.clone(), |s| s.text_color(theme.text_muted))
                            .truncate()
                            .child(summary.headline),
                    )
                    .when_some(summary.attention_suffix, |row, suffix| {
                        row.child(
                            div()
                                .text_size(theme.fonts.meta())
                                .line_height(px(theme.typo.caption_line_height))
                                .text_color(suffix_color)
                                .flex_shrink_0()
                                .child(suffix),
                        )
                    })
                    .when(collapsed && all_succeeded, |row| {
                        row.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .flex_shrink_0()
                                .children((0..dot_count).map(|_| {
                                    div()
                                        .size(px(6.))
                                        .rounded_full()
                                        .bg(theme.signal_success)
                                })),
                        )
                    })
                    .when(can_fold, |row| {
                        row.child(
                            svg()
                                .path(if collapsed {
                                    IconName::ChevronRight.path()
                                } else {
                                    IconName::ChevronDown.path()
                                })
                                .size(px(13.))
                                .flex_shrink_0()
                                .text_color(theme.text_ghost)
                                .opacity(if collapsed { 0.0 } else { 1.0 })
                                .group_hover(header_group.clone(), |s| {
                                    s.opacity(1.0).text_color(theme.text_muted)
                                }),
                        )
                    })
                    .child(div().flex_1().min_w(px(8.)))
                    .when(has_raw, |row| {
                        row.child(render_raw_toggle_button(
                            theme,
                            thread_id,
                            item_id,
                            state.raw_expanded,
                            header_group.clone(),
                            shell.clone(),
                        ))
                    }),
            );

        root = root.child(header_row);

        if !collapsed {
            let ordered = ordered_branch_indices(&state.branches);
            let total = ordered.len();
            let branch_rows = ordered.into_iter().enumerate().map(|(pos, orig_idx)| {
                let branch = &state.branches[orig_idx];
                let is_last = pos + 1 == total;
                render_watch_branch_row(
                    theme,
                    thread_id,
                    item_id,
                    orig_idx,
                    branch,
                    timestamp,
                    false,
                    true,
                    !is_last,
                    line_color,
                    false,
                    false,
                    shell.clone(),
                )
            });
            root = root.children(branch_rows);
        }
    }

    root.when(has_raw && state.raw_expanded, |col| {
        col.child(render_raw_drawer(
            theme,
            thread_id,
            item_id,
            raw_content,
            copied_key,
            shell,
        ))
    })
}

fn render_rail_gutter(
    icon: AnyElement,
    connect_top: bool,
    connect_bottom: bool,
    line_color: Hsla,
) -> impl IntoElement {
    div()
        .w(px(32.))
        .flex_shrink_0()
        .relative()
        .flex()
        .flex_col()
        .items_center()
        .when(connect_top, |el| {
            el.child(
                div()
                    .absolute()
                    .left(px(15.5))
                    .top(px(-2.))
                    .h(px(9.))
                    .w(px(1.))
                    .bg(line_color),
            )
        })
        .when(connect_bottom, |el| {
            el.child(
                div()
                    .absolute()
                    .left(px(15.5))
                    .top(px(19.))
                    .bottom(px(-2.))
                    .w(px(1.))
                    .bg(line_color),
            )
        })
        .child(
            div()
                .w_full()
                .h(px(26.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(icon),
        )
}

fn render_raw_toggle_button(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    raw_expanded: bool,
    group_name: SharedString,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let tid = thread_id.to_string();
    let iid = item_id.to_string();
    let tip = if raw_expanded { "收起原文" } else { "查看原文" };

    div()
        .id(SharedString::from(format!("btn-watch-raw-{item_id}")))
        .w(px(22.))
        .h(px(22.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .opacity(if raw_expanded { 1. } else { 0. })
        .group_hover(group_name, |s| s.opacity(1.))
        .when(raw_expanded, |el| el.bg(theme.hover))
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .on_click(move |_, _window, cx| {
            cx.stop_propagation();
            let _ = shell.update(cx, |this, cx| {
                this.toggle_watch_notice_raw(tid.clone(), iid.clone(), cx);
            });
        })
        .child(
            svg()
                .path(IconName::Code.path())
                .size(px(14.))
                .flex_shrink_0()
                .text_color(if raw_expanded {
                    theme.text
                } else {
                    theme.text_faint
                }),
        )
}

fn render_raw_drawer(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    raw_content: &str,
    copied_key: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let raw_close_shell = shell.clone();
    let raw_close_tid = thread_id.to_string();
    let raw_close_item_id = item_id.to_string();

    let copy_feedback_key = format!("watch-raw:{item_id}");
    let raw_copied = copied_key == Some(copy_feedback_key.as_str());
    let copy_shell = shell;
    let copy_payload = raw_content.to_string();

    div()
        .ml(px(32.))
        .mt(px(6.))
        .px(px(12.))
        .py(px(10.))
        .rounded(theme.r_shell)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::Code.path())
                                .size(px(14.))
                                .flex_shrink_0()
                                .text_color(theme.text_faint),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .line_height(px(theme.typo.caption_line_height))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child("原始唤醒文本"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "btn-watch-raw-copy-{item_id}"
                                )))
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .when(raw_copied, |el| el.bg(theme.good.opacity(0.12)))
                                .when(!raw_copied, |el| el.hover(|s| s.bg(theme.hover)))
                                .active(|s| s.bg(theme.active))
                                .on_click(move |_, _window, cx| {
                                    cx.stop_propagation();
                                    let _ = copy_shell.update(cx, |this, cx| {
                                        this.copy_text_to_clipboard(
                                            copy_feedback_key.clone(),
                                            copy_payload.clone(),
                                            cx,
                                        );
                                    });
                                })
                                .child(
                                    svg()
                                        .path(if raw_copied {
                                            IconName::Check.path()
                                        } else {
                                            IconName::Copy.path()
                                        })
                                        .size(px(13.))
                                        .flex_shrink_0()
                                        .text_color(if raw_copied {
                                            theme.good_ink
                                        } else {
                                            theme.text_faint
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .line_height(px(theme.typo.caption_line_height))
                                        .text_color(if raw_copied {
                                            theme.good_ink
                                        } else {
                                            theme.text_muted
                                        })
                                        .child(if raw_copied { "已复制" } else { "复制" }),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "btn-watch-raw-close-{item_id}"
                                )))
                                .w(px(26.))
                                .h(px(26.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(move |_, _window, cx| {
                                    cx.stop_propagation();
                                    let _ = raw_close_shell.update(cx, |this, cx| {
                                        this.toggle_watch_notice_raw(
                                            raw_close_tid.clone(),
                                            raw_close_item_id.clone(),
                                            cx,
                                        );
                                    });
                                })
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(14.))
                                        .text_color(theme.text_faint),
                                ),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .font(theme.fonts.mono_font.clone())
                .text_size(px(theme.typo.code_size))
                .line_height(px(theme.typo.code_line_height))
                .text_color(theme.text_muted)
                .child(raw_content.to_string()),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_watch_branch_row(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    idx: usize,
    branch: &WatchBranch,
    timestamp: &str,
    show_prefix: bool,
    connect_top: bool,
    connect_bottom: bool,
    line_color: Hsla,
    show_raw_toggle: bool,
    raw_expanded: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let has_pending_interaction = branch
        .target
        .as_ref()
        .is_some_and(|t| t.interaction.is_some());
    let needs_action = branch.target.is_some()
        && (has_pending_interaction
            || matches!(branch.fact, BranchFact::Pending | BranchFact::Waiting));
    let is_clickable = branch.target.is_some();
    let is_error = matches!(branch.fact, BranchFact::Failed | BranchFact::Rejected);

    let dot_color = branch_status_dot_color(branch, theme);
    let ink_color = branch.fact.ink_color(theme);
    let status_ink_color = if branch.fact == BranchFact::Delivered {
        ink_color.opacity(0.85)
    } else {
        ink_color
    };

    let dot = div()
        .size(px(6.))
        .rounded_full()
        .flex_shrink_0()
        .bg(dot_color);
    let icon_el: AnyElement =
        if matches!(branch.fact, BranchFact::Pending | BranchFact::Waiting) && !theme.reduce_motion
        {
            div()
                .flex()
                .items_center()
                .justify_center()
                .child(dot)
                .with_animation(
                    SharedString::from(format!("watch-pulse-{item_id}-{idx}")),
                    Animation::new(Duration::from_millis(1600))
                        .repeat()
                        .with_easing(pulsating_between(0.45, 1.0)),
                    |el, delta| el.opacity(delta),
                )
                .into_any_element()
        } else {
            dot.into_any_element()
        };

    let row_group = SharedString::from(format!("watch-row-grp-{item_id}-{idx}"));
    let display_title = clean_watch_display_title(&branch.title);
    let tooltip_text = format_branch_tooltip(branch, timestamp);
    let remote_host_tail = branch
        .target
        .as_ref()
        .and_then(|t| t.host.as_deref())
        .filter(|host| !branch.title.contains(&format!("@{host}")))
        .map(|host| format!("@{host}"));

    let click_shell = shell.clone();
    let key_shell = shell.clone();
    let click_target = branch.target.clone();
    let key_target = branch.target.clone();

    div()
        .id(SharedString::from(format!("watch-row-{item_id}-{idx}")))
        .group(row_group.clone())
        .w_full()
        .rounded(theme.r_control)
        .flex()
        .flex_row()
        .items_stretch()
        .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
        .when(is_clickable, |el| {
            el.focusable()
                .tab_stop(true)
                .focus_visible(|s| s.bg(theme.active))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
        })
        .when(!is_clickable, |el| el.cursor_default())
        .when_some(click_target, |el, target| {
            el.on_click(move |_, window, cx| {
                cx.stop_propagation();
                let _ = click_shell.update(cx, |this, cx| {
                    this.open_watch_target(&target, has_pending_interaction, window, cx)
                });
            })
        })
        .when_some(key_target, |el, target| {
            el.on_key_down(move |event: &KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    let _ = key_shell.update(cx, |this, cx| {
                        this.open_watch_target(&target, has_pending_interaction, window, cx)
                    });
                }
            })
        })
        .child(render_rail_gutter(
            icon_el,
            connect_top,
            connect_bottom,
            line_color,
        ))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .pr(px(6.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .w_full()
                        .min_h(px(26.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .when(show_prefix, |row| {
                            row.child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .line_height(px(theme.typo.caption_line_height))
                                    .text_color(theme.text_ghost)
                                    .flex_shrink_0()
                                    .child("子会话"),
                            )
                        })
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(theme.typo.caption_size))
                                .line_height(px(theme.typo.caption_line_height))
                                .font_weight(FontWeight::NORMAL)
                                .text_color(if is_error {
                                    theme.text_muted
                                } else {
                                    theme.text_faint
                                })
                                .group_hover(row_group.clone(), |s| {
                                    s.text_color(theme.text_muted)
                                })
                                .child(display_title),
                        )
                        .when_some(remote_host_tail, |row, host_tail| {
                            row.child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .line_height(px(theme.typo.caption_line_height))
                                    .text_color(theme.text_ghost)
                                    .flex_shrink_0()
                                    .child(host_tail),
                            )
                        })
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .line_height(px(theme.typo.caption_line_height))
                                .text_color(status_ink_color)
                                .flex_shrink_0()
                                .child(branch.fact.label()),
                        )
                        .child(div().flex_1().min_w(px(8.)))
                        .when(needs_action, |row| {
                            row.child(
                                div()
                                    .px(px(8.))
                                    .py(px(1.))
                                    .rounded_full()
                                    .bg(theme.signal_pending.opacity(0.14))
                                    .border_1()
                                    .border_color(theme.signal_pending.opacity(0.32))
                                    .text_size(theme.fonts.meta())
                                    .line_height(px(theme.typo.caption_line_height))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.signal_pending_ink)
                                    .flex_shrink_0()
                                    .child("去处理"),
                            )
                        })
                        .when(is_clickable && !needs_action, |row| {
                            row.child(
                                svg()
                                    .path(IconName::ArrowUpRight.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(theme.text_ghost)
                                    .opacity(0.)
                                    .group_hover(row_group.clone(), |s| {
                                        s.opacity(1.).text_color(theme.text_muted)
                                    }),
                            )
                        })
                        .when(show_raw_toggle, |row| {
                            row.child(render_raw_toggle_button(
                                theme,
                                thread_id,
                                item_id,
                                raw_expanded,
                                row_group.clone(),
                                shell,
                            ))
                        }),
                )
                .when_some(
                    branch
                        .reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|r| !r.is_empty())
                        .map(str::to_string),
                    |el, reason| {
                        el.child(
                            div()
                                .when(show_prefix, |d| d.pl(px(48.)))
                                .pb(px(3.))
                                .text_size(px(theme.typo.caption_size))
                                .line_height(px(theme.typo.caption_line_height))
                                .text_color(theme.text_muted)
                                .line_clamp(2)
                                .child(reason),
                        )
                    },
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::{WatchNoticeOutcome, WatchWakeNotice, parse_watch_wake_notice};

    const HEADER: &str = "[workbench thread watch] Watched child thread(s) reached terminal state. Read each thread's result via `thread_read` (pass `at_seq`/`cursor_seq` to pin the settled `result_cursor_seq`) or `sb-cli thread read --thread-id <uri> --view result --at-seq <seq>` before continuing:";

    #[test]
    fn wo081_stall_check_extracts_single_title_and_uri() {
        let raw = workbench_core::watch::format_child_stall_check_message(
            "thr-81",
            Some("审查代码"),
            300,
        );
        let entries = super::parse_child_stall_check(&raw);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "审查代码");
        assert_eq!(entries[0].uri, "thread://thr-81");
        assert_eq!(entries[0].seconds, Some(300));
        assert!(super::parse_child_stall_check("请查看 [代码](thread://thr-81)").is_empty());
    }

    #[test]
    fn wo081_stall_check_keeps_links_without_a_duration() {
        let entries = super::parse_child_stall_check(
            " [workbench child stall check] [旧消息](thread://local/thr-old)",
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].uri, "thread://local/thr-old");
        assert_eq!(entries[0].seconds, None);
    }

    #[test]
    fn wo081_stall_check_preserves_batch_targets() {
        let raw = workbench_core::watch::format_child_stall_check_batch_message(&[
            ("thr-a".into(), Some("第一项".into()), 180),
            ("peer/thr-b".into(), Some("第二项".into()), 420),
        ]);
        let entries = super::parse_child_stall_check(&raw);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].uri, "thread://thr-a");
        assert_eq!(entries[1].title, "第二项");
        assert_eq!(entries[1].uri, "thread://peer/thr-b");
        assert_eq!(entries[1].seconds, Some(420));
    }

    #[test]
    fn wo037_pending_sibling_uses_family_number_and_exact_request() {
        use super::*;
        let mut store = WorkbenchStore::with_demo_data();
        let mut first = store.threads[0].clone();
        first.id = "one".into();
        first.parent_thread_id = Some("parent".into());
        first.pending_interactions = vec![workbench_core::model::PendingInteractionRef {
            id: "approval-A".into(),
            kind: PendingInteractionKind::Approval,
            summary: "写入".into(),
        }];
        let mut second = first.clone();
        second.id = "two".into();
        second.pending_interactions.clear();
        second.transcript.clear();
        store.threads = vec![first, second];
        let wake = parse_watch_wake_notice(&format!("{HEADER}\n- [检查](thread://two): succeeded"))
            .unwrap();
        let mut rows = project_branches(&store, "parent", &wake);
        append_live_branches(&store, "parent", &mut rows);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].number, rows[0].fact), (1, BranchFact::Pending));
        assert_eq!(
            rows[0].target.as_ref().unwrap().interaction.as_deref(),
            Some("approval-A")
        );
        assert_eq!((rows[1].number, rows[1].fact), (2, BranchFact::Delivered));
    }

    #[test]
    fn wo037_watch_receipts_do_not_imply_delivery() {
        use super::{BranchFact, WatchNoticeOutcome::*};
        assert_eq!(BranchFact::from_outcome(TimedOut).label(), "超时");
        assert_eq!(BranchFact::from_outcome(Succeeded).label(), "已完成");
        assert_eq!(BranchFact::from_outcome(Failed).label(), "失败");
        assert_eq!(BranchFact::from_outcome(NeedsInput).label(), "等待输入");
        assert_eq!(BranchFact::from_outcome(Cancelled).label(), "已取消");
        assert_eq!(BranchFact::Approved.label(), "已批准");
        assert_ne!(BranchFact::Approved, BranchFact::Delivered);
        assert_ne!(BranchFact::Approved.label(), BranchFact::Delivered.label());
        assert_eq!(BranchFact::Rejected.label(), "已拒绝");
        assert_eq!(BranchFact::Pending.label(), "待审批");
    }

    fn test_theme(mode: workbench_core::theme::ThemeMode) -> crate::theme::GpuiTheme {
        use gpui::{Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, SharedString};
        let fonts = crate::theme::FontConfig {
            ui_font: Font {
                family: SharedString::from("Segoe UI"),
                features: FontFeatures::default(),
                fallbacks: Some(FontFallbacks::default()),
                weight: FontWeight::NORMAL,
                style: FontStyle::Normal,
            },
            mono_font: Font {
                family: SharedString::from("Consolas"),
                features: FontFeatures::default(),
                fallbacks: Some(FontFallbacks::default()),
                weight: FontWeight::NORMAL,
                style: FontStyle::Normal,
            },
        };
        crate::theme::GpuiTheme::new(mode, fonts)
    }

    #[test]
    fn wo020_branch_fact_icons_and_theme_colors_dark_and_light() {
        use super::BranchFact;
        use gpui_kit_assets::IconName;
        use workbench_core::theme::ThemeMode;

        assert_eq!(BranchFact::Delivered.icon(), IconName::CircleCheck);
        assert_eq!(BranchFact::Failed.icon(), IconName::CircleX);
        assert_eq!(BranchFact::Timeout.icon(), IconName::TimerOff);
        assert_eq!(BranchFact::Cancelled.icon(), IconName::CircleSlash);
        assert_eq!(BranchFact::Pending.icon(), IconName::CircleDot);
        assert_eq!(BranchFact::Waiting.icon(), IconName::CircleDot);
        assert_eq!(BranchFact::Approved.icon(), IconName::Check);
        assert_eq!(BranchFact::Rejected.icon(), IconName::CircleX);

        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let theme = test_theme(mode);

            // Success uses signal_success (never muted gray)
            assert_eq!(BranchFact::Delivered.icon_color(&theme), theme.signal_success);
            assert_eq!(
                BranchFact::Delivered.ink_color(&theme),
                theme.signal_success_ink
            );
            assert_ne!(BranchFact::Delivered.ink_color(&theme), theme.text_muted);

            // Failure and rejection use red signal_error
            assert_eq!(BranchFact::Failed.icon_color(&theme), theme.signal_error);
            assert_eq!(BranchFact::Failed.ink_color(&theme), theme.signal_error_ink);
            assert_eq!(BranchFact::Rejected.icon_color(&theme), theme.signal_error);
            assert_eq!(
                BranchFact::Rejected.ink_color(&theme),
                theme.signal_error_ink
            );

            // Timeout uses amber signal_pending (distinct from red failure)
            assert_eq!(BranchFact::Timeout.icon_color(&theme), theme.signal_pending);
            assert_eq!(
                BranchFact::Timeout.ink_color(&theme),
                theme.signal_pending_ink
            );
            assert_ne!(
                BranchFact::Timeout.icon_color(&theme),
                BranchFact::Failed.icon_color(&theme)
            );

            // Pending / Waiting use amber signal_pending
            assert_eq!(BranchFact::Pending.icon_color(&theme), theme.signal_pending);
            assert_eq!(BranchFact::Waiting.icon_color(&theme), theme.signal_pending);

            // Cancelled uses idle / faint; Approved receipt uses text_muted
            assert_eq!(BranchFact::Cancelled.icon_color(&theme), theme.signal_idle);
            assert_eq!(BranchFact::Cancelled.ink_color(&theme), theme.text_faint);
            assert_eq!(BranchFact::Approved.icon_color(&theme), theme.text_muted);
            assert_eq!(BranchFact::Approved.ink_color(&theme), theme.text_muted);
        }
    }

    #[test]
    fn wo020_rail_severity_line_tinting_and_anomaly_first_stable_sort() {
        use super::{
            BranchFact, RailSeverity, WatchBranch, ordered_branch_indices, rail_line_color,
            rail_severity,
        };
        use workbench_core::theme::ThemeMode;

        let mk = |idx: usize, title: &str, fact: BranchFact| WatchBranch {
            number: idx,
            title: title.to_string(),
            engine: "agy".to_string(),
            fact,
            reason: None,
            target: None,
            is_live: false,
        };

        let mixed = vec![
            mk(1, "ok-1", BranchFact::Delivered),
            mk(2, "cancel-1", BranchFact::Cancelled),
            mk(3, "wait-1", BranchFact::Waiting),
            mk(4, "timeout-1", BranchFact::Timeout),
            mk(5, "fail-1", BranchFact::Failed),
            mk(6, "ok-2", BranchFact::Delivered),
            mk(7, "pending-1", BranchFact::Pending),
            mk(8, "fail-2", BranchFact::Failed),
        ];

        // Stable anomaly-first ordering: Failed > Timeout > Pending/Waiting > Cancelled > Delivered
        let ordered = ordered_branch_indices(&mixed);
        let ordered_titles: Vec<&str> = ordered
            .iter()
            .map(|&i| mixed[i].title.as_str())
            .collect();
        assert_eq!(
            ordered_titles,
            vec![
                "fail-1",
                "fail-2",
                "timeout-1",
                "wait-1",
                "pending-1",
                "cancel-1",
                "ok-1",
                "ok-2",
            ]
        );

        let dark = test_theme(ThemeMode::Dark);
        assert_eq!(rail_severity(&mixed), RailSeverity::Error);
        assert_eq!(
            rail_line_color(RailSeverity::Error, &dark),
            dark.signal_error.opacity(0.40)
        );

        let timeout_only = vec![
            mk(1, "ok", BranchFact::Delivered),
            mk(2, "timeout", BranchFact::Timeout),
        ];
        assert_eq!(rail_severity(&timeout_only), RailSeverity::Warning);
        assert_eq!(
            rail_line_color(RailSeverity::Warning, &dark),
            dark.signal_pending.opacity(0.40)
        );

        let pending_only = vec![
            mk(1, "ok", BranchFact::Delivered),
            mk(2, "pending", BranchFact::Pending),
        ];
        assert_eq!(rail_severity(&pending_only), RailSeverity::Warning);

        let normal_and_cancelled = vec![
            mk(1, "ok", BranchFact::Delivered),
            mk(2, "cancel", BranchFact::Cancelled),
            mk(3, "approved", BranchFact::Approved),
        ];
        assert_eq!(rail_severity(&normal_and_cancelled), RailSeverity::Neutral);
        assert_eq!(
            rail_line_color(RailSeverity::Neutral, &dark),
            dark.line_strong
        );
    }

    #[test]
    fn wo020_default_collapse_policy_and_dynamic_branches_summary() {
        use super::{
            BranchFact, WatchBranch, branches_summary, effective_entries_collapsed,
            is_default_collapsed,
        };

        let mk = |idx: usize, fact: BranchFact| WatchBranch {
            number: idx,
            title: format!("task-{idx}"),
            engine: "agy".to_string(),
            fact,
            reason: None,
            target: None,
            is_live: false,
        };

        // Single branch: never collapses
        let one_ok = vec![mk(1, BranchFact::Delivered)];
        assert!(!is_default_collapsed(&one_ok));
        assert!(!effective_entries_collapsed(&one_ok, false));
        assert!(!effective_entries_collapsed(&one_ok, true));
        assert_eq!(branches_summary(&one_ok).full_text(), "子会话已完成");

        // Two all-succeeded branches: default expanded, user toggle collapses
        let two_ok = vec![mk(1, BranchFact::Delivered), mk(2, BranchFact::Delivered)];
        assert!(!is_default_collapsed(&two_ok));
        assert!(!effective_entries_collapsed(&two_ok, false));
        assert!(effective_entries_collapsed(&two_ok, true));
        assert_eq!(
            branches_summary(&two_ok).full_text(),
            "2 个子会话已全部完成"
        );

        // Three all-succeeded branches: default collapsed, user toggle expands
        let three_ok = vec![
            mk(1, BranchFact::Delivered),
            mk(2, BranchFact::Delivered),
            mk(3, BranchFact::Delivered),
        ];
        assert!(is_default_collapsed(&three_ok));
        assert!(effective_entries_collapsed(&three_ok, false));
        assert!(!effective_entries_collapsed(&three_ok, true));
        assert_eq!(
            branches_summary(&three_ok).full_text(),
            "3 个子会话已全部完成"
        );

        // Three branches with one cancelled or anomaly: NOT default collapsed
        let three_with_cancel = vec![
            mk(1, BranchFact::Delivered),
            mk(2, BranchFact::Delivered),
            mk(3, BranchFact::Cancelled),
        ];
        assert!(!is_default_collapsed(&three_with_cancel));
        assert!(!effective_entries_collapsed(&three_with_cancel, false));
        assert_eq!(
            branches_summary(&three_with_cancel).full_text(),
            "3 个子会话返回"
        );

        // Four mixed branches with 2 anomalies (Failed + Timeout)
        let four_mixed = vec![
            mk(1, BranchFact::Failed),
            mk(2, BranchFact::Timeout),
            mk(3, BranchFact::Cancelled),
            mk(4, BranchFact::Delivered),
        ];
        assert!(!is_default_collapsed(&four_mixed));
        assert!(!effective_entries_collapsed(&four_mixed, false));
        assert!(effective_entries_collapsed(&four_mixed, true));
        let summary = branches_summary(&four_mixed);
        assert_eq!(summary.headline, "4 个子会话返回");
        assert_eq!(summary.attention_suffix.as_deref(), Some("· 2 项异常"));
        assert_eq!(summary.full_text(), "4 个子会话返回 · 2 项异常");
    }

    #[test]
    fn wo020_tooltip_formatting_and_live_branch_flag() {
        use super::{
            BranchFact, WatchBranch, WatchTarget, append_live_branches, format_branch_tooltip,
            parse_watch_wake_notice, project_branches,
        };
        use workbench_core::model::{PendingInteractionKind, WorkbenchStore};

        let branch = WatchBranch {
            number: 1,
            title: "单测补齐".to_string(),
            engine: "agy".to_string(),
            fact: BranchFact::Failed,
            reason: Some("断言失败 × 3".to_string()),
            target: Some(WatchTarget {
                host: Some("office".to_string()),
                workspace: None,
                thread: "thr-1".to_string(),
                interaction: None,
            }),
            is_live: false,
        };
        assert_eq!(
            format_branch_tooltip(&branch, "1 分钟前"),
            "单测补齐 · agy · @office · 1 分钟前\n断言失败 × 3"
        );

        // Verify live sibling is marked `is_live = true` while settled wake branch is `is_live = false`
        let mut store = WorkbenchStore::with_demo_data();
        let mut first = store.threads[0].clone();
        first.id = "live-child".into();
        first.parent_thread_id = Some("parent".into());
        first.pending_interactions = vec![workbench_core::model::PendingInteractionRef {
            id: "approval-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "执行命令".into(),
        }];
        let mut second = first.clone();
        second.id = "done-child".into();
        second.pending_interactions.clear();
        second.transcript.clear();
        store.threads = vec![first, second];
        let wake =
            parse_watch_wake_notice(&format!("{HEADER}\n- [已完成子项](thread://done-child): succeeded"))
                .unwrap();
        let mut rows = project_branches(&store, "parent", &wake);
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].is_live);
        append_live_branches(&store, "parent", &mut rows);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].is_live);
        assert!(!rows[1].is_live);
    }

    #[test]
    fn wo031_parse_watch_wake_notice_single_and_multi_outcomes() {
        // 1. Single succeeded entry with result_cursor_seq
        let single_raw = format!(
            "{HEADER}\n- [侧栏代码审查](thread://thr-1a283ba7267-171): succeeded (result_cursor_seq=101)"
        );
        let single = parse_watch_wake_notice(&single_raw).expect("single wake notice must parse");
        assert_eq!(single.entries.len(), 1);
        assert_eq!(single.entries[0].label, "侧栏代码审查");
        assert_eq!(single.entries[0].uri, "thread://thr-1a283ba7267-171");
        assert_eq!(
            single.entries[0].target_thread_id.as_deref(),
            Some("thr-1a283ba7267-171")
        );
        assert_eq!(single.entries[0].remote_target, None);
        assert_eq!(single.entries[0].outcome, WatchNoticeOutcome::Succeeded);
        assert_eq!(single.entries[0].result_cursor_seq, Some(101));
        assert_eq!(single.entries[0].reason, None);

        // 2. Multi-entry mixed outcomes (succeeded / failed / timed_out / needs_input / cancelled / completed),
        //    with/without result_cursor_seq, with failure reasons, and cross-host sb:// + legacy workbench:// URIs.
        let multi_raw = format!(
            "{HEADER}\n\
             - [侧栏代码审查](thread://thr-171): succeeded (result_cursor_seq=101)\n\
             - [键盘导航测试](thread://thr-172): failed (result_cursor_seq=86). 折叠分组后焦点丢失\n\
             - [窄屏布局验收](thread://thr-173): needs_input (result_cursor_seq=54)\n\
             - [暗色主题比对](thread://thr-174): timed_out. 等待截图超过 5 分钟\n\
             - [旧版兼容检查](thread://thr-175): cancelled (result_cursor_seq=32)\n\
             - [远端编译验证](workbench://wb-office-01/threads/rthr-42): completed\n\
             - [新版本地验证](sb://local/threads/thr-176): succeeded\n\
             - [新版远端验证](sb://wb-office-02/threads/rthr-43): completed"
        );
        let multi = parse_watch_wake_notice(&multi_raw).expect("multi wake notice must parse");
        assert_eq!(multi.entries.len(), 8);

        assert_eq!(multi.entries[0].outcome, WatchNoticeOutcome::Succeeded);
        assert_eq!(multi.entries[0].result_cursor_seq, Some(101));
        assert_eq!(multi.entries[0].reason, None);

        assert_eq!(multi.entries[1].outcome, WatchNoticeOutcome::Failed);
        assert_eq!(multi.entries[1].result_cursor_seq, Some(86));
        assert_eq!(
            multi.entries[1].reason.as_deref(),
            Some("折叠分组后焦点丢失")
        );

        assert_eq!(multi.entries[2].outcome, WatchNoticeOutcome::NeedsInput);
        assert_eq!(multi.entries[2].result_cursor_seq, Some(54));
        assert_eq!(multi.entries[2].reason, None);

        assert_eq!(multi.entries[3].outcome, WatchNoticeOutcome::TimedOut);
        assert_eq!(multi.entries[3].result_cursor_seq, None);
        assert_eq!(
            multi.entries[3].reason.as_deref(),
            Some("等待截图超过 5 分钟")
        );

        assert_eq!(multi.entries[4].outcome, WatchNoticeOutcome::Cancelled);
        assert_eq!(multi.entries[4].result_cursor_seq, Some(32));
        assert_eq!(multi.entries[4].reason, None);

        assert_eq!(multi.entries[5].label, "远端编译验证");
        assert_eq!(
            multi.entries[5].uri,
            "workbench://wb-office-01/threads/rthr-42"
        );
        assert_eq!(multi.entries[5].target_thread_id, None);
        assert_eq!(
            multi.entries[5].remote_target,
            Some(("wb-office-01".to_string(), "rthr-42".to_string()))
        );
        assert_eq!(multi.entries[5].outcome, WatchNoticeOutcome::Completed);
        assert_eq!(multi.entries[5].result_cursor_seq, None);

        assert_eq!(multi.entries[6].uri, "sb://local/threads/thr-176");
        assert_eq!(multi.entries[6].target_thread_id.as_deref(), Some("thr-176"));
        assert_eq!(multi.entries[6].remote_target, None);

        assert_eq!(multi.entries[7].uri, "sb://wb-office-02/threads/rthr-43");
        assert_eq!(multi.entries[7].target_thread_id, None);
        assert_eq!(
            multi.entries[7].remote_target,
            Some(("wb-office-02".to_string(), "rthr-43".to_string()))
        );

        // 3. Ordinary user message -> None
        assert_eq!(
            parse_watch_wake_notice("帮我看一下新版侧栏的选中态逻辑，有没有影响合入的问题？"),
            None
        );

        // 4. Malformed wake messages with no valid entries -> None (safe fallback)
        assert_eq!(
            parse_watch_wake_notice("[workbench thread watch] header without any bullet entries"),
            None
        );
        assert_eq!(
            parse_watch_wake_notice(
                "[workbench thread watch] header\n- [broken](thread://thr-x): unknown_outcome"
            ),
            None
        );
    }

    #[test]
    fn wo031_watch_notice_summary_and_outcome_labels() {
        assert_eq!(WatchNoticeOutcome::Succeeded.label(), "已完成");
        assert_eq!(WatchNoticeOutcome::Completed.label(), "已完成");
        assert_eq!(WatchNoticeOutcome::Failed.label(), "失败");
        assert_eq!(WatchNoticeOutcome::TimedOut.label(), "超时");
        assert_eq!(WatchNoticeOutcome::NeedsInput.label(), "等待输入");
        assert_eq!(WatchNoticeOutcome::Cancelled.label(), "已取消");

        // Single succeeded
        let single_ok = parse_watch_wake_notice(&format!(
            "{HEADER}\n- [任务 A](thread://thr-a): succeeded (result_cursor_seq=10)"
        ))
        .expect("single ok");
        assert_eq!(single_ok.attention_count(), 0);
        assert_eq!(single_ok.summary().headline, "子会话已完成");
        assert_eq!(single_ok.summary().attention_suffix, None);
        assert_eq!(single_ok.summary().full_text(), "子会话已完成");

        // Multi all succeeded (no attention suffix)
        let multi_ok = parse_watch_wake_notice(&format!(
            "{HEADER}\n\
             - [任务 A](thread://thr-a): succeeded (result_cursor_seq=10)\n\
             - [任务 B](thread://thr-b): completed"
        ))
        .expect("multi ok");
        assert_eq!(multi_ok.attention_count(), 0);
        assert_eq!(multi_ok.summary().headline, "2 个子会话已回传");
        assert_eq!(multi_ok.summary().attention_suffix, None);
        assert_eq!(multi_ok.summary().full_text(), "2 个子会话已回传");

        // Multi with 1 failure anomaly
        let multi_one_err = parse_watch_wake_notice(&format!(
            "{HEADER}\n\
             - [任务 A](thread://thr-a): succeeded (result_cursor_seq=10)\n\
             - [任务 B](thread://thr-b): failed (result_cursor_seq=12). 断言失败\n\
             - [任务 C](thread://thr-c): cancelled"
        ))
        .expect("multi with 1 anomaly");
        assert_eq!(multi_one_err.attention_count(), 1);
        assert_eq!(multi_one_err.summary().headline, "3 个子会话已回传");
        assert_eq!(
            multi_one_err.summary().attention_suffix.as_deref(),
            Some("· 1 项异常")
        );
        assert_eq!(
            multi_one_err.summary().full_text(),
            "3 个子会话已回传 · 1 项异常"
        );

        // Multi with mixed anomalies (failed + timed_out + needs_input = 3)
        let multi_mixed: WatchWakeNotice = parse_watch_wake_notice(&format!(
            "{HEADER}\n\
             - [任务 A](thread://thr-a): failed\n\
             - [任务 B](thread://thr-b): timed_out\n\
             - [任务 C](thread://thr-c): needs_input\n\
             - [任务 D](thread://thr-d): succeeded"
        ))
        .expect("multi mixed");
        assert_eq!(multi_mixed.attention_count(), 3);
        assert_eq!(
            multi_mixed.summary().full_text(),
            "4 个子会话已回传 · 3 项异常"
        );
    }

    #[test]
    fn wo063_clean_watch_display_title_strips_bold_markers_preserving_raw_entry() {
        use super::clean_watch_display_title;

        let raw = format!(
            "{HEADER}\n- [你是工单 **WO-056**（SB 布局层级重构）](thread://thr-wo056): succeeded"
        );
        let parsed = parse_watch_wake_notice(&raw).expect("parse notice");
        assert_eq!(parsed.entries.len(), 1);
        // Raw entry data and navigation target stay intact.
        assert_eq!(
            parsed.entries[0].label,
            "你是工单 **WO-056**（SB 布局层级重构）"
        );
        assert_eq!(
            parsed.entries[0].target_thread_id.as_deref(),
            Some("thr-wo056")
        );
        // Display title strips redundant `**` markers cleanly.
        assert_eq!(
            clean_watch_display_title(&parsed.entries[0].label),
            "你是工单 WO-056（SB 布局层级重构）"
        );
        assert_eq!(clean_watch_display_title("普通标题"), "普通标题");
    }
}
