//! Structured parser and GPUI renderer for `[workbench thread watch]` parent wake notices (`WO-031`).
//!
//! Faithfully implements **方案 A · 协作脉络** (WO-024 v2):
//! - Left-aligned, borderless, low-noise collaborative activity stream inside the main 760px column.
//! - Top summary row with subtle branch icon, outcome count / attention count, timestamp, and
//!   secondary「原文」toggle.
//! - Fine-line branch tree (`1px` connector with rounded last-item elbow) showing per-child semantic
//!   status, clickable truncated title (switching to local or remote child threads), optional micro
//!   harness tag resolved from `WorkbenchStore`, muted `seq` cursor, and indented failure/timeout
//!   reason summary.
//! - Collapsible raw wake text drawer with copy action so model-facing CLI instructions stay out of
//!   default sight while remaining one click away for debugging.

use gpui::{
    FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, WeakEntity, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::model::{HarnessKind, is_watch_wake_user_message};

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
    pub notice: WatchWakeNotice,
    pub entry_harnesses: Vec<Option<HarnessKind>>,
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

fn outcome_icon_and_color(theme: &GpuiTheme, outcome: WatchNoticeOutcome) -> (IconName, Hsla) {
    match outcome {
        WatchNoticeOutcome::Succeeded | WatchNoticeOutcome::Completed => {
            (IconName::CircleCheck, theme.good_ink)
        }
        WatchNoticeOutcome::Failed => (IconName::CircleX, theme.bad_ink),
        WatchNoticeOutcome::TimedOut => (IconName::Clock, theme.caution_ink),
        WatchNoticeOutcome::NeedsInput => (IconName::CircleAlert, theme.caution_ink),
        WatchNoticeOutcome::Cancelled => (IconName::Ban, theme.text_faint),
    }
}

fn outcome_text_color(theme: &GpuiTheme, outcome: WatchNoticeOutcome) -> Hsla {
    match outcome {
        WatchNoticeOutcome::Succeeded | WatchNoticeOutcome::Completed => theme.text_muted,
        WatchNoticeOutcome::Failed => theme.bad_ink,
        WatchNoticeOutcome::TimedOut | WatchNoticeOutcome::NeedsInput => theme.caution_ink,
        WatchNoticeOutcome::Cancelled => theme.text_faint,
    }
}

fn summary_icon_color(theme: &GpuiTheme, notice: &WatchWakeNotice) -> Hsla {
    if notice.entries.len() == 1 {
        match notice.entries[0].outcome {
            WatchNoticeOutcome::Failed => theme.bad_ink,
            WatchNoticeOutcome::TimedOut | WatchNoticeOutcome::NeedsInput => theme.caution_ink,
            WatchNoticeOutcome::Succeeded | WatchNoticeOutcome::Completed => theme.good_ink,
            WatchNoticeOutcome::Cancelled => theme.text_faint,
        }
    } else if notice.attention_count() > 0 {
        theme.bad_ink
    } else {
        theme.text_muted
    }
}

/// Renders a `[workbench thread watch]` wake notice using **方案 A · 协作脉络**.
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
    let notice = &state.notice;
    let summary = notice.summary();
    let is_multi = notice.entries.len() > 1;
    let show_entries = !is_multi || !state.entries_collapsed;
    let tree_line_color = theme.line_strong.opacity(0.6);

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
        .id(SharedString::from(format!("watch-notice-summary-{item_id}")))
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
                .text_color(summary_icon_color(theme, notice)),
        )
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .line_height(px(theme.typo.ui_sm_line_height))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text)
                .truncate()
                .child(summary.headline),
        )
        .when_some(summary.attention_suffix, |row, suffix| {
            row.child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .line_height(px(theme.typo.caption_line_height))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.bad_ink)
                    .flex_shrink_0()
                    .child(suffix),
            )
        })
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
                        .child(if state.raw_expanded { "收起原文" } else { "原文" }),
                ),
        );

    let entry_count = notice.entries.len();
    let branch_rows: Vec<_> = notice
        .entries
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let is_last = idx + 1 == entry_count;
            let harness_opt = state.entry_harnesses.get(idx).copied().flatten();
            render_watch_branch_row(
                theme,
                item_id,
                idx,
                entry,
                harness_opt,
                is_last,
                tree_line_color,
                shell.clone(),
            )
        })
        .collect();

    div()
        .w_full()
        .py(px(2.))
        .when(is_search_target, |el| {
            el.px(px(10.))
                .py(px(8.))
                .rounded(theme.r_shell)
                .bg(theme.caution.opacity(0.08))
                .border_1()
                .border_color(theme.search_match_border())
        })
        .flex()
        .flex_col()
        .gap(px(2.))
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
                .child(header_right),
        )
        // Fine-line branch tree connecting watched child threads
        .when(show_entries, |col| {
            col.child(
                div()
                    .w_full()
                    .pl(px(11.))
                    .pt(px(2.))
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
                    ),
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_watch_branch_row(
    theme: &GpuiTheme,
    item_id: &str,
    idx: usize,
    entry: &WatchNoticeEntry,
    harness: Option<HarnessKind>,
    is_last: bool,
    tree_line_color: Hsla,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let (status_icon, status_icon_color) = outcome_icon_and_color(theme, entry.outcome);
    let status_label_color = outcome_text_color(theme, entry.outcome);
    let can_jump = entry.target_thread_id.is_some() || entry.remote_target.is_some();

    let local_target = entry.target_thread_id.clone();
    let remote_target = entry.remote_target.clone();
    let jump_shell = shell;

    let title_button = div()
        .id(SharedString::from(format!("btn-watch-jump-{item_id}-{idx}")))
        .flex_initial()
        .min_w(px(0.))
        .px(px(5.))
        .py(px(2.))
        .rounded(theme.r_control)
        .text_color(theme.text)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .when(can_jump, |el| {
            el.cursor_pointer()
                .hover(|s| s.bg(theme.hover).text_color(theme.brand).underline())
                .active(|s| s.bg(theme.active))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    let _ = jump_shell.update(cx, |this, cx| {
                        if let Some(tid) = local_target.clone() {
                            this.select_thread(tid, None, window, cx);
                        } else if let Some((host_id, tid)) = remote_target.clone() {
                            this.open_remote_thread(host_id, tid, None, window, cx);
                        }
                    });
                })
        })
        .child(
            div()
                .min_w(px(0.))
                .truncate()
                .text_size(px(theme.typo.ui_size))
                .line_height(px(theme.typo.ui_line_height))
                .font_weight(FontWeight::MEDIUM)
                .child(entry.label.clone()),
        )
        .when(can_jump, |el| {
            el.child(
                svg()
                    .path(IconName::ArrowUpRight.path())
                    .size(px(14.))
                    .flex_shrink_0()
                    .text_color(theme.text_faint),
            )
        });

    let secondary_tag = harness
        .map(|h| h.label().to_string())
        .or_else(|| entry.remote_target.as_ref().map(|(host, _)| format!("@{host}")));

    let reason_color = match entry.outcome {
        WatchNoticeOutcome::Failed => theme.bad_ink,
        WatchNoticeOutcome::TimedOut | WatchNoticeOutcome::NeedsInput => theme.caution_ink,
        WatchNoticeOutcome::Succeeded
        | WatchNoticeOutcome::Completed
        | WatchNoticeOutcome::Cancelled => theme.text_muted,
    };

    div()
        .w_full()
        .flex()
        .flex_row()
        .items_stretch()
        // 1px fine-line twig matching Scheme A `.A .twig`
        .child(
            div()
                .w(px(22.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(18.))
                        .w(px(14.))
                        .border_l_1()
                        .border_b_1()
                        .border_color(tree_line_color)
                        .when(is_last, |el| el.rounded_bl(px(7.))),
                )
                .child(
                    div()
                        .flex_1()
                        .w(px(14.))
                        .when(!is_last, |el| el.border_l_1().border_color(tree_line_color)),
                ),
        )
        // Branch entry body (main line + optional indented reason)
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .py(px(3.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .w_full()
                        .min_h(px(30.))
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
                                .gap(px(7.))
                                .child(
                                    svg()
                                        .path(status_icon.path())
                                        .size(px(14.))
                                        .flex_shrink_0()
                                        .text_color(status_icon_color),
                                )
                                .child(title_button)
                                .when_some(secondary_tag, |row, tag| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(6.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .text_size(px(theme.typo.caption_size))
                                            .line_height(px(theme.typo.caption_line_height))
                                            .text_color(theme.text_faint)
                                            .child(tag),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .when_some(entry.result_cursor_seq, |right, seq| {
                                    right.child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .font_features(theme.tabular_nums())
                                            .text_size(px(theme.typo.caption_size))
                                            .line_height(px(theme.typo.caption_line_height))
                                            .text_color(theme.text_faint)
                                            .child(format!("seq {seq}")),
                                    )
                                })
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .line_height(px(theme.typo.caption_line_height))
                                        .font_weight(if entry.outcome.is_attention() {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(status_label_color)
                                        .child(entry.outcome.label()),
                                ),
                        ),
                )
                .when_some(entry.reason.as_ref(), |col, reason_text| {
                    col.child(
                        div()
                            .w_full()
                            .pl(px(26.))
                            .pr(px(4.))
                            .pb(px(2.))
                            .text_size(px(theme.typo.caption_size))
                            .line_height(px(theme.typo.caption_line_height))
                            .text_color(reason_color)
                            .child(reason_text.clone()),
                    )
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::{WatchNoticeOutcome, WatchWakeNotice, parse_watch_wake_notice};

    const HEADER: &str = "[workbench thread watch] Watched child thread(s) reached terminal state. Read each thread's result via `thread_read` (pass `at_seq`/`cursor_seq` to pin the settled `result_cursor_seq`) or `workbench-cli thread read --thread-id <uri> --view result --at-seq <seq>` before continuing:";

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
