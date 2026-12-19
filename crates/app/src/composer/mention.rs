//! Asynchronous `@` quick-mention autocomplete overlay for the shared composer card (`V3-15`).
//!
//! Covers 3 target categories with zero SQLite schema changes:
//! 1. Project files (scanned off the UI thread; inserts ONLY a lightweight relative-path hint such
//!    as `@crates/core/src/lib.rs`, NEVER embedding full file contents into the prompt).
//! 2. Historical threads (local workspace + paired remote hosts; reuses existing lightweight
//!    `ThreadReference` chips bound to `draft_version`).
//! 3. Pinned messages (`item_seq` anchors aligned with `V3-05` targeted `thread_read(at_seq=...)`).

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    HarnessKind, MentionMenuProjection, MentionThreadCandidate, PinnedMessageCandidate,
};

use crate::composer::format_reference_chip_title;
use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use workbench_core::theme::SignalPriority;

/// Per-render snapshot synced into GPUI Global state by `WorkbenchShell::render` before rendering
/// the composer card, working identically in both `CenteredEmpty` and `BottomDock` placements.
#[derive(Debug, Clone, Default)]
pub struct MentionMenuOverlayState {
    pub open: bool,
    pub projection: MentionMenuProjection,
    pub selected_index: usize,
    pub scroll_handle: ScrollHandle,
    pub scroll_to_selected: bool,
}

impl gpui::Global for MentionMenuOverlayState {}

