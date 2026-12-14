//! Left navigation sidebar sheet (`288 DIP` wide / `256 DIP` compact, `r-2xl = 25 DIP`).
//!
//! Implements M0-04:
//! - Brand row with new-thread action (switches center sheet to empty state)
//! - Live title-filtering search input + clear trigger
//! - In-sidebar Inbox filter button with teal pending-interaction count badge
//! - "需要你" quick-jump section + workspace-grouped thread tree with running summaries & pending dots
//! - Bottom Oryn-style capsule navigation switching between "线程" and "项目"

use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    AnyElement, AppContext as _, Context, Entity, Focusable as _, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState};
use gpui_kit_assets::IconName;
use workbench_core::layout::{THREAD_HEADER_HEIGHT, WindowChromeMode};
use workbench_core::model::{
    DelegationBadge, HarnessKind, SidebarNavTab, ThreadReference, ThreadRunState, ThreadSummary,
    WorkbenchStore,
};
use workbench_core::theme::ThemeMode;

use crate::composer::{DraggedThreadRef, ThreadDragPreview};
use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::window::drag_spacer;

/// Explicit pointer travel threshold (in DIP) separating a gentle thread-switch click from
/// an intentional thread drag into the composer (`M4-08`).
pub const THREAD_DRAG_THRESHOLD_PX: f32 = 6.0;

#[derive(Debug, Clone, PartialEq)]
struct ActiveRowPress {
    thread_id: String,
    focus_interaction_id: Option<String>,
    down_x: f32,
    down_y: f32,
    max_distance_px: f32,
    gpui_drag_started: bool,
    dropped: bool,
}

/// Deterministic pointer-gesture classifier guarding sidebar thread rows against accidental
/// active-thread switches when initiating a drag (`M4-08`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThreadDragThresholdTracker {
    pressed: Option<ActiveRowPress>,
}

impl ThreadDragThresholdTracker {
    pub fn begin_press(
        &mut self,
        thread_id: String,
        focus_interaction_id: Option<String>,
        x: f32,
        y: f32,
    ) {
        self.pressed = Some(ActiveRowPress {
            thread_id,
            focus_interaction_id,
            down_x: x,
            down_y: y,
            max_distance_px: 0.0,
            gpui_drag_started: false,
            dropped: false,
        });
    }

    /// Updates maximum pointer displacement since `MouseDown`, returning `true` once the drag
    /// threshold (`THREAD_DRAG_THRESHOLD_PX`) has been crossed.
    pub fn record_move(&mut self, x: f32, y: f32) -> bool {
        let Some(ref mut press) = self.pressed else {
            return false;
        };
        let dx = x - press.down_x;
        let dy = y - press.down_y;
        let dist = dx.hypot(dy);
        if dist > press.max_distance_px {
            press.max_distance_px = dist;
        }
        press.max_distance_px >= THREAD_DRAG_THRESHOLD_PX
    }

    pub fn mark_gpui_drag_started(&mut self) {
        if let Some(ref mut press) = self.pressed {
            press.gpui_drag_started = true;
        }
    }

    pub fn mark_dropped(&mut self) {
        if let Some(ref mut press) = self.pressed {
            press.dropped = true;
        }
    }

    #[cfg(test)]
    pub fn has_exceeded_threshold(&self) -> bool {
        self.pressed
            .as_ref()
            .is_some_and(|p| p.max_distance_px >= THREAD_DRAG_THRESHOLD_PX)
    }

    /// Returns `true` when `.on_click` on `thread_id` must be suppressed because the pointer
    /// crossed the drag threshold or entered a drag/drop gesture.
    pub fn should_suppress_click(&self, thread_id: &str) -> bool {
        self.pressed.as_ref().is_some_and(|p| {
            p.thread_id == thread_id
                && (p.max_distance_px >= THREAD_DRAG_THRESHOLD_PX
                    || p.gpui_drag_started
                    || p.dropped)
        })
    }

