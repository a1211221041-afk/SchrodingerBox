//! Center conversation paper sheet (`r-xl = 22 DIP`, exact `48 DIP` header,
//! centered empty state with workspace selector & composer card, and bottom floating dock).

use gpui::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::TextareaState;
use gpui_kit_assets::IconName;
use workbench_core::layout::{
    LayoutMetrics, THREAD_HEADER_HEIGHT, WindowChromeMode, WindowControlsSlot,
};
use workbench_core::model::{
    PendingInteractionKind, PendingInteractionRef, ThreadMessage, ThreadMessageRole,
    ThreadRunState, ThreadSummary, WorkbenchStore,
};

use crate::composer::{ComposerCardProps, ComposerPlacement, render_composer_card};
use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::window::{drag_spacer, render_window_controls};

pub struct ThreadSheetProps<'a> {
    pub metrics: &'a LayoutMetrics,
    pub chrome_mode: WindowChromeMode,
    pub store: &'a WorkbenchStore,
    pub composer: &'a Entity<TextareaState>,
    pub can_send: bool,
    pub viewport_width: f32,
    pub viewport_height: f32,
}

pub fn render_thread_sheet(
    theme: &GpuiTheme,
    props: ThreadSheetProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let metrics = props.metrics;
    let store = props.store;
    let active_thread = store.active_thread();
    let workspace_name = store
        .active_thread_workspace()
        .map(|w| w.name.as_str())
        .unwrap_or("未选择工作区");
    let harness_label = active_thread
        .map(|t| t.harness.label())
        .unwrap_or("Codex");

    let status_left = format!(
        "青碧主题 · {} · 视口 {}×{} DIP",
        theme.mode.label(),
        props.viewport_width.round() as i32,
        props.viewport_height.round() as i32
    );
    let status_right = if metrics.right_panel_auto_collapsed {
        "窄窗模式 · 右栏已自动收起".to_string()
    } else if active_thread.is_some() {
        format!("工作区 {workspace_name}")
    } else {
        "三栏纸面 · 缝距 8 DIP".to_string()
    };

    div()
        .id("workbench-thread-sheet")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .rounded(theme.r_xl)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .shadow(theme.sh_sm.clone())
        .overflow_hidden()
        // Exact 48 DIP thread header
        .child(render_thread_header(
            theme,
            metrics,
            props.chrome_mode,
            workspace_name,
            active_thread,
            harness_label,
            window,
            cx,
        ))
        // Either centered empty state (M0-05) or active thread view with bottom floating dock
        .when(active_thread.is_none(), |sheet| {
            sheet.child(render_empty_state(
                theme,
                store,
                props.composer,
                props.can_send,
                workspace_name,
                harness_label,
                status_left.clone(),
                status_right.clone(),
                window,
                cx,
            ))
        })
        .when_some(active_thread, |sheet, thread| {
            sheet
                .child(render_thread_transcript_body(
                    theme,
                    thread,
                    store.focused_interaction_id.as_deref(),
                ))
                .child(
                    div()
                        .px(px(18.))
                        .pb(px(14.))
                        .pt(px(6.))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .w_full()
                                .max_w(px(760.))
                                .child(render_composer_card(
                                    theme,
                                    ComposerCardProps {
                                        placement: ComposerPlacement::BottomDock,
                                        textarea: props.composer,
                                        can_send: props.can_send,
                                        workspace_name,
                                        harness_label,
                                        status_left: status_left.clone(),
                                        status_right: status_right.clone(),
                                    },
                                    window,
                                    cx,
                                )),
                        ),
                )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_thread_header(
    theme: &GpuiTheme,
    metrics: &LayoutMetrics,
    chrome_mode: WindowChromeMode,
    workspace_name: &str,
    active_thread: Option<&ThreadSummary>,
    harness_label: &str,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let right_toggle_icon = if metrics.right_panel_visible {
        IconName::PanelRightClose
    } else {
        IconName::PanelRightOpen
    };
    let thread_title = active_thread
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "新会话".to_string());
    let has_pending = active_thread.is_some_and(ThreadSummary::has_pending_interactions);
    let is_running = active_thread.is_some_and(|t| t.state.is_running());

    div()
        .id("workbench-thread-header")
        .h(px(THREAD_HEADER_HEIGHT))
        .px(px(12.))
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .flex_shrink_0()
        // Reopen sidebar button when left sidebar is collapsed
        .when(!metrics.sidebar_visible, |header| {
            header.child(
                div()
                    .id("btn-reopen-sidebar")
                    .w(px(32.))
                    .h(px(32.))
                    .rounded(theme.r_md)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(theme.hover))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_sidebar(cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::PanelLeftOpen.path())
                            .size(px(15.))
                            .text_color(theme.text_muted),
                    ),
            )
        })
        // Workspace / thread breadcrumb + Harness badge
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
                        .text_color(theme.text_faint)
                        .flex_shrink_0()
                        .child(workspace_name.to_string()),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text_ghost)
                        .flex_shrink_0()
                        .child("/"),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .truncate()
                        .child(thread_title),
                )
                .child(
                    div()
                        .px(px(7.))
                        .h(px(20.))
                        .rounded(theme.r_xs)
                        .bg(theme.raised)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .when(has_pending || is_running, |badge| {
                            badge.child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(if has_pending { theme.brand } else { theme.good }),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child(harness_label.to_string()),
                        ),
                ),
        )
        .child(drag_spacer(chrome_mode))
        // Right panel toggle button
        .child(
            div()
                .id("btn-toggle-right-panel")
                .h(px(32.))
                .px(if metrics.right_panel_visible {
                    px(0.)
                } else {
                    px(10.)
                })
                .when(metrics.right_panel_visible, |el| el.w(px(32.)))
                .rounded(theme.r_md)
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .flex_shrink_0()
                .when(!metrics.right_panel_visible, |el| {
                    el.bg(theme.accent_soft)
                        .border_1()
                        .border_color(theme.brand.opacity(0.35))
                })
                .when(metrics.right_panel_visible, |el| {
                    el.hover(|s| s.bg(theme.hover))
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_right_panel(window, cx);
                }))
                .child(
                    svg()
                        .path(right_toggle_icon.path())
                        .size(px(15.))
                        .text_color(if metrics.right_panel_visible {
                            theme.text_muted
                        } else {
                            theme.accent_ink
                        }),
                )
                .when(!metrics.right_panel_visible, |el| {
                    el.child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.accent_ink)
                            .child("展开右栏"),
                    )
                }),
        )
        // Windows caption controls relocate here when right panel is collapsed
        .when(
            metrics.controls_slot == WindowControlsSlot::ThreadHeader,
            |header| {
                header
                    .child(div().w(px(1.)).h(px(16.)).bg(theme.line).mx(px(2.)))
                    .child(render_window_controls(theme, window))
            },
        )
}

