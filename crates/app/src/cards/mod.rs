//! Transcript & right-panel card primitives (`r-lg = 13 DIP`, Oryn D-draft visual tokens).
//!
//! Houses:
//! - Fenced code block recessed well (`--inset`) with in-block selectable text & "复制代码" button (M0-07)
//! - Shared read-only inline unified Diff renderer with red/green line tinting & line numbers (M0-08 & M0-11)
//! - High-fidelity rounded tool call card: 5 low-chroma category tiles, 3 lifecycle states, stats badges,
//!   collapsible header & `--inset` detail well (M0-08)
//! - Inline interactive approval card (Approve / Reject) and structured question card (single/multi-select
//!   options + optional text input + Submit / Cancel) with immutable post-resolution audit trail (M0-09)

use std::ops::Range;

use gpui::{
    AnyElement, Entity, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, WeakEntity, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    ApprovalDetail, ApprovalTargetKind, DiffLineKind, InteractionCard, InteractionPayload,
    QuestionDetail, SelectionBlockKey, ToolCallRecord, ToolPayload, ToolStatus, UnifiedDiffFile,
};
use workbench_core::theme::{ThemeMode, ToolCategory};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::selection::{SelectableText, build_styled_text};

/// Renders an Oryn-style recessed fenced code block (`--inset`, `r-lg = 13 DIP`) supporting
/// in-block drag selection and a top-right independent "复制代码" button with "已复制" feedback.
#[allow(clippy::too_many_arguments)]
pub fn render_code_block_card(
    theme: &GpuiTheme,
    item_id: &str,
    block_id: &str,
    language: Option<&str>,
    code: &str,
    closed: bool,
    selection_range: Option<Range<usize>>,
    copied: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let lang_label = language.unwrap_or("text").to_string();
    let copy_feedback_key = format!("code:{block_id}");
    let copy_payload = code.to_string();
    let copy_shell = shell.clone();

    let display_code = if code.is_empty() { " " } else { code };
    let styled_code = build_styled_text(
        theme,
        SharedString::from(display_code.to_string()),
        &[],
        selection_range,
    );
    let block_key = SelectionBlockKey::new(item_id, block_id);

    div()
        .id(SharedString::from(format!("code-card-{block_id}")))
        .w_full()
        .rounded(theme.r_lg)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        // Header strip: language label + streaming hint + independent "复制代码" button
        .child(
            div()
                .h(px(34.))
                .px(px(12.))
                .border_b_1()
                .border_color(theme.line)
                .bg(theme.raised.opacity(0.65))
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
                        .min_w(px(0.))
                        .child(
                            svg()
                                .path(IconName::Code.path())
                                .size(px(13.))
                                .flex_shrink_0()
                                .text_color(theme.text_faint),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child(lang_label),
                        )
                        .when(!closed, |row| {
                            row.child(
                                div()
                                    .px(px(6.))
                                    .h(px(17.))
                                    .rounded(theme.r_xs)
                                    .bg(theme.accent_soft)
                                    .flex()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(10.))
                                            .text_color(theme.accent_ink)
                                            .child("流式输出中"),
                                    ),
                            )
                        }),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("btn-copy-code-{block_id}")))
                        .h(px(24.))
                        .px(px(8.))
                        .rounded(theme.r_sm)
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .border_1()
                        .border_color(if copied {
                            theme.good.opacity(0.45)
                        } else {
                            theme.line
                        })
                        .bg(if copied {
                            theme.good.opacity(0.12)
                        } else {
                            theme.panel
                        })
                        .hover(|s| s.bg(theme.hover))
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
                                .path(if copied {
                                    IconName::Check.path()
                                } else {
                                    IconName::Copy.path()
                                })
                                .size(px(12.))
                                .text_color(if copied {
                                    theme.good_ink
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if copied {
                                    theme.good_ink
                                } else {
                                    theme.text_muted
                                })
                                .child(if copied { "已复制" } else { "复制代码" }),
                        ),
                ),
        )
        // Selectable monospace code body preserving exact indentation and UTF-8 lines
        .child(
            div()
                .w_full()
                .px(px(14.))
                .py(px(11.))
                .font(theme.fonts.mono_font.clone())
                .text_size(px(theme.typo.code_size))
                .line_height(px(theme.typo.code_line_height))
                .text_color(theme.text)
                .child(SelectableText::new(
                    SharedString::from(format!("sel-code-{block_id}")),
                    block_key,
                    styled_code,
                    shell,
                )),
        )
}

