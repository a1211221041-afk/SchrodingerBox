//! Left navigation sidebar sheet (`288 DIP` wide / `256 DIP` compact, `r-2xl = 25 DIP`).
//!
//! Implements M0-04:
//! - Brand row with new-thread action (switches center sheet to empty state)
//! - Live title-filtering search input + clear trigger
//! - In-sidebar Inbox filter button with teal pending-interaction count badge
//! - "需要你" quick-jump section + workspace-grouped thread tree with running summaries & pending dots
//! - Bottom Oryn-style capsule navigation switching between "线程" and "项目"

use gpui::{
    AnyElement, Context, Entity, Focusable as _, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _,
    px, svg,
};
use gpui_component::input::{Input, InputState};
use gpui_kit_assets::IconName;
use workbench_core::layout::{THREAD_HEADER_HEIGHT, WindowChromeMode};
use workbench_core::model::{
    HarnessKind, SidebarNavTab, ThreadRunState, ThreadSummary, WorkbenchStore,
};
use workbench_core::theme::ThemeMode;

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::window::drag_spacer;

pub struct SidebarRenderProps<'a> {
    pub width: f32,
    pub chrome_mode: WindowChromeMode,
    pub store: &'a WorkbenchStore,
    pub search_input: &'a Entity<InputState>,
    pub workspace_path_input: &'a Entity<InputState>,
}

