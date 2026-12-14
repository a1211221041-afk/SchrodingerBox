//! Transcript card primitives (`r-lg = 13 DIP`, Oryn D-draft visual tokens).
//!
//! Houses:
//! - Fenced code block recessed well (`--inset`) with in-block selectable text & "复制代码" button (M0-07)
//! - Compact tool-call placeholder row (clean extension point for M0-08 full Diff & command output)
//! - Inline interaction anchor placeholder (clean extension point for M0-09 interactive approvals/questions)

use std::ops::Range;

use gpui::{
    InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, WeakEntity, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::model::{PendingInteractionKind, PendingInteractionRef, SelectionBlockKey};
use workbench_core::theme::ToolCategory;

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

/// Compact Oryn-style rounded tool call placeholder row (`r-lg = 13 DIP`), cleanly structured
/// for M0-08 to expand with collapsible command output and unified Diff inspection.
#[allow(clippy::too_many_arguments)]
pub fn render_tool_call_placeholder(
    theme: &GpuiTheme,
    id: &str,
    category: ToolCategory,
    tool_name: &str,
    summary: &str,
    status_label: &str,
    stats_label: Option<&str>,
    completed: bool,
) -> impl IntoElement {
    let icon = match category {
        ToolCategory::Read => IconName::FileText,
        ToolCategory::Edit => IconName::Pencil,
        ToolCategory::Exec => IconName::Terminal,
        ToolCategory::Web => IconName::Globe,
        ToolCategory::Agent => IconName::Bot,
    };
    let cat_color = theme.category_color(category);
    let cat_bg = theme.category_tile_bg(category);

    div()
        .id(SharedString::from(format!("tool-placeholder-{id}")))
        .w_full()
        .h(px(40.))
        .px(px(10.))
        .rounded(theme.r_lg)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(9.))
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
        .child(
            div()
                .font(theme.fonts.mono_font.clone())
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .flex_shrink_0()
                .child(tool_name.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(theme.typo.ui_sm_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(summary.to_string()),
        )
        .when_some(stats_label, |row, stats| {
            row.child(
                div()
                    .font(theme.fonts.mono_font.clone())
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .flex_shrink_0()
                    .child(stats.to_string()),
            )
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .flex_shrink_0()
                .child(if completed {
                    svg()
                        .path(IconName::CircleCheck.path())
                        .size(px(13.))
                        .text_color(theme.good)
                        .into_any_element()
                } else {
                    div()
                        .w(px(7.))
                        .h(px(7.))
                        .rounded_full()
                        .bg(theme.brand)
                        .into_any_element()
                })
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(if completed {
                            theme.text_faint
                        } else {
                            theme.accent_ink
                        })
                        .child(status_label.to_string()),
                )
                .child(
                    svg()
                        .path(IconName::ChevronRight.path())
                        .size(px(13.))
                        .text_color(theme.text_ghost),
                ),
        )
}

/// Inline pending approval / question anchor card reserved for M0-09 interactive forms;
/// highlights with teal border when targeted by `focused_interaction_id` from the sidebar Inbox.
pub fn render_interaction_placeholder(
    theme: &GpuiTheme,
    pending: &PendingInteractionRef,
    is_focused: bool,
) -> impl IntoElement {
    let icon = match pending.kind {
        PendingInteractionKind::Approval => IconName::ShieldAlert,
        PendingInteractionKind::Question => IconName::CircleAlert,
    };

    div()
        .id(SharedString::from(format!("interaction-anchor-{}", pending.id)))
        .w_full()
        .p(px(12.))
        .rounded(theme.r_lg)
        .bg(if is_focused {
            theme.accent_soft
        } else {
            theme.raised
        })
        .border_1()
        .border_color(if is_focused {
            theme.brand
        } else {
            theme.brand.opacity(0.42)
        })
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .w(px(28.))
                .h(px(28.))
                .rounded(theme.r_sm)
                .bg(theme.brand.opacity(0.16))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(14.))
                        .text_color(theme.accent_ink),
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
                                .text_color(theme.accent_ink)
                                .child(pending.kind.badge()),
                        )
                        .when(is_focused, |row| {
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
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text)
                        .child(pending.summary.clone()),
                ),
        )
}
