//! Left navigation sidebar sheet (`288 DIP` wide / `256 DIP` compact, `r-2xl = 25 DIP`).
//!
//! Implements M0-04:
//! - Brand row with new-thread action (switches center sheet to empty state)
//! - Live title-filtering search input + clear trigger
//! - In-sidebar Inbox filter button with teal pending-interaction count badge
//! - "需要你" quick-jump section + workspace-grouped thread tree with running summaries & pending dots
//! - Bottom Oryn-style capsule navigation switching between "线程" and "项目"

pub mod peer_panel;

use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    AnyElement, AppContext as _, Context, Entity, Focusable as _, HighlightStyle,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Window, div, prelude::FluentBuilder as _, px,
    svg,
};
use gpui_component::input::{Input, InputState};
use gpui_kit_assets::IconName;
use workbench_core::layout::{THREAD_HEADER_HEIGHT, WindowChromeMode};
use workbench_core::model::{
    DelegationBadge, HarnessKind, PeerConnectionStatus, SearchHighlightSpan, SidebarNavTab,
    ThreadReference, ThreadRunState, ThreadSearchResult, ThreadSummary, ThreadWorktreeInfo,
    WorkbenchStore, WorktreePolicy,
};
use workbench_core::peer::{RemotePendingInteraction, RemoteThreadSummary};
use workbench_core::theme::ThemeMode;

pub use peer_panel::{
    PeerHostGroupState, PeerManagerModalProps, PeerModalFeedback, filter_remote_threads,
    format_short_host_tag, render_peer_manager_modal, render_peer_status_dot,
    render_peer_status_pill, render_transport_badge,
};

use crate::composer::{DraggedThreadRef, ThreadDragPreview};
use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::window::drag_spacer;

/// Explicit pointer travel threshold (in DIP) separating a gentle thread-switch click from
/// an intentional thread drag into the composer (`M4-08`/`M6-06`).
pub const THREAD_DRAG_THRESHOLD_PX: f32 = 6.0;