/// Shared read-only inline unified Diff file block reused by M0-08 expanded edit tool cards,
/// M0-09 file-change approval previews, and M0-11 right-panel "改动" grouped diffs.
pub fn render_unified_diff_file(
    theme: &GpuiTheme,
    element_id: SharedString,
    file: &UnifiedDiffFile,
    collapsed: bool,
    collapsible_toggle: Option<(WeakEntity<WorkbenchShell>, String)>,
    compact: bool,
) -> impl IntoElement {
    let added_bg = match theme.mode {
        ThemeMode::Light => theme.good.opacity(0.11),
        ThemeMode::Dark => theme.good.opacity(0.16),
    };
    let removed_bg = match theme.mode {
        ThemeMode::Light => theme.bad.opacity(0.11),
        ThemeMode::Dark => theme.bad.opacity(0.16),
    };
    let line_font_size = if compact { 11.5 } else { theme.typo.code_size };
    let line_height = if compact { 17.5 } else { theme.typo.code_line_height };
    let path_display = match file.first_line_hint() {
        Some(line) if !compact => format!("{}:{line}", file.path),
        _ => file.path.clone(),
    };
    let is_clickable = collapsible_toggle.is_some();

    let header = div()
        .id(SharedString::from(format!("{element_id}-hdr")))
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
                .text_color(theme.accent_ink),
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
        .rounded(theme.r_md)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(header)
        .when(!collapsed, |card| {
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
                    .children(file.hunks.iter().enumerate().map(|(hunk_ix, hunk)| {
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .when(hunk_ix > 0, |el| el.border_t_1().border_color(theme.line))
                            .child(
                                div()
                                    .px(px(10.))
                                    .py(px(3.))
                                    .bg(theme.raised.opacity(0.65))
                                    .text_size(px(10.5))
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(hunk.header.clone()),
                            )
                            .children(hunk.lines.iter().map(|line| {
                                let (row_bg, marker, marker_color, text_color) = match line.kind {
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
                                            .w(px(34.))
                                            .flex_shrink_0()
                                            .text_size(px(10.5))
                                            .text_color(match line.kind {
                                                DiffLineKind::Added => theme.good_ink.opacity(0.85),
                                                DiffLineKind::Removed => theme.bad.opacity(0.85),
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
                    })),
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
        ToolStatus::Failed => theme.bad.opacity(0.45),
        ToolStatus::Running => theme.brand.opacity(0.45),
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

    div()
        .id(SharedString::from(format!("tool-card-{}", record.id)))
        .w_full()
        .rounded(theme.r_lg)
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
                .on_click(move |_, _window, cx| {
                    cx.stop_propagation();
                    let _ = shell.update(cx, |this, cx| {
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
                        .rounded(theme.r_sm)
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
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .flex_shrink_0()
                            .child(stat),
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
                        .border_color(theme.brand)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().w(px(4.)).h(px(4.)).rounded_full().bg(theme.brand)),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.accent_ink)
                        .child(status.label()),
                )
                .into_any_element(),
            ToolStatus::Succeeded => svg()
                .path(IconName::CircleCheck.path())
                .size(px(14.))
                .text_color(theme.good)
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
                        .text_color(theme.bad),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.bad)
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
                                let ok = code == 0;
                                row.child(
                                    div()
                                        .px(px(6.))
                                        .h(px(18.))
                                        .rounded(theme.r_xs)
                                        .bg(if ok {
                                            theme.good.opacity(0.14)
                                        } else {
                                            theme.bad.opacity(0.14)
                                        })
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .font(theme.fonts.mono_font.clone())
                                                .text_size(px(10.5))
                                                .text_color(if ok {
                                                    theme.good_ink
                                                } else {
                                                    theme.bad
                                                })
                                                .child(format!("exit {code}")),
                                        ),
                                )
                            }),
                    )
                    .when_some(cwd.as_deref(), |col, dir| {
                        col.child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(10.5))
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
                        .text_size(px(11.5))
                        .line_height(px(17.5))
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
                                .text_size(px(10.5))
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
                    .text_size(px(11.5))
                    .line_height(px(17.5))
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
            .text_size(px(11.5))
            .line_height(px(17.5))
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
pub fn render_interaction_card(
    theme: &GpuiTheme,
    thread_id: &str,
    card: &InteractionCard,
    is_focused: bool,
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let resolved = card.is_resolved();
    let positive = card.resolution.as_ref().is_some_and(|r| r.is_positive());

    let (card_bg, border_color) = if !resolved && is_focused {
        (theme.accent_soft, theme.brand)
    } else if !resolved {
        (theme.raised, theme.brand.opacity(0.55))
    } else if positive {
        (theme.raised, theme.good.opacity(0.45))
    } else {
        (theme.raised, theme.line_strong)
    };

    let (header_icon, icon_color, icon_bg, badge_label) = match (&card.payload, &card.resolution) {
        (InteractionPayload::Approval(detail), None) => (
            IconName::ShieldAlert,
            theme.accent_ink,
            theme.brand.opacity(0.16),
            detail.target.label(),
        ),
        (InteractionPayload::Question(detail), None) => (
            IconName::CircleAlert,
            theme.accent_ink,
            theme.brand.opacity(0.16),
            if detail.multiline {
                "待提问 · 编辑"
            } else if detail.options.is_empty() {
                "待提问 · 输入"
            } else if detail.multi_select {
                "待提问 · 多选"
            } else {
                "待提问 · 单选"
            },
        ),
        (_, Some(res)) if res.is_positive() => (
            IconName::ShieldCheck,
            theme.good_ink,
            theme.good.opacity(0.14),
            res.badge(),
        ),
        (_, Some(res)) => (
            IconName::ShieldX,
            theme.text_muted,
            theme.inset,
            res.badge(),
        ),
    };

    div()
        .id(SharedString::from(format!("interaction-card-{}", card.id)))
        .w_full()
        .p(px(14.))
        .rounded(theme.r_lg)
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
                        .rounded(theme.r_sm)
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
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(icon_color)
                                        .child(badge_label),
                                )
                                .when(!resolved && is_focused, |row| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .h(px(16.))
                                            .rounded(theme.r_xs)
                                            .bg(theme.brand)
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(10.))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.brand_fg)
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
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let resolved_summary = card.resolution_summary();
    let positive = card.resolution.as_ref().is_some_and(|r| r.is_positive());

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
        // Reason / summary copy
        .when_some(detail.reason.as_deref(), |col, reason| {
            col.child(
                div()
                    .text_size(px(theme.typo.ui_sm_size))
                    .text_color(theme.text_muted)
                    .child(reason.to_string()),
            )
        })
        // Command preview well (for Command approval)
        .when(detail.target == ApprovalTargetKind::Command, |col| {
            col.when_some(detail.command.as_deref(), |c, cmd| {
                c.child(
                    div()
                        .w_full()
                        .p(px(10.))
                        .rounded(theme.r_md)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.code_size))
                                .text_color(theme.text)
                                .child(format!("$ {cmd}")),
                        )
                        .when_some(detail.cwd.as_deref(), |well, dir| {
                            well.child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(10.5))
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(format!("cwd: {dir}")),
                            )
                        }),
                )
            })
        })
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
                )
            }))
        })
        // Pending action buttons OR immutable post-resolution audit strip
        .when(card.is_pending(), |col| {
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
                            .h(px(30.))
                            .px(px(14.))
                            .rounded(theme.r_md)
                            .bg(theme.brand)
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .hover(|s| s.opacity(0.9))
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
                                    .text_color(theme.brand_fg),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.brand_fg)
                                    .child(detail.target.confirm_label()),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-reject-{}", card.id)))
                            .h(px(30.))
                            .px(px(14.))
                            .rounded(theme.r_md)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.bad.opacity(0.45))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .hover(|s| s.bg(theme.bad.opacity(0.10)))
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
                                    .text_color(theme.bad),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.bad)
                                    .child(detail.target.reject_label()),
                            ),
                    ),
            )
        })
        .when_some(resolved_summary, |col, summary| {
            col.child(render_resolution_audit_strip(theme, &summary, positive))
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

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(9.))
        // Prompt statement
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .text_color(theme.text_muted)
                .child(detail.prompt.clone()),
        )
        // Selectable single-select / multi-select option rows
        .when(!detail.options.is_empty(), |col| {
            col.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(detail.options.iter().map(|opt| {
                        let is_selected = detail.draft_selected.iter().any(|id| id == &opt.id);
                        let opt_shell = shell.clone();
                        let opt_thread = thread_id.to_string();
                        let opt_card = card.id.clone();
                        let opt_id = opt.id.clone();

                        let marker_icon = match (detail.multi_select, is_selected) {
                            (false, true) => IconName::CircleDot,
                            (false, false) => IconName::Circle,
                            (true, true) => IconName::SquareCheck,
                            (true, false) => IconName::Square,
                        };

                        div()
                            .id(SharedString::from(format!("q-opt-{}-{}", card.id, opt.id)))
                            .w_full()
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(theme.r_md)
                            .bg(if is_selected {
                                theme.accent_soft
                            } else {
                                theme.panel
                            })
                            .border_1()
                            .border_color(if is_selected {
                                theme.brand.opacity(0.6)
                            } else {
                                theme.line
                            })
                            .when(pending, |row| {
                                row.cursor_pointer()
                                    .hover(|s| {
                                        if is_selected {
                                            s.bg(theme.accent_soft)
                                        } else {
                                            s.bg(theme.hover)
                                        }
                                    })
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
                                        theme.accent_ink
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
                                            .text_size(px(theme.typo.ui_sm_size))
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
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_faint)
                                                .child(desc.to_string()),
                                        )
                                    }),
                            )
                    })),
            )
        })
        // Optional free-text custom input (single-line Input or multiline Textarea for Pi `editor`)
        .when(pending && detail.allow_free_text && detail.multiline, |col| {
            col.when_some(question_textarea, |c, textarea_entity| {
                c.child(
                    div()
                        .w_full()
                        .min_h(px(84.))
                        .p(px(10.))
                        .rounded(theme.r_md)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.code_size))
                        .line_height(px(theme.typo.code_line_height))
                        .child(
                            Textarea::new(&textarea_entity)
                                .appearance(false)
                                .bordered(false),
                        ),
                )
            })
        })
        .when(pending && detail.allow_free_text && !detail.multiline, |col| {
            col.when_some(question_input, |c, input_entity| {
                c.child(
                    div()
                        .w_full()
                        .h(px(32.))
                        .px(px(10.))
                        .rounded(theme.r_md)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .text_size(px(theme.typo.ui_sm_size))
                        .child(
                            Input::new(&input_entity)
                                .appearance(false)
                                .bordered(false),
                        ),
                )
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
                            .rounded(theme.r_md)
                            .bg(if can_submit {
                                theme.brand
                            } else {
                                theme.inset
                            })
                            .border_1()
                            .border_color(if can_submit {
                                theme.brand
                            } else {
                                theme.line
                            })
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .when(can_submit, |btn| {
                                btn.cursor_pointer()
                                    .hover(|s| s.opacity(0.9))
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
                                        theme.brand_fg
                                    } else {
                                        theme.text_ghost
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if can_submit {
                                        theme.brand_fg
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
                            .rounded(theme.r_md)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .hover(|s| s.bg(theme.hover))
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
            col.child(render_resolution_audit_strip(theme, &summary, positive))
        })
}

fn render_resolution_audit_strip(
    theme: &GpuiTheme,
    summary: &str,
    positive: bool,
) -> impl IntoElement {
    div()
        .w_full()
        .px(px(10.))
        .py(px(7.))
        .rounded(theme.r_md)
        .bg(if positive {
            theme.good.opacity(0.11)
        } else {
            theme.inset
        })
        .border_1()
        .border_color(if positive {
            theme.good.opacity(0.35)
        } else {
            theme.line
        })
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .child(
            svg()
                .path(if positive {
                    IconName::CircleCheck.path()
                } else {
                    IconName::CircleX.path()
                })
                .size(px(13.))
                .flex_shrink_0()
                .text_color(if positive {
                    theme.good_ink
                } else {
                    theme.text_muted
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(if positive {
                    theme.good_ink
                } else {
                    theme.text_muted
                })
                .child(summary.to_string()),
        )
}