#[allow(clippy::too_many_arguments)]
fn render_empty_state(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    composer: &Entity<TextareaState>,
    can_send: bool,
    workspace_name: &str,
    harness_label: &str,
    status_left: String,
    status_right: String,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let active_ws_path = store
        .active_workspace()
        .map(|w| w.path.clone())
        .unwrap_or_default();

    div()
        .id("workbench-empty-state")
        .flex_1()
        .min_h(px(0.))
        .px(px(28.))
        .py(px(24.))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .overflow_y_scroll()
        .child(
            div()
                .w_full()
                .max_w(px(680.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(18.))
                // Centered product emblem + title
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .w(px(44.))
                                .h(px(44.))
                                .rounded(theme.r_lg)
                                .bg(theme.ink)
                                .shadow(theme.sh_sm.clone())
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(theme.ink_fg)
                                        .child("HW"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(22.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("Harness Workbench"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_size))
                                .text_color(theme.text_muted)
                                .child("选择一个本地工作区，输入第一条任务开始新会话"),
                        ),
                )
                // Local workspace selector pills
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .justify_center()
                                .gap(px(8.))
                                .children(store.workspaces.iter().map(|ws| {
                                    let is_selected = store.active_workspace_id == ws.id;
                                    let ws_id = ws.id.clone();
                                    div()
                                        .id(SharedString::from(format!("empty-ws-pick-{}", ws.id)))
                                        .h(px(32.))
                                        .px(px(11.))
                                        .rounded(theme.r_md)
                                        .cursor_pointer()
                                        .bg(if is_selected {
                                            theme.accent_soft
                                        } else {
                                            theme.raised
                                        })
                                        .border_1()
                                        .border_color(if is_selected {
                                            theme.brand.opacity(0.6)
                                        } else {
                                            theme.line
                                        })
                                        .when(!is_selected, |el| el.hover(|s| s.bg(theme.hover)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_workspace(ws_id.clone(), cx);
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            svg()
                                                .path(if is_selected {
                                                    IconName::FolderOpen.path()
                                                } else {
                                                    IconName::Folder.path()
                                                })
                                                .size(px(13.))
                                                .text_color(if is_selected {
                                                    theme.accent_ink
                                                } else {
                                                    theme.text_faint
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .font_weight(if is_selected {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                })
                                                .text_color(if is_selected {
                                                    theme.accent_ink
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(ws.name.clone()),
                                        )
                                })),
                        )
                        .when(!active_ws_path.is_empty(), |col| {
                            col.child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .child(active_ws_path),
                            )
                        }),
                )
                // Centered composer card (same visual language as the bottom floating dock)
                .child(render_composer_card(
                    theme,
                    ComposerCardProps {
                        placement: ComposerPlacement::CenteredEmpty,
                        textarea: composer,
                        can_send,
                        workspace_name,
                        harness_label,
                        status_left,
                        status_right,
                    },
                    window,
                    cx,
                )),
        )
}

fn render_thread_transcript_body(
    theme: &GpuiTheme,
    thread: &ThreadSummary,
    focused_interaction_id: Option<&str>,
) -> impl IntoElement {
    div()
        .id("workbench-thread-transcript")
        .flex_1()
        .min_h(px(0.))
        .px(px(26.))
        .py(px(18.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .items_center()
        .child(
            div()
                .w_full()
                .max_w(px(760.))
                .flex()
                .flex_col()
                .gap(px(14.))
                .children(thread.messages.iter().map(|msg| {
                    render_message_item(theme, msg, focused_interaction_id)
                }))
                .when_some(thread.state.running_summary(), |col, action| {
                    col.child(render_running_footer(theme, action))
                })
                .when(
                    matches!(thread.state, ThreadRunState::Completed),
                    |col| {
                        col.child(
                            div()
                                .pt(px(4.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    svg()
                                        .path(IconName::CircleCheck.path())
                                        .size(px(13.))
                                        .text_color(theme.good),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .child(format!("回合已完成 · {}", thread.updated_label)),
                                ),
                        )
                    },
                ),
        )
}

fn render_message_item(
    theme: &GpuiTheme,
    msg: &ThreadMessage,
    focused_interaction_id: Option<&str>,
) -> impl IntoElement {
    match msg.role {
        ThreadMessageRole::User => div()
            .w_full()
            .flex()
            .flex_row()
            .justify_end()
            .child(
                div()
                    .max_w(px(580.))
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(theme.r_lg)
                    .bg(theme.raised)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(theme.typo.ui_size))
                            .line_height(px(theme.typo.ui_line_height))
                            .text_color(theme.text)
                            .child(msg.content.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .text_size(px(10.5))
                            .text_color(theme.text_faint)
                            .child(msg.timestamp.clone()),
                    ),
            )
            .into_any_element(),
        ThreadMessageRole::Assistant => {
            let interaction = msg.interaction.as_ref();
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(theme.typo.prose_size))
                        .line_height(px(theme.typo.prose_line_height_dip()))
                        .text_color(theme.text)
                        .child(msg.content.clone()),
                )
                .when_some(interaction, |col, pending| {
                    let is_focused = focused_interaction_id == Some(pending.id.as_str());
                    col.child(render_pending_interaction_anchor(theme, pending, is_focused))
                })
                .into_any_element()
        }
    }
}

/// Lightweight target card reserved for M0-09 full approval/question cards;
/// highlights with teal border when jumped to from the sidebar Inbox filter.
fn render_pending_interaction_anchor(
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
            theme.brand.opacity(0.4)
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

fn render_running_footer(theme: &GpuiTheme, action: &str) -> impl IntoElement {
    div()
        .pt(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .w(px(7.))
                .h(px(7.))
                .rounded_full()
                .bg(theme.good)
                .flex_shrink_0(),
        )
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(format!("工作中… {action}")),
        )
}
