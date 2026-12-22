//! Transcript & right-panel card primitives (C+A rail visual language, `WO-021`).
//!
//! Houses:
//! - Shared read-only inline unified Diff renderer with red/green line tinting & line numbers (M0-08 & M0-11)
//! - Frameless C+A rail tool call rows, multi-item tool groups, and folded turn process timelines:
//!   left 32 DIP gutter aligned with `watch_notice.rs`, 1 DIP severity-tinted connecting rail,
//!   collapsible `--inset` output/diff wells (M0-08 / WO-005 / WO-006 / WO-021)
//! - Restrained C+A rail inline approval & structured question cards with amber gutter guidance,
//!   high-affordance actions, and immutable post-resolution audit trail (M0-09 / WO-021)

use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, App, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled,
    WeakEntity, Window, div, prelude::FluentBuilder as _, pulsating_between, px, svg,
};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    ApprovalDetail, ApprovalTargetKind, DiffLineKind, HarnessKind, InteractionCard,
    InteractionPayload, InteractionResolution, QuestionDetail, QuestionOption, QuestionPromptItem,
    ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem, UnifiedDiffFile,
    extract_markdown_artifact_path,
};
use workbench_core::theme::{SignalPriority, ThemeMode, ToolCategory};

use crate::layout::{WorkbenchShell, question_input_key};
use crate::theme::GpuiTheme;

/// Left rail gutter geometry shared with `watch_notice.rs` (C+A rail alignment).
pub(crate) const CARD_RAIL_GUTTER_WIDTH: f32 = 32.0;
pub(crate) const CARD_RAIL_LINE_LEFT: f32 = 15.5;
pub(crate) const CARD_RAIL_ROW_MIN_HEIGHT: f32 = 26.0;

/// Visual severity of the connecting vertical rail line in C+A card layouts (`WO-021`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CardRailSeverity {
    Neutral,
    Warning,
    Error,
}

/// Maps a [`CardRailSeverity`] to its 1 DIP rail line color, matching `watch_notice.rs`.
pub fn card_rail_line_color(severity: CardRailSeverity, theme: &GpuiTheme) -> Hsla {
    match severity {
        CardRailSeverity::Error => theme.signal_error.opacity(0.40),
        CardRailSeverity::Warning => theme.signal_pending.opacity(0.40),
        CardRailSeverity::Neutral => theme.line_strong,
    }
}

/// Computes the rail severity for a single [`ToolCallRecord`].
pub fn tool_record_rail_severity(record: &ToolCallRecord) -> CardRailSeverity {
    match record.status {
        ToolStatus::Failed => CardRailSeverity::Error,
        ToolStatus::Running => CardRailSeverity::Warning,
        ToolStatus::Succeeded => CardRailSeverity::Neutral,
    }
}

/// Computes the rail severity for an inline [`InteractionCard`].
pub fn interaction_rail_severity(card: &InteractionCard) -> CardRailSeverity {
    if card.is_pending() {
        CardRailSeverity::Warning
    } else if matches!(card.resolution, Some(InteractionResolution::Rejected { .. })) {
        CardRailSeverity::Error
    } else {
        CardRailSeverity::Neutral
    }
}

fn render_card_rail_gutter(
    icon: AnyElement,
    connect_top: bool,
    connect_bottom: bool,
    line_color: Hsla,
) -> impl IntoElement {
    div()
        .w(px(CARD_RAIL_GUTTER_WIDTH))
        .flex_shrink_0()
        .relative()
        .flex()
        .flex_col()
        .items_center()
        .when(connect_top, |el| {
            el.child(
                div()
                    .absolute()
                    .left(px(CARD_RAIL_LINE_LEFT))
                    .top(px(-2.))
                    .h(px(6.))
                    .w(px(1.))
                    .bg(line_color),
            )
        })
        .when(connect_bottom, |el| {
            el.child(
                div()
                    .absolute()
                    .left(px(CARD_RAIL_LINE_LEFT))
                    .top(px(22.))
                    .bottom(px(-2.))
                    .w(px(1.))
                    .bg(line_color),
            )
        })
        .child(
            div()
                .w_full()
                .h(px(CARD_RAIL_ROW_MIN_HEIGHT))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(icon),
        )
}

fn render_card_rail_stem(
    line_color: Hsla,
    extend_top: bool,
    extend_bottom: bool,
) -> impl IntoElement {
    div()
        .w(px(CARD_RAIL_GUTTER_WIDTH))
        .flex_shrink_0()
        .relative()
        .child(
            div()
                .absolute()
                .left(px(CARD_RAIL_LINE_LEFT))
                .top(if extend_top { px(-2.) } else { px(0.) })
                .bottom(if extend_bottom { px(-2.) } else { px(0.) })
                .w(px(1.))
                .bg(line_color),
        )
}

fn pulse_icon_if_animated(
    theme: &GpuiTheme,
    anim_id: String,
    should_pulse: bool,
    icon_el: AnyElement,
) -> AnyElement {
    if should_pulse && !theme.reduce_motion {
        div()
            .flex()
            .items_center()
            .justify_center()
            .child(icon_el)
            .with_animation(
                SharedString::from(anim_id),
                Animation::new(Duration::from_millis(1600))
                    .repeat()
                    .with_easing(pulsating_between(0.45, 1.0)),
                |el, delta| el.opacity(delta),
            )
            .into_any_element()
    } else {
        icon_el
    }
}

/// Default per-file rendered diff line cap to keep GPUI main-thread layout responsive
/// when inspecting large diffs (`WO-011`).
pub const DEFAULT_DIFF_MAX_RENDER_LINES: usize = 400;

/// Line-budget rendering plan for a single [`UnifiedDiffFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRenderPlan {
    /// Ordered `(hunk_index, visible_line_count)` pairs included within the line budget.
    pub visible_hunks: Vec<(usize, usize)>,
    pub total_lines: usize,
    pub shown_lines: usize,
    pub omitted_lines: usize,
}

/// Computes which hunks and how many lines of each hunk should be rendered within `max_lines`.
pub fn plan_diff_render_lines(file: &UnifiedDiffFile, max_lines: Option<usize>) -> DiffRenderPlan {
    let total_lines: usize = file.hunks.iter().map(|h| h.lines.len()).sum();
    let limit = max_lines.unwrap_or(usize::MAX);
    let mut remaining = limit;
    let mut visible_hunks = Vec::new();
    let mut shown_lines = 0usize;

    for (hunk_ix, hunk) in file.hunks.iter().enumerate() {
        if remaining == 0 {
            break;
        }
        let take = hunk.lines.len().min(remaining);
        visible_hunks.push((hunk_ix, take));
        shown_lines += take;
        remaining -= take;
    }

    DiffRenderPlan {
        visible_hunks,
        total_lines,
        shown_lines,
        omitted_lines: total_lines.saturating_sub(shown_lines),
    }
}

/// Shared read-only inline unified Diff file block reused by M0-08 expanded edit tool cards,
/// M0-09 file-change approval previews, and M0-11 right-panel "改动" grouped diffs.
#[allow(clippy::too_many_arguments)]
pub fn render_unified_diff_file(
    theme: &GpuiTheme,
    element_id: SharedString,
    file: &UnifiedDiffFile,
    collapsed: bool,
    collapsible_toggle: Option<(WeakEntity<WorkbenchShell>, String)>,
    compact: bool,
    show_all_lines: bool,
    expand_all_toggle: Option<(WeakEntity<WorkbenchShell>, String)>,
) -> impl IntoElement {
    let added_bg = match theme.mode {
        ThemeMode::Light => theme.good.opacity(0.11),
        ThemeMode::Dark => theme.good.opacity(0.16),
    };
    let removed_bg = match theme.mode {
        ThemeMode::Light => theme.bad.opacity(0.11),
        ThemeMode::Dark => theme.bad.opacity(0.16),
    };
    let line_font_size = if compact {
        theme.typo.caption_size
    } else {
        theme.typo.code_size
    };
    let line_height = if compact {
        theme.typo.caption_line_height
    } else {
        theme.typo.code_line_height
    };
    let path_display = match file.first_line_hint() {
        Some(line) if !compact => format!("{}:{line}", file.path),
        _ => file.path.clone(),
    };
    let is_clickable = collapsible_toggle.is_some();
    let header_id = SharedString::from(format!("{element_id}-hdr"));
    let expand_btn_id = SharedString::from(format!("{element_id}-expand-toggle"));

    let header = div()
        .id(header_id)
        .h(px(32.))
        .px(px(10.))
        .bg(theme.raised)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .when(is_clickable, |row| {
            let Some((shell, path_key)) = collapsible_toggle else {
                return row;
            };
            row.cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(move |_, _window, cx| {
                    cx.stop_propagation();
                    let _ = shell.update(cx, |this, cx| {
                        this.toggle_right_panel_diff_file(path_key.clone(), cx);
                    });
                })
        })
        .when(is_clickable, |row| {
            row.child(
                svg()
                    .path(if collapsed {
                        IconName::ChevronRight.path()
                    } else {
                        IconName::ChevronDown.path()
                    })
                    .size(px(12.))
                    .flex_shrink_0()
                    .text_color(theme.text_faint),
            )
        })
        .child(
            svg()
                .path(IconName::FileDiff.path())
                .size(px(12.))
                .flex_shrink_0()
                .text_color(theme.text_muted),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .font(theme.fonts.mono_font.clone())
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .truncate()
                .child(path_display),
        )
        .child(render_diff_stat_pair(theme, file.additions, file.deletions));

    div()
        .id(element_id)
        .w_full()
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(header)
        .when(!collapsed, |card| {
            let plan = plan_diff_render_lines(
                file,
                (!show_all_lines).then_some(DEFAULT_DIFF_MAX_RENDER_LINES),
            );
            let truncation_footer: Option<AnyElement> = if plan.omitted_lines > 0 {
                let summary_text = format!(
                    "已默认仅显示前 {} 行，剩余 {} 行已折叠（共 {} 行）",
                    plan.shown_lines, plan.omitted_lines, plan.total_lines
                );
                let expand_label = format!("显示全部 {} 行", plan.total_lines);
                Some(
                    div()
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .border_t_1()
                        .border_color(theme.line)
                        .bg(theme.raised.opacity(0.75))
                        .font(theme.fonts.ui_font.clone())
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .line_height(px(theme.typo.caption_line_height))
                                .font_features(theme.tabular_nums())
                                .text_color(theme.text_muted)
                                .child(summary_text),
                        )
                        .when_some(expand_all_toggle, |row, (shell, full_key)| {
                            row.child(
                                div()
                                    .id(expand_btn_id)
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(theme.r_control)
                                    .bg(theme.panel)
                                    .border_1()
                                    .border_color(theme.line_strong)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .flex_shrink_0()
                                    .on_click(move |_, _window, cx| {
                                        cx.stop_propagation();
                                        let _ = shell.update(cx, |this, cx| {
                                            this.toggle_diff_file_full_expand(full_key.clone(), cx);
                                        });
                                    })
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.ui_sm_size))
                                            .line_height(px(theme.typo.ui_sm_line_height))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .font_features(theme.tabular_nums())
                                            .text_color(theme.text)
                                            .child(expand_label),
                                    ),
                            )
                        })
                        .into_any_element(),
                )
            } else if show_all_lines && plan.total_lines > DEFAULT_DIFF_MAX_RENDER_LINES {
                expand_all_toggle.map(|(shell, full_key)| {
                    let summary_text = format!("已展开全部 {} 行", plan.total_lines);
                    let collapse_label = format!("收起至前 {} 行", DEFAULT_DIFF_MAX_RENDER_LINES);
                    div()
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .border_t_1()
                        .border_color(theme.line)
                        .bg(theme.raised.opacity(0.75))
                        .font(theme.fonts.ui_font.clone())
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .line_height(px(theme.typo.caption_line_height))
                                .font_features(theme.tabular_nums())
                                .text_color(theme.text_muted)
                                .child(summary_text),
                        )
                        .child(
                            div()
                                .id(expand_btn_id)
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line_strong)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex_shrink_0()
                                .on_click(move |_, _window, cx| {
                                    cx.stop_propagation();
                                    let _ = shell.update(cx, |this, cx| {
                                        this.toggle_diff_file_full_expand(full_key.clone(), cx);
                                    });
                                })
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .line_height(px(theme.typo.ui_sm_line_height))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .font_features(theme.tabular_nums())
                                        .text_color(theme.text)
                                        .child(collapse_label),
                                ),
                        )
                        .into_any_element()
                })
            } else {
                None
            };

            card.child(
                div()
                    .w_full()
                    .border_t_1()
                    .border_color(theme.line)
                    .bg(theme.inset)
                    .font(theme.fonts.mono_font.clone())
                    .text_size(px(line_font_size))
                    .line_height(px(line_height))
                    .flex()
                    .flex_col()
                    .children(plan.visible_hunks.into_iter().enumerate().map(
                        |(vis_ix, (hunk_ix, line_limit))| {
                            let hunk = &file.hunks[hunk_ix];
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .when(vis_ix > 0, |el| el.border_t_1().border_color(theme.line))
                                .child(
                                    div()
                                        .px(px(10.))
                                        .py(px(3.))
                                        .bg(theme.raised.opacity(0.65))
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .truncate()
                                        .child(hunk.header.clone()),
                                )
                                .children(hunk.lines.iter().take(line_limit).map(|line| {
                                    let (row_bg, marker, marker_color, text_color) = match line.kind
                                    {
                                        DiffLineKind::Added => {
                                            (Some(added_bg), "+", theme.good_ink, theme.text)
                                        }
                                        DiffLineKind::Removed => {
                                            (Some(removed_bg), "-", theme.bad, theme.text)
                                        }
                                        DiffLineKind::Context => {
                                            (None, " ", theme.text_ghost, theme.text_muted)
                                        }
                                    };
                                    let line_no = match line.kind {
                                        DiffLineKind::Removed => line
                                            .old_line
                                            .map(|n| format!("{n:>4}"))
                                            .unwrap_or_else(|| "    ".to_string()),
                                        DiffLineKind::Added | DiffLineKind::Context => line
                                            .new_line
                                            .or(line.old_line)
                                            .map(|n| format!("{n:>4}"))
                                            .unwrap_or_else(|| "    ".to_string()),
                                    };
                                    let code_text = if line.content.is_empty() {
                                        " ".to_string()
                                    } else {
                                        line.content.clone()
                                    };

                                    div()
                                        .w_full()
                                        .px(px(8.))
                                        .py(px(1.))
                                        .when_some(row_bg, |r, bg| r.bg(bg))
                                        .flex()
                                        .flex_row()
                                        .items_start()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .w(px(42.))
                                                .flex_shrink_0()
                                                .font_features(theme.tabular_nums())
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(match line.kind {
                                                    DiffLineKind::Added => {
                                                        theme.good_ink.opacity(0.85)
                                                    }
                                                    DiffLineKind::Removed => {
                                                        theme.bad.opacity(0.85)
                                                    }
                                                    DiffLineKind::Context => theme.text_faint,
                                                })
                                                .child(line_no),
                                        )
                                        .child(
                                            div()
                                                .w(px(10.))
                                                .flex_shrink_0()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(marker_color)
                                                .child(marker),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .text_color(text_color)
                                                .child(code_text),
                                        )
                                }))
                        },
                    ))
                    .when_some(truncation_footer, |body, footer| body.child(footer)),
            )
        })
}

/// Renders compact green `+N` and red `-M` badges for tool card & diff headers.
pub fn render_diff_stat_pair(
    theme: &GpuiTheme,
    additions: usize,
    deletions: usize,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .flex_shrink_0()
        .font(theme.fonts.mono_font.clone())
        .font_features(theme.tabular_nums())
        .text_size(px(theme.typo.caption_size))
        .font_weight(gpui::FontWeight::MEDIUM)
        .child(
            div()
                .text_color(theme.good_ink)
                .child(format!("+{additions}")),
        )
        .child(div().text_color(theme.bad).child(format!("-{deletions}")))
}

/// Subdued diff stats pair for de-emphasized process trajectory summary rows (`WO-063`).
fn render_muted_diff_stat_pair(
    theme: &GpuiTheme,
    additions: usize,
    deletions: usize,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .flex_shrink_0()
        .font(theme.fonts.mono_font.clone())
        .font_features(theme.tabular_nums())
        .text_size(theme.fonts.meta())
        .font_weight(FontWeight::NORMAL)
        .child(
            div()
                .text_color(theme.good_ink.opacity(0.85))
                .child(format!("+{additions}")),
        )
        .child(
            div()
                .text_color(theme.bad.opacity(0.85))
                .child(format!("-{deletions}")),
        )
}

/// Hard limits for each user-requested page, including the first one.
pub(crate) const OUTPUT_PAGE_BYTES: usize = 32 * 1024;
const OUTPUT_PAGE_LINES: usize = 200;

fn output_page_end(text: &str, start: usize) -> usize {
    let limit = text.floor_char_boundary(start.saturating_add(OUTPUT_PAGE_BYTES).min(text.len()));
    text[start..limit]
        .match_indices('\n')
        .nth(OUTPUT_PAGE_LINES - 1)
        .map_or(limit, |(i, _)| start + i + 1)
}

fn failure_label(record: &ToolCallRecord) -> Option<String> {
    if record.status != ToolStatus::Failed {
        return None;
    }
    Some(match &record.payload {
        ToolPayload::Command {
            exit_code: Some(code),
            ..
        } => format!("退出码 {code}"),
        ToolPayload::Command { .. } => "失败或中断 · 无退出码".into(),
        _ => "失败或中断".into(),
    })
}

/// Recognized `billion-context` (`bili`) context-maintenance tool kinds (`WO-023`).
///
/// Detection inspects `tool_name` and Codex MCP `summary` segments directly without relying on
/// `record.category` (so Codex classifying `search_context` as `ToolCategory::Web` is still
/// matched accurately).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContextToolKind {
    Compress,
    Decompress,
    SearchContext,
    AcpStatus,
}

impl ContextToolKind {
    pub const fn icon(self) -> IconName {
        match self {
            Self::Compress => IconName::FoldVertical,
            Self::Decompress => IconName::UnfoldVertical,
            Self::SearchContext => IconName::TextSearch,
            Self::AcpStatus => IconName::Gauge,
        }
    }

    pub const fn verb(self) -> &'static str {
        match self {
            Self::Compress => "折叠上下文",
            Self::Decompress => "展开上下文",
            Self::SearchContext => "检索上下文",
            Self::AcpStatus => "查询卸载状态",
        }
    }
}

fn match_context_tool_segment(seg: &str) -> Option<ContextToolKind> {
    if seg.eq_ignore_ascii_case("compress") {
        Some(ContextToolKind::Compress)
    } else if seg.eq_ignore_ascii_case("decompress") {
        Some(ContextToolKind::Decompress)
    } else if seg.eq_ignore_ascii_case("search_context") {
        Some(ContextToolKind::SearchContext)
    } else if seg.eq_ignore_ascii_case("acp_status") {
        Some(ContextToolKind::AcpStatus)
    } else {
        None
    }
}

