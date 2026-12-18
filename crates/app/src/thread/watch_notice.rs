//! Watch wake parser and the v4 collaboration deck. The raw protocol message
//! stays available for audit, independently of live request and execution state.

use gpui::{
    FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, WeakEntity, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    InteractionResolution, PendingInteractionKind, ThreadSummary, TranscriptItem, WorkbenchStore,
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
    /// Canonical URI (`thread://thr-...`, `thread://<host>/<id>`, `workbench://...`).
    #[allow(dead_code)]
    pub uri: String,
    /// Local `thread_id` extracted from `thread://<id>` / `thread://local/<id>` / `workbench://local/threads/<id>`.
    pub target_thread_id: Option<String>,
    /// Remote `(host_id, thread_id)` extracted from cross-host `thread://<host>/<id>` or `workbench://<host>/threads/<id>`.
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

fn parse_notice_uri_target(uri: &str) -> (Option<String>, Option<(String, String)>) {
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

    if let Some(rest) = trimmed.strip_prefix("workbench://") {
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

    fn label(self) -> &'static str {
        match self {
            Self::Pending => "待审批",
            Self::Approved => "已批准，等待执行",
            Self::Rejected => "已拒绝",
            Self::Delivered => "已送达",
            Self::Timeout => "监听超时",
            Self::Waiting => "等待输入",
            Self::Failed => "执行失败",
            Self::Cancelled => "已取消",
        }
    }

    fn color(self, theme: &GpuiTheme) -> Hsla {
        match self {
            Self::Pending | Self::Waiting => theme.caution_ink,
            Self::Rejected | Self::Failed | Self::Timeout => theme.bad_ink,
            _ => theme.text_muted,
        }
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
        });
    }
    branches.sort_by_key(|b| b.number);
}

