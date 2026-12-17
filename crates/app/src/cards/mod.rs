//! Transcript & right-panel card primitives (`r-lg = 13 DIP`, Oryn D-draft visual tokens).
//!
//! Houses:
//! - Fenced code block recessed well (`--inset`) with in-block selectable text & "复制代码" button (M0-07)
//! - Shared read-only inline unified Diff renderer with red/green line tinting & line numbers (M0-08 & M0-11)
//! - High-fidelity rounded tool call card: 5 low-chroma category tiles, 3 lifecycle states, stats badges,
//!   collapsible header & `--inset` detail well (M0-08)
//! - Inline interactive approval card (Approve / Reject) and structured question card (single/multi-select
//!   options + optional text input + Submit / Cancel) with immutable post-resolution audit trail (M0-09)

use gpui::{
    AnyElement, App, Entity, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, StatefulInteractiveElement, Styled, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    ApprovalDetail, DiffLineKind, InteractionCard, InteractionPayload,
    QuestionDetail, QuestionOption, QuestionPromptItem, ToolCallRecord, ToolPayload, ToolStatus,
    TranscriptItem, UnifiedDiffFile, extract_markdown_artifact_path,
};
use workbench_core::theme::{SignalPriority, ThemeMode, ToolCategory};

use crate::layout::{WorkbenchShell, question_input_key};
use crate::theme::GpuiTheme;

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
pub fn plan_diff_render_lines(
    file: &UnifiedDiffFile,
    max_lines: Option<usize>,
) -> DiffRenderPlan {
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
                                            this.toggle_diff_file_full_expand(
                                                full_key.clone(),
                                                cx,
                                            );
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
                    let collapse_label =
                        format!("收起至前 {} 行", DEFAULT_DIFF_MAX_RENDER_LINES);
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
                                    let (row_bg, marker, marker_color, text_color) =
                                        match line.kind {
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

/// Renders compact green `+N` and red `-M` badges matching Oryn's tool card & diff headers.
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
        .child(div().text_color(theme.good_ink).child(format!("+{additions}")))
        .child(div().text_color(theme.bad).child(format!("-{deletions}")))
}

/// High-fidelity Oryn-style rounded tool call card (`r-lg = 13 DIP`, M0-08).
///
/// Clicking the collapsed/expanded header row toggles the recessed `--inset` detail well showing
/// command + output, red/green unified Diff, file read preview, or web/agent details.
pub fn render_tool_call_card(
    theme: &GpuiTheme,
    thread_id: &str,
    record: &ToolCallRecord,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let icon = match record.category {
        ToolCategory::Read => IconName::FileText,
        ToolCategory::Edit => IconName::Pencil,
        ToolCategory::Exec => IconName::Terminal,
        ToolCategory::Web => IconName::Globe,
        ToolCategory::Agent => IconName::Bot,
    };
    let cat_color = theme.category_color(record.category);
    let cat_bg = theme.category_tile_bg(record.category);
    let border_color = match record.status {
        ToolStatus::Failed => theme.signal_error.opacity(0.45),
        ToolStatus::Running => theme.signal_running.opacity(0.45),
        ToolStatus::Succeeded => theme.line,
    };

    let diff_stats = record.diff_stats();
    let secondary_stat = if diff_stats.is_none() {
        record.secondary_stat_label()
    } else {
        None
    };

    let toggle_thread = thread_id.to_string();
    let toggle_tool = record.id.clone();
    let toggle_shell = shell.clone();
    let artifact_preview_path = extract_markdown_artifact_path(record);

    div()
        .id(SharedString::from(format!("tool-card-{}", record.id)))
        .w_full()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(border_color)
        .overflow_hidden()
        .flex()
        .flex_col()
        // Clickable collapsed/expanded summary row
        .child(
            div()
                .id(SharedString::from(format!("tool-card-hdr-{}", record.id)))
                .w_full()
                .h(px(40.))
                .px(px(10.))
                .overflow_hidden()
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
                .items_center()
                .gap(px(9.))
                // Low-chroma 24×24 category icon square
                .child(
                    div()
                        .w(px(24.))
                        .h(px(24.))
                        .rounded(theme.r_control)
                        .bg(cat_bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(svg().path(icon.path()).size(px(13.)).text_color(cat_color)),
                )
                // Tool category verb (monospace semibold)
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .flex_shrink_0()
                        .child(record.tool_name.clone()),
                )
                // Concise intent / action summary (guaranteed single-line to prevent vertical clipping)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text_muted)
                        .child(record.collapsed_summary()),
                )
                // Diff +N -M stat or line/duration stat
                .when_some(diff_stats, |row, (add, del)| {
                    row.child(render_diff_stat_pair(theme, add, del))
                })
                .when_some(secondary_stat, |row, stat| {
                    row.child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .flex_shrink_0()
                            .child(stat),
                    )
                })
                // Markdown Artifact `[预览]` button for succeeded `.md` write/edit tools (`V3-17`)
                .when_some(artifact_preview_path, |row, md_path| {
                    let preview_shell = shell.clone();
                    let btn_id = SharedString::from(format!("tool-card-preview-{}", record.id));
                    row.child(
                        div()
                            .id(btn_id)
                            .h(px(26.))
                            .px(px(8.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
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
                                    .size(px(11.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child("预览"),
                            ),
                    )
                })
                // Status indicator + expand/collapse chevron
                .child(render_tool_status_cluster(theme, record.status, record.expanded)),
        )
        // Expanded recessed `--inset` well
        .when(record.expanded, |card| {
            card.child(render_tool_expanded_body(theme, &record.id, &record.payload))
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
}

impl ToolGroupKind {
    pub fn from_record(record: &ToolCallRecord) -> Self {
        if record.tool_name.eq_ignore_ascii_case("reasoning") {
            Self::Reasoning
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

    pub const fn category(self) -> ToolCategory {
        match self {
            Self::Reasoning | Self::Agent => ToolCategory::Agent,
            Self::Exec => ToolCategory::Exec,
            Self::Read => ToolCategory::Read,
            Self::Edit => ToolCategory::Edit,
            Self::Web => ToolCategory::Web,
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
        }
    }
}

/// Aggregate execution status for a merged tool-call group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolGroupAggregateStatus {
    Running,
    PartialError,
    AllSucceeded,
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
    pub diff_stats: Option<(usize, usize)>,
    pub total_duration_label: Option<String>,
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
    let mut latest_failed: Option<&ToolCallRecord> = None;

    for record in records {
        match record.status {
            ToolStatus::Running => {
                running_count += 1;
                latest_running = Some(record);
            }
            ToolStatus::Failed => {
                failed_count += 1;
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

    let status = if running_count > 0 {
        ToolGroupAggregateStatus::Running
    } else if failed_count > 0 {
        ToolGroupAggregateStatus::PartialError
    } else {
        ToolGroupAggregateStatus::AllSucceeded
    };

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
        ToolGroupAggregateStatus::PartialError => {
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
        diff_stats: has_diff.then_some((total_add, total_del)),
        total_duration_label: has_duration.then(|| format_group_duration_ms(total_duration_ms)),
    }
}

/// Renders a merged group of >= 2 adjacent tool calls (`WO-005`).
///
/// - **Collapsed (default)**: compact stacked activity-group capsule with overlapping category
///   icon cluster, count badge, live/category breakdown summary, aggregate status pill, and
///   subtle stacked-deck bottom edge (distinct from standalone tool cards).
/// - **Expanded**: lightweight framed group container with top collapse strip, left timeline rail,
///   and the full stack of existing standalone [`render_tool_call_card`] widgets preserving all
///   per-card detail expand/collapse & preview interactions.
#[allow(clippy::too_many_arguments)]
pub fn render_tool_call_group_card(
    theme: &GpuiTheme,
    thread_id: &str,
    group_key: &str,
    records: &[ToolCallRecord],
    expanded: bool,
    search_target_item_id: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    if let [single] = records {
        return render_tool_call_card(theme, thread_id, single, shell).into_any_element();
    }

    let summary = summarize_tool_call_group(records);
    let has_search_hit = search_target_item_id.is_some();
    let border_color = if has_search_hit {
        theme.search_match_border()
    } else {
        match summary.status {
            ToolGroupAggregateStatus::Running => theme.signal_running.opacity(0.48),
            ToolGroupAggregateStatus::PartialError => theme.signal_error.opacity(0.48),
            ToolGroupAggregateStatus::AllSucceeded => theme.line,
        }
    };
    let accent_bar_color = match summary.status {
        ToolGroupAggregateStatus::Running => theme.signal_running,
        ToolGroupAggregateStatus::PartialError => theme.signal_error,
        ToolGroupAggregateStatus::AllSucceeded => theme.line_strong,
    };

    let toggle_thread = thread_id.to_string();
    let toggle_group = group_key.to_string();
    let toggle_shell = shell.clone();

    if !expanded {
        let deck_bg = match theme.mode {
            ThemeMode::Light => theme.inset.opacity(0.82),
            ThemeMode::Dark => theme.inset.opacity(0.68),
        };
        let secondary_duration = if summary.diff_stats.is_none() {
            summary.total_duration_label.clone()
        } else {
            None
        };
        return div()
            .id(SharedString::from(format!("tool-group-{group_key}")))
            .w_full()
            .flex()
            .flex_col()
            // Primary compact activity-group capsule
            .child(
                div()
                    .id(SharedString::from(format!("tool-group-hdr-{group_key}")))
                    .w_full()
                    .min_h(px(46.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(theme.r_shell)
                    .bg(if has_search_hit {
                        theme.caution.opacity(0.08)
                    } else {
                        theme.inset
                    })
                    .border_1()
                    .border_color(border_color)
                    .overflow_hidden()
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
                    .items_center()
                    .gap(px(9.))
                    // Left 3px semantic activity indicator bar
                    .child(
                        div()
                            .w(px(3.))
                            .h(px(24.))
                            .rounded_full()
                            .bg(accent_bar_color)
                            .flex_shrink_0(),
                    )
                    // Overlapping category icon cluster + numeric count pill
                    .child(render_tool_group_icon_stack(
                        theme,
                        &summary.distinct_kinds,
                        summary.total_count,
                    ))
                    // Two-line compact summary: headline (+ active tool chip) & breakdown
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.ui_sm_size))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .child(summary.headline.clone()),
                                    )
                                    .when_some(summary.active_tool_name.clone(), |row, tool_name| {
                                        let sig = theme.signal(SignalPriority::Running);
                                        row.child(
                                            div()
                                                .px(px(6.))
                                                .h(px(24.))
                                                .rounded(theme.r_chip)
                                                .bg(sig.bg)
                                                .border_1()
                                                .border_color(sig.border)
                                                .flex()
                                                .items_center()
                                                .flex_shrink_0()
                                                .child(
                                                    div()
                                                        .font(theme.fonts.mono_font.clone())
                                                        .text_size(px(theme.typo.caption_size))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(sig.ink)
                                                        .child(tool_name),
                                                ),
                                        )
                                    }),
                            )
                            .when(!summary.subtitle.is_empty(), |col| {
                                col.child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .child(summary.subtitle.clone()),
                                )
                            }),
                    )
                    // Aggregate diff stats or total duration
                    .when_some(summary.diff_stats, |row, (add, del)| {
                        row.child(render_diff_stat_pair(theme, add, del))
                    })
                    .when_some(secondary_duration, |row, dur| {
                        row.child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child(dur),
                        )
                    })
                    // Aggregate status indicator
                    .child(render_tool_group_status_badge(theme, &summary))
                    // Expand action chip
                    .child(
                        div()
                            .h(px(26.))
                            .px(px(7.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child("展开"),
                            )
                            .child(
                                svg()
                                    .path(IconName::ChevronRight.path())
                                    .size(px(12.))
                                    .text_color(theme.text_faint),
                            ),
                    ),
            )
            // Subtle stacked-deck edge underneath signifying grouped cards
            .child(
                div()
                    .mx(px(12.))
                    .h(px(4.))
                    .rounded_b(theme.r_control)
                    .bg(deck_bg)
                    .border_l_1()
                    .border_r_1()
                    .border_b_1()
                    .border_color(border_color.opacity(0.65)),
            )
            .into_any_element();
    }

    // Expanded state: framed container with top collapse bar, left timeline rail, and
    // the full existing standalone tool-call cards.
    let container_bg = match theme.mode {
        ThemeMode::Light => theme.inset.opacity(0.55),
        ThemeMode::Dark => theme.inset.opacity(0.45),
    };
    let show_bottom_collapse = records.len() >= 5;
    let bottom_thread = thread_id.to_string();
    let bottom_group = group_key.to_string();
    let bottom_shell = shell.clone();
    let total_count = records.len();

    div()
        .id(SharedString::from(format!("tool-group-{group_key}")))
        .w_full()
        .rounded(theme.r_shell)
        .bg(container_bg)
        .border_1()
        .border_color(border_color)
        .overflow_hidden()
        .flex()
        .flex_col()
        // Lightweight top collapse bar
        .child(
            div()
                .id(SharedString::from(format!("tool-group-hdr-{group_key}")))
                .w_full()
                .h(px(34.))
                .px(px(10.))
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
                .items_center()
                .justify_between()
                .gap(px(8.))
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
                                .path(IconName::Layers.path())
                                .size(px(12.5))
                                .flex_shrink_0()
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .font_features(theme.tabular_nums())
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .flex_shrink_0()
                                .child(format!("工具调用组 · {total_count} 项")),
                        )
                        .when(!summary.category_breakdown.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .child(summary.category_breakdown.clone()),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .flex_shrink_0()
                        .when_some(summary.diff_stats, |row, (add, del)| {
                            row.child(render_diff_stat_pair(theme, add, del))
                        })
                        .child(render_tool_group_status_badge(theme, &summary))
                        .child(
                            div()
                                .h(px(26.))
                                .px(px(6.))
                                .rounded(theme.r_chip)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("收起"),
                                )
                                .child(
                                    svg()
                                        .path(IconName::ChevronUp.path())
                                        .size(px(11.5))
                                        .text_color(theme.text_faint),
                                ),
                        ),
                ),
        )
        // Timeline rail + standalone tool call cards (all per-card interactions preserved)
        .child(
            div()
                .w_full()
                .border_t_1()
                .border_color(theme.line)
                .p(px(10.))
                .flex()
                .flex_row()
                .gap(px(10.))
                .child(
                    div()
                        .w(px(2.))
                        .my(px(4.))
                        .rounded_full()
                        .bg(accent_bar_color.opacity(0.55))
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .children(records.iter().map(|record| {
                            let is_hit = search_target_item_id == Some(record.id.as_str());
                            let card =
                                render_tool_call_card(theme, thread_id, record, shell.clone());
                            if is_hit {
                                div()
                                    .w_full()
                                    .rounded(theme.r_shell)
                                    .border_1()
                                    .border_color(theme.search_match_border())
                                    .child(card)
                                    .into_any_element()
                            } else {
                                card.into_any_element()
                            }
                        })),
                ),
        )
        // Optional bottom collapse footer for long groups (>= 5 items)
        .when(show_bottom_collapse, |container| {
            container.child(
                div()
                    .id(SharedString::from(format!("tool-group-ftr-{group_key}")))
                    .w_full()
                    .h(px(30.))
                    .border_t_1()
                    .border_color(theme.line)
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
                    .items_center()
                    .justify_center()
                    .gap(px(4.))
                    .child(
                        svg()
                            .path(IconName::ChevronUp.path())
                            .size(px(11.5))
                            .text_color(theme.text_faint),
                    )
                    .child(
                        div()
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child(format!("收起以上 {total_count} 项工具调用")),
                    ),
            )
        })
        .into_any_element()
}

fn render_tool_group_icon_stack(
    theme: &GpuiTheme,
    kinds: &[ToolGroupKind],
    total_count: usize,
) -> impl IntoElement {
    let shown = kinds.iter().take(4);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .flex_shrink_0()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .children(shown.enumerate().map(|(idx, kind)| {
                    let cat = kind.category();
                    let icon_color = theme.category_color(cat);
                    let tile_bg = theme.category_tile_bg(cat);
                    div()
                        .w(px(22.))
                        .h(px(22.))
                        .when(idx > 0, |el| el.ml(px(-5.)))
                        .rounded(theme.r_control)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(18.))
                                .h(px(18.))
                                .rounded(px(4.))
                                .bg(tile_bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    svg()
                                        .path(kind.icon().path())
                                        .size(px(11.5))
                                        .text_color(icon_color),
                                ),
                        )
                })),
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
                .justify_center()
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child(total_count.to_string()),
                ),
        )
}