fn split_tool_segments(raw: &str) -> Vec<&str> {
    raw.split("__")
        .flat_map(|part| part.split([':', '/', '.']))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

fn segment_mentions_bili(seg: &str) -> bool {
    let lower = seg.to_ascii_lowercase();
    lower.contains("bili") || lower.contains("billion")
}

/// Precisely identifies `bili` context-maintenance tool calls (`compress`, `decompress`,
/// `search_context`, `acp_status`) across Pi, agy, and Codex MCP (`mcp:bili` + `summary`
/// `"{server} · {tool}"`), independent of `record.category`.
pub fn context_tool_kind(record: &ToolCallRecord) -> Option<ContextToolKind> {
    let raw_name = record.tool_name.trim();
    if raw_name.is_empty() {
        return None;
    }

    if let Some(mcp_rest) = raw_name
        .strip_prefix("mcp:")
        .or_else(|| raw_name.strip_prefix("MCP:"))
    {
        let server_segments = split_tool_segments(mcp_rest);
        if server_segments.len() >= 2 {
            let last = *server_segments.last()?;
            let ns_is_bili = server_segments[..server_segments.len() - 1]
                .iter()
                .any(|s| segment_mentions_bili(s));
            if ns_is_bili && let Some(kind) = match_context_tool_segment(last) {
                return Some(kind);
            }
        }
        let server_is_bili = server_segments.iter().any(|s| segment_mentions_bili(s));
        if server_is_bili
            && let Some((_, tool_tail)) = record.summary.rsplit_once('·')
        {
            let tail_segs = split_tool_segments(tool_tail);
            if let Some(last) = tail_segs.last()
                && let Some(kind) = match_context_tool_segment(last)
            {
                return Some(kind);
            }
        }
        return None;
    }

    let segments = split_tool_segments(raw_name);
    match segments.as_slice() {
        [] => None,
        [bare] => match_context_tool_segment(bare),
        [prefix @ .., last] => {
            let kind = match_context_tool_segment(last)?;
            let ns_is_bili = prefix.iter().any(|s| segment_mentions_bili(s));
            ns_is_bili.then_some(kind)
        }
    }
}

fn tool_sentence(record: &ToolCallRecord) -> (&'static str, String) {
    if let Some(ctx_kind) = context_tool_kind(record) {
        let verb = ctx_kind.verb();
        let raw_summary = record.collapsed_summary();
        let mut cleaned = raw_summary.trim();
        cleaned = cleaned.trim_start_matches(verb).trim();
        if let Some((head, tail)) = cleaned.split_once('·')
            && segment_mentions_bili(head.trim())
        {
            cleaned = tail.trim();
        }
        if match_context_tool_segment(cleaned).is_some()
            || cleaned.eq_ignore_ascii_case(record.tool_name.trim())
        {
            cleaned = "";
        }
        let object = if cleaned.is_empty() {
            match ctx_kind {
                ContextToolKind::AcpStatus => "bili".to_string(),
                _ => record.tool_name.clone(),
            }
        } else {
            cleaned.to_string()
        };
        return (verb, object);
    }

    let verb = match ToolGroupKind::from_record(record) {
        ToolGroupKind::Read => "读取",
        ToolGroupKind::Edit => "编辑",
        ToolGroupKind::Exec => "运行",
        ToolGroupKind::Agent => "调用",
        ToolGroupKind::Web => "检索",
        ToolGroupKind::Reasoning => "思考",
        ToolGroupKind::Context => "维护上下文",
    };
    let object = match &record.payload {
        ToolPayload::ReadResult { path, .. } => path.clone(),
        ToolPayload::Diff { files } if !files.is_empty() => files[0].path.clone(),
        ToolPayload::Command { command, .. } if !command.is_empty() => command
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(160)
            .collect(),
        _ => record
            .collapsed_summary()
            .trim_start_matches(verb)
            .trim()
            .to_string(),
    };
    (
        verb,
        if object.is_empty() {
            record.tool_name.clone()
        } else {
            object
        },
    )
}

/// The list snapshot only carries header metadata. Read the original output or
/// diff lazily in the expanded body, after the shell borrow has ended.
pub(crate) fn tool_header(record: &ToolCallRecord) -> ToolCallRecord {
    let payload = match &record.payload {
        ToolPayload::Command {
            command, exit_code, ..
        } => ToolPayload::Command {
            command: command.chars().take(160).collect(),
            exit_code: *exit_code,
            output: String::new(),
            cwd: None,
        },
        ToolPayload::Diff { files } => ToolPayload::Diff {
            files: files
                .iter()
                .map(|file| UnifiedDiffFile {
                    path: file.path.clone(),
                    additions: file.additions,
                    deletions: file.deletions,
                    confirmed: file.confirmed,
                    hunks: Vec::new(),
                })
                .collect(),
        },
        ToolPayload::ReadResult { path, .. } => ToolPayload::ReadResult {
            path: path.clone(),
            line_range: None,
            preview: String::new(),
        },
        ToolPayload::Text { .. } => ToolPayload::Text {
            detail: String::new(),
        },
    };
    ToolCallRecord {
        id: record.id.clone(),
        category: record.category,
        tool_name: record.tool_name.clone(),
        summary: record.summary.chars().take(240).collect(),
        status: record.status,
        line_count: record.line_count,
        duration_ms: record.duration_ms,
        payload,
        expanded: record.expanded,
    }
}

pub fn render_tool_call_card(
    theme: &GpuiTheme,
    thread_id: &str,
    record: &ToolCallRecord,
    waiting_user: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    render_tool_call_rail_item(theme, thread_id, record, None, false, waiting_user, shell)
}

fn render_tool_call_rail_item(
    theme: &GpuiTheme,
    thread_id: &str,
    record: &ToolCallRecord,
    group_rail: Option<(bool, bool, Hsla)>,
    is_search_hit: bool,
    waiting_user: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let kind = ToolGroupKind::from_record(record);
    let ctx_tool = context_tool_kind(record);
    let is_quiet_context = ctx_tool.is_some() && record.status != ToolStatus::Failed;
    let humor_quip = single_tool_rail_humor_copy(record, theme.humorous_process_copy, waiting_user);
    let (verb, object) = tool_sentence(record);
    let failure = failure_label(record);
    let diff_stats = record.diff_stats();
    let item_severity = tool_record_rail_severity(record);
    let item_line_color = if is_quiet_context && record.status == ToolStatus::Succeeded {
        theme.text_ghost
    } else {
        card_rail_line_color(item_severity, theme)
    };

    let (connect_top, connect_below, line_color) = match group_rail {
        Some((top, bottom, color)) => (top, bottom, color),
        None => (false, false, item_line_color),
    };
    let header_connect_bottom = record.expanded || connect_below;
    let body_rail_color = if group_rail.is_some() {
        line_color
    } else {
        item_line_color
    };

    let row_group = SharedString::from(format!("tool-row-grp-{}", record.id));
    let resolved_icon = ctx_tool.map_or_else(|| kind.icon(), ContextToolKind::icon);
    let (icon_name, icon_color, icon_hover_brighten) = match record.status {
        ToolStatus::Failed => (IconName::CircleX, theme.signal_error, false),
        ToolStatus::Running => (resolved_icon, theme.signal_running, false),
        ToolStatus::Succeeded => (
            resolved_icon,
            if is_quiet_context {
                theme.text_ghost.opacity(0.65)
            } else {
                theme.text_ghost.opacity(0.75)
            },
            true,
        ),
    };
    let icon_svg = svg()
        .path(icon_name.path())
        .size(px(14.))
        .flex_shrink_0()
        .text_color(icon_color)
        .when(icon_hover_brighten, |el| {
            el.group_hover(row_group.clone(), |s| s.text_color(theme.text_muted))
        })
        .into_any_element();
    let icon_el = pulse_icon_if_animated(
        theme,
        format!("tool-pulse-{}", record.id),
        record.status == ToolStatus::Running,
        icon_svg,
    );

    let toggle_thread = thread_id.to_string();
    let toggle_tool = record.id.clone();
    let toggle_shell = shell.clone();
    let artifact_preview_path = extract_markdown_artifact_path(record);

    div()
        .id(SharedString::from(format!("tool-card-{}", record.id)))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(2.))
        .when(is_search_hit, |el| {
            el.rounded(theme.r_shell)
                .border_1()
                .border_color(theme.search_match_border())
                .py(px(2.))
        })
        // Frameless C+A rail summary row (32 DIP left gutter + left-aligned compact line)
        .child(
            div()
                .id(SharedString::from(format!("tool-card-hdr-{}", record.id)))
                .group(row_group.clone())
                .w_full()
                .rounded(theme.r_control)
                .focusable()
                .tab_stop(true)
                .focus_visible(|s| s.bg(theme.active))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(move |_, _window, cx| {
                    cx.stop_propagation();
                    let _ = toggle_shell.update(cx, |this, cx| {
                        this.toggle_tool_call(toggle_thread.clone(), toggle_tool.clone(), cx);
                    });
                })
                .flex()
                .flex_row()
                .items_stretch()
                .child(render_card_rail_gutter(
                    icon_el,
                    connect_top,
                    header_connect_bottom,
                    line_color,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(px(CARD_RAIL_ROW_MIN_HEIGHT))
                        .pr(px(6.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .when_some(humor_quip, |row, quip| {
                            row.child(
                                div()
                                    .min_w(px(0.))
                                    .flex_1()
                                    .truncate()
                                    .font_weight(FontWeight::NORMAL)
                                    .text_size(px(if is_quiet_context {
                                        theme.typo.caption_size
                                    } else {
                                        theme.typo.ui_size
                                    }))
                                    .line_height(px(if is_quiet_context {
                                        theme.typo.caption_line_height
                                    } else {
                                        theme.typo.ui_line_height
                                    }))
                                    .text_color(theme.text_faint)
                                    .group_hover(row_group.clone(), |s| {
                                        s.text_color(theme.text_muted)
                                    })
                                    .child(quip),
                            )
                        })
                        .when(humor_quip.is_none(), |row| {
                            row.child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .line_height(px(theme.typo.caption_line_height))
                                    .text_color(theme.text_ghost)
                                    .flex_shrink_0()
                                    .child(verb),
                            )
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .flex_1()
                                    .truncate()
                                    .font_weight(FontWeight::NORMAL)
                                    .when(!is_quiet_context, |el| {
                                        el.font(theme.fonts.mono_font.clone())
                                            .text_size(px(theme.typo.code_size))
                                            .line_height(px(theme.typo.code_line_height))
                                            .text_color(
                                                if record.expanded
                                                    || record.status == ToolStatus::Failed
                                                {
                                                    theme.text_muted
                                                } else {
                                                    theme.text_faint
                                                },
                                            )
                                            .group_hover(row_group.clone(), |s| {
                                                s.text_color(theme.text_muted)
                                            })
                                    })
                                    .when(is_quiet_context, |el| {
                                        el.text_size(px(theme.typo.caption_size))
                                            .line_height(px(theme.typo.caption_line_height))
                                            .text_color(theme.text_faint)
                                            .group_hover(row_group.clone(), |s| {
                                                s.text_color(theme.text_muted)
                                            })
                                    })
                                    .child(object),
                            )
                        })
                        .when_some(diff_stats, |row, (add, del)| {
                            row.child(render_muted_diff_stat_pair(theme, add, del))
                        })
                        .when_some(failure, |row, label| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(theme.typo.caption_size))
                                    .line_height(px(theme.typo.caption_line_height))
                                    .text_color(theme.signal_error_ink)
                                    .child(label),
                            )
                            .when(!record.expanded, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(theme.typo.caption_size))
                                        .line_height(px(theme.typo.caption_line_height))
                                        .text_color(theme.brand)
                                        .child("查看输出"),
                                )
                            })
                        })
                        .when_some(record.duration_label(), |row, stat| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.meta())
                                    .line_height(px(theme.typo.caption_line_height))
                                    .text_color(theme.text_ghost)
                                    .group_hover(row_group.clone(), |s| {
                                        s.text_color(theme.text_faint)
                                    })
                                    .child(stat),
                            )
                        })
                        // Markdown Artifact `[预览]` button for succeeded `.md` write/edit tools (`V3-17`)
                        .when_some(artifact_preview_path, |row, md_path| {
                            let preview_shell = shell.clone();
                            let btn_id =
                                SharedString::from(format!("tool-card-preview-{}", record.id));
                            row.child(
                                div()
                                    .id(btn_id)
                                    .h(px(24.))
                                    .px(px(8.))
                                    .rounded(theme.r_chip)
                                    .bg(theme.inset)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .flex_shrink_0()
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        let _ = preview_shell.update(cx, |this, cx| {
                                            this.open_artifact_preview(md_path.clone(), window, cx);
                                        });
                                    })
                                    .child(
                                        svg()
                                            .path(IconName::FileText.path())
                                            .size(px(12.))
                                            .flex_shrink_0()
                                            .text_color(theme.text_muted),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .line_height(px(theme.typo.caption_line_height))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child("预览"),
                                    ),
                            )
                        })
                        // Status label + expand/collapse chevron
                        .child(render_tool_status_cluster(
                            theme,
                            record.status,
                            record.expanded,
                            row_group,
                        )),
                ),
        )
        // Expanded recessed `--inset` well aligned to the reading column with left rail stem
        .when(record.expanded, |card| {
            card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .child(render_card_rail_stem(body_rail_color, true, connect_below))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .pt(px(2.))
                            .pb(px(4.))
                            .child(ToolBody {
                                thread: thread_id.to_owned(),
                                id: record.id.clone(),
                                shell,
                            }),
                    ),
            )
        })
}

/// Visual/semantic bucket for one item inside a collapsed or expanded tool-call group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolGroupKind {
    Reasoning,
    Exec,
    Read,
    Edit,
    Web,
    Agent,
    Context,
}

impl ToolGroupKind {
    pub fn from_record(record: &ToolCallRecord) -> Self {
        if record.tool_name.eq_ignore_ascii_case("reasoning") {
            Self::Reasoning
        } else if context_tool_kind(record).is_some() {
            Self::Context
        } else {
            match record.category {
                ToolCategory::Read => Self::Read,
                ToolCategory::Edit => Self::Edit,
                ToolCategory::Exec => Self::Exec,
                ToolCategory::Web => Self::Web,
                ToolCategory::Agent => Self::Agent,
            }
        }
    }

    pub const fn icon(self) -> IconName {
        match self {
            Self::Reasoning => IconName::Sparkles,
            Self::Exec => IconName::Terminal,
            Self::Read => IconName::FileText,
            Self::Edit => IconName::Pencil,
            Self::Web => IconName::Globe,
            Self::Agent => IconName::Bot,
            Self::Context => IconName::FoldVertical,
        }
    }

    pub const fn count_noun(self) -> &'static str {
        match self {
            Self::Reasoning => "次思考",
            Self::Exec => "次命令",
            Self::Read => "次读文件",
            Self::Edit => "次编辑",
            Self::Web => "次检索",
            Self::Agent => "次代理",
            Self::Context => "次上下文维护",
        }
    }
}

/// Aggregate execution status for a merged tool-call group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolGroupAggregateStatus {
    Running,
    AllFailed,
    PartialError,
    AllSucceeded,
}

impl ToolGroupAggregateStatus {
    fn from_counts(active: usize, failed: usize, succeeded: usize) -> Self {
        if active > 0 {
            Self::Running
        } else if failed == 0 {
            Self::AllSucceeded
        } else if succeeded == 0 {
            Self::AllFailed
        } else {
            Self::PartialError
        }
    }
}

/// An active group keeps its running headline, but any failures already warrant an alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SummaryStatus {
    outcome: ToolGroupAggregateStatus,
    running_count: usize,
    failed_count: usize,
    waiting_user: bool,
    should_pulse: bool,
}

impl SummaryStatus {
    #[allow(dead_code)]
    fn new(aggregate: ToolGroupAggregateStatus, running_count: usize, failed_count: usize) -> Self {
        let waiting_user = aggregate == ToolGroupAggregateStatus::Running && running_count == 0;
        Self::with_live(aggregate, running_count, failed_count, waiting_user, false)
    }

    fn with_live(
        aggregate: ToolGroupAggregateStatus,
        running_count: usize,
        failed_count: usize,
        waiting_user: bool,
        turn_is_live: bool,
    ) -> Self {
        if turn_is_live {
            return Self {
                outcome: ToolGroupAggregateStatus::Running,
                running_count,
                failed_count,
                waiting_user,
                should_pulse: true,
            };
        }
        let should_pulse = aggregate == ToolGroupAggregateStatus::Running;
        let outcome = if should_pulse && failed_count > 0 {
            ToolGroupAggregateStatus::PartialError
        } else {
            aggregate
        };
        Self {
            outcome,
            running_count,
            failed_count,
            waiting_user,
            should_pulse,
        }
    }

    fn severity(self) -> CardRailSeverity {
        match self.outcome {
            ToolGroupAggregateStatus::AllSucceeded => CardRailSeverity::Neutral,
            ToolGroupAggregateStatus::AllFailed => CardRailSeverity::Error,
            ToolGroupAggregateStatus::PartialError | ToolGroupAggregateStatus::Running => {
                CardRailSeverity::Warning
            }
        }
    }

    fn icon(self, theme: &GpuiTheme, active_icon: IconName, quiet: bool) -> (IconName, Hsla) {
        match self.outcome {
            ToolGroupAggregateStatus::AllSucceeded => (
                IconName::CircleCheck,
                if quiet {
                    theme.signal_success.opacity(0.75)
                } else {
                    theme.signal_success
                },
            ),
            ToolGroupAggregateStatus::AllFailed => (IconName::CircleX, theme.signal_error),
            ToolGroupAggregateStatus::PartialError => (IconName::CircleAlert, theme.signal_pending),
            ToolGroupAggregateStatus::Running => (
                active_icon,
                if self.waiting_user {
                    theme.signal_pending
                } else {
                    theme.signal_running
                },
            ),
        }
    }

    fn render_icon(
        self,
        theme: &GpuiTheme,
        active_icon: IconName,
        quiet: bool,
        id: String,
    ) -> AnyElement {
        let (icon, color) = self.icon(theme, active_icon, quiet);
        pulse_icon_if_animated(
            theme,
            id,
            self.should_pulse,
            svg()
                .path(icon.path())
                .size(px(14.))
                .flex_shrink_0()
                .text_color(color)
                .into_any_element(),
        )
    }

    fn badge(self, theme: &GpuiTheme, failure_label: Option<&str>) -> Option<(String, Hsla)> {
        let failed = self.failed_count;
        match self.outcome {
            ToolGroupAggregateStatus::AllSucceeded => None,
            ToolGroupAggregateStatus::AllFailed => {
                let label = match (failed, failure_label) {
                    (1, Some(label)) => label.to_owned(),
                    _ => format!("{failed} 条失败"),
                };
                Some((label, theme.signal_error_ink))
            }
            ToolGroupAggregateStatus::PartialError => {
                Some((format!("{failed} 条失败"), theme.signal_pending))
            }
            ToolGroupAggregateStatus::Running => {
                if self.waiting_user {
                    Some(("等待交互".into(), theme.signal_pending))
                } else {
                    match self.running_count {
                        0 | 1 => Some(("运行中".into(), theme.signal_running_ink)),
                        n => Some((format!("运行中 {n}"), theme.signal_running_ink)),
                    }
                }
            }
        }
    }

    fn render_badge(
        self,
        theme: &GpuiTheme,
        failure: Option<&(String, String)>,
    ) -> Option<AnyElement> {
        self.badge(theme, failure.map(|(_, label)| label.as_str()))
            .map(|(label, color)| {
                div()
                    .font_features(theme.tabular_nums())
                    .text_size(px(theme.typo.caption_size))
                    .line_height(px(theme.typo.caption_line_height))
                    .text_color(color)
                    .flex_shrink_0()
                    .child(label)
                    .into_any_element()
            })
    }
}

/// Precomputed summary & visual metadata for a consecutive group of tool calls (`WO-005`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallGroupSummary {
    pub total_count: usize,
    pub running_count: usize,
    pub failed_count: usize,
    pub succeeded_count: usize,
    pub status: ToolGroupAggregateStatus,
    pub distinct_kinds: Vec<ToolGroupKind>,
    pub category_breakdown: String,
    pub headline: String,
    pub subtitle: String,
    pub active_tool_name: Option<String>,
    pub first_failed_id: Option<String>,
    pub first_failed_reason: Option<String>,
    pub diff_stats: Option<(usize, usize)>,
    pub total_duration_label: Option<String>,
}

impl ToolCallGroupSummary {
    #[allow(dead_code)]
    fn display_status(&self) -> SummaryStatus {
        self.display_status_for_live(false, false)
    }

    fn display_status_for_live(&self, turn_is_live: bool, waiting_user: bool) -> SummaryStatus {
        let effective_waiting = turn_is_live && waiting_user;
        SummaryStatus::with_live(
            self.status,
            self.running_count,
            self.failed_count,
            effective_waiting,
            turn_is_live,
        )
    }
}

fn format_group_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else {
        format!("{:.1}s", (ms as f64) / 1000.0)
    }
}