pub fn render_sidebar(
    theme: &GpuiTheme,
    props: SidebarRenderProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let store = props.store;
    let active_nav = store.nav_tab;
    let pending_total = store.pending_interaction_count();
    let inbox_active = store.filter.inbox_only;
    let has_search = !store.filter.search_query.trim().is_empty();
    let search_focused = props.search_input.read(cx).focus_handle(cx).is_focused(window);
    let theme_icon = match theme.mode {
        ThemeMode::Dark => IconName::Sun,
        ThemeMode::Light => IconName::Moon,
    };

    div()
        .id("workbench-sidebar")
        .w(px(props.width))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .rounded(theme.r_2xl)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .shadow(theme.sh_sm.clone())
        .overflow_hidden()
        // Brand row (48 DIP)
        .child(
            div()
                .h(px(THREAD_HEADER_HEIGHT))
                .px(px(14.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .flex_shrink_0()
                // Own geometric product mark
                .child(
                    div()
                        .w(px(24.))
                        .h(px(24.))
                        .rounded(theme.r_sm)
                        .bg(theme.ink)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme.ink_fg)
                                .child("HW"),
                        ),
                )
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("Harness"),
                )
                .child(drag_spacer(props.chrome_mode))
                // Runtime Dark / Light theme switch
                .child(
                    div()
                        .id("btn-toggle-theme")
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(theme.r_md)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme.text_muted)
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_theme(window, cx);
                        }))
                        .child(
                            svg()
                                .path(theme_icon.path())
                                .size(px(14.))
                                .text_color(theme.text_muted),
                        ),
                )
                // Collapse sidebar button
                .child(
                    div()
                        .id("btn-collapse-sidebar")
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(theme.r_md)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme.text_muted)
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_sidebar(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::PanelLeftClose.path())
                                .size(px(14.))
                                .text_color(theme.text_muted),
                        ),
                )
                // Primary ink "+" button -> switches center sheet to empty state
                .child(
                    div()
                        .id("btn-new-thread")
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(theme.r_md)
                        .bg(theme.ink)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.opacity(0.88))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.start_new_thread(None, window, cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::Plus.path())
                                .size(px(14.))
                                .text_color(theme.ink_fg),
                        ),
                ),
        )
        // Search box & Inbox filter row
        .child(
            div()
                .px(px(10.))
                .pb(px(6.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .flex_shrink_0()
                // Live title search input
                .child(
                    div()
                        .h(px(32.))
                        .px(px(9.))
                        .rounded(theme.r_md)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(if search_focused {
                            theme.brand.opacity(0.75)
                        } else {
                            theme.line
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::Search.path())
                                .size(px(13.))
                                .flex_shrink_0()
                                .text_color(if search_focused {
                                    theme.accent_ink
                                } else {
                                    theme.text_faint
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.ui_sm_size))
                                .child(
                                    Input::new(props.search_input)
                                        .appearance(false)
                                        .bordered(false),
                                ),
                        )
                        .when(has_search, |row| {
                            row.child(
                                div()
                                    .id("btn-clear-sidebar-search")
                                    .w(px(20.))
                                    .h(px(20.))
                                    .rounded(theme.r_xs)
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(theme.hover))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.clear_sidebar_search(window, cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::X.path())
                                            .size(px(12.))
                                            .text_color(theme.text_faint),
                                    ),
                            )
                        })
                        .when(!has_search, |row| {
                            row.child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0()
                                    .child("Ctrl K"),
                            )
                        }),
                )
                // Inbox filter button with teal pending-count badge
                .child(
                    div()
                        .id("btn-sidebar-inbox-filter")
                        .h(px(32.))
                        .px(px(10.))
                        .rounded(theme.r_sm)
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .border_1()
                        .border_color(if inbox_active {
                            theme.brand.opacity(0.45)
                        } else {
                            theme.panel.opacity(0.0)
                        })
                        .when(inbox_active, |el| el.bg(theme.accent_soft))
                        .when(!inbox_active, |el| el.hover(|s| s.bg(theme.hover)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_inbox_filter(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::Inbox.path())
                                .size(px(14.))
                                .text_color(if inbox_active {
                                    theme.accent_ink
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(theme.typo.ui_size))
                                .font_weight(if inbox_active {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(if inbox_active {
                                    theme.accent_ink
                                } else {
                                    theme.text
                                })
                                .child(if inbox_active {
                                    "收件箱 · 仅看待处理"
                                } else {
                                    "收件箱"
                                }),
                        )
                        .child(inbox_count_pill(theme, pending_total, inbox_active)),
                )
                // Quick three-Harness new-thread pills (`Codex` / `Pi` / `agy`, M3-01)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .children(
                            [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy]
                                .into_iter()
                                .map(|target| {
                                    let is_active_new = store.active_thread_id.is_none()
                                        && store.selected_new_thread_harness == target;
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-sidebar-new-{}",
                                            target.code()
                                        )))
                                        .flex_1()
                                        .min_w(px(0.))
                                        .h(px(26.))
                                        .px(px(6.))
                                        .rounded(theme.r_sm)
                                        .cursor_pointer()
                                        .bg(if is_active_new {
                                            theme.accent_soft
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if is_active_new {
                                            theme.brand.opacity(0.45)
                                        } else {
                                            theme.line
                                        })
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.start_new_thread_with_harness(
                                                None, target, window, cx,
                                            );
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_center()
                                        .gap(px(3.))
                                        .child(
                                            svg()
                                                .path(IconName::Plus.path())
                                                .size(px(10.5))
                                                .flex_shrink_0()
                                                .text_color(if is_active_new {
                                                    theme.accent_ink
                                                } else {
                                                    theme.text_faint
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(if is_active_new {
                                                    theme.accent_ink
                                                } else {
                                                    theme.text_muted
                                                })
                                                .truncate()
                                                .child(target.label()),
                                        )
                                }),
                        ),
                ),
        )
        // Scrollable main body: Threads tree or Projects manager
        .child(
            div()
                .id("sidebar-scroll-body")
                .flex_1()
                .min_h(px(0.))
                .px(px(10.))
                .py(px(4.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.))
                .when(active_nav == SidebarNavTab::Threads, |body| {
                    body.child(render_threads_body(theme, store, cx))
                })
                .when(active_nav == SidebarNavTab::Projects, |body| {
                    body.child(render_projects_body(
                        theme,
                        store,
                        props.workspace_path_input,
                        window,
                        cx,
                    ))
                }),
        )
        // Bottom floating capsule navigation ("线程" | "项目")
        .child(
            div()
                .px(px(10.))
                .pb(px(10.))
                .pt(px(6.))
                .flex_shrink_0()
                .child(
                    div()
                        .p(px(4.))
                        .rounded(theme.r_xl)
                        .bg(theme.floating)
                        .border_1()
                        .border_color(theme.line)
                        .shadow(theme.sh_xs.clone())
                        .flex()
                        .flex_row()
                        .gap(px(4.))
                        .child(nav_capsule_item(
                            "nav-threads",
                            IconName::MessageSquare,
                            SidebarNavTab::Threads,
                            active_nav == SidebarNavTab::Threads,
                            theme,
                            cx,
                        ))
                        .child(nav_capsule_item(
                            "nav-projects",
                            IconName::Folder,
                            SidebarNavTab::Projects,
                            active_nav == SidebarNavTab::Projects,
                            theme,
                            cx,
                        )),
                ),
        )
}