fn render_tool_group_status_badge(
    theme: &GpuiTheme,
    summary: &ToolCallGroupSummary,
) -> AnyElement {
    match summary.status {
        ToolGroupAggregateStatus::Running => {
            let sig = theme.signal(SignalPriority::Running);
            let label = if summary.running_count > 1 {
                format!("运行中 {}", summary.running_count)
            } else {
                "运行中".to_string()
            };
            div()
                .h(px(26.))
                .px(px(6.))
                .rounded(theme.r_chip)
                .bg(sig.bg)
                .border_1()
                .border_color(sig.border)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .flex_shrink_0()
                .child(
                    div()
                        .w(px(8.))
                        .h(px(8.))
                        .rounded_full()
                        .border_2()
                        .border_color(sig.dot)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().w(px(3.)).h(px(3.)).rounded_full().bg(sig.dot)),
                )
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(sig.ink)
                        .child(label),
                )
                .into_any_element()
        }
        ToolGroupAggregateStatus::PartialError => {
            let sig = theme.signal(SignalPriority::Error);
            div()
                .h(px(26.))
                .px(px(6.))
                .rounded(theme.r_chip)
                .bg(sig.bg)
                .border_1()
                .border_color(sig.border)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .flex_shrink_0()
                .child(
                    svg()
                        .path(IconName::CircleX.path())
                        .size(px(11.5))
                        .text_color(sig.dot),
                )
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(sig.ink)
                        .child(format!("{} 项失败", summary.failed_count)),
                )
                .into_any_element()
        }
        ToolGroupAggregateStatus::AllSucceeded => svg()
            .path(IconName::CircleCheck.path())
            .size(px(14.))
            .flex_shrink_0()
            .text_color(theme.signal_success)
            .into_any_element(),
    }
}