/// Renders a `[workbench thread watch]` wake notice without leaving the parent thread.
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
    let headline = format!("并行协作 · {} 个子会话", state.branches.len());
    let is_multi = !raw_content.is_empty() && state.branches.len() > 1;
    let show_entries = !is_multi || !state.entries_collapsed;
    let tree_line_color = theme.line_strong;

    let fold_shell = shell.clone();
    let fold_tid = thread_id.to_string();
    let fold_item_id = item_id.to_string();

    let raw_toggle_shell = shell.clone();
    let raw_toggle_tid = thread_id.to_string();
    let raw_toggle_item_id = item_id.to_string();

    let raw_close_shell = shell.clone();
    let raw_close_tid = thread_id.to_string();
    let raw_close_item_id = item_id.to_string();

    let copy_feedback_key = format!("watch-raw:{item_id}");
    let raw_copied = copied_key == Some(copy_feedback_key.as_str());
    let copy_shell = shell.clone();
    let copy_payload = raw_content.to_string();

    let header_left = div()
        .id(SharedString::from(format!(
            "watch-notice-summary-{item_id}"
        )))
        .min_w(px(0.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .rounded(theme.r_control)
        .px(px(4.))
        .py(px(2.))
        .when(is_multi, |el| {
            el.cursor_pointer()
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
        })
        .child(
            svg()
                .path(IconName::GitBranch.path())
                .size(px(15.))
                .flex_shrink_0()
                .text_color(theme.text_muted),
        )
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .line_height(px(theme.typo.ui_sm_line_height))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text)
                .truncate()
                .child(headline),
        )
        .when(is_multi, |row| {
            row.child(
                svg()
                    .path(if show_entries {
                        IconName::ChevronDown.path()
                    } else {
                        IconName::ChevronRight.path()
                    })
                    .size(px(14.))
                    .flex_shrink_0()
                    .text_color(theme.text_faint),
            )
        });

    let header_right = div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .when(!timestamp.is_empty(), |meta| {
            meta.child(
                div()
                    .font_features(theme.tabular_nums())
                    .text_size(px(theme.typo.caption_size))
                    .line_height(px(theme.typo.caption_line_height))
                    .text_color(theme.text_faint)
                    .child(timestamp.to_string()),
            )
        })
        .child(
            div()
                .id(SharedString::from(format!("btn-watch-raw-{item_id}")))
                .h(px(26.))
                .px(px(7.))
                .rounded(theme.r_control)
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .when(state.raw_expanded, |el| el.bg(theme.hover))
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(move |_, _window, cx| {
                    cx.stop_propagation();
                    let _ = raw_toggle_shell.update(cx, |this, cx| {
                        this.toggle_watch_notice_raw(
                            raw_toggle_tid.clone(),
                            raw_toggle_item_id.clone(),
                            cx,
                        );
                    });
                })
                .child(
                    svg()
                        .path(IconName::Code.path())
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(if state.raw_expanded {
                            theme.text
                        } else {
                            theme.text_faint
                        }),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .line_height(px(theme.typo.caption_line_height))
                        .text_color(if state.raw_expanded {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .child(if state.raw_expanded {
                            "收起原文"
                        } else {
                            "原文"
                        }),
                ),
        );

    let entry_count = state.branches.len();
    let branch_rows = state.branches.iter().enumerate().map(|(idx, branch)| {
        let is_last = idx + 1 == entry_count;
        render_watch_branch_row(
            theme,
            item_id,
            idx,
            branch,
            is_last,
            tree_line_color,
            shell.clone(),
        )
    });

    div()
        .w_full()
        .relative()
        .pl(px(13.))
        .pr(px(16.))
        .py(px(10.))
        .rounded(px(12.))
        .bg(theme.raised)
        .border_1()
        .border_color(if is_search_target {
            theme.search_match_border()
        } else {
            theme.line
        })
        .shadow(theme.sh_xs.clone())
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .absolute()
                .top(px(0.))
                .left(px(12.))
                .right(px(12.))
                .h(px(1.))
                .bg(theme.glass_edge),
        )
        // Top activity summary row
        .child(
            div()
                .w_full()
                .min_h(px(28.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .child(header_left),
                )
                .when(!raw_content.is_empty(), |el| el.child(header_right)),
        )
        // Fine-line branch tree connecting watched child threads
        .when(show_entries, |col| {
            col.child(
                div()
                    .w_full()
                    .pl(px(2.))
                    .flex()
                    .flex_col()
                    .children(branch_rows),
            )
        })
        // Secondary collapsible raw wake text drawer
        .when(state.raw_expanded, |col| {
            col.child(
                div()
                    .w_full()
                    .mt(px(8.))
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
                                                    .child(if raw_copied {
                                                        "已复制"
                                                    } else {
                                                        "复制"
                                                    }),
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
                    ),
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_watch_branch_row(
    theme: &GpuiTheme,
    item_id: &str,
    idx: usize,
    branch: &WatchBranch,
    is_last: bool,
    tree_line_color: Hsla,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let pending = branch
        .target
        .as_ref()
        .is_some_and(|t| t.interaction.is_some());
    let color = branch.fact.color(theme);
    let action = |name: &'static str, handle: bool| {
        let shell = shell.clone();
        div()
            .id(SharedString::from(format!("watch-{name}-{item_id}-{idx}")))
            .when_some(branch.target.clone(), |el, target| {
                el.focusable()
                    .tab_stop(true)
                    .focus_visible(|s| s.bg(theme.active))
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme.brand).underline())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        let _ = shell.update(cx, |this, cx| {
                            this.open_watch_target(&target, handle, window, cx)
                        });
                    })
            })
    };
    div()
        .w_full()
        .flex()
        .items_stretch()
        .child(
            div()
                .w(px(16.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(18.))
                        .w(px(10.))
                        .border_l_1()
                        .border_b_1()
                        .border_color(tree_line_color)
                        .when(is_last, |el| el.rounded_bl(px(5.))),
                )
                .child(
                    div()
                        .flex_1()
                        .when(!is_last, |el| el.border_l_1().border_color(tree_line_color)),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .w_full()
                        .h(px(36.))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .rounded(px(6.))
                        .hover(|s| s.bg(theme.hover))
                        .text_size(px(theme.typo.caption_size))
                        .child(
                            div()
                                .w(px(32.))
                                .flex_shrink_0()
                                .font_features(theme.tabular_nums())
                                .text_color(theme.text_muted)
                                .child(format!("#{}", branch.number)),
                        )
                        .child(
                            action("title", false)
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(branch.title.clone()),
                        )
                        .child(
                            div()
                                .w(px(78.))
                                .min_w(px(0.))
                                .truncate()
                                .text_color(theme.text_faint)
                                .child(branch.engine.clone()),
                        )
                        .child(
                            div()
                                .w(px(146.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .text_color(color)
                                .when(pending, |el| {
                                    el.child(div().size(px(6.)).rounded_full().bg(theme.caution))
                                })
                                .when(branch.fact == BranchFact::Delivered, |el| {
                                    el.child(
                                        svg()
                                            .path(IconName::Check.path())
                                            .size(px(14.))
                                            .text_color(color),
                                    )
                                })
                                .child(branch.fact.label()),
                        )
                        .when(branch.target.is_some(), |el| {
                            el.child(
                                action("action", pending)
                                    .w(px(86.))
                                    .flex_shrink_0()
                                    .flex()
                                    .justify_end()
                                    .text_color(if pending {
                                        theme.caution_ink
                                    } else {
                                        theme.brand
                                    })
                                    .child(if pending {
                                        "去处理 →"
                                    } else {
                                        "查看对照 →"
                                    }),
                            )
                        }),
                )
                .when_some(branch.reason.clone(), |el, reason| {
                    el.child(
                        div()
                            .pl(px(40.))
                            .pb(px(4.))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child(reason),
                    )
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::{WatchNoticeOutcome, WatchWakeNotice, parse_watch_wake_notice};

    const HEADER: &str = "[workbench thread watch] Watched child thread(s) reached terminal state. Read each thread's result via `thread_read` (pass `at_seq`/`cursor_seq` to pin the settled `result_cursor_seq`) or `workbench-cli thread read --thread-id <uri> --view result --at-seq <seq>` before continuing:";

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
        assert_eq!(BranchFact::from_outcome(TimedOut).label(), "监听超时");
        assert_eq!(BranchFact::from_outcome(Succeeded).label(), "已送达");
        assert_eq!(BranchFact::Approved.label(), "已批准，等待执行");
        assert_eq!(BranchFact::Rejected.label(), "已拒绝");
        assert_eq!(BranchFact::Pending.label(), "待审批");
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
        //    with/without result_cursor_seq, with failure reasons, and cross-host workbench:// URI.
        let multi_raw = format!(
            "{HEADER}\n\
             - [侧栏代码审查](thread://thr-171): succeeded (result_cursor_seq=101)\n\
             - [键盘导航测试](thread://thr-172): failed (result_cursor_seq=86). 折叠分组后焦点丢失\n\
             - [窄屏布局验收](thread://thr-173): needs_input (result_cursor_seq=54)\n\
             - [暗色主题比对](thread://thr-174): timed_out. 等待截图超过 5 分钟\n\
             - [旧版兼容检查](thread://thr-175): cancelled (result_cursor_seq=32)\n\
             - [远端编译验证](workbench://wb-office-01/threads/rthr-42): completed"
        );
        let multi = parse_watch_wake_notice(&multi_raw).expect("multi wake notice must parse");
        assert_eq!(multi.entries.len(), 6);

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
}