fn render_threads_body(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let needs_you = store.needs_you_threads();
    let groups = store.filtered_workspace_groups();
    let show_needs_you = !store.filter.inbox_only && !needs_you.is_empty();

    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .when(show_needs_you, |col| {
            col.child(render_needs_you_section(theme, store, &needs_you, cx))
        })
        .when(groups.is_empty(), |col| {
            col.child(render_empty_filter_notice(theme, store, cx))
        })
        .children(groups.into_iter().map(|group| {
            let ws = group.workspace;
            let ws_id = ws.id.clone();
            let ws_name = ws.name.clone();
            let ws_badge = ws.short_badge.clone();
            let thread_count = group.threads.len();

            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                // Workspace directory group header
                .child(
                    div()
                        .px(px(8.))
                        .h(px(26.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            div()
                                .w(px(18.))
                                .h(px(18.))
                                .rounded(theme.r_xs)
                                .bg(theme.accent_soft)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(theme.accent_ink)
                                        .child(ws_badge),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(ws_name),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-ws-new-{ws_id}")))
                                .w(px(20.))
                                .h(px(20.))
                                .rounded(theme.r_xs)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_new_thread(Some(ws_id.clone()), window, cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::Plus.path())
                                        .size(px(12.))
                                        .text_color(theme.text_faint),
                                ),
                        )
                        .child(neutral_count_pill(theme, thread_count)),
                )
                .children(group.threads.into_iter().map(|thread| {
                    let is_selected =
                        store.active_thread_id.as_deref() == Some(thread.id.as_str());
                    render_thread_row(theme, thread, is_selected, store.filter.inbox_only, cx)
                }))
        }))
        .when(store.search_has_more, |col| {
            let loaded = store
                .sqlite_search_result_ids
                .as_ref()
                .map_or(store.threads.len(), Vec::len);
            let total = store.search_total_matches;
            col.child(
                div()
                    .id("btn-load-more-threads")
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(theme.r_md)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(theme.hover))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.load_more_search_results(cx);
                    }))
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.accent_ink)
                            .child(format!("加载更多会话（{loaded}/{total}）")),
                    ),
            )
        })
}

fn render_needs_you_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    needs_you: &[&ThreadSummary],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pending_items_total: usize = needs_you.iter().map(|t| t.pending_interactions.len()).sum();

    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .px(px(8.))
                .h(px(24.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    svg()
                        .path(IconName::Hand.path())
                        .size(px(12.))
                        .text_color(theme.accent_ink),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .child("需要你"),
                )
                .child(inbox_count_pill(theme, pending_items_total, false)),
        )
        .children(needs_you.iter().map(|thread| {
            let thread_id = thread.id.clone();
            let focus_id = thread.first_pending_interaction().map(|p| p.id.clone());
            let badge = thread
                .first_pending_interaction()
                .map(|p| p.kind.badge())
                .unwrap_or("待处理");
            let is_selected = store.active_thread_id.as_deref() == Some(thread.id.as_str())
                && store.focused_interaction_id.is_some();

            div()
                .id(SharedString::from(format!("needs-you-{}", thread.id)))
                .px(px(10.))
                .py(px(7.))
                .rounded(theme.r_sm)
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .when(is_selected, |el| el.bg(theme.accent_soft))
                .when(!is_selected, |el| el.hover(|s| s.bg(theme.hover)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_thread(thread_id.clone(), focus_id.clone(), window, cx);
                }))
                .child(
                    div()
                        .w(px(7.))
                        .h(px(7.))
                        .rounded_full()
                        .bg(theme.brand)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(thread.title.clone()),
                )
                .child(
                    div()
                        .px(px(5.))
                        .h(px(17.))
                        .rounded(theme.r_xs)
                        .bg(theme.accent_soft)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme.accent_ink)
                                .child(badge),
                        ),
                )
        }))
}