    /// Clears the in-flight press on `MouseUp`. If GPUI started a drag at its built-in 2px
    /// threshold but the user released cleanly below [`THREAD_DRAG_THRESHOLD_PX`] without
    /// dropping, returns `Some((thread_id, focus_interaction_id))` so a gentle slightly-shaky
    /// click still selects the thread while any drag `>= 6px` never switches threads.
    pub fn finish_mouse_up(&mut self) -> Option<(String, Option<String>)> {
        let press = self.pressed.take()?;
        if press.gpui_drag_started
            && press.max_distance_px < THREAD_DRAG_THRESHOLD_PX
            && !press.dropped
        {
            Some((press.thread_id, press.focus_interaction_id))
        } else {
            None
        }
    }
}

/// Active right-click context menu state anchored to a sidebar thread row (`M4-07`).
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadContextMenuState {
    pub reference: ThreadReference,
    pub x: f32,
    pub y: f32,
}

/// One visible node in the flattened sidebar parent-child thread tree (`M4-07`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarTreeNode<'a> {
    pub thread: &'a ThreadSummary,
    pub depth: usize,
    pub child_count: usize,
    pub collapsed: bool,
    pub is_last_sibling: bool,
}

/// Organizes a workspace's threads into a deterministic parent-child hierarchy tree (`M4-07`).
///
/// - Children whose `parent_thread_id` is present in `threads` nest directly beneath their parent.
/// - Threads whose parent is absent (e.g. filtered out by search/inbox) remain visible as roots.
/// - Collapsed parents hide their descendants while reporting `collapsed = true` and `child_count`.
/// - Cycle-safe against malformed `parent_thread_id` graphs.
pub fn build_sidebar_thread_tree<'a>(
    threads: &[&'a ThreadSummary],
    collapsed_parents: &BTreeSet<String>,
) -> Vec<SidebarTreeNode<'a>> {
    let present_ids: BTreeSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
    let mut children_by_parent: BTreeMap<&str, Vec<&'a ThreadSummary>> = BTreeMap::new();
    let mut roots: Vec<&'a ThreadSummary> = Vec::new();

    for &thread in threads {
        let parent_in_group = thread
            .parent_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|pid| !pid.is_empty() && *pid != thread.id.as_str() && present_ids.contains(pid));
        if let Some(pid) = parent_in_group {
            children_by_parent.entry(pid).or_default().push(thread);
        } else {
            roots.push(thread);
        }
    }

    let mut out = Vec::with_capacity(threads.len());
    let mut visited: BTreeSet<&str> = BTreeSet::new();

    fn push_subtree<'a>(
        thread: &'a ThreadSummary,
        depth: usize,
        is_last_sibling: bool,
        children_by_parent: &BTreeMap<&str, Vec<&'a ThreadSummary>>,
        collapsed_parents: &BTreeSet<String>,
        visited: &mut BTreeSet<&'a str>,
        out: &mut Vec<SidebarTreeNode<'a>>,
    ) {
        if !visited.insert(thread.id.as_str()) {
            return;
        }
        let children = children_by_parent
            .get(thread.id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let collapsed = !children.is_empty() && collapsed_parents.contains(&thread.id);
        out.push(SidebarTreeNode {
            thread,
            depth,
            child_count: children.len(),
            collapsed,
            is_last_sibling,
        });
        if collapsed {
            fn mark_descendants_visited<'a>(
                parent_id: &str,
                children_by_parent: &BTreeMap<&str, Vec<&'a ThreadSummary>>,
                visited: &mut BTreeSet<&'a str>,
            ) {
                if let Some(children) = children_by_parent.get(parent_id) {
                    for child in children {
                        if visited.insert(child.id.as_str()) {
                            mark_descendants_visited(child.id.as_str(), children_by_parent, visited);
                        }
                    }
                }
            }
            mark_descendants_visited(thread.id.as_str(), children_by_parent, visited);
            return;
        }
        let len = children.len();
        for (idx, child) in children.iter().enumerate() {
            push_subtree(
                child,
                depth + 1,
                idx + 1 == len,
                children_by_parent,
                collapsed_parents,
                visited,
                out,
            );
        }
    }

    let root_len = roots.len();
    for (idx, root) in roots.into_iter().enumerate() {
        push_subtree(
            root,
            0,
            idx + 1 == root_len,
            &children_by_parent,
            collapsed_parents,
            &mut visited,
            &mut out,
        );
    }

    // Fallback: if a pure cycle existed with no roots, emit remaining threads at depth 0.
    if visited.len() < threads.len() {
        for &thread in threads {
            if !visited.contains(thread.id.as_str()) {
                push_subtree(
                    thread,
                    0,
                    true,
                    &children_by_parent,
                    collapsed_parents,
                    &mut visited,
                    &mut out,
                );
            }
        }
    }

    out
}