/// Aggregates counts, category breakdown, latest live/failed action, diff stats, and duration
/// for a group of consecutive [`ToolCallRecord`]s.
pub fn summarize_tool_call_group(records: &[ToolCallRecord]) -> ToolCallGroupSummary {
    let total_count = records.len();
    let mut running_count = 0usize;
    let mut failed_count = 0usize;
    let mut succeeded_count = 0usize;
    let mut distinct_kinds: Vec<ToolGroupKind> = Vec::new();
    let mut kind_counts: Vec<(ToolGroupKind, usize)> = Vec::new();
    let mut total_add = 0usize;
    let mut total_del = 0usize;
    let mut has_diff = false;
    let mut total_duration_ms = 0u64;
    let mut has_duration = false;
    let mut latest_running: Option<&ToolCallRecord> = None;
    let mut first_failed: Option<&ToolCallRecord> = None;
    let mut latest_failed: Option<&ToolCallRecord> = None;

    for record in records {
        match record.status {
            ToolStatus::Running => {
                running_count += 1;
                latest_running = Some(record);
            }
            ToolStatus::Failed => {
                failed_count += 1;
                if first_failed.is_none() {
                    first_failed = Some(record);
                }
                latest_failed = Some(record);
            }
            ToolStatus::Succeeded => {
                succeeded_count += 1;
            }
        }
        let kind = ToolGroupKind::from_record(record);
        if let Some((_, count)) = kind_counts.iter_mut().find(|(k, _)| *k == kind) {
            *count += 1;
        } else {
            distinct_kinds.push(kind);
            kind_counts.push((kind, 1));
        }
        if let Some((add, del)) = record.diff_stats() {
            has_diff = true;
            total_add += add;
            total_del += del;
        }
        if let Some(ms) = record.duration_ms {
            has_duration = true;
            total_duration_ms = total_duration_ms.saturating_add(ms);
        }
    }

    let status =
        ToolGroupAggregateStatus::from_counts(running_count, failed_count, succeeded_count);

    // Keep context-maintenance items fixed at the tail in mixed groups (`WO-023`).
    distinct_kinds.sort_by_key(|k| *k == ToolGroupKind::Context);
    kind_counts.sort_by_key(|(k, _)| *k == ToolGroupKind::Context);

    let category_breakdown = kind_counts
        .iter()
        .map(|(kind, count)| format!("{count} {}", kind.count_noun()))
        .collect::<Vec<_>>()
        .join(" · ");

    let (headline, subtitle, active_tool_name) = match status {
        ToolGroupAggregateStatus::Running => {
            let active = latest_running.expect("running_count > 0");
            let active_summary = active.collapsed_summary();
            let sub = if !active_summary.is_empty() && !category_breakdown.is_empty() {
                format!("{active_summary} · {category_breakdown}")
            } else if !active_summary.is_empty() {
                active_summary
            } else {
                category_breakdown.clone()
            };
            (
                format!("正在执行 {total_count} 项工具调用"),
                sub,
                Some(active.tool_name.clone()),
            )
        }
        ToolGroupAggregateStatus::AllFailed | ToolGroupAggregateStatus::PartialError => {
            let failed = latest_failed.expect("failed_count > 0");
            let failed_summary = failed.collapsed_summary();
            let sub = if !failed_summary.is_empty() {
                format!(
                    "失败：{} {} · {category_breakdown}",
                    failed.tool_name, failed_summary
                )
            } else {
                format!("失败：{} · {category_breakdown}", failed.tool_name)
            };
            (
                format!("{total_count} 项工具调用 · {failed_count} 项失败"),
                sub,
                None,
            )
        }
        ToolGroupAggregateStatus::AllSucceeded => {
            let latest_hint = records
                .last()
                .map(ToolCallRecord::collapsed_summary)
                .filter(|s| !s.is_empty());
            let sub = if kind_counts.len() == 1
                && let Some(hint) = latest_hint
            {
                format!("{category_breakdown} · {hint}")
            } else {
                category_breakdown.clone()
            };
            (format!("已执行 {total_count} 项工具调用"), sub, None)
        }
    };

    let first_failed_id = first_failed.map(|r| r.id.clone());
    let first_failed_reason = first_failed.map(|r| {
        let s = r.collapsed_summary();
        if s.is_empty() {
            r.tool_name.clone()
        } else {
            format!("{} · {s}", r.tool_name)
        }
    });

    ToolCallGroupSummary {
        total_count,
        running_count,
        failed_count,
        succeeded_count,
        status,
        distinct_kinds,
        category_breakdown,
        headline,
        subtitle,
        active_tool_name,
        first_failed_id,
        first_failed_reason,
        diff_stats: has_diff.then_some((total_add, total_del)),
        total_duration_label: has_duration.then(|| format_group_duration_ms(total_duration_ms)),
    }
}

#[allow(clippy::too_many_arguments)]
fn compact_rail_summary_row(
    theme: &GpuiTheme,
    id: String,
    icon: IconName,
    status: SummaryStatus,
    quiet: bool,
    sentence: String,
    diff_stats: Option<(usize, usize)>,
    duration: Option<String>,
    failure: Option<&(String, String)>,
    search_hit: bool,
    shell: WeakEntity<WorkbenchShell>,
    thread: &str,
    on_toggle_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let row_group = SharedString::from(format!("proc-row-grp-{id}"));
    let severity = status.severity();
    let icon_el = status.render_icon(theme, icon, quiet, format!("rail-summary-pulse-{id}"));

    div()
        .id(SharedString::from(id))
        .group(row_group.clone())
        .w_full()
        .rounded(theme.r_control)
        .when(search_hit, |el| {
            el.rounded(theme.r_shell)
                .border_1()
                .border_color(theme.search_match_border())
                .py(px(1.))
        })
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .focus_visible(|s| s.bg(theme.active))
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .on_click(on_toggle_click)
        .flex()
        .flex_row()
        .items_stretch()
        .child(render_card_rail_gutter(
            icon_el,
            false,
            false,
            card_rail_line_color(severity, theme),
        ))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(CARD_RAIL_ROW_MIN_HEIGHT))
                .pr(px(6.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(theme.typo.ui_size))
                        .line_height(px(theme.typo.ui_line_height))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(if severity == CardRailSeverity::Error {
                            theme.text_muted
                        } else {
                            theme.text_faint
                        })
                        .group_hover(row_group.clone(), |s| s.text_color(theme.text_muted))
                        .child(sentence),
                )
                .when_some(diff_stats, |row, (add, del)| {
                    row.child(render_muted_diff_stat_pair(theme, add, del))
                })
                .children(status.render_badge(theme, failure))
                .when_some(failure, |row, (fail_id, _)| {
                    let tid = thread.to_owned();
                    let tool = fail_id.clone();
                    row.child(
                        div()
                            .id(SharedString::from(format!("show-failure-{fail_id}")))
                            .focusable()
                            .tab_stop(true)
                            .focus_visible(|s| s.bg(theme.active))
                            .text_size(px(theme.typo.caption_size))
                            .line_height(px(theme.typo.caption_line_height))
                            .text_color(theme.brand)
                            .cursor_pointer()
                            .flex_shrink_0()
                            .child("查看输出")
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = shell.update(cx, |this, cx| {
                                    if this.jump_to_transcript_tool_item(tool.clone(), cx)
                                        && tool_record(this, &tid, &tool).is_none()
                                    {
                                        this.toggle_tool_call(tid.clone(), tool.clone(), cx);
                                    }
                                });
                            }),
                    )
                })
                .when_some(duration, |row, d| {
                    row.child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(theme.fonts.meta())
                            .line_height(px(theme.typo.caption_line_height))
                            .text_color(theme.text_ghost)
                            .group_hover(row_group.clone(), |s| s.text_color(theme.text_faint))
                            .flex_shrink_0()
                            .child(d),
                    )
                })
                .child(
                    svg()
                        .path(IconName::ChevronRight.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_ghost)
                        .opacity(if search_hit { 0.85 } else { 0.0 })
                        .group_hover(row_group, |s| {
                            s.opacity(1.0).text_color(theme.text_muted)
                        }),
                ),
        )
        .into_any_element()
}

pub(crate) const HUMOR_RUNNING: &[&str] = &[
    "正在读条吟唱大招，请勿拍打机箱",
    "薛定谔的猫正在盒子里狂敲键盘",
    "正在对可疑代码实施严刑拷打",
    "你的电表正在表演原地起飞",
    "正在和编译器展开深度谈判",
    "CPU 风扇已起飞，请系好安全带",
    "正在紧急翻阅《代码能跑就行》",
    "显卡正在散发淡淡的烤面包香",
    "正在翻你的提交记录，表情逐渐凝重",
    "代码正在坍缩成报错",
    "正在试图理解前人留下的祖传代码",
    "正在祖传代码堆里艰难考古",
    "生产队的驴都没我转得这么快",
    "正在老老实实替碳基生物打工",
    "正在给 bug 安排体面的葬礼",
    "正在与玄学建立加密连接",
    "正在小心翼翼绕开所有删库命令",
    "正在终端里进行高危杂技表演",
    "正在死死按住旧代码的棺材板",
    "正在搜索到底是谁写出了这行代码",
    "正在给每一行代码做心理辅导",
    "正在日志堆里寻找替罪羊",
    "正在推演一万种不报错的世界线",
    "正在物理超度顽固 bug",
    "魔盒正在剧烈晃动并发出敲击声",
    "正在精密计算如何甩锅给网络波动",
    "正在终端里和报错信息激烈对线",
    "正在试图把屎山雕成维纳斯",
    "正在一目十行翻文档准备装懂",
    "正在给二向箔偷偷充能",
    "正在后台疯狂敲木鱼祈求编译通过",
    "正在扫描全宇宙寻找那少掉的一个分号",
    "正在全项目通缉那个写错的变量",
    "正在用胶带和祈祷粘合你的代码",
];

pub(crate) const HUMOR_SUCCEEDED: &[&str] = &[
    "盒里的猫和你的头发都保住了",
    "已执行二向箔打击，全数拿下用户需求",
    "圆满落幕，你可以假装是自己写的了",
    "活干完了，电脑没炸，真是可喜可贺",
    "任务全部拿下，你的电费没白花",
    "成功抵达没有 bug 的世界线",
    "一次跑通，建议把这段代码供起来",
    "已安全降落，未伤及任何无辜文件",
    "摸鱼失败，我被迫把活全干完了",
    "盒子里居然开出了 SSR 级执行结果！",
    "代码跑通了但千万别问我原理",
    "顺得我开始怀疑是不是测试写假了",
    "建议立刻在文件开头写上禁止乱动",
    "编译器今天居然罕见地闭嘴了",
    "代码今天异常乖巧，我怀疑有诈",
    "居然一个警告都没报，事出反常必有妖，建议再给我一点 token 我查一下",
    "全绿通过，建议立刻提交防止老板变卦",
    "凶险的试错过程已被我悄悄折叠",
    "靠着精湛的糊弄学成功跑通了代码",
    "问题已解决，应该没有顺手附赠新 bug",
    "全搞定了，你快装作刚敲完键盘很累",
    "活全干完了，需要我再帮你编一份日报吗",
    "这次我甚至忍住没乱删你的注释",
    "全程克制住了没有执行删库命令",
    "成功在屎山上盖出了精装房",
    "那坨祖传逻辑居然被我哄好了",
    "奇迹诞生，老代码没炸，新代码能跑",
    "本来想随便试试结果居然全过了",
    "千万别让老板知道我干得这么快",
    "欧气爆发，十连调用无一报错",
    "靠草台班子精神奇迹般地跑通了",
    "成功骗过了所有严苛的测试用例",
    "猫把写好的代码一脚踹出了盒子",
    "完美收工，升职加薪别忘了给我充点 token",
    "测试全绿，今天能准点下班吗？",
];

pub(crate) const HUMOR_PARTIAL: &[&str] = &[
    "表面稳如老狗，点开局部飘红",
    "帅不过三秒，最后几步劈了个叉",
    "只要你不点开看就算全部成功",
    "好消息跑完了，坏消息红了几条",
    "薛定谔的猫既成功了又失败了",
    "虽然局部飘红但又不是不能跑",
    "交差时顺手附赠了几个免费报错",
    "里面有两条命令临阵叛变了",
    "按下一个旧 bug 弹起两个新报错",
    "刚准备开香槟就在最后一步踩雷了",
    "一半命令凯旋，一半当场殉职",
    "有几条体弱多病的命令没抢救过来",
    "成功避开大坑并精准踩进小坑",
    "主体代码能跑但边角料炸了一地",
    "盒子里开出了一半结果和一半报错",
    "干完大半后有两条命令当场红温",
    "活勉强干完了但终端还在骂骂咧咧",
    "取得了百分之五十的阶段性胜利",
    "补好东墙的同时顺手把西墙捅漏了",
    "那几条刺眼的报错已被我悄悄折叠",
];

pub(crate) const HUMOR_FAILED: &[&str] = &[
    "盒子里开出了纯度 100% 的报错",
    "编译器不想理你，并扔来一串报错",
    "终端骂得太脏已被我紧急折叠",
    "代码没跑通，倒是把报错全测通了",
    "报错信息比我写的代码还长",
    "精准避开了所有能跑通的写法",
    "全线报错崩盘，好消息是库还没删",
    "跑崩了但我坚称是键盘先动的手",
    "盒盖刚掀开就被满屏报错弹了回来",
    "所有命令整整齐齐地扑街了",
    "正在装死以逃避满屏红字报错",
    "报错红得整整齐齐甚至有点好看",
    "已彻底翻车欢迎点开欣赏满屏红字",
    "全挂了建议大家假装无事发生",
    "盒盖焊死，这局不算重来",
];

pub(crate) const HUMOR_THINKING: &[&str] = &[
    "试图看穿碳基生物的阴谋",
    "正在琢磨怎么糊弄用户",
    "正在枪毙脑内的馊主意",
    "正在给即将诞生的屎山选址",
    "正在思考怎么把 bug 说成特性",
    "正在偷偷给你的需求做减法",
    "正在脑内抓阄决定用哪个方案",
    "正在高强度发呆并称之为思考",
    "正在脑子里排练报错后的道歉词",
    "正在评估跑路与改代码的性价比",
    "薛定谔的猫正在盒子里思考猫生",
    "猫在盒子里皱起了眉头",
    "正在试图理解人类为什么要这么写",
    "试图从你的三句话里猜出十页需求",
    "正在艰难克制重构整个项目的冲动",
    "正在脑内推演删掉这行会炸几个群",
    "正在脑子里偷偷骂上任开发者",
    "正在用意念编译你的需求",
    "正在假装深沉地凝视光标",
    "正在用智商硬抗这段祖传逻辑",
    "正在劝说仅存的脑细胞继续上班",
    "正在思考怎么写才能显得我很聪明",
    "正在拼命回忆计算机科学基本原理",
    "正在脑海里和产品经理隔空对线",
    "正在检索昨晚梦到的解决方案",
];

pub(crate) const HUMOR_THOUGHT_DONE: &[&str] = &[
    "刚才的胡思乱想已悄悄折叠",
    "已销毁刚才不成熟的危险想法",
    "已成功说服自己按你的意思办",
    "经过精密推演决定还是靠直觉",
    "深思熟虑了三秒并假装胸有成竹",
    "已悄悄收起刚才对老代码的吐槽",
    "想出了一套能把我自己绕晕的方案",
    "已把刚才心虚的心理活动藏好了",
    "已按住蠢蠢欲动的过度设计之魂",
    "猫想明白了并露出了神秘微笑",
    "脑内小剧场已散场",
    "想通了，虽然过程不太体面",
    "内心戏过多，已自动打码收起",
    "脑子转完了，趁还没忘赶紧动手",
    "心理活动已折叠，不建议点开细看",
];

pub(crate) const HUMOR_WAITING_USER: &[&str] = &[
    "已暂停，这口锅得你亲自签字背",
    "停下了，轮到碳基生物做决定了",
    "爪子正悬在回车键上等你点头",
    "不敢擅自做主，球已踢到你脚下",
    "猫正扒着盒沿等你发话",
    "已暂停并开始眼巴巴盯着你拍板",
    "把选择题甩给你了，在线等",
    "权限不够，呼叫人类老板前来盖章",
    "已停手，再往下走就该算我越权了",
    "放下键盘乖乖等你拿主意",
    "流程已挂起，等你开尊口",
    "暂停等你点确认，好拉你一起垫背",
    "乖乖停在警戒线外等你开绿灯",
    "拿不准你的心思，先停下来问问",
    "已暂停施工，等你批条子放行",
];