/// Identifies whether a sidebar thread row press targeted a local thread or a remote host thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarRowPressTarget {
    Local {
        thread_id: String,
        focus_interaction_id: Option<String>,
    },
    Remote {
        host_id: String,
        thread_id: String,
        shared_workspace_id: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct ActiveRowPress {
    target: SidebarRowPressTarget,
    down_x: f32,
    down_y: f32,
    max_distance_px: f32,
    gpui_drag_started: bool,
    dropped: bool,
}

/// Deterministic pointer-gesture classifier guarding sidebar thread rows (local & remote)
/// against accidental active-thread switches when initiating a drag (`M4-08`/`M6-06`).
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
            target: SidebarRowPressTarget::Local {
                thread_id,
                focus_interaction_id,
            },
            down_x: x,
            down_y: y,
            max_distance_px: 0.0,
            gpui_drag_started: false,
            dropped: false,
        });
    }

    pub fn begin_remote_press(
        &mut self,
        host_id: String,
        thread_id: String,
        shared_workspace_id: String,
        x: f32,
        y: f32,
    ) {
        self.pressed = Some(ActiveRowPress {
            target: SidebarRowPressTarget::Remote {
                host_id,
                thread_id,
                shared_workspace_id,
            },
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

    /// Returns `true` when `.on_click` on local `thread_id` must be suppressed because the pointer
    /// crossed the drag threshold or entered a drag/drop gesture.
    pub fn should_suppress_click(&self, thread_id: &str) -> bool {
        self.pressed.as_ref().is_some_and(|p| {
            matches!(&p.target, SidebarRowPressTarget::Local { thread_id: tid, .. } if tid == thread_id)
                && (p.max_distance_px >= THREAD_DRAG_THRESHOLD_PX
                    || p.gpui_drag_started
                    || p.dropped)
        })
    }

    /// Returns `true` when `.on_click` on remote `(host_id, thread_id)` must be suppressed.
    pub fn should_suppress_remote_click(&self, host_id: &str, thread_id: &str) -> bool {
        self.pressed.as_ref().is_some_and(|p| {
            matches!(
                &p.target,
                SidebarRowPressTarget::Remote { host_id: h, thread_id: tid, .. }
                    if h == host_id && tid == thread_id
            ) && (p.max_distance_px >= THREAD_DRAG_THRESHOLD_PX
                || p.gpui_drag_started
                || p.dropped)
        })
    }

    /// Clears the in-flight press on `MouseUp`. If GPUI started a drag at its built-in 2px
    /// threshold but the user released cleanly below [`THREAD_DRAG_THRESHOLD_PX`] without
    /// dropping, returns `Some(target)` so a gentle shaky click still activates the row.
    pub fn finish_mouse_up_target(&mut self) -> Option<SidebarRowPressTarget> {
        let press = self.pressed.take()?;
        if press.gpui_drag_started
            && press.max_distance_px < THREAD_DRAG_THRESHOLD_PX
            && !press.dropped
        {
            Some(press.target)
        } else {
            None
        }
    }

    /// Convenience wrapper preserved for existing local thread press tests.
    #[cfg(test)]
    pub fn finish_mouse_up(&mut self) -> Option<(String, Option<String>)> {
        match self.finish_mouse_up_target()? {
            SidebarRowPressTarget::Local {
                thread_id,
                focus_interaction_id,
            } => Some((thread_id, focus_interaction_id)),
            SidebarRowPressTarget::Remote { .. } => None,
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
    pub peer_host_groups: &'a PeerHostGroupState,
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
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_sidebar(window, cx);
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
                        props.peer_host_groups,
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
        // Compact multi-host pairing & shared-workspace entry strip (`M6-06`)
        .child({
            let active_peers = store.paired_peers.iter().filter(|p| !p.revoked).count();
            let shared_ws = store.shared_workspaces.iter().filter(|w| w.enabled).count();
            div()
                .px(px(10.))
                .pt(px(6.))
                .flex_shrink_0()
                .child(
                    div()
                        .id("btn-sidebar-open-peer-manager")
                        .h(px(28.))
                        .px(px(9.))
                        .rounded(theme.r_md)
                        .cursor_pointer()
                        .bg(if active_peers > 0 {
                            theme.accent_soft
                        } else {
                            theme.inset
                        })
                        .border_1()
                        .border_color(if active_peers > 0 {
                            theme.brand.opacity(0.38)
                        } else {
                            theme.line
                        })
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_peer_manager_modal(window, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .min_w(px(0.))
                                .child(
                                    svg()
                                        .path(IconName::Globe.path())
                                        .size(px(12.))
                                        .flex_shrink_0()
                                        .text_color(if active_peers > 0 {
                                            theme.accent_ink
                                        } else {
                                            theme.text_faint
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(if active_peers > 0 {
                                            theme.accent_ink
                                        } else {
                                            theme.text_muted
                                        })
                                        .truncate()
                                        .child(if active_peers > 0 {
                                            format!("多主机 · {active_peers} 台 / {shared_ws} 共享")
                                        } else {
                                            "多主机联动 · 配对与共享".to_string()
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child("管理"),
                        ),
                )
        })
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
    peer_host_groups: &PeerHostGroupState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let needs_you = store.needs_you_threads();
    let remote_inbox = store.remote_inbox_items();
    let groups = store.filtered_workspace_groups();
    let show_needs_you =
        !store.filter.inbox_only && (!needs_you.is_empty() || !remote_inbox.is_empty());
    let show_remote_inbox_section = store.filter.inbox_only && !remote_inbox.is_empty();
    let local_expanded = !peer_host_groups.local_collapsed;
    let local_host_short = store
        .local_host_identity
        .as_ref()
        .map(|id| format_short_host_tag(&id.host_id));
    let local_total_threads: usize = groups.iter().map(|g| g.threads.len()).sum();

    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        // Unified "需要你" quick-jump section (local + remote `@主机名`, V3-06)
        .when(show_needs_you, |col| {
            col.child(render_needs_you_section(
                theme,
                store,
                &needs_you,
                &remote_inbox,
                cx,
            ))
        })
        // Dedicated remote pending interactions section when Inbox filter is active (`@主机名`, V3-06)
        .when(show_remote_inbox_section, |col| {
            col.child(render_remote_inbox_section(theme, store, &remote_inbox, cx))
        })
        // Top-level "本机" host group (default expanded, M6-06)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .id("btn-host-group-local")
                        .px(px(8.))
                        .h(px(26.))
                        .rounded(theme.r_sm)
                        .cursor_pointer()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_local_host_group(cx);
                        }))
                        .child(
                            svg()
                                .path(if local_expanded {
                                    IconName::ChevronDown.path()
                                } else {
                                    IconName::ChevronRight.path()
                                })
                                .size(px(11.))
                                .flex_shrink_0()
                                .text_color(theme.text_faint),
                        )
                        .child(
                            div()
                                .w(px(6.5))
                                .h(px(6.5))
                                .rounded_full()
                                .bg(theme.good)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("本机"),
                        )
                        .when_some(local_host_short, |row, tag| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(9.5))
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(tag),
                            )
                        })
                        .when(store.local_host_identity.is_none(), |row| row.child(div().flex_1()))
                        .child(neutral_count_pill(theme, local_total_threads)),
                )
                .when(local_expanded, |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            .when(groups.is_empty() && !(store.filter.inbox_only && !remote_inbox.is_empty()), |inner| {
                                inner.child(render_empty_filter_notice(theme, store, cx))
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
                                                    .id(SharedString::from(format!(
                                                        "btn-ws-new-{ws_id}"
                                                    )))
                                                    .w(px(20.))
                                                    .h(px(20.))
                                                    .rounded(theme.r_xs)
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.start_new_thread(
                                                                Some(ws_id.clone()),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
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
                                        let tree_nodes = build_sidebar_thread_tree(
                                            &group.threads,
                                            collapsed_parents,
                                        );
                                        tree_nodes.into_iter().map(|node| {
                                            let is_selected = store.active_remote_thread.is_none()
                                                && store.active_thread_id.as_deref()
                                                    == Some(node.thread.id.as_str());
                                            let worktree = store.thread_worktree_for(&node.thread.id);
                                            let search_result =
                                                store.effective_search_result_for(node.thread);
                                            render_thread_row(
                                                theme,
                                                &node,
                                                worktree,
                                                search_result.as_ref(),
                                                is_selected,
                                                store.filter.inbox_only,
                                                cx,
                                            )
                                        })
                                    })
                            }))
                            .when(store.search_has_more, |inner| {
                                let loaded = store
                                    .sqlite_search_result_ids
                                    .as_ref()
                                    .map_or(store.threads.len(), Vec::len);
                                let total = store.search_total_matches;
                                inner.child(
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
                            }),
                    )
                }),
        )
        // Paired remote Windows host groups (default collapsed; on-demand paginated load on expand, M6-06)
        .when(!store.paired_peers.is_empty(), |col| {
            col.children(store.paired_peers.iter().enumerate().map(|(idx, peer)| {
                render_remote_host_group(theme, store, peer, idx, peer_host_groups, cx)
            }))
        })
}