pub struct SidebarRenderProps<'a> {
    pub width: f32,
    pub chrome_mode: WindowChromeMode,
    pub store: &'a WorkbenchStore,
    pub collapsed_parent_threads: &'a BTreeSet<String>,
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
                    body.child(render_threads_body(
                        theme,
                        store,
                        props.collapsed_parent_threads,
                        cx,
                    ))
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
        // Compact background host mode status & quick toggle strip (`M5-04` / `M5-05`)
        .child({
            let bg_mode = store.background_host_mode;
            div()
                .px(px(10.))
                .pt(px(6.))
                .flex_shrink_0()
                .child(
                    div()
                        .id("btn-sidebar-background-host-toggle")
                        .h(px(28.))
                        .px(px(9.))
                        .rounded(theme.r_md)
                        .cursor_pointer()
                        .bg(if bg_mode {
                            theme.good.opacity(0.12)
                        } else {
                            theme.inset
                        })
                        .border_1()
                        .border_color(if bg_mode {
                            theme.good.opacity(0.38)
                        } else {
                            theme.line
                        })
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_background_host_mode(cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .flex_shrink_0()
                                        .bg(if bg_mode { theme.good } else { theme.text_faint }),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(if bg_mode {
                                            theme.good_ink
                                        } else {
                                            theme.text_muted
                                        })
                                        .truncate()
                                        .child(if bg_mode {
                                            "后台被控 · 托盘常驻"
                                        } else {
                                            "常规模式 · 关窗即退出"
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .px(px(5.))
                                .h(px(16.))
                                .rounded(theme.r_xs)
                                .bg(if bg_mode {
                                    theme.good.opacity(0.22)
                                } else {
                                    theme.panel
                                })
                                .border_1()
                                .border_color(if bg_mode {
                                    theme.good.opacity(0.45)
                                } else {
                                    theme.line
                                })
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(if bg_mode {
                                            theme.good_ink
                                        } else {
                                            theme.text_faint
                                        })
                                        .child(if bg_mode { "ON" } else { "OFF" }),
                                ),
                        ),
                )
        })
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
    collapsed_parents: &BTreeSet<String>,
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
                .children({
                    let tree_nodes = build_sidebar_thread_tree(&group.threads, collapsed_parents);
                    tree_nodes.into_iter().map(|node| {
                        let is_selected =
                            store.active_thread_id.as_deref() == Some(node.thread.id.as_str());
                        render_thread_row(theme, &node, is_selected, store.filter.inbox_only, cx)
                    })
                })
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
    node: &SidebarTreeNode<'_>,
    is_selected: bool,
    inbox_only: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let thread = node.thread;
    let thread_id = thread.id.clone();
    let thread_id_down = thread.id.clone();
    let thread_id_toggle = thread.id.clone();
    let focus_id = if inbox_only {
        thread.first_pending_interaction().map(|p| p.id.clone())
    } else {
        None
    };
    let focus_id_down = focus_id.clone();
    let has_pending = thread.has_pending_interactions();
    let is_running = thread.state.is_running();
    let subtitle = thread.sidebar_subtitle().to_string();
    let delegation_badge = thread.delegation_badge();
    let thread_ref = thread.to_reference();
    let ctx_ref = thread_ref.clone();
    let drag_theme = theme.clone();
    let weak_shell = cx.weak_entity();
    let depth = node.depth.min(3);
    let indent_px = (depth as f32) * 14.0;
    let has_children = node.child_count > 0;

    let row_card = div()
        .id(SharedString::from(format!("thread-row-{}", thread.id)))
        .flex_1()
        .min_w(px(0.))
        .px(px(if depth > 0 { 8. } else { 10. }))
        .py(px(if depth > 0 { 6.5 } else { 8. }))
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
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.begin_sidebar_row_press(
                    thread_id_down.clone(),
                    focus_id_down.clone(),
                    event.position,
                    cx,
                );
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.open_thread_context_menu(ctx_ref.clone(), event.position, cx);
                cx.stop_propagation();
            }),
        )
        .on_drag(
            DraggedThreadRef(thread_ref),
            move |dragged, _cursor_offset, _window, cx| {
                let _ = weak_shell.update(cx, |this, _| {
                    this.mark_sidebar_drag_started();
                });
                cx.new(|_| ThreadDragPreview::new(dragged.0.clone(), drag_theme.clone()))
            },
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            if !this.should_suppress_sidebar_row_click(&thread_id) {
                this.select_thread(thread_id.clone(), focus_id.clone(), window, cx);
            }
        }))
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                // Optional parent expand/collapse toggle button for threads with delegated children
                .when(has_children, |row| {
                    let chevron = if node.collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    };
                    let toggle_id = SharedString::from(format!("btn-toggle-children-{}", thread.id));
                    row.child(
                        div()
                            .id(toggle_id)
                            .w(px(16.))
                            .h(px(16.))
                            .rounded(theme.r_xs)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .hover(|s| s.bg(theme.hover))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_parent_thread_collapsed(thread_id_toggle.clone(), cx);
                                cx.stop_propagation();
                            }))
                            .child(
                                svg()
                                    .path(chevron.path())
                                    .size(px(11.))
                                    .text_color(theme.text_faint),
                            ),
                    )
                })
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
                .when(has_children && node.collapsed, |row| {
                    row.child(
                        div()
                            .px(px(4.))
                            .h(px(15.))
                            .rounded(theme.r_xs)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(theme.text_faint)
                                    .child(format!("+{}", node.child_count)),
                            ),
                    )
                })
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
                .pl(px(if has_children { 21. } else { 13. }))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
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
                .when_some(delegation_badge, |row, badge| {
                    row.child(render_delegation_badge(theme, badge))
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
        );

    if depth == 0 {
        return row_card.into_any_element();
    }

    // Indented child row with subtle vertical + horizontal Oryn hairline tree connector
    div()
        .relative()
        .w_full()
        .pl(px(indent_px))
        .flex()
        .flex_row()
        .items_stretch()
        .child(
            div()
                .absolute()
                .left(px(indent_px - 8.0))
                .top(px(0.))
                .bottom(if node.is_last_sibling {
                    px(18.)
                } else {
                    px(0.)
                })
                .w(px(1.))
                .bg(theme.line_strong),
        )
        .child(
            div()
                .absolute()
                .left(px(indent_px - 8.0))
                .top(px(16.))
                .w(px(7.))
                .h(px(1.))
                .bg(theme.line_strong),
        )
        .child(row_card)
        .into_any_element()
}