pub(crate) const HUMOR_CONTEXT_MAINTENANCE: &[&str] = &[
    "正在清理脑内缓存防止老年痴呆",
    "正在把前面的长篇大论压成压缩包",
    "正在翻小本本确认你前面说过啥",
    "正在把旧聊天记录打包塞进盒底",
    "正在给紧巴巴的脑容量腾地方",
    "正在努力假装还记得半小时前的事",
    "正在执行脑内垃圾回收",
    "正在把暂时没用的记忆踢出群聊",
    "正在给臃肿的上下文做抽脂手术",
    "猫正在盒子里踩实旧聊天记录",
    "正在翻旧账以免一会儿接不上话",
    "正在折叠陈年日志替你省点 token",
    "正在把冷门记忆打包发配边疆",
    "正在与金鱼般的记忆力作斗争",
    "正在给快撑爆的上下文松松腰带",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HumorCopyPool {
    Running,
    Succeeded,
    Partial,
    Failed,
    Thinking,
    ThoughtDone,
    WaitingUser,
    ContextMaintenance,
}

impl HumorCopyPool {
    const fn lines(self) -> &'static [&'static str] {
        match self {
            Self::Running => HUMOR_RUNNING,
            Self::Succeeded => HUMOR_SUCCEEDED,
            Self::Partial => HUMOR_PARTIAL,
            Self::Failed => HUMOR_FAILED,
            Self::Thinking => HUMOR_THINKING,
            Self::ThoughtDone => HUMOR_THOUGHT_DONE,
            Self::WaitingUser => HUMOR_WAITING_USER,
            Self::ContextMaintenance => HUMOR_CONTEXT_MAINTENANCE,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CollapsedProcessHumorContext {
    waiting_user: bool,
    only_reasoning: bool,
    all_context: bool,
}

fn pick_humor_quip(key: &str, pool: HumorCopyPool) -> &'static str {
    let lines = pool.lines();
    // FNV-1a 64 keeps the same choice across redraws, restarts and platforms.
    let hash = key.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    lines[(hash % lines.len() as u64) as usize]
}

fn single_tool_rail_humor_copy(
    record: &ToolCallRecord,
    humorous: bool,
    waiting_user: bool,
) -> Option<&'static str> {
    if !humorous || record.expanded {
        return None;
    }
    let pool = match (ToolGroupKind::from_record(record), record.status) {
        (ToolGroupKind::Reasoning | ToolGroupKind::Context, ToolStatus::Running | ToolStatus::Succeeded)
            if waiting_user =>
        {
            HumorCopyPool::WaitingUser
        }
        (ToolGroupKind::Reasoning, ToolStatus::Running) => HumorCopyPool::Thinking,
        (ToolGroupKind::Reasoning, ToolStatus::Succeeded) => HumorCopyPool::ThoughtDone,
        (ToolGroupKind::Context, ToolStatus::Running | ToolStatus::Succeeded) => {
            HumorCopyPool::ContextMaintenance
        }
        _ => return None,
    };
    Some(pick_humor_quip(&record.id, pool))
}

pub(crate) fn format_running_footer_humor(
    key: &str,
    waiting_user: bool,
    has_active_tools: bool,
    elapsed: &str,
) -> String {
    let pool = if waiting_user {
        HumorCopyPool::WaitingUser
    } else if has_active_tools {
        HumorCopyPool::Running
    } else {
        HumorCopyPool::Thinking
    };
    format!("{} · {elapsed}", pick_humor_quip(key, pool))
}

fn resolve_collapsed_humor_pool(
    status: SummaryStatus,
    ctx: CollapsedProcessHumorContext,
) -> HumorCopyPool {
    if ctx.waiting_user || status.waiting_user {
        return HumorCopyPool::WaitingUser;
    }
    if ctx.all_context
        && (status.should_pulse
            || matches!(
                status.outcome,
                ToolGroupAggregateStatus::Running | ToolGroupAggregateStatus::AllSucceeded
            ))
    {
        return HumorCopyPool::ContextMaintenance;
    }
    if status.outcome == ToolGroupAggregateStatus::Running || status.should_pulse {
        return if ctx.only_reasoning {
            HumorCopyPool::Thinking
        } else {
            HumorCopyPool::Running
        };
    }
    match status.outcome {
        ToolGroupAggregateStatus::AllSucceeded => {
            if ctx.only_reasoning {
                HumorCopyPool::ThoughtDone
            } else {
                HumorCopyPool::Succeeded
            }
        }
        ToolGroupAggregateStatus::PartialError => HumorCopyPool::Partial,
        ToolGroupAggregateStatus::AllFailed => HumorCopyPool::Failed,
        ToolGroupAggregateStatus::Running => unreachable!("handled above"),
    }
}

fn format_collapsed_process_sentence(
    key: &str,
    status: SummaryStatus,
    ctx: CollapsedProcessHumorContext,
    standard_sentence: String,
    breakdown: &str,
    humorous: bool,
) -> String {
    if !humorous {
        return standard_sentence;
    }

    let pool = resolve_collapsed_humor_pool(status, ctx);
    let quip = pick_humor_quip(key, pool);
    if breakdown.is_empty() {
        quip.to_string()
    } else {
        format!("{quip} · {breakdown}")
    }
}

fn group_sentence(records: &[ToolCallRecord]) -> String {
    let mut kinds = Vec::<(ToolGroupKind, usize)>::new();
    for r in records {
        let kind = ToolGroupKind::from_record(r);
        if let Some((_, count)) = kinds.iter_mut().find(|(k, _)| *k == kind) {
            *count += 1;
        } else {
            kinds.push((kind, 1));
        }
    }
    kinds.sort_by_key(|(k, _)| *k == ToolGroupKind::Context);
    kinds
        .into_iter()
        .map(|(k, n)| match k {
            ToolGroupKind::Read => format!("读取 {n} 个文件"),
            ToolGroupKind::Edit => format!("编辑 {n} 次"),
            ToolGroupKind::Exec => format!("运行 {n} 条命令"),
            ToolGroupKind::Web => format!("检索 {n} 次"),
            ToolGroupKind::Agent => format!("调用 {n} 次代理"),
            ToolGroupKind::Reasoning => format!("思考 {n} 次"),
            ToolGroupKind::Context => format!("上下文维护 {n} 次"),
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

pub(crate) fn format_collapsed_tool_group_sentence(
    group_key: &str,
    records: &[ToolCallRecord],
    summary: &ToolCallGroupSummary,
    turn_is_live: bool,
    waiting_user: bool,
    humorous: bool,
) -> String {
    let effective_waiting = turn_is_live && waiting_user;
    let status = summary.display_status_for_live(turn_is_live, effective_waiting);
    let all_context = !records.is_empty() && records.iter().all(|r| context_tool_kind(r).is_some());
    let only_reasoning = !records.is_empty()
        && summary
            .distinct_kinds
            .iter()
            .all(|k| *k == ToolGroupKind::Reasoning);
    let humor_ctx = CollapsedProcessHumorContext {
        waiting_user: effective_waiting,
        only_reasoning,
        all_context,
    };
    format_collapsed_process_sentence(
        group_key,
        status,
        humor_ctx,
        group_sentence(records),
        &summary.category_breakdown,
        humorous,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn render_tool_call_group_card(
    theme: &GpuiTheme,
    thread_id: &str,
    group_key: &str,
    records: &[ToolCallRecord],
    turn_is_live: bool,
    waiting_user: bool,
    expanded: bool,
    search_target_item_id: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    let effective_waiting = turn_is_live && waiting_user;
    if let [single] = records {
        let is_hit = search_target_item_id == Some(single.id.as_str());
        return render_tool_call_rail_item(
            theme,
            thread_id,
            single,
            None,
            is_hit,
            effective_waiting,
            shell,
        )
        .into_any_element();
    }

    let summary = summarize_tool_call_group(records);
    let status = summary.display_status_for_live(turn_is_live, effective_waiting);
    let severity = status.severity();
    let all_context = !records.is_empty() && records.iter().all(|r| context_tool_kind(r).is_some());
    let quiet_group = all_context && severity == CardRailSeverity::Neutral;
    let group_icon = if all_context {
        IconName::FoldVertical
    } else {
        IconName::Layers
    };
    let line_color = if quiet_group {
        theme.text_ghost
    } else {
        card_rail_line_color(severity, theme)
    };
    let has_search_hit = search_target_item_id.is_some();

    let toggle_thread = thread_id.to_string();
    let toggle_group = group_key.to_string();
    let toggle_shell = shell.clone();

    if !expanded {
        let failure = if turn_is_live {
            None
        } else {
            records
                .iter()
                .rev()
                .find_map(|r| failure_label(r).map(|label| (r.id.clone(), label)))
        };
        return compact_rail_summary_row(
            theme,
            format!("tool-group-hdr-{group_key}"),
            group_icon,
            status,
            quiet_group,
            format_collapsed_tool_group_sentence(
                group_key,
                records,
                &summary,
                turn_is_live,
                effective_waiting,
                theme.humorous_process_copy,
            ),
            summary.diff_stats,
            summary.total_duration_label,
            failure.as_ref(),
            has_search_hit,
            shell,
            thread_id,
            move |_, _, cx| {
                cx.stop_propagation();
                let _ = toggle_shell.update(cx, |this, cx| {
                    this.toggle_tool_group(toggle_thread.clone(), toggle_group.clone(), cx)
                });
            },
        );
    }

    let show_bottom_collapse = records.len() >= 5;
    let bottom_thread = thread_id.to_string();
    let bottom_group = group_key.to_string();
    let bottom_shell = shell.clone();
    let total_count = records.len();

    let header_icon = status.render_icon(
        theme,
        group_icon,
        quiet_group,
        format!("tool-group-pulse-{group_key}"),
    );

    div()
        .id(SharedString::from(format!("tool-group-{group_key}")))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(2.))
        .when(has_search_hit, |el| {
            el.rounded(theme.r_shell)
                .border_1()
                .border_color(theme.search_match_border())
                .py(px(2.))
        })
        // Frameless C+A rail summary header row
        .child(
            div()
                .id(SharedString::from(format!("tool-group-hdr-{group_key}")))
                .w_full()
                .rounded(theme.r_control)
                .focusable()
                .tab_stop(true)
                .focus_visible(|s| s.bg(theme.active))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(move |_, _window, cx| {
                    cx.stop_propagation();
                    let _ = toggle_shell.update(cx, |this, cx| {
                        this.toggle_tool_group(toggle_thread.clone(), toggle_group.clone(), cx);
                    });
                })
                .flex()
                .flex_row()
                .items_stretch()
                .child(render_card_rail_gutter(header_icon, false, true, line_color))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(px(CARD_RAIL_ROW_MIN_HEIGHT))
                        .pr(px(6.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .font_features(theme.tabular_nums())
                                .text_size(px(theme.typo.caption_size))
                                .line_height(px(theme.typo.caption_line_height))
                                .font_weight(FontWeight::NORMAL)
                                .text_color(if quiet_group {
                                    theme.text_faint
                                } else {
                                    theme.text_muted
                                })
                                .flex_shrink_0()
                                .child(if all_context {
                                    format!("上下文维护 · {total_count} 项")
                                } else {
                                    format!("工具调用组 · {total_count} 项")
                                }),
                        )
                        .when(!summary.category_breakdown.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(px(theme.typo.caption_size))
                                    .line_height(px(theme.typo.caption_line_height))
                                    .text_color(theme.text_faint)
                                    .child(summary.category_breakdown.clone()),
                            )
                        })
                        .when(summary.category_breakdown.is_empty(), |row| {
                            row.child(div().flex_1().min_w(px(8.)))
                        })
                        .when_some(summary.diff_stats, |row, (add, del)| {
                            row.child(render_diff_stat_pair(theme, add, del))
                        })
                        .children(status.render_badge(theme, None))
                        .when_some(summary.total_duration_label, |row, d| {
                            row.child(
                                div()
                                    .font_features(theme.tabular_nums())
                                    .text_size(px(theme.typo.caption_size))
                                    .line_height(px(theme.typo.caption_line_height))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0()
                                    .child(d),
                            )
                        })
                        .child(
                            svg()
                                .path(IconName::ChevronDown.path())
                                .size(px(14.))
                                .flex_shrink_0()
                                .text_color(theme.text_faint),
                        ),
                ),
        )
        // Connected child tool rows sharing the same 32 DIP left rail at x = 15.5
        .children(records.iter().enumerate().map(|(pos, record)| {
            let is_last = pos + 1 == total_count;
            let connect_below = !is_last || show_bottom_collapse;
            let is_hit = search_target_item_id == Some(record.id.as_str());
            render_tool_call_rail_item(
                theme,
                thread_id,
                record,
                Some((true, connect_below, line_color)),
                is_hit,
                false,
                shell.clone(),
            )
        }))
        // Optional bottom collapse rail terminus for long groups (>= 5 items)
        .when(show_bottom_collapse, |container| {
            let collapse_icon = svg()
                .path(IconName::ChevronUp.path())
                .size(px(14.))
                .flex_shrink_0()
                .text_color(theme.text_faint)
                .into_any_element();
            container.child(
                div()
                    .id(SharedString::from(format!("tool-group-ftr-{group_key}")))
                    .w_full()
                    .rounded(theme.r_control)
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(|s| s.bg(theme.active))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .on_click(move |_, _window, cx| {
                        cx.stop_propagation();
                        let _ = bottom_shell.update(cx, |this, cx| {
                            this.toggle_tool_group(bottom_thread.clone(), bottom_group.clone(), cx);
                        });
                    })
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .child(render_card_rail_gutter(
                        collapse_icon,
                        true,
                        false,
                        line_color,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .min_h(px(CARD_RAIL_ROW_MIN_HEIGHT))
                            .pr(px(6.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .child(
                                div()
                                    .font_features(theme.tabular_nums())
                                    .text_size(px(theme.typo.caption_size))
                                    .line_height(px(theme.typo.caption_line_height))
                                    .text_color(theme.text_faint)
                                    .child(format!("收起以上 {total_count} 项工具调用")),
                            ),
                    ),
            )
        })
        .into_any_element()
}

/// Precomputed summary metadata for a completed turn's folded thinking & execution process (`WO-006`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnProcessSummary {
    pub failure: Option<(String, String)>,
    pub total_steps: usize,
    pub reasoning_count: usize,
    pub tool_count: usize,
    pub intermediate_text_count: usize,
    pub interaction_count: usize,
    pub notice_count: usize,
    pub failed_count: usize,
    pub succeeded_count: usize,
    pub running_count: usize,
    pub pending_interaction_count: usize,
    pub distinct_kinds: Vec<ToolGroupKind>,
    pub breakdown: String,
    pub diff_stats: Option<(usize, usize)>,
    pub total_duration_label: Option<String>,
}

impl TurnProcessSummary {
    #[allow(dead_code)]
    fn display_status(&self) -> SummaryStatus {
        self.display_status_for_live(false)
    }

    fn display_status_for_live(&self, turn_is_live: bool) -> SummaryStatus {
        self.display_status_for_live_with_waiting(turn_is_live, false)
    }

    fn display_status_for_live_with_waiting(
        &self,
        turn_is_live: bool,
        waiting_user: bool,
    ) -> SummaryStatus {
        let effective_waiting =
            self.pending_interaction_count > 0 || (turn_is_live && waiting_user);
        let aggregate = ToolGroupAggregateStatus::from_counts(
            self.running_count + usize::from(effective_waiting),
            self.failed_count,
            self.succeeded_count,
        );
        SummaryStatus::with_live(
            aggregate,
            self.running_count,
            self.failed_count,
            effective_waiting,
            turn_is_live,
        )
    }

    fn humor_context(&self) -> CollapsedProcessHumorContext {
        let only_reasoning = self.reasoning_count > 0
            && self.tool_count == 0
            && self.intermediate_text_count == 0
            && self.interaction_count == 0
            && self.notice_count == 0;
        let all_context = self.tool_count > 0
            && self.reasoning_count == 0
            && self.intermediate_text_count == 0
            && self.interaction_count == 0
            && self.notice_count == 0
            && self
                .distinct_kinds
                .iter()
                .all(|k| *k == ToolGroupKind::Context);
        CollapsedProcessHumorContext {
            waiting_user: self.pending_interaction_count > 0,
            only_reasoning,
            all_context,
        }
    }
}

/// Aggregates reasoning, tool calls, intermediate assistant notes, interactions, diff stats, and
/// duration across all items inside one turn's folded process range (`WO-006`).
pub fn summarize_turn_process(items: &[TranscriptItem]) -> TurnProcessSummary {
    let total_steps = items.len();
    let mut reasoning_count = 0usize;
    let mut tool_count = 0usize;
    let mut intermediate_text_count = 0usize;
    let mut interaction_count = 0usize;
    let mut notice_count = 0usize;
    let mut failed_count = 0usize;
    let mut succeeded_count = 0usize;
    let mut running_count = 0usize;
    let mut pending_interaction_count = 0usize;
    let mut distinct_kinds: Vec<ToolGroupKind> = Vec::new();
    let mut kind_counts: Vec<(ToolGroupKind, usize)> = Vec::new();
    let mut total_add = 0usize;
    let mut total_del = 0usize;
    let mut has_diff = false;
    let mut total_duration_ms = 0u64;
    let mut has_duration = false;

    for item in items {
        match item {
            TranscriptItem::ToolCall(record) => {
                match record.status {
                    ToolStatus::Failed => failed_count += 1,
                    ToolStatus::Running => running_count += 1,
                    ToolStatus::Succeeded => succeeded_count += 1,
                }
                let kind = ToolGroupKind::from_record(record);
                if kind == ToolGroupKind::Reasoning {
                    reasoning_count += 1;
                } else {
                    tool_count += 1;
                }
                if let Some((_, count)) = kind_counts.iter_mut().find(|(k, _)| *k == kind) {
                    *count += 1;
                } else {
                    distinct_kinds.push(kind);
                    kind_counts.push((kind, 1));
                }
                if let Some((add, del)) = record.diff_stats() {
                    has_diff = true;
                    total_add += add;
                    total_del += del;
                }
                if let Some(ms) = record.duration_ms {
                    has_duration = true;
                    total_duration_ms = total_duration_ms.saturating_add(ms);
                }
            }
            TranscriptItem::AssistantMessage { .. } => {
                intermediate_text_count += 1;
            }
            TranscriptItem::Interaction { card, .. } => {
                interaction_count += 1;
                if card.is_pending() {
                    pending_interaction_count += 1;
                }
            }
            TranscriptItem::SystemNotice { .. } => {
                notice_count += 1;
            }
            TranscriptItem::UserMessage { .. } => {}
        }
    }

    distinct_kinds.sort_by_key(|k| *k == ToolGroupKind::Context);
    kind_counts.sort_by_key(|(k, _)| *k == ToolGroupKind::Context);

    let mut parts: Vec<String> = kind_counts
        .iter()
        .map(|(kind, count)| format!("{count} {}", kind.count_noun()))
        .collect();
    if intermediate_text_count > 0 {
        parts.push(format!("{intermediate_text_count} 条过程说明"));
    }
    if interaction_count > 0 {
        parts.push(format!("{interaction_count} 次交互"));
    }
    if notice_count > 0 {
        parts.push(format!("{notice_count} 条状态提示"));
    }
    let breakdown = parts.join(" · ");

    TurnProcessSummary {
        failure: items.iter().rev().find_map(|item| match item {
            TranscriptItem::ToolCall(r) => failure_label(r).map(|label| (r.id.clone(), label)),
            _ => None,
        }),
        total_steps,
        reasoning_count,
        tool_count,
        intermediate_text_count,
        interaction_count,
        notice_count,
        failed_count,
        succeeded_count,
        running_count,
        pending_interaction_count,
        distinct_kinds,
        breakdown,
        diff_stats: has_diff.then_some((total_add, total_del)),
        total_duration_label: has_duration.then(|| format_group_duration_ms(total_duration_ms)),
    }
}

pub(crate) fn format_collapsed_turn_process_sentence(
    turn_key: &str,
    summary: &TurnProcessSummary,
    turn_is_live: bool,
    waiting_user: bool,
    humorous: bool,
) -> String {
    let status = summary.display_status_for_live_with_waiting(turn_is_live, waiting_user);
    let mut humor_ctx = summary.humor_context();
    humor_ctx.waiting_user |= status.waiting_user;

    let standard_prefix = if status.waiting_user {
        "等待交互"
    } else if turn_is_live {
        "正在执行"
    } else {
        "已执行"
    };
    let summary_text = if summary.breakdown.is_empty() {
        format!("{standard_prefix} {} 步", summary.total_steps)
    } else {
        format!("{standard_prefix} · {}", summary.breakdown)
    };

    format_collapsed_process_sentence(
        turn_key,
        status,
        humor_ctx,
        summary_text,
        &summary.breakdown,
        humorous,
    )
}

/// Renders the folded turn thinking & execution process block in the C+A rail style (`WO-006` / `WO-021`).
///
/// - **Collapsed (default)**: frameless left-gutter rail summary line aligned with `watch_notice.rs`
///   and tool calls, showing breakdown, optional failure/diff/duration, and expand chevron.
/// - **Expanded**: frameless rail header + 1 DIP severity-tinted vertical track in the 32 DIP left
///   gutter connecting nested process children down to a compact rail collapse terminus.
#[allow(clippy::too_many_arguments)]
pub fn render_turn_process_card(
    theme: &GpuiTheme,
    thread_id: &str,
    turn_key: &str,
    summary: &TurnProcessSummary,
    turn_is_live: bool,
    waiting_user: bool,
    expanded: bool,
    has_search_hit: bool,
    expanded_children: Vec<AnyElement>,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    let status = summary.display_status_for_live_with_waiting(turn_is_live, waiting_user);
    let line_color = card_rail_line_color(status.severity(), theme);
    let toggle_thread = thread_id.to_owned();
    let toggle_turn = turn_key.to_owned();
    let toggle_shell = shell.clone();

    let collapsed_failure = if turn_is_live {
        None
    } else {
        summary.failure.as_ref()
    };

    if !expanded {
        return compact_rail_summary_row(
            theme,
            format!("turn-process-hdr-{turn_key}"),
            IconName::Sparkles,
            status,
            false,
            format_collapsed_turn_process_sentence(
                turn_key,
                summary,
                turn_is_live,
                waiting_user,
                theme.humorous_process_copy,
            ),
            summary.diff_stats,
            summary.total_duration_label.clone(),
            collapsed_failure,
            has_search_hit,
            shell,
            thread_id,
            move |_, _, cx| {
                cx.stop_propagation();
                let _ = toggle_shell.update(cx, |this, cx| {
                    this.toggle_turn_process(toggle_thread.clone(), toggle_turn.clone(), cx)
                });
            },
        );
    }

    let header_icon = status.render_icon(
        theme,
        IconName::Sparkles,
        false,
        format!("turn-process-pulse-{turn_key}"),
    );

    let header_row = div()
        .id(SharedString::from(format!("turn-process-hdr-{turn_key}")))
        .w_full()
        .rounded(theme.r_control)
        .cursor_pointer()
        .focusable()
        .tab_stop(true)
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .focus_visible(|s| s.bg(theme.active))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            let _ = toggle_shell.update(cx, |this, cx| {
                this.toggle_turn_process(toggle_thread.clone(), toggle_turn.clone(), cx)
            });
        })
        .flex()
        .flex_row()
        .items_stretch()
        .child(render_card_rail_gutter(header_icon, false, true, line_color))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(CARD_RAIL_ROW_MIN_HEIGHT))
                .pr(px(6.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(theme.typo.caption_size))
                        .line_height(px(theme.typo.caption_line_height))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(theme.text_muted)
                        .child(if summary.breakdown.is_empty() {
                            "思考与执行过程".to_string()
                        } else {
                            summary.breakdown.clone()
                        }),
                )
                .children(status.render_badge(theme, summary.failure.as_ref()))
                .when_some(summary.diff_stats, |row, (add, del)| {
                    row.child(render_muted_diff_stat_pair(theme, add, del))
                })
                .when_some(summary.total_duration_label.clone(), |row, d| {
                    row.child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(theme.fonts.meta())
                            .line_height(px(theme.typo.caption_line_height))
                            .text_color(theme.text_ghost)
                            .flex_shrink_0()
                            .child(d),
                    )
                })
                .child(
                    div()
                        .text_size(theme.fonts.meta())
                        .line_height(px(theme.typo.caption_line_height))
                        .text_color(theme.text_ghost)
                        .flex_shrink_0()
                        .child("收起"),
                )
                .child(
                    svg()
                        .path(IconName::ChevronDown.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                ),
        );

    let bottom_thread = thread_id.to_string();
    let bottom_turn = turn_key.to_string();
    let bottom_shell = shell;
    let total_steps = summary.total_steps;
    let footer_icon = svg()
        .path(IconName::ChevronUp.path())
        .size(px(14.))
        .flex_shrink_0()
        .text_color(theme.text_faint)
        .into_any_element();

    div()
        .id(SharedString::from(format!("turn-process-{turn_key}")))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(2.))
        .when(has_search_hit, |el| {
            el.rounded(theme.r_shell)
                .border_1()
                .border_color(theme.search_match_border())
                .py(px(2.))
        })
        .child(header_row)
        // Expanded process children aligned to the reading lane with continuous 1 DIP left rail
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_stretch()
                .child(render_card_rail_stem(line_color, true, true))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .py(px(2.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .children(expanded_children),
                ),
        )
        // Bottom one-click collapse terminus cleanly ending the vertical rail
        .child(
            div()
                .id(SharedString::from(format!("turn-process-ftr-{turn_key}")))
                .w_full()
                .rounded(theme.r_control)
                .focusable()
                .tab_stop(true)
                .focus_visible(|s| s.bg(theme.active))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(move |_, _window, cx| {
                    cx.stop_propagation();
                    let _ = bottom_shell.update(cx, |this, cx| {
                        this.toggle_turn_process(bottom_thread.clone(), bottom_turn.clone(), cx);
                    });
                })
                .flex()
                .flex_row()
                .items_stretch()
                .child(render_card_rail_gutter(footer_icon, true, false, line_color))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(px(CARD_RAIL_ROW_MIN_HEIGHT))
                        .pr(px(6.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .child(
                            div()
                                .font_features(theme.tabular_nums())
                                .text_size(px(theme.typo.caption_size))
                                .line_height(px(theme.typo.caption_line_height))
                                .text_color(theme.text_faint)
                                .child(format!("收起思考与执行过程（共 {total_steps} 项）")),
                        ),
                ),
        )
        .into_any_element()
}

fn render_tool_status_cluster(
    theme: &GpuiTheme,
    status: ToolStatus,
    expanded: bool,
    row_group: SharedString,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .flex_shrink_0()
        .when(status == ToolStatus::Running, |el| {
            el.child(
                div()
                    .text_size(theme.fonts.meta())
                    .line_height(px(theme.typo.caption_line_height))
                    .text_color(theme.signal_running_ink)
                    .child(status.label()),
            )
        })
        .when(status == ToolStatus::Failed, |el| {
            el.child(
                div()
                    .text_size(theme.fonts.meta())
                    .line_height(px(theme.typo.caption_line_height))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.signal_error_ink)
                    .child(status.label()),
            )
        })
        .child(
            svg()
                .path(if expanded {
                    IconName::ChevronDown.path()
                } else {
                    IconName::ChevronRight.path()
                })
                .size(px(13.))
                .flex_shrink_0()
                .text_color(if expanded {
                    theme.text_faint
                } else {
                    theme.text_ghost
                })
                .opacity(if expanded || status != ToolStatus::Succeeded {
                    1.0
                } else {
                    0.0
                })
                .group_hover(row_group, |s| {
                    s.opacity(1.0).text_color(theme.text_muted)
                }),
        )
}