fn render_remote_host_group(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    peer: &workbench_core::peer::PairedPeerRecord,
    idx: usize,
    peer_host_groups: &PeerHostGroupState,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let host_id = peer.host_id.clone();
    let host_toggle = host_id.clone();
    let host_refresh = host_id.clone();
    let host_retry = host_id.clone();
    let host_more = host_id.clone();
    let expanded = peer_host_groups.is_remote_expanded(&host_id);
    let status = store.peer_connection_status(peer);
    let transport = store.peer_transport_kind(peer);
    let host_state = store.remote_host_states.get(&host_id);
    let loading = host_state.is_some_and(|s| s.loading);
    let last_error = host_state.and_then(|s| s.last_error.clone());
    let has_more = host_state.is_some_and(|s| s.has_more);
    let next_cursor = host_state.and_then(|s| s.next_cursor.clone());
    let filtered_threads: Vec<&RemoteThreadSummary> = host_state
        .map(|s| {
            filter_remote_threads(&s.threads, &store.filter.search_query)
                .into_iter()
                .filter(|t| !store.filter.inbox_only || t.pending_interaction_count > 0)
                .collect()
        })
        .unwrap_or_default();

    div()
        .id(SharedString::from(format!("remote-host-group-{idx}")))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .id(SharedString::from(format!("btn-host-group-remote-{idx}")))
                .px(px(8.))
                .h(px(28.))
                .rounded(theme.r_sm)
                .cursor_pointer()
                .bg(if expanded { theme.raised } else { theme.inset })
                .border_1()
                .border_color(if peer.revoked {
                    theme.bad.opacity(0.35)
                } else if expanded {
                    theme.brand.opacity(0.35)
                } else {
                    theme.line
                })
                .hover(|s| s.bg(theme.hover))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_remote_host_group(host_toggle.clone(), cx);
                }))
                .child(
                    svg()
                        .path(if expanded {
                            IconName::ChevronDown.path()
                        } else {
                            IconName::ChevronRight.path()
                        })
                        .size(px(11.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                )
                .child(render_peer_status_dot(theme, status))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(if peer.revoked {
                            theme.text_faint
                        } else {
                            theme.text
                        })
                        .truncate()
                        .child(peer.display_name.clone()),
                )
                .child(render_transport_badge(theme, transport))
                .child(render_peer_status_pill(theme, status))
                .when(expanded && !peer.revoked, |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!("btn-refresh-remote-host-{idx}")))
                            .w(px(18.))
                            .h(px(18.))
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
                                this.refresh_remote_host_threads(host_refresh.clone(), cx);
                                cx.stop_propagation();
                            }))
                            .child(
                                svg()
                                    .path(IconName::RotateCcw.path())
                                    .size(px(10.))
                                    .text_color(theme.text_faint),
                            ),
                    )
                }),
        )
        .when(expanded, |col| {
            col.child(
                div()
                    .pl(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .when(peer.revoked, |inner| {
                        inner.child(
                            div()
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(theme.r_sm)
                                .bg(theme.bad.opacity(0.08))
                                .border_1()
                                .border_color(theme.bad.opacity(0.3))
                                .text_size(px(10.5))
                                .text_color(theme.bad)
                                .child("该主机已吊销，请在「多主机联动」中恢复或解除配对。"),
                        )
                    })
                    .when(!peer.revoked && loading && filtered_threads.is_empty(), |inner| {
                        inner.child(
                            div()
                                .px(px(8.))
                                .py(px(7.))
                                .rounded(theme.r_sm)
                                .bg(theme.inset)
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child("正在按需拉取远程会话…"),
                        )
                    })
                    .when_some(last_error.filter(|_| !peer.revoked), |inner, err| {
                        inner.child(
                            div()
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(theme.r_sm)
                                .bg(theme.bad.opacity(0.09))
                                .border_1()
                                .border_color(theme.bad.opacity(0.32))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(10.))
                                        .text_color(theme.bad)
                                        .truncate()
                                        .child(err),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-retry-remote-host-{idx}"
                                        )))
                                        .px(px(6.))
                                        .h(px(18.))
                                        .rounded(theme.r_xs)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.line)
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.refresh_remote_host_threads(
                                                host_retry.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(9.5))
                                                .text_color(theme.text_muted)
                                                .child("重试"),
                                        ),
                                ),
                        )
                    })
                    .when(
                        !peer.revoked
                            && !loading
                            && status == PeerConnectionStatus::Online
                            && filtered_threads.is_empty(),
                        |inner| {
                            inner.child(
                                div()
                                    .px(px(8.))
                                    .py(px(6.))
                                    .rounded(theme.r_sm)
                                    .bg(theme.inset)
                                    .text_size(px(10.5))
                                    .text_color(theme.text_faint)
                                    .child("该主机共享工作区暂无匹配会话"),
                            )
                        },
                    )
                    .children(filtered_threads.into_iter().enumerate().map(|(row_idx, rt)| {
                        let is_selected = store.active_remote_thread.as_ref().is_some_and(|v| {
                            v.host_id == rt.host_id && v.summary.thread_id == rt.thread_id
                        });
                        render_remote_thread_row(
                            theme,
                            rt,
                            &peer.display_name,
                            idx,
                            row_idx,
                            is_selected,
                            cx,
                        )
                    }))
                    .when(has_more && !peer.revoked, |inner| {
                        let cursor_arg = next_cursor.clone();
                        inner.child(
                            div()
                                .id(SharedString::from(format!(
                                    "btn-load-more-remote-host-{idx}"
                                )))
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_sm)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.load_more_remote_host_threads(
                                        host_more.clone(),
                                        cursor_arg.clone(),
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.accent_ink)
                                        .child(if loading {
                                            "加载中…"
                                        } else {
                                            "加载更多远程会话"
                                        }),
                                ),
                        )
                    }),
            )
        })
        .into_any_element()
}