/// Renders the floating `@` completion popover anchored cleanly above the composer dock.
pub fn render_mention_autocomplete_popover(
    theme: &GpuiTheme,
    state: &MentionMenuOverlayState,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pulse_gen = cx
        .try_global::<crate::theme::motion::ShellMotionSnapshot>()
        .map_or(0, |s| s.mention_menu_gen);
    let pulse = crate::theme::motion::sample_popover_pulse(
        "popover-pulse-mention",
        pulse_gen,
        window,
        cx,
    );
    let proj = &state.projection;
    let query = proj.query.as_str();
    let header_title = if query.is_empty() {
        "快捷引用 @（文件 / 历史会话 / 固定消息）".to_string()
    } else {
        format!("匹配 @{query}")
    };

    let mut running_idx = 0usize;
    let file_rows: Vec<(usize, String)> = proj
        .files
        .iter()
        .cloned()
        .map(|path| {
            let idx = running_idx;
            running_idx += 1;
            (idx, path)
        })
        .collect();
    let thread_rows: Vec<(usize, MentionThreadCandidate)> = proj
        .threads
        .iter()
        .cloned()
        .map(|cand| {
            let idx = running_idx;
            running_idx += 1;
            (idx, cand)
        })
        .collect();
    let pinned_rows: Vec<(usize, PinnedMessageCandidate)> = proj
        .pinned_messages
        .iter()
        .cloned()
        .map(|cand| {
            let idx = running_idx;
            running_idx += 1;
            (idx, cand)
        })
        .collect();

    let file_badge = if proj.is_scanning_files {
        "后台扫描中…"
    } else if proj.files_truncated {
        "仅插路径 · 已设上限"
    } else {
        "仅插相对路径"
    };

    let mut selected_child_ix = None;
    let mut child_ix = 0usize;
    if !file_rows.is_empty() || proj.is_scanning_files {
        child_ix += 1; // section_header
        if file_rows.is_empty() && proj.is_scanning_files {
            child_ix += 1;
        } else {
            for (idx, _) in &file_rows {
                if *idx == state.selected_index {
                    selected_child_ix = Some(child_ix);
                }
                child_ix += 1;
            }
        }
    }
    if !thread_rows.is_empty() {
        child_ix += 1; // section_header
        for (idx, _) in &thread_rows {
            if *idx == state.selected_index {
                selected_child_ix = Some(child_ix);
            }
            child_ix += 1;
        }
    }
    if !pinned_rows.is_empty() {
        child_ix += 1; // section_header
        for (idx, _) in &pinned_rows {
            if *idx == state.selected_index {
                selected_child_ix = Some(child_ix);
            }
            child_ix += 1;
        }
    }
    if state.scroll_to_selected
        && let Some(target_ix) = selected_child_ix
    {
        state.scroll_handle.scroll_to_item(target_ix);
    }

    div()
        .id("composer-mention-popover")
        .absolute()
        .bottom_full()
        .left(px(0.))
        .right(px(0.))
        .mb(px(8.0 - 4.0 * (1.0 - pulse)))
        .opacity(0.88 + 0.12 * pulse)
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .overflow_hidden()
        .flex()
        .flex_col()
        // Header bar
        .child(
            div()
                .px(px(12.))
                .py(px(7.))
                .border_b_1()
                .border_color(theme.line)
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
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(header_title),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("↑↓ 选择 · Enter/Tab 确认 · Esc 关闭"),
                        ),
                )
                .child(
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
                                .text_color(theme.text_faint)
                                .child("按需读取 · 零全文注入"),
                        ),
                ),
        )
        // Scrollable results body
        .child(
            div()
                .id("composer-mention-popover-scroll")
                .max_h(px(320.))
                .overflow_y_scroll()
                .track_scroll(&state.scroll_handle)
                .p(px(6.))
                .flex()
                .flex_col()
                .gap(px(4.))
                // Section 1: Workspace project files (relative paths only)
                .when(!file_rows.is_empty() || proj.is_scanning_files, |col| {
                    col.child(section_header(
                        theme,
                        "项目文件",
                        Some(file_badge),
                        proj.is_scanning_files,
                    ))
                    .when(file_rows.is_empty() && proj.is_scanning_files, |c| {
                        c.child(
                            div()
                                .px(px(10.))
                                .py(px(6.))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("正在后台异步扫描当前工作区路径…"),
                        )
                    })
                    .children(file_rows.into_iter().map(|(idx, rel_path)| {
                        render_file_row(theme, idx, &rel_path, idx == state.selected_index, cx)
                    }))
                })
                // Section 2: Historical threads (reuses lightweight ThreadReference chips)
                .when(!thread_rows.is_empty(), |col| {
                    col.child(section_header(
                        theme,
                        "历史会话",
                        Some("复用引用芯片"),
                        false,
                    ))
                    .children(thread_rows.into_iter().map(|(idx, cand)| {
                        render_thread_row(theme, idx, &cand, idx == state.selected_index, cx)
                    }))
                })
                // Section 3: Pinned messages (`item_seq` anchors aligned with V3-05)
                .when(!pinned_rows.is_empty(), |col| {
                    col.child(section_header(
                        theme,
                        "固定消息",
                        Some("item_seq 定点锚点"),
                        false,
                    ))
                    .children(pinned_rows.into_iter().map(|(idx, cand)| {
                        render_pinned_message_row(
                            theme,
                            idx,
                            &cand,
                            idx == state.selected_index,
                            cx,
                        )
                    }))
                })
                // Empty state
                .when(proj.is_empty() && !proj.is_scanning_files, |col| {
                    let msg = if query.is_empty() {
                        "当前工作区暂无可引用的文件、历史会话或已提交消息 · Esc 关闭后按原文发送"
                    } else {
                        "未找到匹配项 · Esc 关闭后按原文发送"
                    };
                    col.child(
                        div()
                            .px(px(10.))
                            .py(px(12.))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child(msg),
                    )
                }),
        )
}

fn section_header(
    theme: &GpuiTheme,
    title: &str,
    badge: Option<&str>,
    highlight: bool,
) -> impl IntoElement {
    div()
        .px(px(8.))
        .pt(px(4.))
        .pb(px(2.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text_faint)
                .child(title.to_string()),
        )
        .when_some(badge, |row, label| {
            let sig = theme.signal(SignalPriority::Running);
            row.child(
                div()
                    .px(px(6.))
                    .h(px(24.))
                    .rounded(theme.r_chip)
                    .bg(if highlight { sig.bg } else { theme.inset })
                    .border_1()
                    .border_color(if highlight { sig.border } else { theme.line })
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(if highlight {
                                sig.ink
                            } else {
                                theme.text_faint
                            })
                            .font_features(theme.tabular_nums())
                            .child(label.to_string()),
                    ),
            )
        })
}