/// Precomputed summary metadata for a completed turn's folded thinking & execution process (`WO-006`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnProcessSummary {
    pub total_steps: usize,
    pub reasoning_count: usize,
    pub tool_count: usize,
    pub intermediate_text_count: usize,
    pub interaction_count: usize,
    pub notice_count: usize,
    pub failed_count: usize,
    pub distinct_kinds: Vec<ToolGroupKind>,
    pub breakdown: String,
    pub diff_stats: Option<(usize, usize)>,
    pub total_duration_label: Option<String>,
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
                if record.status == ToolStatus::Failed {
                    failed_count += 1;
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
            TranscriptItem::Interaction { .. } => {
                interaction_count += 1;
            }
            TranscriptItem::SystemNotice { .. } => {
                notice_count += 1;
            }
            TranscriptItem::UserMessage { .. } => {}
        }
    }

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
        total_steps,
        reasoning_count,
        tool_count,
        intermediate_text_count,
        interaction_count,
        notice_count,
        failed_count,
        distinct_kinds,
        breakdown,
        diff_stats: has_diff.then_some((total_add, total_del)),
        total_duration_label: has_duration.then(|| format_group_duration_ms(total_duration_ms)),
    }
}

/// Renders the isolated "思考与执行过程 · 已结束" collapsible block shown above a turn's final
/// assistant reply (`WO-006`).
///
/// - **Collapsed (default)**: restrained single-line recessed capsule visually subordinate to the
///   formal final reply below it, displaying the "思考与执行过程" label, "已结束" badge, optional
///   failure badge, aggregate step/tool breakdown, diff/duration stats, and expand chevron.
/// - **Expanded**: quiet framed isolation container with top collapse header, left rail, nested
///   WO-005 tool groups / standalone cards / intermediate process notes, and bottom one-click
///   collapse bar separating the process archive from the final reply below.
#[allow(clippy::too_many_arguments)]
pub fn render_turn_process_card(
    theme: &GpuiTheme,
    thread_id: &str,
    turn_key: &str,
    summary: &TurnProcessSummary,
    expanded: bool,
    has_search_hit: bool,
    expanded_children: Vec<AnyElement>,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    let success_sig = theme.signal(SignalPriority::Success);
    let error_sig = theme.signal(SignalPriority::Error);
    let has_failed = summary.failed_count > 0;
    let border_color = if has_search_hit {
        theme.search_match_border()
    } else if has_failed {
        theme.signal_error.opacity(0.36)
    } else {
        theme.line
    };
    let rail_color = if has_failed {
        theme.signal_error.opacity(0.45)
    } else {
        theme.line_strong
    };

    let toggle_thread = thread_id.to_string();
    let toggle_turn = turn_key.to_string();
    let toggle_shell = shell.clone();
    let secondary_duration = if summary.diff_stats.is_none() {
        summary.total_duration_label.clone()
    } else {
        None
    };

    let header_bg = if has_search_hit {
        theme.caution.opacity(0.08)
    } else {
        match theme.mode {
            ThemeMode::Light => theme.inset.opacity(0.68),
            ThemeMode::Dark => theme.inset.opacity(0.56),
        }
    };

    let header_row = div()
        .id(SharedString::from(format!("turn-process-hdr-{turn_key}")))
        .w_full()
        .min_h(px(38.))
        .px(px(11.))
        .py(px(6.))
        .when(!expanded, |el| el.bg(header_bg))
        .cursor_pointer()
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .on_click(move |_, _window, cx| {
            cx.stop_propagation();
            let _ = toggle_shell.update(cx, |this, cx| {
                this.toggle_turn_process(toggle_thread.clone(), toggle_turn.clone(), cx);
            });
        })
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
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
                        .path(if has_failed {
                            IconName::CircleAlert.path()
                        } else {
                            IconName::CircleCheck.path()
                        })
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(if has_failed {
                            error_sig.dot
                        } else {
                            theme.signal_success
                        }),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_muted)
                        .flex_shrink_0()
                        .child("思考与执行过程"),
                )
                // "已结束" status badge
                .child(
                    div()
                        .h(px(24.))
                        .px(px(6.))
                        .rounded(theme.r_chip)
                        .bg(success_sig.bg)
                        .border_1()
                        .border_color(success_sig.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(success_sig.ink)
                                .child("已结束"),
                        ),
                )
                .when(has_failed, |row| {
                    row.child(
                        div()
                            .h(px(24.))
                            .px(px(6.))
                            .rounded(theme.r_chip)
                            .bg(error_sig.bg)
                            .border_1()
                            .border_color(error_sig.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .font_features(theme.tabular_nums())
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(error_sig.ink)
                                    .child(format!("{} 项失败", summary.failed_count)),
                            ),
                    )
                })
                .when(!summary.breakdown.is_empty(), |row| {
                    row.child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child(summary.breakdown.clone()),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .flex_shrink_0()
                .when_some(summary.diff_stats, |row, (add, del)| {
                    row.child(render_diff_stat_pair(theme, add, del))
                })
                .when_some(secondary_duration, |row, dur| {
                    row.child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .flex_shrink_0()
                            .child(dur),
                    )
                })
                .child(
                    div()
                        .h(px(26.))
                        .px(px(7.))
                        .rounded(theme.r_chip)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child(if expanded { "收起" } else { "展开" }),
                        )
                        .child(
                            svg()
                                .path(if expanded {
                                    IconName::ChevronUp.path()
                                } else {
                                    IconName::ChevronRight.path()
                                })
                                .size(px(11.5))
                                .text_color(theme.text_faint),
                        ),
                ),
        );

    if !expanded {
        return div()
            .id(SharedString::from(format!("turn-process-{turn_key}")))
            .w_full()
            .rounded(theme.r_shell)
            .border_1()
            .border_color(border_color)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(header_row)
            .into_any_element();
    }

    let container_bg = match theme.mode {
        ThemeMode::Light => theme.inset.opacity(0.42),
        ThemeMode::Dark => theme.inset.opacity(0.38),
    };
    let bottom_thread = thread_id.to_string();
    let bottom_turn = turn_key.to_string();
    let bottom_shell = shell;
    let total_steps = summary.total_steps;

    div()
        .id(SharedString::from(format!("turn-process-{turn_key}")))
        .w_full()
        .rounded(theme.r_shell)
        .bg(container_bg)
        .border_1()
        .border_color(border_color)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(header_row)
        // Isolated process body with subtle vertical timeline rail
        .child(
            div()
                .w_full()
                .border_t_1()
                .border_color(theme.line)
                .p(px(10.))
                .flex()
                .flex_row()
                .gap(px(10.))
                .child(
                    div()
                        .w(px(2.))
                        .my(px(4.))
                        .rounded_full()
                        .bg(rail_color)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .children(expanded_children),
                ),
        )
        // Bottom one-click collapse strip separating process archive from the final reply below
        .child(
            div()
                .id(SharedString::from(format!("turn-process-ftr-{turn_key}")))
                .w_full()
                .h(px(30.))
                .border_t_1()
                .border_color(theme.line)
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
                .items_center()
                .justify_center()
                .gap(px(4.))
                .child(
                    svg()
                        .path(IconName::ChevronUp.path())
                        .size(px(11.5))
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child(format!("收起思考与执行过程（共 {total_steps} 项）")),
                ),
        )
        .into_any_element()
}