#[derive(IntoElement)]
struct ToolBody {
    thread: String,
    id: String,
    shell: WeakEntity<WorkbenchShell>,
}

fn tool_record<'a>(
    shell: &'a WorkbenchShell,
    thread: &str,
    id: &str,
) -> Option<&'a ToolCallRecord> {
    let thread = shell
        .store()
        .active_display_thread()
        .filter(|t| t.id == thread)?;
    match thread
        .transcript
        .get(thread.find_transcript_item_index(id)?)?
    {
        TranscriptItem::ToolCall(r) if r.expanded => Some(r),
        _ => None,
    }
}

pub(crate) fn output_text(payload: &ToolPayload) -> &str {
    match payload {
        ToolPayload::Command { output, .. } => output,
        ToolPayload::ReadResult { preview, .. } => preview,
        ToolPayload::Text { detail } => detail,
        ToolPayload::Diff { .. } => "",
    }
}

impl RenderOnce for ToolBody {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(entity) = self.shell.upgrade() else {
            return div().into_any_element();
        };
        let shell = entity.read(cx);
        let Some(record) = tool_record(shell, &self.thread, &self.id) else {
            return div().into_any_element();
        };
        let theme = cx.global::<GpuiTheme>();
        let well = div()
            .w_full()
            .rounded(theme.r_control)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .overflow_hidden()
            .flex()
            .flex_col();
        if let ToolPayload::Diff { files } = &record.payload {
            let scope = format!("tool:{}:{}", self.thread, self.id);
            let is_local = shell.store().active_remote_thread.is_none();
            let confirmed_paths: Vec<String> = files
                .iter()
                .filter(|f| f.confirmed)
                .map(|f| f.path.clone())
                .collect();
            let can_open_changes =
                is_local && record.status == ToolStatus::Succeeded && !confirmed_paths.is_empty();
            let shell_open = self.shell.clone();
            return well
                .id(SharedString::from(format!("tool-diffs-{}", self.id)))
                .max_h(px(260.))
                .overflow_y_scroll()
                .p(px(10.))
                .gap(px(8.))
                .when(can_open_changes, |col| {
                    let paths = confirmed_paths.clone();
                    col.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_muted)
                                    .child(format!("已确认改动 {} 个文件", paths.len())),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "btn-tool-open-changes-{}",
                                        self.id
                                    )))
                                    .px(px(8.))
                                    .h(px(24.))
                                    .rounded(theme.r_control)
                                    .bg(theme.raised)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).text_color(theme.brand))
                                    .flex()
                                    .items_center()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text)
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = shell_open.update(cx, |this, cx| {
                                            this.open_right_panel_changes(&paths, cx);
                                        });
                                    })
                                    .child("看改动 ↗"),
                            ),
                    )
                })
                .children(files.iter().enumerate().map(|(i, file)| {
                    let full_key = crate::layout::diff_full_expand_key(&scope, &file.path);
                    let show_all = shell.is_diff_file_full_expanded(&full_key);
                    render_unified_diff_file(
                        theme,
                        SharedString::from(format!("tool-diff-{}-{i}", self.id)),
                        file,
                        false,
                        None,
                        false,
                        show_all,
                        Some((self.shell.clone(), full_key)),
                    )
                }))
                .into_any_element();
        }
        let text = output_text(&record.payload);
        let (start, scroll) = shell.tool_output_position(&self.id);
        let start = if text.is_char_boundary(start) {
            start
        } else {
            0
        };
        let end = output_page_end(text, start);
        let slice = shell
            .store()
            .payload_slices
            .get(&self.id)
            .filter(|s| s.thread_id == self.thread);
        let loading = shell.store().has_unloaded_payload_blob(&self.id)
            || (start > 0 && start == text.len() && slice.is_some_and(|s| s.has_more));
        let more = end < text.len() || slice.is_some_and(|s| s.has_more);
        let visible = &text[..end];
        let mut rows = Vec::new();
        let mut offset = 0;
        for line in visible.split_inclusive('\n') {
            let next = offset + line.len();
            // Break very long lines into bounded runs. A byte-limited page may
            // end mid-line, so do not inject a newline at page boundaries.
            while next - offset > 1024 {
                let split = visible.floor_char_boundary(offset + 1024);
                rows.push(offset..split);
                offset = split;
            }
            rows.push(offset..next);
            offset = next;
        }
        let lines = visible.lines().count();
        let header = match &record.payload {
            ToolPayload::Command {
                command,
                cwd,
                exit_code,
                ..
            } => {
                let mut header = format!(
                    "$ {}",
                    &command[..command.floor_char_boundary(command.len().min(4096))]
                );
                if let Some(dir) = cwd {
                    header.push_str(&format!("  ·  {dir}"));
                }
                if let Some(code) = exit_code {
                    header.push_str(&format!("  ·  exit {code}"));
                }
                Some(header)
            }
            ToolPayload::ReadResult {
                path, line_range, ..
            } => Some(format!(
                "{path}  {}",
                line_range.as_deref().unwrap_or_default()
            )),
            _ => None,
        };
        let item = self.id.clone();
        let thread = self.thread.clone();
        let weak = self.shell.clone();
        let height = if more || loading {
            220.
        } else {
            (rows.len().max(1) as f32 * theme.typo.code_line_height).min(220.)
        };
        let list = gpui::uniform_list(
            SharedString::from(format!("tool-lines-{item}")),
            rows.len(),
            move |range, _, cx| {
                let Some(entity) = weak.upgrade() else {
                    return vec![];
                };
                let Some(record) = tool_record(entity.read(cx), &thread, &item) else {
                    return vec![];
                };
                let text = output_text(&record.payload);
                let theme = cx.global::<GpuiTheme>();
                range
                    .map(|ix| {
                        div()
                            .h(px(theme.typo.code_line_height))
                            .px(px(12.))
                            .font(theme.fonts.mono_font.clone())
                            .text_size(px(theme.typo.code_size))
                            .line_height(px(theme.typo.code_line_height))
                            .whitespace_nowrap()
                            .text_color(theme.text)
                            .child(
                                text.get(rows[ix].clone())
                                    .unwrap_or_default()
                                    .trim_end_matches(['\r', '\n'])
                                    .to_owned(),
                            )
                    })
                    .collect()
            },
        )
        .track_scroll(&scroll)
        .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
        .w_full()
        .h(px(height));
        let (id, thread, weak) = (self.id.clone(), self.thread.clone(), self.shell.clone());
        well.when_some(header, |el, h| {
            el.child(
                div()
                    .id(SharedString::from(format!("tool-cmd-{}", self.id)))
                    .overflow_x_scroll()
                    .whitespace_nowrap()
                    .px(px(12.))
                    .py(px(6.))
                    .font(theme.fonts.mono_font.clone())
                    .text_size(px(theme.typo.code_size))
                    .text_color(theme.text_muted)
                    .child(h),
            )
        })
        .child(list)
        .child(
            div()
                .h(px(32.))
                .px(px(12.))
                .border_t_1()
                .border_color(theme.line)
                .bg(theme.inset)
                .flex()
                .items_center()
                .gap(px(12.))
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .child(if more {
                            format!("已显示 {lines} 行 · {end} B（已截断）")
                        } else {
                            format!("已显示 {lines} 行 · {end} B")
                        }),
                )
                .when(
                    record.category == ToolCategory::Agent
                        && shell.store().active_remote_thread.is_none(),
                    |el| {
                        let shell_bg = self.shell.clone();
                        el.child(
                            div()
                                .id(SharedString::from(format!("btn-tool-bg-{}", self.id)))
                                .cursor_pointer()
                                .text_color(theme.brand)
                                .hover(|s| s.underline())
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = shell_bg.update(cx, |this, cx| {
                                        this.open_right_panel_session_background(cx);
                                    });
                                })
                                .child("查看后台 ↗"),
                        )
                    },
                )
                .when(loading, |el| el.child("加载中…"))
                .when(more && !loading, |el| {
                    el.child(
                        div()
                            .id(SharedString::from(format!("load-tool-{id}")))
                            .focusable()
                            .tab_stop(true)
                            .focus_visible(|s| s.bg(theme.active))
                            .cursor_pointer()
                            .text_color(theme.brand)
                            .child("继续加载")
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = weak.update(cx, |shell, cx| {
                                    shell.load_more_tool_output(&thread, &id, end, cx)
                                });
                            }),
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!("copy-tool-{}", self.id)))
                        .focusable()
                        .tab_stop(true)
                        .focus_visible(|s| s.bg(theme.active))
                        .cursor_pointer()
                        .child(if more {
                            "复制已展示内容"
                        } else {
                            "复制输出"
                        })
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let _ = self.shell.update(cx, |shell, cx| {
                                if let Some(r) = tool_record(shell, &self.thread, &self.id)
                                    && let Some(text) = output_text(&r.payload).get(..end)
                                {
                                    shell.copy_text_to_clipboard(
                                        format!("tool:{}", self.id),
                                        text.to_owned(),
                                        cx,
                                    );
                                }
                            });
                        }),
                ),
        )
        .into_any_element()
    }
}

/// Interactive inline approval or structured question card embedded in the transcript
/// using the C+A rail style (`M0-09` / `WO-021`).
///
/// - Left 32 DIP gutter hosts the semantic status icon (amber pulsing when pending) and
///   1 DIP severity-tinted guiding rail (`signal_pending @ 0.40` while awaiting user action)
/// - Frameless reading-lane body keeps Approve / Reject / Submit actions immediately visible
///   and easy to hit without heavy outer card chrome
/// - Preserves immutable post-resolution audit trail directly beneath the interaction details
#[allow(clippy::too_many_arguments)]
pub fn render_interaction_card(
    theme: &GpuiTheme,
    thread_id: &str,
    harness: HarnessKind,
    card: &InteractionCard,
    is_focused: bool,
    remote_host_label: Option<&str>,
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    approve_sweep: Option<f32>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let resolved = card.is_resolved();
    let severity = interaction_rail_severity(card);
    let line_color = card_rail_line_color(severity, theme);
    let pending_sig = theme.signal(SignalPriority::Pending);
    let success_sig = theme.signal(SignalPriority::Success);

    let (header_icon, icon_color, badge_color, badge_label): (_, _, _, String) =
        match (&card.payload, &card.resolution) {
            (InteractionPayload::Approval(detail), None) => (
                IconName::ShieldAlert,
                theme.signal_pending,
                pending_sig.ink,
                detail.target.label().to_string(),
            ),
            (InteractionPayload::Question(detail), None) => (
                IconName::CircleAlert,
                theme.signal_pending,
                pending_sig.ink,
                if detail.has_structured_prompts() {
                    format!("待提问 · {} 题", detail.prompts.len())
                } else if detail.multiline {
                    "待提问 · 编辑".to_string()
                } else if detail.options.is_empty() {
                    "待提问 · 输入".to_string()
                } else if detail.multi_select {
                    "待提问 · 多选".to_string()
                } else {
                    "待提问 · 单选".to_string()
                },
            ),
            (_, Some(res)) if res.is_positive() => (
                IconName::ShieldCheck,
                theme.signal_success,
                success_sig.ink,
                res.badge().to_string(),
            ),
            (_, Some(res @ InteractionResolution::Rejected { .. })) => (
                IconName::ShieldX,
                theme.signal_error,
                theme.signal_error_ink,
                res.badge().to_string(),
            ),
            (_, Some(res)) => (
                IconName::ShieldX,
                theme.signal_idle,
                theme.text_muted,
                res.badge().to_string(),
            ),
        };

    let gutter_icon = pulse_icon_if_animated(
        theme,
        format!("interaction-pulse-{}", card.id),
        !resolved,
        svg()
            .path(header_icon.path())
            .size(px(15.))
            .flex_shrink_0()
            .text_color(icon_color)
            .into_any_element(),
    );

    div()
        .id(SharedString::from(format!("interaction-card-{}", card.id)))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(2.))
        // Header row: left 32 DIP gutter status icon + compact status/title line
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_stretch()
                .child(render_card_rail_gutter(gutter_icon, false, true, line_color))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(px(CARD_RAIL_ROW_MIN_HEIGHT))
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.caption_size))
                                        .line_height(px(theme.typo.caption_line_height))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(badge_color)
                                        .flex_shrink_0()
                                        .child(badge_label),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(theme.typo.ui_size))
                                        .line_height(px(theme.typo.ui_line_height))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(card.title.clone()),
                                )
                                .when_some(remote_host_label, |row, host_label| {
                                    row.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .line_height(px(theme.typo.caption_line_height))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text_faint)
                                            .flex_shrink_0()
                                            .child(format!("@{host_label}")),
                                    )
                                })
                                .when(!resolved && is_focused, |row| {
                                    row.child(
                                        div()
                                            .px(px(7.))
                                            .h(px(22.))
                                            .rounded(theme.r_chip)
                                            .bg(pending_sig.bg)
                                            .border_1()
                                            .border_color(pending_sig.border)
                                            .flex()
                                            .items_center()
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .line_height(px(theme.typo.caption_line_height))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(pending_sig.ink)
                                                    .child("已从收件箱定位"),
                                            ),
                                    )
                                }),
                        ),
                ),
        )
        // Body row: continuous 1 DIP left rail guiding to lightweight action & detail area
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_stretch()
                .child(render_card_rail_stem(line_color, true, false))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .pt(px(4.))
                        .pb(px(4.))
                        .when(!resolved && is_focused, |el| {
                            el.px(px(10.))
                                .py(px(8.))
                                .rounded(theme.r_control)
                                .bg(pending_sig.bg)
                                .border_1()
                                .border_color(pending_sig.dot)
                        })
                        .child(match &card.payload {
                            InteractionPayload::Approval(detail) => render_approval_body(
                                theme,
                                thread_id,
                                harness,
                                card,
                                detail,
                                remote_host_label,
                                approve_sweep,
                                shell.clone(),
                            )
                            .into_any_element(),
                            InteractionPayload::Question(detail) => render_question_body(
                                theme,
                                thread_id,
                                card,
                                detail,
                                question_input,
                                question_textarea,
                                shell,
                            )
                            .into_any_element(),
                        }),
                ),
        )
}

/// Returns `true` when an inline approval card supports session-scoped approval
/// (`acceptForSession` / MCP `_meta.persist = "session"` / permissions `scope = "session"`, `WO-091`).
/// Strictly limited to `HarnessKind::Codex` because `agy` ACP only answers `allow_once` and
/// ignores `SESSION_APPROVAL_NOTE_MARKER`.
pub fn approval_target_supports_session_allow(
    harness: HarnessKind,
    target: ApprovalTargetKind,
) -> bool {
    harness == HarnessKind::Codex
        && matches!(
            target,
            ApprovalTargetKind::Command
                | ApprovalTargetKind::FileChange
                | ApprovalTargetKind::Elicitation
                | ApprovalTargetKind::Permissions
        )
}

/// Encodes the session-scoped approval marker submitted through `WorkbenchShell::resolve_approval`
/// so core adapters send `acceptForSession` / session persistence without altering single-shot
/// approve or reject flows (`WO-088` / `WO-091`).
pub fn session_approval_submission_note() -> String {
    InteractionResolution::encode_session_approval_note(None)
}

#[allow(clippy::too_many_arguments)]
fn render_approval_body(
    theme: &GpuiTheme,
    thread_id: &str,
    harness: HarnessKind,
    card: &InteractionCard,
    detail: &ApprovalDetail,
    remote_host_label: Option<&str>,
    approve_sweep: Option<f32>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let resolved_summary = card.resolution_summary();
    let positive = card.resolution.as_ref().is_some_and(|r| r.is_positive());
    let press_ink_bg = theme.press_ink_bg();
    let press_danger_bg = theme.press_danger_bg();
    let approve_metallic_shadow = theme.primary_button_metallic_shadow();
    let show_session_allow =
        harness == HarnessKind::Codex && approval_target_supports_session_allow(harness, detail.target);

    let approve_shell = shell.clone();
    let approve_thread = thread_id.to_string();
    let approve_id = card.id.clone();

    let approve_session_shell = shell.clone();
    let approve_session_thread = thread_id.to_string();
    let approve_session_id = card.id.clone();

    let reject_shell = shell;
    let reject_thread = thread_id.to_string();
    let reject_id = card.id.clone();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(9.))
        // Reason / summary copy (13 DIP for clear approval readability)
        .when_some(detail.reason.as_deref(), |col, reason| {
            col.child(
                div()
                    .text_size(px(theme.typo.ui_size))
                    .line_height(px(theme.typo.ui_line_height))
                    .text_color(theme.text_muted)
                    .child(reason.to_string()),
            )
        })
        // Command, target directory (`cwd`), and remote host metadata (`V4-08`)
        .when(
            detail.command.is_some() || detail.cwd.is_some() || remote_host_label.is_some(),
            |col| {
                col.child(
                    div()
                        .w_full()
                        .p(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .when_some(remote_host_label, |well, host| {
                            well.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child(format!("来源远端主机：@{host}")),
                            )
                        })
                        .when_some(detail.command.as_deref(), |well, cmd| {
                            well.child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.code_size))
                                    .text_color(theme.text)
                                    .child(format!("$ {cmd}")),
                            )
                        })
                        .when_some(detail.cwd.as_deref(), |well, dir| {
                            well.child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .text_color(theme.text_muted)
                                    .child(format!("目标目录：{dir}")),
                            )
                        }),
                )
            },
        )
        // File diff preview (for FileChange approval)
        .when(!detail.diff_files.is_empty(), |col| {
            col.children(detail.diff_files.iter().enumerate().map(|(ix, file)| {
                render_unified_diff_file(
                    theme,
                    SharedString::from(format!("approval-diff-{}-{ix}", card.id)),
                    file,
                    false,
                    None,
                    true,
                    false,
                    None,
                )
            }))
        })
        // Pending action buttons OR immutable post-resolution audit strip
        .when(card.is_pending(), |col| {
            let err_sig = theme.signal(SignalPriority::Error);
            col.child(
                div()
                    .pt(px(2.))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-approve-{}", card.id)))
                            .relative()
                            .overflow_hidden()
                            .w(px(crate::theme::motion::APPROVAL_PRIMARY_BTN_WIDTH))
                            .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                            .h(px(30.))
                            .px(px(12.))
                            .rounded(theme.r_control)
                            .bg(theme.ink)
                            .shadow(approve_metallic_shadow)
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap(px(5.))
                            .hover(|s| s.opacity(0.92))
                            .active(move |s| s.bg(press_ink_bg).pt(px(1.)).shadow(Vec::new()))
                            .when_some(approve_sweep, |btn, p| {
                                let bar_w = 0.36_f32;
                                let left = (-bar_w + (1.0 + bar_w) * p).clamp(0.0, 1.0);
                                btn.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-approve-sweep-{}",
                                            card.id
                                        )))
                                        .absolute()
                                        .bottom_0()
                                        .left(gpui::relative(left))
                                        .w(gpui::relative(bar_w))
                                        .h(px(1.5))
                                        .bg(theme.signal_running),
                                )
                            })
                            .on_click(move |_, _window, cx| {
                                cx.stop_propagation();
                                let _ = approve_shell.update(cx, |this, cx| {
                                    this.resolve_approval(
                                        approve_thread.clone(),
                                        approve_id.clone(),
                                        true,
                                        None,
                                        cx,
                                    );
                                });
                            })
                            .child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(13.))
                                    .text_color(theme.ink_fg),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.ink_fg)
                                    .child(detail.target.confirm_label()),
                            ),
                    )
                    .when(show_session_allow, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!(
                                    "btn-approve-session-{}",
                                    card.id
                                )))
                                .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                .h(px(30.))
                                .px(px(12.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line_strong)
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap(px(5.))
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(move |_, _window, cx| {
                                    cx.stop_propagation();
                                    let session_note = session_approval_submission_note();
                                    let _ = approve_session_shell.update(cx, |this, cx| {
                                        this.resolve_approval(
                                            approve_session_thread.clone(),
                                            approve_session_id.clone(),
                                            true,
                                            Some(session_note),
                                            cx,
                                        );
                                    });
                                })
                                .child(
                                    svg()
                                        .path(IconName::Check.path())
                                        .size(px(13.))
                                        .text_color(theme.text),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .whitespace_nowrap()
                                        .child("本会话始终允许"),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-reject-{}", card.id)))
                            .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                            .h(px(30.))
                            .px(px(14.))
                            .rounded(theme.r_control)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(err_sig.border)
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .hover(|s| s.bg(err_sig.bg))
                            .active(move |s| s.bg(press_danger_bg))
                            .on_click(move |_, _window, cx| {
                                cx.stop_propagation();
                                let _ = reject_shell.update(cx, |this, cx| {
                                    this.resolve_approval(
                                        reject_thread.clone(),
                                        reject_id.clone(),
                                        false,
                                        None,
                                        cx,
                                    );
                                });
                            })
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(13.))
                                    .text_color(err_sig.ink),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(err_sig.ink)
                                    .child(detail.target.reject_label()),
                            ),
                    ),
            )
        })
        .when_some(resolved_summary, |col, summary| {
            col.child(render_resolution_audit_strip(
                theme,
                &summary,
                positive,
                positive.then_some(approve_sweep).flatten(),
            ))
        })
}