fn render_file_row(
    theme: &GpuiTheme,
    idx: usize,
    rel_path: &str,
    is_selected: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    div()
        .id(SharedString::from(format!("mention-file-row-{idx}")))
        .px(px(8.))
        .py(px(5.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .when(is_selected, |r| r.bg(theme.active))
        .when(!is_selected, |r| r.hover(|s| s.bg(theme.hover)))
        .active(|s| s.bg(theme.active))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_mention_menu_index(idx, window, cx);
        }))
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
                .gap(px(6.))
                .child(
                    svg()
                        .path(IconName::FileText.path())
                        .size(px(12.))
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
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(if is_selected {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(theme.text)
                        .truncate()
                        .child(rel_path.to_string()),
                ),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_ghost)
                .flex_shrink_0()
                .child("路径"),
        )
}

fn render_thread_row(
    theme: &GpuiTheme,
    idx: usize,
    cand: &MentionThreadCandidate,
    is_selected: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let short_title = format_reference_chip_title(&cand.reference.title);
    let remote_tag = cand.reference.host_id.as_deref().filter(|_| cand.reference.is_remote()).map(|hid| {
        let label = cand.host_display_name.as_deref().unwrap_or(hid);
        format!("@{}", crate::sidebar::format_short_host_tag(label))
    });
    let _ = HarnessKind::Codex;

    div()
        .id(SharedString::from(format!("mention-thread-row-{idx}")))
        .px(px(8.))
        .py(px(5.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .when(is_selected, |r| r.bg(theme.active))
        .when(!is_selected, |r| r.hover(|s| s.bg(theme.hover)))
        .active(|s| s.bg(theme.active))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_mention_menu_index(idx, window, cx);
        }))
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
                .gap(px(6.))
                .when_some(remote_tag, |row, tag| {
                    row.child(
                        div()
                            .px(px(5.))
                            .h(px(24.))
                            .rounded(theme.r_chip)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text_muted)
                                    .child(tag),
                            ),
                    )
                })
                .child(
                    div()
                        .px(px(5.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child(cand.reference.harness.label()),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(if is_selected {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(theme.text)
                        .truncate()
                        .child(short_title),
                ),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_ghost)
                .font_features(theme.tabular_nums())
                .flex_shrink_0()
                .child(if cand.updated_label.is_empty() {
                    "芯片".to_string()
                } else {
                    format!("{} · 芯片", cand.updated_label)
                }),
        )
}

fn render_pinned_message_row(
    theme: &GpuiTheme,
    idx: usize,
    cand: &PinnedMessageCandidate,
    is_selected: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let seq_badge = format!("#{}", cand.item_seq);
    let title = format_reference_chip_title(&cand.thread_title);
    let scope_tag = if cand.is_current_thread {
        "当前会话"
    } else {
        "历史会话"
    };

    div()
        .id(SharedString::from(format!("mention-pinned-row-{idx}")))
        .px(px(8.))
        .py(px(5.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .when(is_selected, |r| r.bg(theme.active))
        .when(!is_selected, |r| r.hover(|s| s.bg(theme.hover)))
        .active(|s| s.bg(theme.active))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_mention_menu_index(idx, window, cx);
        }))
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
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .px(px(5.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .font_features(theme.tabular_nums())
                                        .child(seq_badge),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child(format!("{} · {}", scope_tag, cand.role_label())),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if is_selected {
                                    theme.text
                                } else {
                                    theme.text_muted
                                })
                                .truncate()
                                .child(title),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(if is_selected {
                            theme.text
                        } else {
                            theme.text_faint
                        })
                        .truncate()
                        .child(cand.preview.clone()),
                ),
        )
        .child(
            div()
                .font(theme.fonts.mono_font.clone())
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_ghost)
                .flex_shrink_0()
                .child("锚点"),
        )
}