fn render_tool_status_cluster(
    theme: &GpuiTheme,
    status: ToolStatus,
    expanded: bool,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .flex_shrink_0()
        .child(match status {
            ToolStatus::Running => div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .child(
                    div()
                        .w(px(12.))
                        .h(px(12.))
                        .rounded_full()
                        .border_2()
                        .border_color(theme.signal_running)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(4.))
                                .h(px(4.))
                                .rounded_full()
                                .bg(theme.signal_running),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.signal_running_ink)
                        .child(status.label()),
                )
                .into_any_element(),
            ToolStatus::Succeeded => svg()
                .path(IconName::CircleCheck.path())
                .size(px(14.))
                .text_color(theme.signal_success)
                .into_any_element(),
            ToolStatus::Failed => div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .child(
                    svg()
                        .path(IconName::CircleX.path())
                        .size(px(14.))
                        .text_color(theme.signal_error),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.signal_error_ink)
                        .child(status.label()),
                )
                .into_any_element(),
        })
        .child(
            svg()
                .path(if expanded {
                    IconName::ChevronDown.path()
                } else {
                    IconName::ChevronRight.path()
                })
                .size(px(13.))
                .text_color(theme.text_ghost),
        )
}

fn render_tool_expanded_body(
    theme: &GpuiTheme,
    tool_id: &str,
    payload: &ToolPayload,
) -> AnyElement {
    match payload {
        ToolPayload::Command {
            command,
            output,
            exit_code,
            cwd,
        } => div()
            .w_full()
            .border_t_1()
            .border_color(theme.line)
            .bg(theme.inset)
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(8.))
            // Command line + cwd / exit code metadata
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.code_size))
                                    .text_color(theme.text)
                                    .child(format!("$ {command}")),
                            )
                            .when_some(*exit_code, |row, code| {
                                let sig = theme.signal(if code == 0 {
                                    SignalPriority::Success
                                } else {
                                    SignalPriority::Error
                                });
                                row.child(
                                    div()
                                        .px(px(6.))
                                        .h(px(24.))
                                        .rounded(theme.r_chip)
                                        .bg(sig.bg)
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .font(theme.fonts.mono_font.clone())
                                                .font_features(theme.tabular_nums())
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(sig.ink)
                                                .child(format!("exit {code}")),
                                        ),
                                )
                            }),
                    )
                    .when_some(cwd.as_deref(), |col, dir| {
                        col.child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(format!("cwd: {dir}")),
                        )
                    }),
            )
            // Divider + monospace output well
            .when(!output.is_empty(), |col| {
                col.child(div().w_full().h(px(1.)).bg(theme.line)).child(
                    div()
                        .w_full()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.code_size))
                        .line_height(px(theme.typo.code_line_height))
                        .text_color(theme.text_muted)
                        .child(output.clone()),
                )
            })
            .into_any_element(),
        ToolPayload::Diff { files } => div()
            .w_full()
            .border_t_1()
            .border_color(theme.line)
            .bg(theme.inset)
            .p(px(10.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .children(files.iter().enumerate().map(|(ix, file)| {
                render_unified_diff_file(
                    theme,
                    SharedString::from(format!("tool-diff-{tool_id}-{ix}")),
                    file,
                    false,
                    None,
                    false,
                    false,
                    None,
                )
            }))
            .into_any_element(),
        ToolPayload::ReadResult {
            path,
            line_range,
            preview,
        } => div()
            .w_full()
            .border_t_1()
            .border_color(theme.line)
            .bg(theme.inset)
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .truncate()
                            .child(path.clone()),
                    )
                    .when_some(line_range.as_deref(), |row, range| {
                        row.child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child(range.to_string()),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .pt(px(4.))
                    .border_t_1()
                    .border_color(theme.line)
                    .font(theme.fonts.mono_font.clone())
                    .text_size(px(theme.typo.code_size))
                    .line_height(px(theme.typo.code_line_height))
                    .text_color(theme.text_muted)
                    .child(preview.clone()),
            )
            .into_any_element(),
        ToolPayload::Text { detail } => div()
            .w_full()
            .border_t_1()
            .border_color(theme.line)
            .bg(theme.inset)
            .p(px(12.))
            .font(theme.fonts.mono_font.clone())
            .text_size(px(theme.typo.code_size))
            .line_height(px(theme.typo.code_line_height))
            .text_color(theme.text_muted)
            .child(detail.clone())
            .into_any_element(),
    }
}

