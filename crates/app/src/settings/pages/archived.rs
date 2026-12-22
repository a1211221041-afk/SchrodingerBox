use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::model::{ArchivedThreadRecord, HarnessKind};
use workbench_core::theme::SignalPriority;

use crate::settings::SettingsWindow;
use crate::theme::GpuiTheme;

use super::render_inspector_section;

/// Right-aligned page header actions for Settings `Archived`: Refresh + Danger Purge All (`WO-118`).
pub(super) fn render_header_actions(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let has_archived = !window_view.snapshot().archived_threads.is_empty();
    let err_sig = theme.signal(SignalPriority::Error);

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .id("settings-btn-refresh-archived")
                .h(px(28.))
                .px(px(10.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line_strong)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.refresh_archived_threads(cx);
                }))
                .child(
                    svg()
                        .path(IconName::RotateCcw.path())
                        .size(px(12.))
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("刷新列表"),
                ),
        )
        .child(
            div()
                .id("settings-btn-purge-all-archived")
                .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                .h(px(28.))
                .px(px(11.))
                .rounded(theme.r_control)
                .bg(if has_archived {
                    err_sig.bg
                } else {
                    theme.inset
                })
                .border_1()
                .border_color(if has_archived {
                    err_sig.border
                } else {
                    theme.line
                })
                .when(has_archived, |btn| {
                    btn.cursor_pointer()
                        .hover(move |s| s.bg(err_sig.dot.opacity(0.22)))
                        .active(|s| s.bg(theme.press_danger_bg()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.request_purge_all_archived(cx);
                        }))
                })
                .when(!has_archived, |btn| btn.opacity(0.5))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .child(
                    svg()
                        .path(IconName::ShieldAlert.path())
                        .size(px(12.))
                        .text_color(if has_archived {
                            err_sig.ink
                        } else {
                            theme.text_ghost
                        }),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(if has_archived {
                            err_sig.ink
                        } else {
                            theme.text_ghost
                        })
                        .child("一键彻底删除"),
                ),
        )
        .into_any_element()
}

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let total = snap.archived_threads.len();
    let root_count = snap
        .archived_threads
        .iter()
        .filter(|r| r.hierarchy_depth == 0)
        .count();
    let nested_count = total.saturating_sub(root_count);

    let summary_desc = if total == 0 {
        "共 0 条 · 归档后的会话会从主侧栏隐藏但保留历史".to_string()
    } else if nested_count > 0 {
        format!("共 {total} 条（含 {root_count} 个顶层与 {nested_count} 个嵌套子会话）")
    } else {
        format!("共 {total} 条 · 可随时查看详情、恢复到主侧栏或彻底清理")
    };

    let mut section = render_inspector_section(theme, "已归档会话列表", Some(&summary_desc));

    if snap.archived_threads.is_empty() {
        section = section.child(
            div()
                .py(px(22.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_muted)
                        .child("暂无已归档会话"),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("在主窗口左侧会话列表右键点击任意本地会话并选择「归档…」后，该会话及其嵌套子会话将汇总于此。"),
                ),
        );
    } else {
        let len = snap.archived_threads.len();
        for (idx, rec) in snap.archived_threads.iter().enumerate() {
            section = section.child(render_archived_row(theme, idx, rec, idx + 1 == len, cx));
        }
    }

    div().flex().flex_col().gap(px(16.)).child(section)
}

fn render_archived_row(
    theme: &GpuiTheme,
    idx: usize,
    rec: &ArchivedThreadRecord,
    is_last: bool,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let indent_px = (rec.hierarchy_depth.min(4) as f32) * 18.0;
    let tid_view = rec.thread.id.clone();
    let tid_restore = rec.thread.id.clone();
    let title_restore = rec.thread.title.clone();
    let desc_count = rec.archived_descendant_count;
    let include_descendants = desc_count > 0;
    let restore_label = if desc_count > 0 {
        format!("恢复（含 {desc_count} 子会话）")
    } else {
        "取消归档".to_string()
    };
    let harness_label = harness_badge_label(rec.thread.harness);

    div()
        .id(SharedString::from(format!("settings-archived-row-{idx}")))
        .w_full()
        .pl(px(indent_px))
        .py(px(10.))
        .when(!is_last, |row| row.border_b_1().border_color(theme.line))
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
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .min_w(px(0.))
                        .when(rec.hierarchy_depth > 0, |row| {
                            row.child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0()
                                    .child("↳"),
                            )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(rec.thread.title.clone()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(meta_chip(theme, harness_label, true))
                        .child(meta_chip(theme, rec.workspace_name.clone(), false))
                        .child(meta_chip(
                            theme,
                            format!("归档于 {}", rec.archived_label),
                            false,
                        ))
                        .when(rec.archived_descendant_count > 0, |row| {
                            row.child(meta_chip(
                                theme,
                                format!("含 {} 个子会话", rec.archived_descendant_count),
                                false,
                            ))
                        })
                        .when_some(
                            rec.parent_title
                                .as_deref()
                                .filter(|s| !s.trim().is_empty()),
                            |row, parent_title| {
                                row.child(meta_chip(
                                    theme,
                                    format!("上级：{parent_title}"),
                                    false,
                                ))
                            },
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .flex_shrink_0()
                .child(
                    div()
                        .id(SharedString::from(format!("settings-archived-view-{idx}")))
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.view_archived_thread(tid_view.clone(), cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::MessageSquare.path())
                                .size(px(12.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("查看"),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "settings-archived-restore-{idx}"
                        )))
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.ink)
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.unarchive_thread(
                                tid_restore.clone(),
                                title_restore.clone(),
                                include_descendants,
                                desc_count,
                                cx,
                            );
                        }))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(12.))
                                .text_color(theme.ink_fg),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.ink_fg)
                                .child(restore_label),
                        ),
                ),
        )
}

fn harness_badge_label(harness: HarnessKind) -> &'static str {
    harness.label()
}

fn meta_chip(
    theme: &GpuiTheme,
    text: impl Into<SharedString>,
    emphasized: bool,
) -> impl IntoElement {
    div()
        .px(px(6.))
        .h(px(22.))
        .rounded(theme.r_chip)
        .bg(if emphasized { theme.panel } else { theme.inset })
        .border_1()
        .border_color(if emphasized {
            theme.line_strong
        } else {
            theme.line
        })
        .flex()
        .items_center()
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .font_weight(if emphasized {
                    gpui::FontWeight::MEDIUM
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if emphasized {
                    theme.text
                } else {
                    theme.text_muted
                })
                .child(text.into()),
        )
}