fn render_thread_row(
    theme: &GpuiTheme,
    thread: &ThreadSummary,
    is_selected: bool,
    inbox_only: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let thread_id = thread.id.clone();
    let focus_id = if inbox_only {
        thread.first_pending_interaction().map(|p| p.id.clone())
    } else {
        None
    };
    let has_pending = thread.has_pending_interactions();
    let is_running = thread.state.is_running();
    let subtitle = thread.sidebar_subtitle().to_string();

    div()
        .id(SharedString::from(format!("thread-row-{}", thread.id)))
        .px(px(10.))
        .py(px(8.))
        .rounded(if is_selected { theme.r_lg } else { theme.r_sm })
        .cursor_pointer()
        .border_1()
        .border_color(if is_selected {
            theme.line
        } else {
            theme.panel.opacity(0.0)
        })
        .when(is_selected, |el| el.bg(theme.active))
        .when(!is_selected, |el| el.hover(|s| s.bg(theme.hover)))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_thread(thread_id.clone(), focus_id.clone(), window, cx);
        }))
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                // State indicator: pending (teal dot) / running (good dot) / completed (subtle check)
                .child(render_thread_state_dot(theme, &thread.state, has_pending))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(if is_selected || has_pending {
                            gpui::FontWeight::MEDIUM
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(if is_selected {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .truncate()
                        .child(thread.title.clone()),
                )
                .when(has_pending, |row| {
                    let count = thread.pending_interactions.len();
                    if count > 1 {
                        row.child(inbox_count_pill(theme, count, false))
                    } else {
                        row.child(
                            div()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded_full()
                                .bg(theme.brand)
                                .flex_shrink_0(),
                        )
                    }
                }),
        )
        .child(
            div()
                .pl(px(13.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child({
                    let (badge_bg, badge_border, badge_fg) = match thread.harness {
                        HarnessKind::Pi => {
                            (theme.accent_soft, theme.brand.opacity(0.35), theme.accent_ink)
                        }
                        HarnessKind::Agy => (
                            theme.good.opacity(0.14),
                            theme.good.opacity(0.38),
                            theme.good_ink,
                        ),
                        HarnessKind::Codex => (theme.inset, theme.line, theme.text_faint),
                    };
                    div()
                        .px(px(4.))
                        .h(px(15.))
                        .rounded(theme.r_xs)
                        .bg(badge_bg)
                        .border_1()
                        .border_color(badge_border)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(9.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(badge_fg)
                                .child(thread.harness.label()),
                        )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(if has_pending {
                            theme.accent_ink
                        } else if is_running {
                            theme.text_muted
                        } else {
                            theme.text_faint
                        })
                        .truncate()
                        .child(subtitle),
                ),
        )
        .into_any_element()
}

fn render_thread_state_dot(
    theme: &GpuiTheme,
    state: &ThreadRunState,
    has_pending: bool,
) -> impl IntoElement {
    if has_pending {
        return div()
            .w(px(7.))
            .h(px(7.))
            .rounded_full()
            .bg(theme.brand)
            .flex_shrink_0()
            .into_any_element();
    }
    match state {
        ThreadRunState::Running { .. } => div()
            .w(px(7.))
            .h(px(7.))
            .rounded_full()
            .bg(theme.good)
            .flex_shrink_0()
            .into_any_element(),
        ThreadRunState::Completed => svg()
            .path(IconName::Check.path())
            .size(px(11.))
            .flex_shrink_0()
            .text_color(theme.text_faint)
            .into_any_element(),
        ThreadRunState::Idle | ThreadRunState::NeedsAttention => div()
            .w(px(6.))
            .h(px(6.))
            .rounded_full()
            .bg(theme.text_ghost)
            .flex_shrink_0()
            .into_any_element(),
    }
}

fn render_empty_filter_notice(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let hint = if store.filter.inbox_only && !store.filter.search_query.trim().is_empty() {
        "收件箱中没有匹配该标题的待处理会话"
    } else if store.filter.inbox_only {
        "当前没有待审批或待提问会话"
    } else if !store.filter.is_active() && store.threads.is_empty() {
        "暂无本地会话，选择项目后即可开始"
    } else {
        "没有找到匹配该标题的会话"
    };

    div()
        .px(px(12.))
        .py(px(18.))
        .rounded(theme.r_lg)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .text_color(theme.text_muted)
                .child(hint),
        )
        .when(store.filter.is_active(), |box_el| {
            box_el.child(
                div()
                    .id("btn-clear-all-filters")
                    .px(px(10.))
                    .h(px(26.))
                    .rounded(theme.r_md)
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .hover(|s| s.bg(theme.hover))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_sidebar_filters(window, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.accent_ink)
                            .child("清除筛选"),
                    ),
            )
        })
}

fn render_projects_body(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    workspace_path_input: &Entity<InputState>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let path_focused = workspace_path_input.read(cx).focus_handle(cx).is_focused(window);
    let has_path = !workspace_path_input.read(cx).value().trim().is_empty();

    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        // Open local directory bar
        .child(
            div()
                .p(px(8.))
                .rounded(theme.r_lg)
                .bg(theme.inset)
                .border_1()
                .border_color(if path_focused {
                    theme.brand.opacity(0.75)
                } else {
                    theme.line
                })
                .flex()
                .flex_col()
                .gap(px(6.))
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
                                .child(
                                    svg()
                                        .path(IconName::FolderPlus.path())
                                        .size(px(13.))
                                        .text_color(theme.accent_ink),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("打开本地目录"),
                                ),
                        ),
                )
                // Primary Windows native directory picker (`cx.prompt_for_paths`)
                .child(
                    div()
                        .id("btn-pick-local-workspace")
                        .h(px(30.))
                        .px(px(10.))
                        .rounded(theme.r_sm)
                        .bg(theme.accent_soft)
                        .border_1()
                        .border_color(theme.brand.opacity(0.45))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(6.))
                        .hover(|s| s.opacity(0.9))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.prompt_open_local_workspace(window, cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::FolderOpen.path())
                                .size(px(13.))
                                .text_color(theme.accent_ink),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.accent_ink)
                                .child("选择本地文件夹…"),
                        ),
                )
                // Text path input fallback for keyboard / headless automation
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .h(px(28.))
                                .px(px(8.))
                                .rounded(theme.r_sm)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .text_size(px(theme.typo.caption_size))
                                .child(
                                    Input::new(workspace_path_input)
                                        .appearance(false)
                                        .bordered(false),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-add-local-workspace")
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(theme.r_sm)
                                .bg(if has_path { theme.brand } else { theme.raised })
                                .border_1()
                                .border_color(if has_path { theme.brand } else { theme.line })
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .when(has_path, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_local_workspace(window, cx);
                                        }))
                                })
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(if has_path {
                                            theme.brand_fg
                                        } else {
                                            theme.text_ghost
                                        })
                                        .child("添加"),
                                ),
                        ),
                ),
        )
        // Recent local workspaces header
        .child(
            div()
                .px(px(8.))
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_faint)
                .child(format!("最近本地项目（{}）", store.workspaces.len())),
        )
        // Workspace cards
        .children(store.workspaces.iter().map(|ws| {
            let is_active = store.active_workspace_id == ws.id;
            let ws_id_select = ws.id.clone();
            let ws_id_new = ws.id.clone();
            let thread_count = store.thread_count_for_workspace(&ws.id);
            let pending_count = store.pending_count_for_workspace(&ws.id);

            div()
                .id(SharedString::from(format!("project-card-{}", ws.id)))
                .px(px(10.))
                .py(px(9.))
                .rounded(theme.r_lg)
                .cursor_pointer()
                .bg(if is_active { theme.active } else { theme.raised })
                .border_1()
                .border_color(if is_active {
                    theme.brand.opacity(0.5)
                } else {
                    theme.line
                })
                .when(!is_active, |el| el.hover(|s| s.bg(theme.hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_workspace(ws_id_select.clone(), cx);
                }))
                .flex()
                .flex_col()
                .gap(px(5.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            div()
                                .w(px(20.))
                                .h(px(20.))
                                .rounded(theme.r_xs)
                                .bg(if is_active {
                                    theme.brand
                                } else {
                                    theme.accent_soft
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(if is_active {
                                            theme.brand_fg
                                        } else {
                                            theme.accent_ink
                                        })
                                        .child(ws.short_badge.clone()),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(ws.name.clone()),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-project-new-{}", ws.id)))
                                .px(px(7.))
                                .h(px(22.))
                                .rounded(theme.r_sm)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(3.))
                                .flex_shrink_0()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_new_thread(Some(ws_id_new.clone()), window, cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::Plus.path())
                                        .size(px(11.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(theme.text_muted)
                                        .child("新会话"),
                                ),
                        ),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(10.5))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(ws.path.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(if is_active {
                                    theme.accent_ink
                                } else {
                                    theme.text_faint
                                })
                                .child(if is_active {
                                    format!("{thread_count} 条会话 · 默认工作区")
                                } else {
                                    format!("{thread_count} 条会话 · {}", ws.last_active_label)
                                }),
                        )
                        .when(pending_count > 0, |row| {
                            row.child(inbox_count_pill(theme, pending_count, false))
                        }),
                )
        }))
}