/// Interactive inline approval or structured question card embedded in the transcript (M0-09).
///
/// Supports:
/// - Command & file-change approval cards with clickable "批准" / "拒绝" actions
/// - Structured question cards with single/multi-select options, optional free-text input,
///   and "提交" / "取消" actions
/// - Strict single-resolution audit trail preserved directly on the card once handled
#[allow(clippy::too_many_arguments)]
pub fn render_interaction_card(
    theme: &GpuiTheme,
    thread_id: &str,
    card: &InteractionCard,
    is_focused: bool,
    remote_host_label: Option<&str>,
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    approve_sweep: Option<f32>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let resolved = card.is_resolved();
    let positive = card.resolution.as_ref().is_some_and(|r| r.is_positive());
    let pending_sig = theme.signal(SignalPriority::Pending);
    let success_sig = theme.signal(SignalPriority::Success);

    let (card_bg, border_color) = if !resolved && is_focused {
        (theme.raised, pending_sig.dot)
    } else if !resolved {
        (theme.raised, pending_sig.border)
    } else if positive {
        (theme.raised, success_sig.border)
    } else {
        (theme.raised, theme.line_strong)
    };

    let (header_icon, icon_color, icon_bg, badge_label): (_, _, _, String) =
        match (&card.payload, &card.resolution) {
            (InteractionPayload::Approval(detail), None) => (
                IconName::ShieldAlert,
                pending_sig.ink,
                pending_sig.bg,
                detail.target.label().to_string(),
            ),
            (InteractionPayload::Question(detail), None) => (
                IconName::CircleAlert,
                pending_sig.ink,
                pending_sig.bg,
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
                success_sig.ink,
                success_sig.bg,
                res.badge().to_string(),
            ),
            (_, Some(res)) => (
                IconName::ShieldX,
                theme.text_muted,
                theme.inset,
                res.badge().to_string(),
            ),
        };

    div()
        .id(SharedString::from(format!("interaction-card-{}", card.id)))
        .w_full()
        .p(px(14.))
        .rounded(theme.r_shell)
        .bg(card_bg)
        .border_1()
        .border_color(border_color)
        .flex()
        .flex_col()
        .gap(px(10.))
        // Header row: icon + badge + optional inbox-focus pill + title
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(theme.r_control)
                        .bg(icon_bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(header_icon.path())
                                .size(px(14.))
                                .text_color(icon_color),
                        ),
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
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(icon_color)
                                        .child(badge_label),
                                )
                                .when_some(remote_host_label, |row, host_label| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .h(px(24.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_muted)
                                                    .child(format!("@{host_label}")),
                                            ),
                                    )
                                })
                                .when(!resolved && is_focused, |row| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .h(px(24.))
                                            .rounded(theme.r_chip)
                                            .bg(pending_sig.bg)
                                            .border_1()
                                            .border_color(pending_sig.border)
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(pending_sig.ink)
                                                    .child("已从收件箱定位"),
                                            ),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(card.title.clone()),
                        ),
                ),
        )
        // Body: Approval detail OR Structured Question form
        .child(match &card.payload {
            InteractionPayload::Approval(detail) => render_approval_body(
                theme,
                thread_id,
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
        })
}