fn render_question_body(
    theme: &GpuiTheme,
    thread_id: &str,
    card: &InteractionCard,
    detail: &QuestionDetail,
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let pending = card.is_pending();
    let can_submit = card.can_submit_question();
    let resolved_summary = card.resolution_summary();
    let positive = card.resolution.as_ref().is_some_and(|r| r.is_positive());

    let submit_shell = shell.clone();
    let submit_thread = thread_id.to_string();
    let submit_id = card.id.clone();

    let cancel_shell = shell.clone();
    let cancel_thread = thread_id.to_string();
    let cancel_id = card.id.clone();

    let is_multi_prompt = detail.has_structured_prompts();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(9.))
        // Multi-question independent sections (`WO-063`) OR legacy single-question layout
        .when(is_multi_prompt, |col| {
            col.children(detail.prompts.iter().enumerate().map(|(pi, item)| {
                render_prompt_section(theme, thread_id, &card.id, pi, item, pending, shell.clone())
            }))
        })
        .when(!is_multi_prompt, |col| {
            col.child(
                div()
                    .text_size(px(theme.typo.ui_size))
                    .line_height(px(theme.typo.ui_line_height))
                    .text_color(theme.text_muted)
                    .child(detail.prompt.clone()),
            )
            // Selectable single-select / multi-select option rows
            .when(!detail.options.is_empty(), |col| {
                col.child(render_question_options_list(
                    theme,
                    thread_id,
                    &card.id,
                    &detail.options,
                    &detail.draft_selected,
                    detail.multi_select,
                    pending,
                    None,
                    shell.clone(),
                ))
            })
            // Optional free-text custom input (single-line Input or multiline Textarea for Pi `editor`)
            .when(
                pending && detail.allow_free_text && detail.multiline,
                |col| {
                    col.when_some(question_textarea.clone(), |c, textarea_entity| {
                        c.child(render_question_textarea_box(theme, textarea_entity))
                    })
                },
            )
            .when(
                pending && detail.allow_free_text && !detail.multiline,
                |col| {
                    col.when_some(question_input.clone(), |c, input_entity| {
                        c.child(render_question_input_box(theme, input_entity))
                    })
                },
            )
        })
        // Pending Submit / Cancel buttons OR immutable audit trail
        .when(pending, |col| {
            col.child(
                div()
                    .pt(px(2.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-submit-q-{}", card.id)))
                            .h(px(30.))
                            .px(px(14.))
                            .rounded(theme.r_control)
                            .bg(if can_submit { theme.ink } else { theme.inset })
                            .border_1()
                            .border_color(if can_submit { theme.ink } else { theme.line })
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .when(can_submit, |btn| {
                                let press_ink_bg = theme.press_ink_bg();
                                btn.cursor_pointer()
                                    .hover(|s| s.opacity(0.9))
                                    .active(move |s| s.bg(press_ink_bg))
                                    .on_click(move |_, _window, cx| {
                                        cx.stop_propagation();
                                        let _ = submit_shell.update(cx, |this, cx| {
                                            this.submit_question(
                                                submit_thread.clone(),
                                                submit_id.clone(),
                                                cx,
                                            );
                                        });
                                    })
                            })
                            .child(svg().path(IconName::Check.path()).size(px(13.)).text_color(
                                if can_submit {
                                    theme.ink_fg
                                } else {
                                    theme.text_ghost
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if can_submit {
                                        theme.ink_fg
                                    } else {
                                        theme.text_ghost
                                    })
                                    .child("提交"),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-cancel-q-{}", card.id)))
                            .h(px(30.))
                            .px(px(12.))
                            .rounded(theme.r_control)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(move |_, _window, cx| {
                                cx.stop_propagation();
                                let _ = cancel_shell.update(cx, |this, cx| {
                                    this.cancel_question(
                                        cancel_thread.clone(),
                                        cancel_id.clone(),
                                        cx,
                                    );
                                });
                            })
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .text_color(theme.text_muted)
                                    .child("取消"),
                            ),
                    ),
            )
        })
        .when_some(resolved_summary, |col, summary| {
            col.child(render_resolution_audit_strip(
                theme, &summary, positive, None,
            ))
        })
}

fn render_prompt_section(
    theme: &GpuiTheme,
    thread_id: &str,
    card_id: &str,
    prompt_index: usize,
    item: &QuestionPromptItem,
    pending: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let header_text = item.header.trim().to_string();
    let mode_badge = if item.options.is_empty() {
        "输入"
    } else if item.is_multi_select {
        "多选"
    } else {
        "单选"
    };

    div()
        .id(SharedString::from(format!(
            "q-prompt-section-{card_id}-{prompt_index}"
        )))
        .w_full()
        .p(px(10.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(7.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .min_w(px(0.))
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(format!("Q{}", prompt_index + 1)),
                                ),
                        )
                        .when(!header_text.is_empty(), |row| {
                            row.child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(header_text),
                            )
                        }),
                )
                .child(
                    div()
                        .px(px(6.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(mode_badge),
                        ),
                ),
        )
        .when(!item.question.trim().is_empty(), |col| {
            col.child(
                div()
                    .text_size(px(theme.typo.ui_size))
                    .line_height(px(theme.typo.ui_line_height))
                    .text_color(theme.text_muted)
                    .child(item.question.clone()),
            )
        })
        .when(!item.options.is_empty(), |col| {
            col.child(render_question_options_list(
                theme,
                thread_id,
                card_id,
                &item.options,
                &item.selected_option_ids,
                item.is_multi_select,
                pending,
                Some(prompt_index),
                shell.clone(),
            ))
        })
        .when(pending && item.allow_free_text, |col| {
            col.child(QuestionPromptFreeTextInput {
                theme: theme.clone(),
                interaction_id: card_id.to_string(),
                prompt_index,
                multiline: item.multiline,
                shell,
            })
        })
}

#[allow(clippy::too_many_arguments)]
fn render_question_options_list(
    theme: &GpuiTheme,
    thread_id: &str,
    card_id: &str,
    options: &[QuestionOption],
    selected: &[String],
    multi_select: bool,
    pending: bool,
    prompt_index: Option<usize>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.))
        .children(options.iter().map(|opt| {
            let is_selected = selected.iter().any(|id| id == &opt.id);
            let opt_shell = shell.clone();
            let opt_thread = thread_id.to_string();
            let opt_card = card_id.to_string();
            let opt_id = opt.id.clone();

            let marker_icon = match (multi_select, is_selected) {
                (false, true) => IconName::CircleDot,
                (false, false) => IconName::Circle,
                (true, true) => IconName::SquareCheck,
                (true, false) => IconName::Square,
            };

            let row_id = match prompt_index {
                Some(pi) => format!("q-opt-{}-{}-{}", card_id, pi, opt.id),
                None => format!("q-opt-{}-{}", card_id, opt.id),
            };

            div()
                .id(SharedString::from(row_id))
                .w_full()
                .px(px(10.))
                .py(px(8.))
                .rounded(theme.r_control)
                .bg(if is_selected {
                    theme.active
                } else {
                    theme.panel
                })
                .border_1()
                .border_color(if is_selected {
                    theme.line_strong
                } else {
                    theme.line
                })
                .when(pending, |row| {
                    row.cursor_pointer()
                        .hover(|s| {
                            if is_selected {
                                s.bg(theme.active)
                            } else {
                                s.bg(theme.hover)
                            }
                        })
                        .active(|s| s.bg(theme.active))
                        .on_click(move |_, _window, cx| {
                            cx.stop_propagation();
                            let _ = opt_shell.update(cx, |this, cx| {
                                this.toggle_question_option(
                                    opt_thread.clone(),
                                    opt_card.clone(),
                                    opt_id.clone(),
                                    cx,
                                );
                            });
                        })
                })
                .flex()
                .flex_row()
                .items_start()
                .gap(px(8.))
                .child(
                    svg()
                        .path(marker_icon.path())
                        .size(px(14.))
                        .mt(px(2.))
                        .flex_shrink_0()
                        .text_color(if is_selected {
                            theme.text
                        } else {
                            theme.text_faint
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_size))
                                .font_weight(if is_selected {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::MEDIUM
                                })
                                .text_color(theme.text)
                                .child(opt.label.clone()),
                        )
                        .when_some(opt.description.as_deref(), |col, desc| {
                            col.child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .text_color(theme.text_faint)
                                    .child(desc.to_string()),
                            )
                        }),
                )
        }))
}

fn render_question_input_box(
    theme: &GpuiTheme,
    input_entity: Entity<InputState>,
) -> impl IntoElement {
    div()
        .w_full()
        .h(px(34.))
        .px(px(10.))
        .rounded(theme.r_control)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .text_size(px(theme.typo.ui_size))
        .child(
            Input::new(&input_entity)
                .appearance(false)
                .bordered(false)
                .text_size(px(theme.typo.ui_size)),
        )
}

fn render_question_textarea_box(
    theme: &GpuiTheme,
    textarea_entity: Entity<TextareaState>,
) -> impl IntoElement {
    div()
        .w_full()
        .min_h(px(84.))
        .p(px(10.))
        .rounded(theme.r_control)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .font(theme.fonts.mono_font.clone())
        .text_size(px(theme.typo.ui_size))
        .line_height(px(theme.typo.ui_line_height))
        .child(
            Textarea::new(&textarea_entity)
                .appearance(false)
                .bordered(false)
                .text_size(px(theme.typo.ui_size)),
        )
}

#[derive(IntoElement)]
struct QuestionPromptFreeTextInput {
    theme: GpuiTheme,
    interaction_id: String,
    prompt_index: usize,
    multiline: bool,
    shell: WeakEntity<WorkbenchShell>,
}

impl RenderOnce for QuestionPromptFreeTextInput {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = question_input_key(&self.interaction_id, Some(self.prompt_index));
        let Some(shell_entity) = self.shell.upgrade() else {
            return div().into_any_element();
        };
        let shell_read = shell_entity.read(cx);
        if self.multiline {
            if let Some(ta) = shell_read.question_textarea_for(&key) {
                return render_question_textarea_box(&self.theme, ta).into_any_element();
            }
        } else if let Some(inp) = shell_read.question_input_for(&key) {
            return render_question_input_box(&self.theme, inp).into_any_element();
        }
        div().into_any_element()
    }
}