fn neutral_count_pill(theme: &GpuiTheme, count: usize) -> impl IntoElement {
    div()
        .px(px(6.))
        .h(px(18.))
        .rounded(theme.r_sm)
        .border_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child(count.to_string()),
        )
}

fn inbox_count_pill(theme: &GpuiTheme, count: usize, emphasized: bool) -> impl IntoElement {
    let has_items = count > 0;
    let bg = if has_items && emphasized {
        theme.brand
    } else if has_items {
        theme.accent_soft
    } else {
        theme.inset
    };
    let fg = if has_items && emphasized {
        theme.brand_fg
    } else if has_items {
        theme.accent_ink
    } else {
        theme.text_faint
    };
    let border = if has_items {
        theme.brand.opacity(0.4)
    } else {
        theme.line
    };

    div()
        .px(px(6.))
        .min_w(px(20.))
        .h(px(18.))
        .rounded(theme.r_sm)
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .font_weight(if has_items {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(fg)
                .child(count.to_string()),
        )
}

fn nav_capsule_item(
    id: &'static str,
    icon: IconName,
    section: SidebarNavTab,
    selected: bool,
    theme: &GpuiTheme,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let fg = if selected {
        theme.accent_ink
    } else {
        theme.text_muted
    };

    div()
        .id(id)
        .flex_1()
        .h(px(36.))
        .rounded(theme.r_lg)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .when(selected, |el| el.bg(theme.accent_soft))
        .when(!selected, |el| el.hover(|s| s.bg(theme.hover)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.set_sidebar_nav(section, cx);
        }))
        .child(svg().path(icon.path()).size(px(14.)).text_color(fg))
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(if selected {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::MEDIUM
                })
                .text_color(fg)
                .child(section.label()),
        )
}