fn render_delegation_badge(theme: &GpuiTheme, badge: DelegationBadge) -> impl IntoElement {
    let (bg, border, fg) = match badge {
        DelegationBadge::Running => (
            theme.good.opacity(0.14),
            theme.good.opacity(0.38),
            theme.good_ink,
        ),
        DelegationBadge::NeedsApproval => (
            theme.accent_soft,
            theme.brand.opacity(0.42),
            theme.accent_ink,
        ),
        DelegationBadge::Completed => (theme.inset, theme.line, theme.text_muted),
        DelegationBadge::Failed => (
            theme.bad.opacity(0.14),
            theme.bad.opacity(0.45),
            theme.bad,
        ),
        DelegationBadge::Cancelled => (theme.inset, theme.line, theme.text_faint),
        DelegationBadge::UnknownDispatch => (
            theme.caution.opacity(0.18),
            theme.caution.opacity(0.5),
            theme.caution_ink,
        ),
    };

    div()
        .px(px(4.))
        .h(px(15.))
        .rounded(theme.r_xs)
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .flex_shrink_0()
        .child(
            div()
                .text_size(px(9.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(fg)
                .child(badge.label()),
        )
}

/// Renders the lightweight Oryn floating right-click context menu for a sidebar thread row (`M4-07`).
pub fn render_thread_context_menu(
    theme: &GpuiTheme,
    menu: &ThreadContextMenuState,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const MENU_W: f32 = 216.0;
    const MENU_H: f32 = 76.0;
    let clamped_x = menu.x.clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
    let clamped_y = menu.y.clamp(8.0, (viewport_height - MENU_H - 8.0).max(8.0));
    let attach_ref = menu.reference.clone();

    div()
        .id("thread-context-menu-backdrop")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_thread_context_menu(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, _, cx| {
                this.dismiss_thread_context_menu(cx);
            }),
        )
        .child(
            div()
                .id("thread-context-menu-card")
                .absolute()
                .left(px(clamped_x))
                .top(px(clamped_y))
                .w(px(MENU_W))
                .p(px(5.))
                .rounded(theme.r_lg)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_md.clone())
                .flex()
                .flex_col()
                .gap(px(3.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .px(px(8.))
                        .py(px(3.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .px(px(4.))
                                .h(px(14.))
                                .rounded(theme.r_xs)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(9.0))
                                        .text_color(theme.text_faint)
                                        .child(menu.reference.harness.label()),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(menu.reference.title.clone()),
                        ),
                )
                .child(
                    div()
                        .id("btn-ctx-reference-thread")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_sm)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.accent_soft))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.attach_reference_to_active_composer(attach_ref.clone(), cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            svg()
                                .path(IconName::Plus.path())
                                .size(px(13.))
                                .text_color(theme.accent_ink),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("引用到当前输入坞"),
                        ),
                ),
        )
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

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::delegation::DelegationPhase;
    use workbench_core::model::{TurnMetrics, WorkbenchStore};

    fn make_thread(
        id: &str,
        parent: Option<&str>,
        phase: Option<DelegationPhase>,
    ) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            workspace_id: "ws-1".into(),
            title: format!("Thread {id}"),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 1_700_000_000_000,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: 0,
            earliest_loaded_seq: None,
            has_older_history: false,
            transcript_loaded: false,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: parent.map(str::to_string),
            delegation_request_id: parent.map(|p| format!("dlg-{p}-{id}")),
            delegation_phase: phase,
        }
    }

    #[test]
    fn sidebar_parent_child_tree_builds_nesting_and_toggles_collapse() {
        let parent = make_thread("thr-p", None, None);
        let child_1 = make_thread("thr-c1", Some("thr-p"), Some(DelegationPhase::Accepted));
        let grand = make_thread("thr-g1", Some("thr-c1"), Some(DelegationPhase::Succeeded));
        let child_2 = make_thread("thr-c2", Some("thr-p"), Some(DelegationPhase::UnknownDispatch));
        let orphan = make_thread("thr-orphan", Some("thr-missing"), Some(DelegationPhase::Failed));
        let refs = vec![&parent, &child_1, &grand, &child_2, &orphan];

        // Expanded: parent(0) -> c1(1) -> g1(2), c2(1), orphan(0).
        let expanded = build_sidebar_thread_tree(&refs, &BTreeSet::new());
        let shape: Vec<(&str, usize, usize, bool, bool)> = expanded
            .iter()
            .map(|n| {
                (
                    n.thread.id.as_str(),
                    n.depth,
                    n.child_count,
                    n.collapsed,
                    n.is_last_sibling,
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                ("thr-p", 0, 2, false, false),
                ("thr-c1", 1, 1, false, false),
                ("thr-g1", 2, 0, false, true),
                ("thr-c2", 1, 0, false, true),
                ("thr-orphan", 0, 0, false, true),
            ]
        );

        // Collapsing parent hides c1, g1, c2 while preserving child_count=2 and orphan root.
        let mut collapsed_set = BTreeSet::new();
        collapsed_set.insert("thr-p".to_string());
        let collapsed = build_sidebar_thread_tree(&refs, &collapsed_set);
        let collapsed_ids: Vec<(&str, usize, bool)> = collapsed
            .iter()
            .map(|n| (n.thread.id.as_str(), n.child_count, n.collapsed))
            .collect();
        assert_eq!(
            collapsed_ids,
            vec![("thr-p", 2, true), ("thr-orphan", 0, false)]
        );
    }

    #[test]
    fn sidebar_tree_handles_cycles_safely() {
        let a = make_thread("thr-a", Some("thr-b"), None);
        let b = make_thread("thr-b", Some("thr-a"), None);
        let nodes = build_sidebar_thread_tree(&[&a, &b], &BTreeSet::new());
        assert_eq!(nodes.len(), 2);
    }

    #[test]
    fn drag_threshold_tracker_separates_gentle_click_from_intentional_drag() {
        let mut tracker = ThreadDragThresholdTracker::default();

        // 1. Clean click (0px travel): click allowed, no recovery needed on mouse_up.
        tracker.begin_press("thr-1".into(), None, 40.0, 100.0);
        assert!(!tracker.record_move(41.0, 101.0));
        assert!(!tracker.has_exceeded_threshold());
        assert!(!tracker.should_suppress_click("thr-1"));
        assert_eq!(tracker.finish_mouse_up(), None);

        // 2. Slight jitter (3px < 6px threshold) where GPUI started a drag at 2px:
        //    on_click is suppressed while active, but mouse_up recovers the gentle click.
        tracker.begin_press("thr-2".into(), Some("int-1".into()), 40.0, 100.0);
        assert!(!tracker.record_move(43.0, 100.0));
        tracker.mark_gpui_drag_started();
        assert!(!tracker.has_exceeded_threshold());
        assert!(tracker.should_suppress_click("thr-2"));
        assert_eq!(
            tracker.finish_mouse_up(),
            Some(("thr-2".into(), Some("int-1".into())))
        );

        // 3. Intentional drag (>= 6px threshold): click suppressed AND mouse_up NEVER switches thread!
        tracker.begin_press("thr-3".into(), None, 40.0, 100.0);
        assert!(tracker.record_move(46.0, 100.0));
        tracker.mark_gpui_drag_started();
        assert!(tracker.has_exceeded_threshold());
        assert!(tracker.should_suppress_click("thr-3"));
        assert_eq!(tracker.finish_mouse_up(), None);

        // 4. Dropped onto composer: NEVER switches active thread on mouse_up.
        tracker.begin_press("thr-4".into(), None, 40.0, 100.0);
        tracker.record_move(43.0, 100.0);
        tracker.mark_gpui_drag_started();
        tracker.mark_dropped();
        assert!(tracker.should_suppress_click("thr-4"));
        assert_eq!(tracker.finish_mouse_up(), None);
    }

    #[test]
    fn context_menu_and_drag_attach_dedup_and_preserve_active_thread() {
        let mut store = WorkbenchStore::with_demo_data();
        let active_before = store.active_thread_id.clone();
        let target = store.threads[1].to_reference();

        let p1 = store
            .attach_draft_reference(active_before.as_deref(), target.clone())
            .expect("first attach succeeds");
        assert_eq!(p1.version, 1);
        assert_eq!(p1.references.len(), 1);
        assert_eq!(store.active_thread_id, active_before);

        // Re-attaching via drag or right-click deduplicates cleanly.
        assert!(
            store
                .attach_draft_reference(active_before.as_deref(), target.clone())
                .is_none()
        );
        assert_eq!(store.draft_version_for(active_before.as_deref()), 1);

        let p2 = store
            .remove_draft_reference(active_before.as_deref(), &target.uri)
            .expect("remove succeeds");
        assert_eq!(p2.version, 2);
        assert!(p2.references.is_empty());
    }
}