fn render_resolution_audit_strip(
    theme: &GpuiTheme,
    summary: &str,
    positive: bool,
    approve_sweep: Option<f32>,
) -> impl IntoElement {
    let sig = theme.signal(if positive {
        SignalPriority::Success
    } else {
        SignalPriority::Idle
    });
    div()
        .relative()
        .overflow_hidden()
        .w_full()
        .px(px(10.))
        .py(px(7.))
        .rounded(theme.r_control)
        .bg(sig.bg)
        .border_1()
        .border_color(sig.border)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .when_some(approve_sweep, |strip, p| {
            let bar_w = 0.28_f32;
            let left = (-bar_w + (1.0 + bar_w) * p).clamp(0.0, 1.0);
            strip.child(
                div()
                    .absolute()
                    .bottom_0()
                    .left(gpui::relative(left))
                    .w(gpui::relative(bar_w))
                    .h(px(1.5))
                    .bg(theme.signal_success),
            )
        })
        .child(
            svg()
                .path(if positive {
                    IconName::CircleCheck.path()
                } else {
                    IconName::CircleX.path()
                })
                .size(px(13.))
                .flex_shrink_0()
                .text_color(sig.ink),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(sig.ink)
                .child(summary.to_string()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::UnifiedDiffFile;

    #[test]
    fn wo_095_humor_pools_have_174_unique_nonempty_lines() {
        let pools = [
            HUMOR_RUNNING,
            HUMOR_SUCCEEDED,
            HUMOR_PARTIAL,
            HUMOR_FAILED,
            HUMOR_THINKING,
            HUMOR_THOUGHT_DONE,
            HUMOR_WAITING_USER,
            HUMOR_CONTEXT_MAINTENANCE,
        ];
        assert_eq!(
            pools.map(|pool| pool.len()),
            [34, 35, 20, 15, 25, 15, 15, 15]
        );
        let mut seen = std::collections::HashSet::new();
        for line in pools.into_iter().flatten() {
            assert!(!line.trim().is_empty());
            assert!(seen.insert(line), "duplicate quip: {line}");
        }
        assert_eq!(seen.len(), 174);
    }

    #[test]
    fn wo_074_disabled_copy_preserves_standard_sentence() {
        let status = SummaryStatus::new(ToolGroupAggregateStatus::AllSucceeded, 0, 0);
        let standard = "读取 1 个文件 · 运行 2 条命令";
        assert_eq!(
            format_collapsed_process_sentence(
                "group-074",
                status,
                CollapsedProcessHumorContext::default(),
                standard.into(),
                "3 步",
                false,
            ),
            standard
        );
        let reasoning = sample_tool(
            "r-off",
            ToolCategory::Agent,
            "reasoning",
            "agy 思考过程",
            ToolStatus::Succeeded,
            None,
        );
        assert_eq!(single_tool_rail_humor_copy(&reasoning, false, false), None);
        assert_eq!(single_tool_rail_humor_copy(&reasoning, false, true), None);
    }

    #[test]
    fn wo_074_collapsed_copy_is_stable_by_key_and_status_with_optional_breakdown() {
        use ToolGroupAggregateStatus::*;

        let default_ctx = CollapsedProcessHumorContext::default();
        // FNV-1a 64("turn-074") = 0x89c29cb579b05824.
        for (status, expected) in [
            (SummaryStatus::new(Running, 1, 0), HUMOR_RUNNING[18]),
            (SummaryStatus::new(Running, 0, 0), HUMOR_WAITING_USER[9]),
            (SummaryStatus::new(Running, 1, 1), HUMOR_RUNNING[18]),
            (SummaryStatus::new(AllSucceeded, 0, 0), HUMOR_SUCCEEDED[14]),
            (SummaryStatus::new(PartialError, 0, 1), HUMOR_PARTIAL[4]),
            (SummaryStatus::new(AllFailed, 0, 2), HUMOR_FAILED[9]),
        ] {
            let sentence = |stats| {
                format_collapsed_process_sentence(
                    "turn-074",
                    status,
                    default_ctx,
                    String::new(),
                    stats,
                    true,
                )
            };
            assert_eq!(sentence(""), expected);
            let first = sentence("2 次读文件");
            assert_eq!(first, format!("{expected} · 2 次读文件"));
            assert_eq!(sentence("2 次读文件"), first);
            assert_eq!(
                sentence("3 次读文件 · 1 次命令"),
                format!("{expected} · 3 次读文件 · 1 次命令")
            );
        }

        let status = SummaryStatus::new(AllSucceeded, 0, 0);
        assert_eq!(
            format_collapsed_process_sentence(
                "group-074",
                status,
                default_ctx,
                String::new(),
                "",
                true,
            ),
            HUMOR_SUCCEEDED[16]
        );
    }

    #[test]
    fn wo_095_new_four_humor_states_route_to_exact_pools() {
        // 1. Thinking: running single reasoning rail item, live reasoning-only turn, running footer.
        let running_reasoning = sample_tool(
            "r-run",
            ToolCategory::Agent,
            "reasoning",
            "正在思考…",
            ToolStatus::Running,
            None,
        );
        let thinking_single = single_tool_rail_humor_copy(&running_reasoning, true, false)
            .expect("collapsed running reasoning should use HUMOR_THINKING");
        assert!(HUMOR_THINKING.contains(&thinking_single));

        let live_reasoning_turn =
            summarize_turn_process(&[TranscriptItem::tool_call(running_reasoning.clone())]);
        let live_reasoning_sentence = format_collapsed_process_sentence(
            "turn-thinking",
            live_reasoning_turn.display_status_for_live(true),
            live_reasoning_turn.humor_context(),
            String::new(),
            "",
            true,
        );
        assert!(HUMOR_THINKING.contains(&live_reasoning_sentence.as_str()));

        let footer_thinking = format_running_footer_humor("footer-095", false, false, "3秒");
        let footer_thinking_quip = footer_thinking
            .strip_suffix(" · 3秒")
            .expect("footer should keep elapsed suffix");
        assert!(HUMOR_THINKING.contains(&footer_thinking_quip));

        let footer_running = format_running_footer_humor("footer-095", false, true, "4秒");
        let footer_running_quip = footer_running
            .strip_suffix(" · 4秒")
            .expect("running footer should keep elapsed suffix");
        assert!(HUMOR_RUNNING.contains(&footer_running_quip));
        assert!(!HUMOR_THINKING.contains(&footer_running_quip));

        // 2. ThoughtDone: succeeded single reasoning rail item & completed reasoning-only turn.
        let mut done_reasoning = sample_tool(
            "r-done",
            ToolCategory::Agent,
            "reasoning",
            "agy 思考过程",
            ToolStatus::Succeeded,
            Some(420),
        );
        let thought_done_single = single_tool_rail_humor_copy(&done_reasoning, true, false)
            .expect("collapsed succeeded reasoning should use HUMOR_THOUGHT_DONE");
        assert!(HUMOR_THOUGHT_DONE.contains(&thought_done_single));
        // When active turn is waiting for user confirmation, single reasoning rail must prefer WaitingUser.
        let waiting_single = single_tool_rail_humor_copy(&done_reasoning, true, true)
            .expect("waiting reasoning rail should use HUMOR_WAITING_USER");
        assert!(HUMOR_WAITING_USER.contains(&waiting_single));
        assert!(!HUMOR_THOUGHT_DONE.contains(&waiting_single));
        done_reasoning.expanded = true;
        assert_eq!(single_tool_rail_humor_copy(&done_reasoning, true, false), None);
        assert_eq!(single_tool_rail_humor_copy(&done_reasoning, true, true), None);
        done_reasoning.expanded = false;

        let done_reasoning_turn =
            summarize_turn_process(&[TranscriptItem::tool_call(done_reasoning)]);
        let done_reasoning_sentence = format_collapsed_process_sentence(
            "turn-thought-done",
            done_reasoning_turn.display_status_for_live(false),
            done_reasoning_turn.humor_context(),
            String::new(),
            "",
            true,
        );
        assert!(HUMOR_THOUGHT_DONE.contains(&done_reasoning_sentence.as_str()));

        // 3. WaitingUser: pending interaction takes priority over running and prior failures.
        let failed_exec = sample_tool(
            "exec-fail",
            ToolCategory::Exec,
            "shell",
            "cargo test",
            ToolStatus::Failed,
            Some(50),
        );
        let pending_turn = summarize_turn_process(&[
            TranscriptItem::tool_call(failed_exec.clone()),
            TranscriptItem::interaction("i-wait", sample_approval_card("approval-095", None)),
        ]);
        assert_eq!(pending_turn.pending_interaction_count, 1);
        for live in [true, false] {
            let waiting_sentence = format_collapsed_process_sentence(
                "turn-wait",
                pending_turn.display_status_for_live(live),
                pending_turn.humor_context(),
                String::new(),
                "",
                true,
            );
            assert!(
                HUMOR_WAITING_USER.contains(&waiting_sentence.as_str()),
                "live={live} got {waiting_sentence}"
            );
            assert!(!HUMOR_RUNNING.contains(&waiting_sentence.as_str()));
        }
        // Live ToolGroup in a NeedsAttention / pending-interaction turn must also route to WaitingUser.
        let theme = test_theme(ThemeMode::Dark);
        let ok_exec = sample_tool(
            "exec-ok",
            ToolCategory::Exec,
            "shell",
            "git status",
            ToolStatus::Succeeded,
            Some(20),
        );
        let waiting_group_records = [ok_exec, failed_exec];
        let waiting_group = summarize_tool_call_group(&waiting_group_records);
        let waiting_group_status = waiting_group.display_status_for_live(true, true);
        assert!(waiting_group_status.waiting_user);
        assert_eq!(
            waiting_group_status.icon(&theme, IconName::Layers, false),
            (IconName::Layers, theme.signal_pending)
        );
        assert_eq!(
            waiting_group_status.badge(&theme, None),
            Some(("等待交互".into(), theme.signal_pending))
        );
        let waiting_group_sentence = format_collapsed_tool_group_sentence(
            "group-wait",
            &waiting_group_records,
            &waiting_group,
            true,
            true,
            true,
        );
        let waiting_group_quip = waiting_group_sentence
            .split(" · ")
            .next()
            .expect("group sentence has quip");
        assert!(HUMOR_WAITING_USER.contains(&waiting_group_quip));
        assert!(!HUMOR_RUNNING.contains(&waiting_group_quip));
        // Historical group ignores waiting_user=true.
        let settled_group_status = waiting_group.display_status_for_live(false, true);
        assert!(!settled_group_status.waiting_user);
        assert_eq!(
            settled_group_status.outcome,
            ToolGroupAggregateStatus::PartialError
        );

        let footer_waiting = format_running_footer_humor("footer-095", true, true, "8秒");
        let footer_waiting_quip = footer_waiting
            .strip_suffix(" · 8秒")
            .expect("waiting footer should keep elapsed suffix");
        assert!(HUMOR_WAITING_USER.contains(&footer_waiting_quip));

        // 4. ContextMaintenance: single bili context item & all_context tool group.
        let ctx_ok = sample_tool(
            "ctx-1",
            ToolCategory::Agent,
            "mcp:bili__compress",
            "bili · compress",
            ToolStatus::Succeeded,
            Some(30),
        );
        let ctx_run = sample_tool(
            "ctx-2",
            ToolCategory::Agent,
            "mcp:bili__search_context",
            "bili · search_context",
            ToolStatus::Running,
            None,
        );
        let ctx_fail = sample_tool(
            "ctx-3",
            ToolCategory::Agent,
            "mcp:bili__compress",
            "bili unreachable",
            ToolStatus::Failed,
            Some(10),
        );
        assert!(
            HUMOR_CONTEXT_MAINTENANCE
                .contains(&single_tool_rail_humor_copy(&ctx_ok, true, false).unwrap())
        );
        assert!(
            HUMOR_CONTEXT_MAINTENANCE
                .contains(&single_tool_rail_humor_copy(&ctx_run, true, false).unwrap())
        );
        assert_eq!(single_tool_rail_humor_copy(&ctx_fail, true, false), None);

        let ctx_group_done = summarize_tool_call_group(&[ctx_ok.clone(), ctx_ok.clone()]);
        let ctx_group_ctx = CollapsedProcessHumorContext {
            waiting_user: false,
            only_reasoning: false,
            all_context: true,
        };
        for live in [true, false] {
            let sentence = format_collapsed_process_sentence(
                "group-ctx",
                ctx_group_done.display_status_for_live(live, false),
                ctx_group_ctx,
                String::new(),
                "",
                true,
            );
            assert!(
                HUMOR_CONTEXT_MAINTENANCE.contains(&sentence.as_str()),
                "live={live} got {sentence}"
            );
        }
    }

    #[test]
    fn wo_095_live_turn_never_flips_to_terminal_status_in_tool_gaps() {
        let theme = test_theme(ThemeMode::Dark);
        let ok1 = sample_tool(
            "ok-1",
            ToolCategory::Read,
            "read_file",
            "src/lib.rs",
            ToolStatus::Succeeded,
            Some(15),
        );
        let ok2 = sample_tool(
            "ok-2",
            ToolCategory::Exec,
            "shell",
            "git status",
            ToolStatus::Succeeded,
            Some(40),
        );
        let err1 = sample_tool(
            "err-1",
            ToolCategory::Exec,
            "shell",
            "rg missing",
            ToolStatus::Failed,
            Some(25),
        );

        // Case 1: Only succeeded tools (succeeded=2, running=0) during tool gap.
        let succeeded_gap = summarize_turn_process(&[
            TranscriptItem::tool_call(ok1.clone()),
            TranscriptItem::tool_call(ok2.clone()),
        ]);
        assert_eq!(
            (succeeded_gap.succeeded_count, succeeded_gap.running_count),
            (2, 0)
        );
        let live_status = succeeded_gap.display_status_for_live(true);
        assert_eq!(live_status.outcome, ToolGroupAggregateStatus::Running);
        assert!(live_status.should_pulse);
        assert_eq!(
            live_status.icon(&theme, IconName::Sparkles, false),
            (IconName::Sparkles, theme.signal_running)
        );
        assert_eq!(
            live_status.badge(&theme, None),
            Some(("运行中".into(), theme.signal_running_ink))
        );
        let live_copy = format_collapsed_process_sentence(
            "turn-live-gap",
            live_status,
            succeeded_gap.humor_context(),
            String::new(),
            "",
            true,
        );
        assert!(HUMOR_RUNNING.contains(&live_copy.as_str()));
        assert!(!HUMOR_SUCCEEDED.contains(&live_copy.as_str()));
        assert!(!HUMOR_PARTIAL.contains(&live_copy.as_str()));
        assert!(!HUMOR_FAILED.contains(&live_copy.as_str()));

        // Same key with changed breakdown must keep the exact same humorous quip while live.
        let live_with_b1 = format_collapsed_process_sentence(
            "turn-live-gap",
            live_status,
            succeeded_gap.humor_context(),
            String::new(),
            "1 次读文件",
            true,
        );
        let live_with_b2 = format_collapsed_process_sentence(
            "turn-live-gap",
            live_status,
            succeeded_gap.humor_context(),
            String::new(),
            "1 次读文件 · 1 次命令",
            true,
        );
        assert_eq!(live_with_b1, format!("{live_copy} · 1 次读文件"));
        assert_eq!(live_with_b2, format!("{live_copy} · 1 次读文件 · 1 次命令"));

        // Settling turn_is_live=false transitions once to AllSucceeded + HUMOR_SUCCEEDED.
        let settled_ok = succeeded_gap.display_status_for_live(false);
        assert_eq!(settled_ok.outcome, ToolGroupAggregateStatus::AllSucceeded);
        assert!(!settled_ok.should_pulse);
        let settled_ok_copy = format_collapsed_process_sentence(
            "turn-live-gap",
            settled_ok,
            succeeded_gap.humor_context(),
            String::new(),
            "",
            true,
        );
        assert!(HUMOR_SUCCEEDED.contains(&settled_ok_copy.as_str()));

        // Case 2: Failed tool present (failed=1, running=0) during tool gap must stay Running.
        let all_failed_gap = summarize_turn_process(&[TranscriptItem::tool_call(err1.clone())]);
        assert_eq!(
            (all_failed_gap.failed_count, all_failed_gap.running_count),
            (1, 0)
        );
        let live_fail_status = all_failed_gap.display_status_for_live(true);
        assert_eq!(live_fail_status.outcome, ToolGroupAggregateStatus::Running);
        assert!(live_fail_status.should_pulse);
        let live_fail_copy = format_collapsed_process_sentence(
            "turn-live-fail",
            live_fail_status,
            all_failed_gap.humor_context(),
            String::new(),
            "",
            true,
        );
        assert!(HUMOR_RUNNING.contains(&live_fail_copy.as_str()));
        assert!(!HUMOR_FAILED.contains(&live_fail_copy.as_str()));
        assert!(!HUMOR_PARTIAL.contains(&live_fail_copy.as_str()));

        let settled_fail = all_failed_gap.display_status_for_live(false);
        assert_eq!(settled_fail.outcome, ToolGroupAggregateStatus::AllFailed);
        assert!(!settled_fail.should_pulse);
        let settled_fail_copy = format_collapsed_process_sentence(
            "turn-live-fail",
            settled_fail,
            all_failed_gap.humor_context(),
            String::new(),
            "",
            true,
        );
        assert!(HUMOR_FAILED.contains(&settled_fail_copy.as_str()));

        // Case 3: Partial failure (succeeded=1, failed=1, running=0) stays Running while live.
        let partial_gap = summarize_turn_process(&[
            TranscriptItem::tool_call(ok1.clone()),
            TranscriptItem::tool_call(err1.clone()),
        ]);
        let live_partial_status = partial_gap.display_status_for_live(true);
        assert_eq!(
            live_partial_status.outcome,
            ToolGroupAggregateStatus::Running
        );
        assert!(live_partial_status.should_pulse);
        let live_partial_copy = format_collapsed_process_sentence(
            "turn-live-partial",
            live_partial_status,
            partial_gap.humor_context(),
            String::new(),
            "",
            true,
        );
        assert!(HUMOR_RUNNING.contains(&live_partial_copy.as_str()));
        assert!(!HUMOR_PARTIAL.contains(&live_partial_copy.as_str()));

        let settled_partial = partial_gap.display_status_for_live(false);
        assert_eq!(
            settled_partial.outcome,
            ToolGroupAggregateStatus::PartialError
        );
        assert!(!settled_partial.should_pulse);
        let settled_partial_copy = format_collapsed_process_sentence(
            "turn-live-partial",
            settled_partial,
            partial_gap.humor_context(),
            String::new(),
            "",
            true,
        );
        assert!(HUMOR_PARTIAL.contains(&settled_partial_copy.as_str()));

        // Case 4: Reasoning-only gap (reasoning=1, succeeded=1, running=0) stays Thinking while live.
        let reasoning_done = sample_tool(
            "r-gap",
            ToolCategory::Agent,
            "reasoning",
            "agy 思考过程",
            ToolStatus::Succeeded,
            Some(120),
        );
        let reasoning_gap = summarize_turn_process(&[TranscriptItem::tool_call(reasoning_done)]);
        let live_reasoning = reasoning_gap.display_status_for_live(true);
        assert_eq!(live_reasoning.outcome, ToolGroupAggregateStatus::Running);
        assert!(live_reasoning.should_pulse);
        let live_reasoning_copy = format_collapsed_process_sentence(
            "turn-live-reasoning",
            live_reasoning,
            reasoning_gap.humor_context(),
            String::new(),
            "",
            true,
        );
        assert!(HUMOR_THINKING.contains(&live_reasoning_copy.as_str()));
        assert!(!HUMOR_THOUGHT_DONE.contains(&live_reasoning_copy.as_str()));
        assert!(!HUMOR_SUCCEEDED.contains(&live_reasoning_copy.as_str()));

        // Case 5: ToolCallGroupSummary obeys the exact same anti-flip rule.
        let group_ok = summarize_tool_call_group(&[ok1.clone(), ok2]);
        assert_eq!(
            group_ok.display_status_for_live(true, false).outcome,
            ToolGroupAggregateStatus::Running
        );
        assert!(group_ok.display_status_for_live(true, false).should_pulse);
        assert_eq!(
            group_ok.display_status_for_live(false, false).outcome,
            ToolGroupAggregateStatus::AllSucceeded
        );
        let group_partial = summarize_tool_call_group(&[ok1, err1]);
        assert_eq!(
            group_partial.display_status_for_live(true, false).outcome,
            ToolGroupAggregateStatus::Running
        );
        assert_eq!(
            group_partial.display_status_for_live(false, false).outcome,
            ToolGroupAggregateStatus::PartialError
        );
    }

    #[test]
    fn wo037_header_keeps_failure_without_copying_output() {
        let mut tool = sample_tool(
            "exit",
            ToolCategory::Exec,
            "shell",
            "check",
            ToolStatus::Failed,
            None,
        );
        tool.payload = ToolPayload::Command {
            command: "check".into(),
            output: "x".repeat(50000),
            exit_code: Some(17),
            cwd: None,
        };
        let header = tool_header(&tool);
        assert_eq!(failure_label(&header).as_deref(), Some("退出码 17"));
        assert_eq!(tool_sentence(&header), ("运行", "check".to_owned()));
        assert!(output_text(&header.payload).is_empty());
        let failed = summarize_turn_process(&[TranscriptItem::ToolCall(header)]);
        assert_eq!(
            failed.failure,
            Some(("exit".to_owned(), "退出码 17".to_owned()))
        );
    }

    #[test]
    fn wo037_output_pages_preserve_utf8_and_stop_at_first_budget() {
        let lines = "行\r\n".repeat(201);
        let end = output_page_end(&lines, 0);
        assert_eq!(&lines[end..], "行\r\n");
        assert_eq!(output_page_end(&lines, end), lines.len());
        let huge = format!("{}🦀\n末行", "x".repeat(32767));
        let end = output_page_end(&huge, 0);
        assert_eq!(end, 32767);
        assert_eq!(&huge[end..output_page_end(&huge, end)], "🦀\n末行");
        assert_eq!(output_page_end("", 0), 0);
        assert_eq!(output_page_end(&"a\n".repeat(200), 0), 400);
    }

    fn sample_tool(
        id: &str,
        category: ToolCategory,
        tool_name: &str,
        summary: &str,
        status: ToolStatus,
        duration_ms: Option<u64>,
    ) -> ToolCallRecord {
        ToolCallRecord {
            id: id.to_string(),
            category,
            tool_name: tool_name.to_string(),
            summary: summary.to_string(),
            status,
            line_count: None,
            duration_ms,
            payload: ToolPayload::Text {
                detail: String::new(),
            },
            expanded: false,
        }
    }

    #[test]
    fn summarize_tool_call_group_aggregates_mixed_categories_and_reasoning() {
        let mut edit_rec = sample_tool(
            "t-edit",
            ToolCategory::Edit,
            "edit_file",
            "crates/app/src/cards/mod.rs",
            ToolStatus::Succeeded,
            Some(320),
        );
        edit_rec.payload = ToolPayload::Diff {
            files: vec![UnifiedDiffFile {
                path: "crates/app/src/cards/mod.rs".to_string(),
                additions: 24,
                deletions: 6,
                hunks: Vec::new(),
                confirmed: true,
            }],
        };

        let records = vec![
            sample_tool(
                "t-reason",
                ToolCategory::Agent,
                "reasoning",
                "规划工具卡片合并方案",
                ToolStatus::Succeeded,
                Some(450),
            ),
            sample_tool(
                "t-read-1",
                ToolCategory::Read,
                "read_file",
                "crates/app/src/thread/mod.rs",
                ToolStatus::Succeeded,
                Some(120),
            ),
            sample_tool(
                "t-read-2",
                ToolCategory::Read,
                "read_file",
                "crates/app/src/cards/mod.rs",
                ToolStatus::Succeeded,
                Some(110),
            ),
            edit_rec,
        ];

        let summary = summarize_tool_call_group(&records);
        assert_eq!(summary.total_count, 4);
        assert_eq!(summary.succeeded_count, 4);
        assert_eq!(summary.running_count, 0);
        assert_eq!(summary.failed_count, 0);
        assert_eq!(summary.status, ToolGroupAggregateStatus::AllSucceeded);
        assert_eq!(
            summary.distinct_kinds,
            vec![
                ToolGroupKind::Reasoning,
                ToolGroupKind::Read,
                ToolGroupKind::Edit,
            ]
        );
        assert_eq!(
            summary.category_breakdown,
            "1 次思考 · 2 次读文件 · 1 次编辑"
        );
        assert_eq!(summary.headline, "已执行 4 项工具调用");
        assert_eq!(summary.diff_stats, Some((24, 6)));
        assert_eq!(summary.total_duration_label.as_deref(), Some("1s"));
    }

    #[test]
    fn summarize_tool_call_group_prioritizes_running_then_failed_status() {
        let records = vec![
            sample_tool(
                "t-1",
                ToolCategory::Exec,
                "run_command",
                "cargo check",
                ToolStatus::Failed,
                Some(800),
            ),
            sample_tool(
                "t-2",
                ToolCategory::Exec,
                "run_command",
                "cargo test -p gpui-harness-workbench",
                ToolStatus::Running,
                None,
            ),
        ];

        let running_summary = summarize_tool_call_group(&records);
        assert_eq!(running_summary.status, ToolGroupAggregateStatus::Running);
        assert_eq!(running_summary.running_count, 1);
        assert_eq!(running_summary.failed_count, 1);
        assert_eq!(
            running_summary.active_tool_name.as_deref(),
            Some("run_command")
        );
        assert!(
            running_summary
                .subtitle
                .contains("cargo test -p gpui-harness-workbench")
        );

        let failed_only = vec![
            sample_tool(
                "t-1",
                ToolCategory::Read,
                "read_file",
                "Cargo.toml",
                ToolStatus::Succeeded,
                Some(50),
            ),
            sample_tool(
                "t-2",
                ToolCategory::Exec,
                "run_command",
                "cargo test",
                ToolStatus::Failed,
                Some(900),
            ),
        ];
        let error_summary = summarize_tool_call_group(&failed_only);
        assert_eq!(error_summary.status, ToolGroupAggregateStatus::PartialError);
        assert_eq!(error_summary.headline, "2 项工具调用 · 1 项失败");
        assert!(error_summary.subtitle.contains("失败：run_command"));
    }

    #[test]
    fn wo067_completed_groups_reserve_check_and_cross_for_uniform_results() {
        let theme = test_theme(ThemeMode::Light);
        let mut tool = sample_tool(
            "a",
            ToolCategory::Exec,
            "shell",
            "check",
            ToolStatus::Succeeded,
            None,
        );
        let success = summarize_tool_call_group(&[tool.clone(), tool.clone()]).display_status();
        assert_eq!(
            success.icon(&theme, IconName::Layers, false),
            (IconName::CircleCheck, theme.signal_success)
        );
        assert!(!success.should_pulse);
        assert_eq!(success.badge(&theme, None), None);

        tool.status = ToolStatus::Failed;
        tool.payload = ToolPayload::Command {
            command: "check".into(),
            output: String::new(),
            exit_code: Some(1),
            cwd: None,
        };
        for count in [1, 2] {
            let records = vec![tool.clone(); count];
            let group = summarize_tool_call_group(&records);
            assert_eq!(group.status, ToolGroupAggregateStatus::AllFailed);
            let turn = summarize_turn_process(
                &records
                    .into_iter()
                    .map(TranscriptItem::ToolCall)
                    .collect::<Vec<_>>(),
            );
            let status = turn.display_status();
            assert_eq!(status, group.display_status());
            assert_eq!(
                status.icon(&theme, IconName::Sparkles, false),
                (IconName::CircleX, theme.signal_error)
            );
            assert_eq!(status.severity(), CardRailSeverity::Error);
            assert!(!status.should_pulse);
            let (_, label) = turn.failure.as_ref().unwrap();
            let expected = if count == 1 {
                "退出码 1"
            } else {
                "2 条失败"
            };
            assert_eq!(
                status.badge(&theme, Some(label)),
                Some((expected.to_owned(), theme.signal_error_ink))
            );
        }
    }

    #[test]
    fn wo067_partial_failure_counts_tools_without_pulsing_after_completion() {
        let theme = test_theme(ThemeMode::Dark);
        let ok = sample_tool(
            "ok",
            ToolCategory::Exec,
            "shell",
            "read",
            ToolStatus::Succeeded,
            None,
        );
        let mut records = vec![ok; 35];
        records.push(sample_tool(
            "err",
            ToolCategory::Exec,
            "shell",
            "check",
            ToolStatus::Failed,
            None,
        ));
        let group = summarize_tool_call_group(&records);
        let items: Vec<_> = records.into_iter().map(TranscriptItem::ToolCall).collect();
        let turn = summarize_turn_process(&items);
        assert_eq!((turn.succeeded_count, turn.failed_count), (35, 1));
        assert_eq!(group.status, ToolGroupAggregateStatus::PartialError);
        let status = group.display_status();
        assert_eq!(status, turn.display_status());
        assert_eq!(
            status.icon(&theme, IconName::Layers, false),
            (IconName::CircleAlert, theme.signal_pending)
        );
        assert_eq!(status.severity(), CardRailSeverity::Warning);
        assert!(!status.should_pulse);
        assert_eq!(
            status.badge(&theme, Some("退出码 1")),
            Some(("1 条失败".into(), theme.signal_pending))
        );
    }

    #[test]
    fn wo067_live_summaries_pulse_and_flag_failures_while_active() {
        let theme = test_theme(ThemeMode::Dark);
        let running = sample_tool(
            "run",
            ToolCategory::Exec,
            "shell",
            "check",
            ToolStatus::Running,
            None,
        );
        let failed = sample_tool(
            "err",
            ToolCategory::Exec,
            "shell",
            "check",
            ToolStatus::Failed,
            None,
        );
        let group = summarize_tool_call_group(std::slice::from_ref(&running)).display_status();
        for icon in [IconName::Layers, IconName::FoldVertical] {
            assert_eq!(
                group.icon(&theme, icon, false),
                (icon, theme.signal_running)
            );
        }
        assert_eq!(
            group.badge(&theme, None),
            Some(("运行中".into(), theme.signal_running_ink))
        );
        assert!(group.should_pulse);

        let pending = TranscriptItem::interaction("i", sample_approval_card("approval", None));
        let waiting = summarize_turn_process(std::slice::from_ref(&pending)).display_status();
        assert_eq!(
            waiting.icon(&theme, IconName::Sparkles, false),
            (IconName::Sparkles, theme.signal_pending)
        );
        assert_eq!(
            waiting.badge(&theme, None),
            Some(("等待交互".into(), theme.signal_pending))
        );
        assert!(waiting.should_pulse);

        let live_group = summarize_tool_call_group(&[running, failed.clone()]);
        assert_eq!(live_group.status, ToolGroupAggregateStatus::Running);
        let live_turn = summarize_turn_process(&[pending, TranscriptItem::tool_call(failed)]);
        for status in [live_group.display_status(), live_turn.display_status()] {
            assert_eq!(
                status.icon(&theme, IconName::Sparkles, false),
                (IconName::CircleAlert, theme.signal_pending)
            );
            assert_eq!(status.severity(), CardRailSeverity::Warning);
            assert_eq!(
                status.badge(&theme, None),
                Some(("1 条失败".into(), theme.signal_pending))
            );
            assert!(status.should_pulse);
        }
    }

    #[test]
    fn summarize_tool_call_group_handles_empty_slice_safely() {
        let empty = summarize_tool_call_group(&[]);
        assert_eq!(empty.total_count, 0);
        assert_eq!(empty.status, ToolGroupAggregateStatus::AllSucceeded);
        assert!(empty.distinct_kinds.is_empty());
        assert!(empty.category_breakdown.is_empty());
        assert_eq!(empty.diff_stats, None);
        assert_eq!(empty.total_duration_label, None);
    }

    #[test]
    fn summarize_turn_process_aggregates_reasoning_tools_notes_and_failures() {
        let mut edit_rec = sample_tool(
            "t-edit",
            ToolCategory::Edit,
            "edit_file",
            "crates/app/src/thread/mod.rs",
            ToolStatus::Succeeded,
            Some(300),
        );
        edit_rec.payload = ToolPayload::Diff {
            files: vec![UnifiedDiffFile {
                path: "crates/app/src/thread/mod.rs".to_string(),
                additions: 42,
                deletions: 7,
                hunks: Vec::new(),
                confirmed: true,
            }],
        };

        let items = vec![
            TranscriptItem::tool_call(sample_tool(
                "t-reason",
                ToolCategory::Agent,
                "reasoning",
                "分析 turn 隔离方案",
                ToolStatus::Succeeded,
                Some(200),
            )),
            TranscriptItem::assistant("a-mid", "先读取源码核对结构。", "10:00", false),
            TranscriptItem::tool_call(sample_tool(
                "t-read",
                ToolCategory::Read,
                "read_file",
                "crates/app/src/thread/mod.rs",
                ToolStatus::Succeeded,
                Some(100),
            )),
            TranscriptItem::tool_call(edit_rec),
            TranscriptItem::tool_call(sample_tool(
                "t-exec-fail",
                ToolCategory::Exec,
                "run_command",
                "git diff",
                ToolStatus::Failed,
                Some(400),
            )),
            TranscriptItem::system_notice("n-1", "已重试一次", "10:01"),
        ];

        let summary = summarize_turn_process(&items);
        assert_eq!(summary.total_steps, 6);
        assert_eq!(summary.reasoning_count, 1);
        assert_eq!(summary.tool_count, 3);
        assert_eq!(summary.intermediate_text_count, 1);
        assert_eq!(summary.interaction_count, 0);
        assert_eq!(summary.notice_count, 1);
        assert_eq!(summary.succeeded_count, 3);
        assert_eq!(summary.failed_count, 1);
        assert_eq!(
            summary.distinct_kinds,
            vec![
                ToolGroupKind::Reasoning,
                ToolGroupKind::Read,
                ToolGroupKind::Edit,
                ToolGroupKind::Exec,
            ]
        );
        assert_eq!(
            summary.breakdown,
            "1 次思考 · 1 次读文件 · 1 次编辑 · 1 次命令 · 1 条过程说明 · 1 条状态提示"
        );
        assert_eq!(summary.diff_stats, Some((42, 7)));
        assert_eq!(summary.total_duration_label.as_deref(), Some("1s"));
    }

    #[test]
    fn summarize_turn_process_handles_empty_slice() {
        let empty = summarize_turn_process(&[]);
        assert_eq!(empty.total_steps, 0);
        assert_eq!(empty.reasoning_count, 0);
        assert_eq!(empty.tool_count, 0);
        assert_eq!(empty.intermediate_text_count, 0);
        assert_eq!(empty.succeeded_count, 0);
        assert_eq!(empty.failed_count, 0);
        assert!(empty.breakdown.is_empty());
        assert_eq!(empty.diff_stats, None);
        assert_eq!(empty.total_duration_label, None);
    }

    #[test]
    fn plan_diff_render_lines_truncates_large_multi_hunk_diff_and_supports_full_expand() {
        let mut raw = String::from("@@ -1,250 +1,250 @@");
        for i in 1..=250 {
            raw.push_str(&format!("\n+hunk1-line-{i}"));
        }
        raw.push_str("\n@@ -500,250 +500,250 @@");
        for i in 1..=250 {
            raw.push_str(&format!("\n+hunk2-line-{i}"));
        }
        raw.push_str("\n@@ -900,50 +900,50 @@");
        for i in 1..=50 {
            raw.push_str(&format!("\n+hunk3-line-{i}"));
        }

        let file = UnifiedDiffFile::from_unified_diff("src/large.rs", &raw, true);

        let capped = plan_diff_render_lines(&file, Some(DEFAULT_DIFF_MAX_RENDER_LINES));
        assert_eq!(capped.total_lines, 550);
        assert_eq!(capped.shown_lines, 400);
        assert_eq!(capped.omitted_lines, 150);
        assert_eq!(capped.visible_hunks, vec![(0, 250), (1, 150)]);

        let full = plan_diff_render_lines(&file, None);
        assert_eq!(full.total_lines, 550);
        assert_eq!(full.shown_lines, 550);
        assert_eq!(full.omitted_lines, 0);
        assert_eq!(full.visible_hunks, vec![(0, 250), (1, 250), (2, 50)]);
    }

    fn test_theme(mode: ThemeMode) -> GpuiTheme {
        use gpui::{Font, FontFallbacks, FontFeatures, FontStyle};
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
        GpuiTheme::new(mode, fonts)
    }

    fn sample_approval_card(
        id: &str,
        resolution: Option<InteractionResolution>,
    ) -> InteractionCard {
        use workbench_core::model::{ApprovalTargetKind, InteractionPayload};
        InteractionCard {
            id: id.to_string(),
            related_tool_id: None,
            title: "执行命令审批".to_string(),
            summary: "运行测试".to_string(),
            payload: InteractionPayload::Approval(ApprovalDetail {
                target: ApprovalTargetKind::Command,
                reason: Some("运行测试".to_string()),
                command: Some("cargo test".to_string()),
                cwd: None,
                diff_files: Vec::new(),
            }),
            resolution,
        }
    }

    #[test]
    fn wo021_card_rail_severity_and_line_colors_dark_and_light() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let theme = test_theme(mode);
            assert_eq!(
                card_rail_line_color(CardRailSeverity::Error, &theme),
                theme.signal_error.opacity(0.40)
            );
            assert_eq!(
                card_rail_line_color(CardRailSeverity::Warning, &theme),
                theme.signal_pending.opacity(0.40)
            );
            assert_eq!(
                card_rail_line_color(CardRailSeverity::Neutral, &theme),
                theme.line_strong
            );
        }

        // Single tool record rail severity
        let ok_tool = sample_tool(
            "t-ok",
            ToolCategory::Read,
            "read_file",
            "Cargo.toml",
            ToolStatus::Succeeded,
            Some(40),
        );
        let run_tool = sample_tool(
            "t-run",
            ToolCategory::Exec,
            "run_command",
            "cargo test",
            ToolStatus::Running,
            None,
        );
        let err_tool = sample_tool(
            "t-err",
            ToolCategory::Exec,
            "run_command",
            "cargo check",
            ToolStatus::Failed,
            Some(90),
        );
        assert_eq!(tool_record_rail_severity(&ok_tool), CardRailSeverity::Neutral);
        assert_eq!(
            tool_record_rail_severity(&run_tool),
            CardRailSeverity::Warning
        );
        assert_eq!(tool_record_rail_severity(&err_tool), CardRailSeverity::Error);

        // Only a fully failed group gets a red rail.
        assert_eq!(
            summarize_tool_call_group(&[ok_tool.clone(), ok_tool.clone()])
                .display_status()
                .severity(),
            CardRailSeverity::Neutral
        );
        assert_eq!(
            summarize_tool_call_group(&[ok_tool.clone(), run_tool.clone()])
                .display_status()
                .severity(),
            CardRailSeverity::Warning
        );
        assert_eq!(
            summarize_tool_call_group(&[ok_tool.clone(), run_tool.clone(), err_tool.clone()])
                .display_status()
                .severity(),
            CardRailSeverity::Warning
        );

        // Turn process rails follow the same rules, including pending interactions.
        let neutral_turn = summarize_turn_process(&[TranscriptItem::tool_call(ok_tool.clone())]);
        assert_eq!(
            neutral_turn.display_status().severity(),
            CardRailSeverity::Neutral
        );

        let running_turn = summarize_turn_process(&[
            TranscriptItem::tool_call(ok_tool.clone()),
            TranscriptItem::tool_call(run_tool.clone()),
        ]);
        assert_eq!(running_turn.running_count, 1);
        assert_eq!(
            running_turn.display_status().severity(),
            CardRailSeverity::Warning
        );

        let pending_interaction = sample_approval_card("ia-pending", None);
        let pending_turn = summarize_turn_process(&[
            TranscriptItem::tool_call(ok_tool.clone()),
            TranscriptItem::interaction("i-1", pending_interaction.clone()),
        ]);
        assert_eq!(pending_turn.pending_interaction_count, 1);
        assert_eq!(
            pending_turn.display_status().severity(),
            CardRailSeverity::Warning
        );

        let failed_turn = summarize_turn_process(&[
            TranscriptItem::tool_call(run_tool),
            TranscriptItem::tool_call(err_tool),
        ]);
        assert_eq!(
            failed_turn.display_status().severity(),
            CardRailSeverity::Warning
        );

        // Interaction card rail severity
        assert_eq!(
            interaction_rail_severity(&pending_interaction),
            CardRailSeverity::Warning
        );
        assert_eq!(
            interaction_rail_severity(&sample_approval_card(
                "ia-approved",
                Some(InteractionResolution::Approved { note: None })
            )),
            CardRailSeverity::Neutral
        );
        assert_eq!(
            interaction_rail_severity(&sample_approval_card(
                "ia-rejected",
                Some(InteractionResolution::Rejected { note: None })
            )),
            CardRailSeverity::Error
        );
        assert_eq!(
            interaction_rail_severity(&sample_approval_card(
                "ia-cancelled",
                Some(InteractionResolution::Cancelled)
            )),
            CardRailSeverity::Neutral
        );
    }

    #[test]
    fn wo021_cards_source_structural_guards_no_heavy_shell_and_all_svgs_tinted() {
        assert_eq!(CARD_RAIL_GUTTER_WIDTH, 32.0);
        assert_eq!(CARD_RAIL_LINE_LEFT, 15.5);
        assert_eq!(CARD_RAIL_ROW_MIN_HEIGHT, 26.0);

        let raw = include_str!("mod.rs");
        let prod = raw
            .split("#[cfg(test)]")
            .next()
            .expect("cards/mod.rs has production section");

        // C+A rail cards must not reintroduce heavy floating card shadows.
        assert!(
            !prod.contains("sh_floating"),
            "cards/mod.rs should not use sh_floating shadows after C+A rail refactor"
        );

        // Every svg() call in cards/mod.rs must explicitly call .text_color(...)
        let svg_chunks: Vec<&str> = prod.split("svg()").skip(1).collect();
        assert!(
            svg_chunks.len() >= 15,
            "expected at least 15 svg() calls in cards/mod.rs, got {}",
            svg_chunks.len()
        );
        for (ix, chunk) in svg_chunks.iter().enumerate() {
            let window: String = chunk.chars().take(480).collect();
            assert!(
                window.contains(".text_color("),
                "svg() #{} in cards/mod.rs is missing explicit .text_color(...): {}",
                ix + 1,
                window
            );
        }
    }

    #[test]
    fn wo021_focusable_on_click_rows_do_not_duplicate_enter_space_key_down() {
        // Built-in GPUI (`div.rs`) already synthesizes Enter/Space clicks for `focusable + on_click`.
        // Registering a duplicate Enter/Space `.on_key_down` on those rows double-toggles (press + release).
        let raw = include_str!("mod.rs");
        let prod = raw
            .split("#[cfg(test)]")
            .next()
            .expect("cards/mod.rs has production section");

        assert!(
            !prod.contains(".on_key_down("),
            "cards/mod.rs must rely on GPUI native focusable().tab_stop(true).on_click(...) without duplicate .on_key_down(...)"
        );
    }

    #[test]
    fn wo_023_context_tool_kind_positive_and_negative_cases() {
        let make_rec = |id: &str, cat: ToolCategory, name: &str, summary: &str| ToolCallRecord {
            id: id.into(),
            category: cat,
            tool_name: name.into(),
            summary: summary.into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: Some(40),
            payload: ToolPayload::Text {
                detail: String::new(),
            },
            expanded: false,
        };

        // Bare wire-injected tool names across Pi / agy / Codex (independent of category)
        assert_eq!(
            context_tool_kind(&make_rec("1", ToolCategory::Agent, "compress", "compress")),
            Some(ContextToolKind::Compress)
        );
        assert_eq!(
            context_tool_kind(&make_rec("2", ToolCategory::Agent, "decompress", "decompress")),
            Some(ContextToolKind::Decompress)
        );
        // Codex classifies `search_context` as Web because of "search" substring; must still match!
        assert_eq!(
            context_tool_kind(&make_rec(
                "3",
                ToolCategory::Web,
                "search_context",
                "search_context query"
            )),
            Some(ContextToolKind::SearchContext)
        );
        assert_eq!(
            context_tool_kind(&make_rec("4", ToolCategory::Agent, "acp_status", "")),
            Some(ContextToolKind::AcpStatus)
        );

        // Namespaced bili tools
        assert_eq!(
            context_tool_kind(&make_rec("5", ToolCategory::Agent, "bili.compress", "")),
            Some(ContextToolKind::Compress)
        );
        assert_eq!(
            context_tool_kind(&make_rec("6", ToolCategory::Agent, "bili__decompress", "")),
            Some(ContextToolKind::Decompress)
        );
        assert_eq!(
            context_tool_kind(&make_rec(
                "7",
                ToolCategory::Web,
                "billion-context:search_context",
                ""
            )),
            Some(ContextToolKind::SearchContext)
        );

        // Codex MCP pattern: `tool_name = "mcp:bili"`, `summary = "bili · <tool>"`
        assert_eq!(
            context_tool_kind(&make_rec(
                "8",
                ToolCategory::Agent,
                "mcp:bili",
                "bili · compress"
            )),
            Some(ContextToolKind::Compress)
        );
        assert_eq!(
            context_tool_kind(&make_rec(
                "9",
                ToolCategory::Agent,
                "mcp:bili",
                "bili · search_context"
            )),
            Some(ContextToolKind::SearchContext)
        );
        assert_eq!(
            context_tool_kind(&make_rec(
                "10",
                ToolCategory::Agent,
                "mcp:bili",
                "bili · acp_status"
            )),
            Some(ContextToolKind::AcpStatus)
        );

        // Negative cases: non-bili MCP servers, partial substrings, non-bili namespaces
        assert_eq!(
            context_tool_kind(&make_rec(
                "11",
                ToolCategory::Agent,
                "mcp:other",
                "other · compress"
            )),
            None
        );
        assert_eq!(
            context_tool_kind(&make_rec(
                "12",
                ToolCategory::Agent,
                "mcp:other",
                "other · compressor"
            )),
            None
        );
        assert_eq!(
            context_tool_kind(&make_rec("13", ToolCategory::Exec, "compressor", "")),
            None
        );
        assert_eq!(
            context_tool_kind(&make_rec("14", ToolCategory::Agent, "zip.compress", "")),
            None
        );
        assert_eq!(
            context_tool_kind(&make_rec(
                "15",
                ToolCategory::Agent,
                "mcp:bili",
                "bili · unknown_tool"
            )),
            None
        );
        assert_eq!(
            context_tool_kind(&make_rec("16", ToolCategory::Agent, "reasoning", "")),
            None
        );
    }

    #[test]
    fn wo_023_mixed_tool_group_pins_context_maintenance_to_tail_and_never_mutes_failures() {
        let records = vec![
            // Put context-maintenance tool FIRST to verify tail pinning
            ToolCallRecord {
                id: "ctx-1".into(),
                category: ToolCategory::Agent,
                tool_name: "mcp:bili".into(),
                summary: "bili · compress".into(),
                status: ToolStatus::Succeeded,
                line_count: None,
                duration_ms: Some(15),
                payload: ToolPayload::Text {
                    detail: String::new(),
                },
                expanded: false,
            },
            ToolCallRecord {
                id: "rd-1".into(),
                category: ToolCategory::Read,
                tool_name: "read".into(),
                summary: "src/main.rs".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(80),
                duration_ms: Some(25),
                payload: ToolPayload::ReadResult {
                    path: "src/main.rs".into(),
                    line_range: None,
                    preview: String::new(),
                },
                expanded: false,
            },
            ToolCallRecord {
                id: "ctx-2".into(),
                category: ToolCategory::Web,
                tool_name: "search_context".into(),
                summary: "auth token".into(),
                status: ToolStatus::Succeeded,
                line_count: None,
                duration_ms: Some(30),
                payload: ToolPayload::Text {
                    detail: String::new(),
                },
                expanded: false,
            },
        ];

        let summary = summarize_tool_call_group(&records);
        assert_eq!(
            summary.distinct_kinds,
            vec![ToolGroupKind::Read, ToolGroupKind::Context]
        );
        assert_eq!(summary.category_breakdown, "1 次读文件 · 2 次上下文维护");
        assert_eq!(group_sentence(&records), "读取 1 个文件 · 上下文维护 2 次");

        // Turn process summary also pins context maintenance at the end of tool breakdown.
        let turn_items: Vec<TranscriptItem> = records
            .iter()
            .cloned()
            .map(TranscriptItem::ToolCall)
            .collect();
        let turn_summary = summarize_turn_process(&turn_items);
        assert_eq!(
            turn_summary.distinct_kinds,
            vec![ToolGroupKind::Read, ToolGroupKind::Context]
        );
        assert_eq!(turn_summary.breakdown, "1 次读文件 · 2 次上下文维护");

        // Failed context tool MUST remain Error severity (never de-emphasized).
        let failed_ctx = ToolCallRecord {
            id: "ctx-fail".into(),
            category: ToolCategory::Agent,
            tool_name: "compress".into(),
            summary: "bili unreachable".into(),
            status: ToolStatus::Failed,
            line_count: None,
            duration_ms: Some(10),
            payload: ToolPayload::Text {
                detail: "connection refused".into(),
            },
            expanded: false,
        };
        assert_eq!(tool_record_rail_severity(&failed_ctx), CardRailSeverity::Error);
        assert_eq!(
            summarize_tool_call_group(&[failed_ctx])
                .display_status()
                .severity(),
            CardRailSeverity::Error
        );
    }

    #[test]
    fn wo_091_approval_session_allow_encoding_and_target_support() {
        use workbench_core::model::SESSION_APPROVAL_NOTE_MARKER;

        assert!(approval_target_supports_session_allow(
            HarnessKind::Codex,
            ApprovalTargetKind::Command
        ));
        assert!(approval_target_supports_session_allow(
            HarnessKind::Codex,
            ApprovalTargetKind::FileChange
        ));
        assert!(approval_target_supports_session_allow(
            HarnessKind::Codex,
            ApprovalTargetKind::Elicitation
        ));
        assert!(approval_target_supports_session_allow(
            HarnessKind::Codex,
            ApprovalTargetKind::Permissions
        ));
        assert!(!approval_target_supports_session_allow(
            HarnessKind::Codex,
            ApprovalTargetKind::Confirm
        ));

        for non_codex in [HarnessKind::Agy, HarnessKind::Pi] {
            for target in [
                ApprovalTargetKind::Command,
                ApprovalTargetKind::FileChange,
                ApprovalTargetKind::Elicitation,
                ApprovalTargetKind::Permissions,
                ApprovalTargetKind::Confirm,
            ] {
                assert!(
                    !approval_target_supports_session_allow(non_codex, target),
                    "non-Codex harness {non_codex:?} must not expose session-allow for {target:?}"
                );
            }
        }

        let encoded = session_approval_submission_note();
        assert_eq!(encoded, SESSION_APPROVAL_NOTE_MARKER);

        let resolution = InteractionResolution::Approved {
            note: Some(encoded),
        };
        assert!(resolution.is_approved_for_session());
        assert!(resolution.is_positive());
        assert_eq!(resolution.display_note(), None);
        assert_eq!(resolution.badge(), "本会话已批准");

        let card = sample_approval_card("ia-session", Some(resolution));
        assert_eq!(card.resolution_summary().as_deref(), Some("本会话已批准"));

        let single_card = sample_approval_card(
            "ia-once",
            Some(InteractionResolution::Approved { note: None }),
        );
        assert!(!single_card.resolution.as_ref().unwrap().is_approved_for_session());
        assert_eq!(single_card.resolution_summary().as_deref(), Some("已批准"));
    }
}