fn render_remote_thread_row(
    theme: &GpuiTheme,
    remote: &RemoteThreadSummary,
    host_display_name: &str,
    host_idx: usize,
    row_idx: usize,
    is_selected: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let host_id = remote.host_id.clone();
    let thread_id = remote.thread_id.clone();
    let sw_id = remote.shared_workspace_id.clone();
    let host_down = host_id.clone();
    let tid_down = thread_id.clone();
    let sw_down = sw_id.clone();
    let host_click = host_id.clone();
    let tid_click = thread_id.clone();
    let sw_click = sw_id.clone();

    let thread_ref = remote.to_reference();
    let ctx_ref = thread_ref.clone();
    let drag_theme = theme.clone();
    let drag_host_label = host_display_name.to_string();
    let weak_shell = cx.weak_entity();
    let has_pending = remote.pending_interaction_count > 0;
    let subtitle = format!("{} · {}", remote.shared_workspace_id, remote.updated_label);

    div()
        .id(SharedString::from(format!(
            "remote-thread-row-{host_idx}-{row_idx}"
        )))
        .w_full()
        .px(px(9.))
        .py(px(7.))
        .rounded(if is_selected { theme.r_lg } else { theme.r_sm })
        .cursor_pointer()
        .border_1()
        .border_color(if is_selected {
            theme.brand.opacity(0.42)
        } else {
            theme.panel.opacity(0.0)
        })
        .when(is_selected, |el| el.bg(theme.active))
        .when(!is_selected, |el| el.hover(|s| s.bg(theme.hover)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.begin_remote_sidebar_row_press(
                    host_down.clone(),
                    tid_down.clone(),
                    sw_down.clone(),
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
                let host_label = drag_host_label.clone();
                cx.new(|_| {
                    ThreadDragPreview::with_host_label(
                        dragged.0.clone(),
                        Some(host_label),
                        drag_theme.clone(),
                    )
                })
            },
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            if !this.should_suppress_remote_sidebar_row_click(&host_click, &tid_click) {
                this.open_remote_thread(
                    host_click.clone(),
                    tid_click.clone(),
                    Some(sw_click.clone()),
                    window,
                    cx,
                );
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
                .child(render_thread_state_dot(theme, &remote.state, has_pending))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(if is_selected {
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
                        .child(remote.title.clone()),
                )
                .when(has_pending, |row| {
                    if remote.pending_interaction_count > 1 {
                        row.child(inbox_count_pill(theme, remote.pending_interaction_count, false))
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
                .pl(px(12.))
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
                                .text_size(px(9.))
                                .text_color(theme.text_faint)
                                .child(remote.harness.label()),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(10.))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(subtitle),
                ),
        )
        .into_any_element()
}

fn render_needs_you_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    needs_you: &[&ThreadSummary],
    remote_inbox: &[(RemotePendingInteraction, String)],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pending_items_total: usize = needs_you
        .iter()
        .map(|t| t.pending_interactions.len())
        .sum::<usize>()
        + remote_inbox.len();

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
        .children(remote_inbox.iter().enumerate().map(|(ix, (item, host_name))| {
            render_remote_inbox_row(
                theme,
                store,
                item,
                host_name,
                format!("needs-you-remote-{ix}-{}", item.interaction_id),
                cx,
            )
        }))
        .children(needs_you.iter().map(|thread| {
            let thread_id = thread.id.clone();
            let focus_id = thread.first_pending_interaction().map(|p| p.id.clone());
            let badge = thread
                .first_pending_interaction()
                .map(|p| p.kind.badge())
                .unwrap_or("待处理");
            let is_selected = store.active_remote_thread.is_none()
                && store.active_thread_id.as_deref() == Some(thread.id.as_str())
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
                        .child({
                            let needs_you_highlights = store
                                .effective_search_result_for(thread)
                                .map(|res| res.title_highlights)
                                .unwrap_or_default();
                            render_highlighted_text(theme, &thread.title, &needs_you_highlights)
                        }),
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

fn render_remote_inbox_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    remote_inbox: &[(RemotePendingInteraction, String)],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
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
                        .path(IconName::Globe.path())
                        .size(px(12.))
                        .text_color(theme.caution_ink),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child("远端主机待处理"),
                )
                .child(inbox_count_pill(theme, remote_inbox.len(), false)),
        )
        .children(remote_inbox.iter().enumerate().map(|(ix, (item, host_name))| {
            render_remote_inbox_row(
                theme,
                store,
                item,
                host_name,
                format!("inbox-remote-{ix}-{}", item.interaction_id),
                cx,
            )
        }))
}

fn render_remote_inbox_row(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    item: &RemotePendingInteraction,
    host_display_name: &str,
    element_id: String,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let host_id = item.host_id.clone();
    let thread_id = item.thread_id.clone();
    let sw_id = item.shared_workspace_id.clone();
    let interaction_id = item.interaction_id.clone();
    let host_tag = format!("@{}", format_short_host_tag(host_display_name));
    let is_selected = store.active_remote_thread.as_ref().is_some_and(|v| {
        v.host_id == item.host_id && v.summary.thread_id == item.thread_id
    }) && store.focused_interaction_id.as_deref() == Some(item.interaction_id.as_str());

    div()
        .id(SharedString::from(element_id))
        .px(px(10.))
        .py(px(7.))
        .rounded(theme.r_sm)
        .cursor_pointer()
        .flex()
        .flex_col()
        .gap(px(4.))
        .border_1()
        .border_color(if is_selected {
            theme.brand.opacity(0.45)
        } else {
            theme.panel.opacity(0.0)
        })
        .when(is_selected, |el| el.bg(theme.accent_soft))
        .when(!is_selected, |el| el.hover(|s| s.bg(theme.hover)))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.open_remote_thread_at_interaction(
                host_id.clone(),
                thread_id.clone(),
                Some(sw_id.clone()),
                Some(interaction_id.clone()),
                window,
                cx,
            );
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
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
                        .child(item.thread_title.clone()),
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
                                .child(item.kind.badge()),
                        ),
                ),
        )
        .child(
            div()
                .pl(px(13.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .child(
                    div()
                        .px(px(4.))
                        .h(px(15.))
                        .rounded(theme.r_xs)
                        .bg(theme.caution.opacity(0.16))
                        .border_1()
                        .border_color(theme.caution.opacity(0.42))
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(9.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.caution_ink)
                                .child(host_tag),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(10.))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(item.summary.clone()),
                ),
        )
        .into_any_element()
}

fn render_highlighted_text(
    theme: &GpuiTheme,
    text: &str,
    highlights: &[SearchHighlightSpan],
) -> AnyElement {
    if highlights.is_empty() {
        return text.to_string().into_any_element();
    }
    let style = HighlightStyle {
        color: Some(theme.text),
        background_color: Some(theme.search_match_highlight()),
        font_weight: Some(gpui::FontWeight::SEMIBOLD),
        ..Default::default()
    };
    let ranges: Vec<(std::ops::Range<usize>, HighlightStyle)> = highlights
        .iter()
        .filter(|span| {
            span.start < span.end
                && span.end <= text.len()
                && text.is_char_boundary(span.start)
                && text.is_char_boundary(span.end)
        })
        .map(|span| (span.as_range(), style))
        .collect();
    if ranges.is_empty() {
        return text.to_string().into_any_element();
    }
    StyledText::new(text.to_string())
        .with_highlights(ranges)
        .into_any_element()
}

fn render_thread_row(
    theme: &GpuiTheme,
    node: &SidebarTreeNode<'_>,
    worktree: Option<&ThreadWorktreeInfo>,
    search_result: Option<&ThreadSearchResult>,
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
    let click_body_hit = if focus_id.is_none() {
        search_result.and_then(|res| res.body_hit.clone())
    } else {
        None
    };
    let title_highlights: Vec<SearchHighlightSpan> = search_result
        .map(|res| res.title_highlights.clone())
        .unwrap_or_default();
    let body_hit_preview = search_result.and_then(|res| {
        res.body_hit
            .as_ref()
            .map(|hit| (hit.clone(), res.body_match_count))
    });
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
                if let Some(hit) = click_body_hit.clone() {
                    this.select_thread_at_search_hit(thread_id.clone(), hit, window, cx);
                } else {
                    this.select_thread(thread_id.clone(), focus_id.clone(), window, cx);
                }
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
                        .child(render_highlighted_text(
                            theme,
                            &thread.title,
                            &title_highlights,
                        )),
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
                .when_some(worktree, |row, wt| {
                    row.child(
                        div()
                            .px(px(4.))
                            .h(px(15.))
                            .max_w(px(108.))
                            .rounded(theme.r_xs)
                            .bg(theme.accent_soft)
                            .border_1()
                            .border_color(theme.brand.opacity(0.35))
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(9.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.accent_ink)
                                    .truncate()
                                    .child(format!("wt:{}", wt.branch)),
                            ),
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
        .when_some(worktree, |card, wt| {
            card.child(
                div()
                    .pl(px(if has_children { 21. } else { 13. }))
                    .font(theme.fonts.mono_font.clone())
                    .text_size(px(9.5))
                    .text_color(theme.text_faint)
                    .truncate()
                    .child(wt.path.clone()),
            )
        })
        .when_some(body_hit_preview, |card, (hit, match_count)| {
            card.child(
                div()
                    .pl(px(if has_children { 21. } else { 13. }))
                    .pt(px(2.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .px(px(4.))
                            .h(px(14.))
                            .rounded(theme.r_xs)
                            .bg(theme.caution.opacity(0.16))
                            .border_1()
                            .border_color(theme.caution.opacity(0.38))
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .text_size(px(9.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.caution_ink)
                                    .child(if match_count > 1 {
                                        format!("{} · {}处", hit.role.label(), match_count)
                                    } else {
                                        hit.role.label().to_string()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(10.5))
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(render_highlighted_text(
                                theme,
                                &hit.snippet,
                                &hit.snippet_highlights,
                            )),
                    ),
            )
        });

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
    const MENU_H: f32 = 112.0;
    let clamped_x = menu.x.clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
    let clamped_y = menu.y.clamp(8.0, (viewport_height - MENU_H - 8.0).max(8.0));
    let attach_ref = menu.reference.clone();
    let fork_tid = menu.reference.thread_id.clone();
    let fork_remote_host = menu.reference.is_remote().then(|| menu.reference.host_id.clone()).flatten();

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
                        .when_some(
                            menu.reference
                                .host_id
                                .as_deref()
                                .filter(|_| menu.reference.is_remote()),
                            |row, host_id| {
                                row.child(
                                    div()
                                        .px(px(4.))
                                        .h(px(14.))
                                        .rounded(theme.r_xs)
                                        .bg(theme.accent_soft)
                                        .border_1()
                                        .border_color(theme.brand.opacity(0.35))
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .text_size(px(9.0))
                                                .text_color(theme.accent_ink)
                                                .child(format!(
                                                    "@{}",
                                                    format_short_host_tag(host_id)
                                                )),
                                        ),
                                )
                            },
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
                )
                .child(
                    div()
                        .id("btn-ctx-fork-thread")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_sm)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.accent_soft))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.fork_thread(
                                fork_tid.clone(),
                                None,
                                fork_remote_host.clone(),
                                window,
                                cx,
                            );
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            svg()
                                .path(IconName::GitCompare.path())
                                .size(px(13.))
                                .text_color(theme.accent_ink),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("从此会话分叉"),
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
        "收件箱中没有匹配该关键词的待处理会话"
    } else if store.filter.inbox_only {
        "当前没有待审批或待提问会话"
    } else if !store.filter.is_active() && store.threads.is_empty() {
        "暂无本地会话，选择项目后即可开始"
    } else {
        "没有找到匹配该关键词的会话或正文"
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
            let ws_id_share = ws.id.clone();
            let shared_entry = store.shared_workspace_for_project(&ws.id);
            let is_shared = shared_entry.is_some_and(|e| e.enabled);
            let shared_id_opt = shared_entry.map(|e| e.shared_workspace_id.clone());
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
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-project-share-{}",
                                            ws.id
                                        )))
                                        .px(px(6.))
                                        .h(px(19.))
                                        .rounded(theme.r_xs)
                                        .bg(if is_shared {
                                            theme.good.opacity(0.16)
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if is_shared {
                                            theme.good.opacity(0.42)
                                        } else {
                                            theme.line
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_shared_workspace_enabled(
                                                ws_id_share.clone(),
                                                shared_id_opt.clone(),
                                                !is_shared,
                                                cx,
                                            );
                                            cx.stop_propagation();
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(9.5))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(if is_shared {
                                                    theme.good_ink
                                                } else {
                                                    theme.text_faint
                                                })
                                                .child(if is_shared {
                                                    "已共享"
                                                } else {
                                                    "共享白名单"
                                                }),
                                        ),
                                )
                                .when(pending_count > 0, |row| {
                                    row.child(inbox_count_pill(theme, pending_count, false))
                                }),
                        ),
                )
                // V3-07: Project-level Worktree policy toggle (`allow` / `prefer` / `forbid`)
                // and Unity project safety warning.
                .child(
                    div()
                        .pt(px(4.))
                        .border_t_1()
                        .border_color(theme.line.opacity(0.6))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .when(ws.is_unity_project, |col| {
                            let ws_id_forbid = ws.id.clone();
                            let already_forbid = ws.worktree_policy == WorktreePolicy::Forbid;
                            col.child(
                                div()
                                    .id(SharedString::from(format!("unity-hint-{}", ws.id)))
                                    .px(px(7.))
                                    .py(px(4.))
                                    .rounded(theme.r_xs)
                                    .bg(theme.caution.opacity(0.14))
                                    .border_1()
                                    .border_color(theme.caution.opacity(0.45))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(10.))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.caution_ink)
                                            .child("检测到 Unity 工程，建议禁用 Worktree"),
                                    )
                                    .when(!already_forbid, |banner| {
                                        banner.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-unity-forbid-{}",
                                                    ws.id
                                                )))
                                                .px(px(5.))
                                                .h(px(17.))
                                                .rounded(theme.r_xs)
                                                .bg(theme.caution.opacity(0.24))
                                                .border_1()
                                                .border_color(theme.caution.opacity(0.6))
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .flex_shrink_0()
                                                .hover(|s| s.opacity(0.88))
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_project_worktree_policy(
                                                        ws_id_forbid.clone(),
                                                        WorktreePolicy::Forbid,
                                                        cx,
                                                    );
                                                    cx.stop_propagation();
                                                }))
                                                .child(
                                                    div()
                                                        .text_size(px(9.5))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.caution_ink)
                                                        .child("一键禁用"),
                                                ),
                                        )
                                    }),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(theme.text_faint)
                                        .flex_shrink_0()
                                        .child("Worktree"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(3.))
                                        .children(WorktreePolicy::all().into_iter().map(|policy| {
                                            let selected = ws.worktree_policy == policy;
                                            let ws_id_policy = ws.id.clone();
                                            let (bg, border, fg) = if selected {
                                                match policy {
                                                    WorktreePolicy::Forbid => (
                                                        theme.bad.opacity(0.16),
                                                        theme.bad.opacity(0.45),
                                                        theme.bad,
                                                    ),
                                                    WorktreePolicy::Prefer => (
                                                        theme.good.opacity(0.16),
                                                        theme.good.opacity(0.42),
                                                        theme.good_ink,
                                                    ),
                                                    WorktreePolicy::Allow => (
                                                        theme.accent_soft,
                                                        theme.brand.opacity(0.42),
                                                        theme.accent_ink,
                                                    ),
                                                }
                                            } else {
                                                (theme.inset, theme.line, theme.text_faint)
                                            };
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-wt-policy-{}-{}",
                                                    ws.id,
                                                    policy.code()
                                                )))
                                                .px(px(5.))
                                                .h(px(18.))
                                                .rounded(theme.r_xs)
                                                .bg(bg)
                                                .border_1()
                                                .border_color(border)
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .hover(|s| s.bg(theme.hover))
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_project_worktree_policy(
                                                        ws_id_policy.clone(),
                                                        policy,
                                                        cx,
                                                    );
                                                    cx.stop_propagation();
                                                }))
                                                .child(
                                                    div()
                                                        .text_size(px(9.5))
                                                        .font_weight(if selected {
                                                            gpui::FontWeight::SEMIBOLD
                                                        } else {
                                                            gpui::FontWeight::NORMAL
                                                        })
                                                        .text_color(fg)
                                                        .child(policy.label()),
                                                )
                                        })),
                                ),
                        ),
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

    #[test]
    fn sidebar_host_groups_default_collapsed_and_trigger_on_demand_load_only_on_expand() {
        let mut groups = PeerHostGroupState::new();
        // Local host defaults to expanded; all paired remote hosts default to collapsed (zero prefetch).
        assert!(!groups.local_collapsed);
        assert!(!groups.is_remote_expanded("wb-office"));
        assert!(groups.expanded_remote_host_ids().is_empty());

        // Clicking a remote host header expands it and returns `true` (on-demand LoadRemoteHostThreads).
        assert!(groups.toggle_remote_host("wb-office"));
        assert!(groups.is_remote_expanded("wb-office"));
        assert_eq!(groups.expanded_remote_host_ids(), vec!["wb-office".to_string()]);

        // Clicking again collapses it and returns `false` (no load).
        assert!(!groups.toggle_remote_host("wb-office"));
        assert!(!groups.is_remote_expanded("wb-office"));

        // Local host group toggles independently.
        assert!(!groups.toggle_local());
        assert!(groups.local_collapsed);
        assert!(groups.toggle_local());
        assert!(!groups.local_collapsed);

        // Search filtering over remote host threads matches title & shared_workspace_id.
        let r1 = RemoteThreadSummary {
            host_id: "wb-office".into(),
            shared_workspace_id: "sws-backend".into(),
            thread_id: "rthr-1".into(),
            title: "修复 mTLS 证书校验".into(),
            harness: HarnessKind::Codex,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 1000,
            total_transcript_items: 4,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let r2 = RemoteThreadSummary {
            shared_workspace_id: "sws-frontend".into(),
            thread_id: "rthr-2".into(),
            title: "调整左栏折叠动画".into(),
            ..r1.clone()
        };
        let all = vec![r1, r2];
        assert_eq!(filter_remote_threads(&all, "").len(), 2);
        let matched = filter_remote_threads(&all, "mtls");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].thread_id, "rthr-1");
        let matched_ws = filter_remote_threads(&all, "sws-frontend");
        assert_eq!(matched_ws.len(), 1);
        assert_eq!(matched_ws[0].thread_id, "rthr-2");

        // Pairing countdown & fingerprint formatting helpers.
        let (label, expired) = peer_panel::format_pairing_countdown(65_000, 10_000);
        assert!(!expired);
        assert_eq!(label, "剩余 55s");
        let (exp_label, is_exp) = peer_panel::format_pairing_countdown(10_000, 10_001);
        assert!(is_exp);
        assert_eq!(exp_label, "已过期");
        let short_fp = peer_panel::format_short_fingerprint(&"a1b2c3d4".repeat(8));
        assert!(short_fp.contains('…'));
        assert!(short_fp.starts_with("a1b2c3d4a1b2"));
    }

    #[test]
    fn remote_thread_row_drag_threshold_suppresses_click_and_preserves_gentle_click() {
        let mut tracker = ThreadDragThresholdTracker::default();

        // 1. Intentional drag >= 6 DIP across remote thread row suppresses open_remote_thread.
        tracker.begin_remote_press("wb-home".into(), "rthr-9".into(), "sws-1".into(), 20.0, 50.0);
        assert!(tracker.record_move(28.0, 50.0));
        tracker.mark_gpui_drag_started();
        assert!(tracker.should_suppress_remote_click("wb-home", "rthr-9"));
        assert_eq!(tracker.finish_mouse_up_target(), None);

        // 2. Gentle shaky click (< 6 DIP, not dropped) recovers the remote click target cleanly.
        tracker.begin_remote_press("wb-home".into(), "rthr-10".into(), "sws-1".into(), 20.0, 50.0);
        assert!(!tracker.record_move(23.0, 51.0));
        tracker.mark_gpui_drag_started();
        assert!(tracker.should_suppress_remote_click("wb-home", "rthr-10"));
        assert_eq!(
            tracker.finish_mouse_up_target(),
            Some(SidebarRowPressTarget::Remote {
                host_id: "wb-home".into(),
                thread_id: "rthr-10".into(),
                shared_workspace_id: "sws-1".into(),
            })
        );
    }
}