fn render_approval_body(
    theme: &GpuiTheme,
    thread_id: &str,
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

    let approve_shell = shell.clone();
    let approve_thread = thread_id.to_string();
    let approve_id = card.id.clone();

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
                            .active(move |s| {
                                s.bg(press_ink_bg)
                                    .pt(px(1.))
                                    .shadow(Vec::new())
                            })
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
                render_prompt_section(
                    theme,
                    thread_id,
                    &card.id,
                    pi,
                    item,
                    pending,
                    shell.clone(),
                )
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
            .when(pending && detail.allow_free_text && detail.multiline, |col| {
                col.when_some(question_textarea.clone(), |c, textarea_entity| {
                    c.child(render_question_textarea_box(theme, textarea_entity))
                })
            })
            .when(pending && detail.allow_free_text && !detail.multiline, |col| {
                col.when_some(question_input.clone(), |c, input_entity| {
                    c.child(render_question_input_box(theme, input_entity))
                })
            })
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
                            .bg(if can_submit {
                                theme.ink
                            } else {
                                theme.inset
                            })
                            .border_1()
                            .border_color(if can_submit {
                                theme.ink
                            } else {
                                theme.line
                            })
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
                            .child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(13.))
                                    .text_color(if can_submit {
                                        theme.ink_fg
                                    } else {
                                        theme.text_ghost
                                    }),
                            )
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
                theme,
                &summary,
                positive,
                None,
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

fn render_question_input_box(theme: &GpuiTheme, input_entity: Entity<InputState>) -> impl IntoElement {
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
        assert_eq!(summary.category_breakdown, "1 次思考 · 2 次读文件 · 1 次编辑");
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
}
