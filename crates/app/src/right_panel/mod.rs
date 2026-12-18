//! Right paper sheet (`default 420 DIP`, `min 360 DIP`, sliding-pill "改动 / 文件 / 会话" tabs, V4-20 & V4-21).
//!
//! - Three-tier narrow header adaptation (`>=410` icon+text / `330..409` compact text / `<330`
//!   second row) so tabs never collide with Windows caption controls (`─ □ ×`, P0 Red Line 10).
//! - "改动" tab: confirmed turn file diffs (`tnum` totals + collapsible per-file unified Diffs)
//!   sourced strictly from `store.active_display_thread()`.
//! - "文件" tab: single-column `文件树 → 预览 → 返回` read-only workspace explorer (hard-blocked for
//!   remote sessions, zero local fallback).
//! - "会话" tab: strictly authentic current-session context (engine, mode, host, project, branch,
//!   copyable session ID, parent/child hierarchy, background tasks with click-to-jump) plus a
//!   `查看系统监控 ↗` link opening `SettingsSection::Monitor` via `cx.defer` (P0 Red Line 8).

pub mod files;

use std::collections::BTreeSet;

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
    svg,
};
use gpui_kit_assets::IconName;
use workbench_core::layout::{
    LayoutMetrics, RightPanelHeaderMode, RightPanelTab, THREAD_HEADER_HEIGHT, WINDOW_CONTROL_SIZE,
    WindowChromeMode, WindowControlsSlot, right_panel_header_mode,
};
use workbench_core::model::{
    AgyBackgroundStatus, DelegationBadge, HarnessKind, ThreadRunState, ThreadSummary,
    ToolStatus, TranscriptItem, WorkbenchStore, infer_peer_transport_kind,
};
use workbench_core::theme::{SignalPriority, ThemeMode};

use crate::cards::{render_diff_stat_pair, render_unified_diff_file};
use crate::layout::WorkbenchShell;
use crate::right_panel::files::{FilesTabRenderProps, RightPanelFilesState, render_files_tab};
use crate::settings::SettingsSection;
use crate::theme::GpuiTheme;
use crate::window::{drag_spacer, render_window_controls};

const TAB_ICON_TEXT_WIDTH: f32 = 72.0;
const TAB_COMPACT_TEXT_WIDTH: f32 = 54.0;
const TAB_TRACK_PAD: f32 = 3.0;
const TAB_ITEM_GAP: f32 = 2.0;

/// Backward-compatible type alias unified directly with `workbench_core::layout::RightPanelTab`.
pub type RightPanelViewTab = RightPanelTab;

pub struct RightPanelRenderProps<'a> {
    pub metrics: &'a LayoutMetrics,
    pub chrome_mode: WindowChromeMode,
    pub active_tab: RightPanelViewTab,
    pub slider_position: f32,
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub store: &'a WorkbenchStore,
    pub collapsed_diff_files: &'a BTreeSet<String>,
    pub agy_background_expanded: bool,
    pub files: &'a RightPanelFilesState,
    pub copied_key: Option<&'a str>,
    pub focus_rings: &'a crate::theme::FocusRingRegistry,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Pure, unified session-context snapshot for the right-panel "会话" tab (`V4-20` & `V4-21`).
///
/// Strictly resolves against `store.active_display_thread()` and `store.active_remote_thread()`
/// so remote threads never display leaked local workspace, agy background, or child-thread state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RightPanelSessionContext {
    pub is_remote: bool,
    pub harness: HarnessKind,
    pub model_thinking_label: Option<String>,
    pub execution_mode_label: String,
    pub host_label: String,
    pub project_label: String,
    pub project_subpath: Option<String>,
    pub branch_label: String,
    pub branch_base_ref: Option<String>,
    pub session_id: Option<String>,
    pub native_session_id: Option<String>,
    pub native_session_file: Option<String>,
    pub fork_summary: Option<String>,
    pub parent_thread: Option<SessionLinkItem>,
    pub child_threads: Vec<SessionLinkItem>,
    pub agy_background: Option<AgyBackgroundStatus>,
    pub running_tools: Vec<RunningToolItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLinkItem {
    pub thread_id: String,
    pub title: String,
    pub harness: HarnessKind,
    pub status_label: String,
    pub clickable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningToolItem {
    pub tool_item_id: String,
    pub tool_name: String,
    pub summary: String,
}

/// Builds a truthful, zero-leakage session context snapshot from `store`.
pub fn build_session_context(store: &WorkbenchStore) -> RightPanelSessionContext {
    let active_remote = store.active_remote_thread();
    let active_thread = store.active_display_thread();
    let is_remote = active_remote.is_some();
    let harness = store.active_harness();

    let model_thinking_label = active_thread.and_then(|t| {
        let model = t.model_id.as_deref().filter(|s| !s.trim().is_empty());
        let thinking = t.thinking_level.map(|lvl| lvl.label());
        match (model, thinking) {
            (Some(m), Some(th)) => Some(format!("{m} · {th}")),
            (Some(m), None) => Some(m.to_string()),
            (None, Some(th)) => Some(th.to_string()),
            (None, None) => None,
        }
    });

    let worktree = if !is_remote {
        active_thread.and_then(|t| store.thread_worktree_for(&t.id))
    } else {
        None
    };

    let execution_mode_label = if is_remote {
        "远程实时订阅（只读文件）".to_string()
    } else if harness == HarnessKind::Agy {
        match store.active_agy_mode_view() {
            Some(view) => {
                let label = view
                    .available_modes
                    .iter()
                    .find(|m| m.id == view.mode_id)
                    .map(|m| m.name.as_str())
                    .unwrap_or(view.mode_id.as_str());
                if view.is_confirmed {
                    format!("{label}（ACP 已确认）")
                } else {
                    format!("{label}（草稿预设）")
                }
            }
            None => "默认".to_string(),
        }
    } else if worktree.is_some() {
        "Worktree 隔离".to_string()
    } else {
        "标准会话".to_string()
    };

    let host_label = if let Some(remote) = active_remote {
        let transport = store
            .paired_peers
            .iter()
            .find(|p| p.host_id == remote.host_id)
            .map(|p| infer_peer_transport_kind(p).label());
        match transport {
            Some(t) => format!("{} ({}) · {t}", remote.host_display_name, remote.host_id),
            None => format!("{} ({})", remote.host_display_name, remote.host_id),
        }
    } else if let Some(ref local_id) = store.local_host_identity {
        format!("本机 · {}", local_id.host_id)
    } else {
        "本机 (Local)".to_string()
    };

    let local_workspace = if !is_remote {
        store.active_thread_workspace()
    } else {
        None
    };

    let (project_label, project_subpath) = if let Some(remote) = active_remote {
        (remote.shared_workspace_id.clone(), None)
    } else if let Some(ws) = local_workspace {
        (ws.name.clone(), Some(ws.path.clone()))
    } else {
        ("未选择工作区".to_string(), None)
    };

    let (branch_label, branch_base_ref) = if is_remote {
        ("远端工作区".to_string(), None)
    } else if let Some(wt) = worktree {
        (wt.branch.clone(), wt.base_ref.clone())
    } else if local_workspace.is_some() {
        ("主工作区（未绑定 Worktree）".to_string(), None)
    } else {
        ("-".to_string(), None)
    };

    let session_id = if let Some(remote) = active_remote {
        Some(remote.summary.thread_id.clone())
    } else {
        active_thread.map(|t| t.id.clone())
    };

    let native_session_id = if let Some(remote) = active_remote {
        Some(format!("thread://{}/{}", remote.host_id, remote.summary.thread_id))
    } else {
        active_thread
            .and_then(|t| t.native_session_id.as_deref())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
    };

    let native_session_file = if !is_remote {
        active_thread
            .and_then(|t| store.native_session_file_for(&t.id))
            .map(str::to_string)
    } else {
        None
    };

    let fork_summary = if !is_remote {
        active_thread
            .and_then(|t| store.thread_fork_for(&t.id))
            .map(workbench_core::model::format_fork_origin_summary)
    } else {
        None
    };

    let parent_thread = active_thread.and_then(|t| {
        let pid = t.parent_thread_id.as_deref()?.trim();
        if pid.is_empty() {
            return None;
        }
        if is_remote {
            Some(SessionLinkItem {
                thread_id: pid.to_string(),
                title: format!("远端父会话 {pid}"),
                harness: t.harness,
                status_label: "远端".to_string(),
                clickable: false,
            })
        } else if let Some(parent) = store.threads.iter().find(|cand| cand.id == pid) {
            Some(SessionLinkItem {
                thread_id: parent.id.clone(),
                title: parent.title.clone(),
                harness: parent.harness,
                status_label: parent.state.label().to_string(),
                clickable: true,
            })
        } else {
            Some(SessionLinkItem {
                thread_id: pid.to_string(),
                title: pid.to_string(),
                harness: t.harness,
                status_label: "已归档".to_string(),
                clickable: false,
            })
        }
    });

    let child_threads = if !is_remote {
        if let Some(current) = active_thread {
            store
                .threads
                .iter()
                .filter(|cand| cand.parent_thread_id.as_deref() == Some(current.id.as_str()))
                .map(|child| {
                    let badge = child
                        .delegation_badge()
                        .map(DelegationBadge::label)
                        .unwrap_or_else(|| child.state.label());
                    SessionLinkItem {
                        thread_id: child.id.clone(),
                        title: child.title.clone(),
                        harness: child.harness,
                        status_label: badge.to_string(),
                        clickable: true,
                    }
                })
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let agy_background = if !is_remote {
        active_thread
            .filter(|t| t.harness == HarnessKind::Agy)
            .and_then(|t| store.agy_background_status_for(&t.id))
            .cloned()
    } else {
        None
    };

    let running_tools = active_thread
        .map(|t| {
            t.transcript
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::ToolCall(rec) if rec.status == ToolStatus::Running => {
                        Some(RunningToolItem {
                            tool_item_id: rec.id.clone(),
                            tool_name: rec.tool_name.clone(),
                            summary: rec.collapsed_summary(),
                        })
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    RightPanelSessionContext {
        is_remote,
        harness,
        model_thinking_label,
        execution_mode_label,
        host_label,
        project_label,
        project_subpath,
        branch_label,
        branch_base_ref,
        session_id,
        native_session_id,
        native_session_file,
        fork_summary,
        parent_thread,
        child_threads,
        agy_background,
        running_tools,
    }
}

pub fn render_right_panel(
    theme: &GpuiTheme,
    props: RightPanelRenderProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let _ = (props.viewport_width, props.viewport_height);
    let metrics = props.metrics;
    let active_tab = props.active_tab;
    let header_mode = right_panel_header_mode(metrics.right_panel_width);

    // Strictly use active_display_thread() so remote threads never leak local changes/metadata.
    let active_remote = props.store.active_remote_thread();
    let active_thread = props.store.active_display_thread();
    let confirmed_file_count = active_thread.map_or(0, |t| t.confirmed_file_changes().len());
    let has_unread_changes = active_thread.is_some_and(|t| t.has_unread_changes);

    let stacked_tab_width = ((metrics.right_panel_width - 20.0 - TAB_TRACK_PAD * 2.0 - TAB_ITEM_GAP * 2.0)
        / 3.0)
        .max(64.0);

    div()
        .id("workbench-right-panel")
        .w(px(metrics.right_panel_width))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .rounded(theme.r_shell)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        // Top 48 DIP header bar + optional second row at < 330 DIP (never collides with window controls)
        .child(
            div()
                .h(px(THREAD_HEADER_HEIGHT))
                .px(px(10.))
                .when(header_mode != RightPanelHeaderMode::StackedSecondRow, |bar| {
                    bar.border_b_1().border_color(theme.line)
                })
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .flex_shrink_0()
                .when(header_mode != RightPanelHeaderMode::StackedSecondRow, |bar| {
                    let tab_width = match header_mode {
                        RightPanelHeaderMode::IconAndText => TAB_ICON_TEXT_WIDTH,
                        RightPanelHeaderMode::CompactText => TAB_COMPACT_TEXT_WIDTH,
                        RightPanelHeaderMode::StackedSecondRow => TAB_COMPACT_TEXT_WIDTH,
                    };
                    let show_icons = header_mode == RightPanelHeaderMode::IconAndText;
                    bar.child(render_tab_strip(
                        theme,
                        active_tab,
                        props.slider_position,
                        tab_width,
                        show_icons,
                        confirmed_file_count,
                        has_unread_changes,
                        props.focus_rings,
                        cx,
                    ))
                })
                .when(header_mode == RightPanelHeaderMode::StackedSecondRow, |bar| {
                    bar.child(
                        div()
                            .px(px(4.))
                            .text_size(px(theme.typo.ui_sm_size))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted)
                            .flex_shrink_0()
                            .child("检查器"),
                    )
                })
                .child(drag_spacer(props.chrome_mode))
                // Drawer close X (ultra-narrow drawer mode) or native titlebar panel close X
                .when(metrics.show_right_panel_close_x, |header| {
                    let fh_close = props.focus_rings.handle("btn-close-right-panel", cx);
                    let press_bg = theme.press_bg();
                    header.child(
                        crate::theme::with_neutral_focus(
                            div()
                                .id("btn-close-right-panel")
                                .w(px(WINDOW_CONTROL_SIZE))
                                .h(px(WINDOW_CONTROL_SIZE))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .active(move |s| s.bg(press_bg))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_right_panel(window, cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(14.))
                                        .text_color(theme.text_muted),
                                ),
                            &fh_close,
                            theme,
                        ),
                    )
                })
                // Windows caption controls occupy the right end when right panel is open in Custom chrome mode
                .when(
                    metrics.controls_slot == WindowControlsSlot::RightPanelHeader,
                    |header| {
                        header
                            .when(metrics.show_right_panel_close_x, |h| {
                                h.child(div().w(px(1.)).h(px(16.)).bg(theme.line).mx(px(2.)))
                            })
                            .child(render_window_controls(theme, window))
                    },
                ),
        )
        // Compact second row for narrow `< 330 DIP` panels (zero collision with `─ □ ×`)
        .when(header_mode == RightPanelHeaderMode::StackedSecondRow, |panel| {
            panel.child(
                div()
                    .id("right-panel-stacked-tab-row")
                    .w_full()
                    .px(px(10.))
                    .pb(px(8.))
                    .border_b_1()
                    .border_color(theme.line)
                    .flex_shrink_0()
                    .child(render_tab_strip(
                        theme,
                        active_tab,
                        props.slider_position,
                        stacked_tab_width,
                        false,
                        confirmed_file_count,
                        has_unread_changes,
                        props.focus_rings,
                        cx,
                    )),
            )
        })
        // Fixed-width tab content (switching tabs never alters panel width)
        .child(if active_tab == RightPanelTab::Files {
            let active_ws = if active_remote.is_none() {
                props.store.active_thread_workspace()
            } else {
                None
            };
            div()
                .id("right-panel-files-body")
                .flex_1()
                .min_h(px(0.))
                .p(px(12.))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(render_files_tab(
                    theme,
                    FilesTabRenderProps {
                        is_remote: active_remote.is_some(),
                        remote_host_label: active_remote.map(|r| r.host_display_name.as_str()),
                        workspace_name: active_ws.map(|w| w.name.as_str()),
                        workspace_path: active_ws.map(|w| w.path.as_str()),
                        files: props.files,
                        shell: props.shell.clone(),
                    },
                    cx,
                ))
                .into_any_element()
        } else {
            div()
                .id("right-panel-scroll-body")
                .flex_1()
                .min_h(px(0.))
                .p(px(16.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.))
                .when(active_tab == RightPanelTab::Changes, |body| {
                    body.child(render_changes_tab(
                        theme,
                        active_thread,
                        props.collapsed_diff_files,
                        props.shell.clone(),
                    ))
                })
                .when(active_tab == RightPanelTab::Session, |body| {
                    body.child(render_session_tab(
                        theme,
                        props.store,
                        active_thread,
                        props.agy_background_expanded,
                        props.copied_key,
                        props.focus_rings,
                        cx,
                    ))
                })
                .into_any_element()
        })
}

#[allow(clippy::too_many_arguments)]
fn render_tab_strip(
    theme: &GpuiTheme,
    active_tab: RightPanelViewTab,
    slider_position: f32,
    tab_width: f32,
    show_icon: bool,
    confirmed_file_count: usize,
    has_unread_changes: bool,
    focus_rings: &crate::theme::FocusRingRegistry,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let slider_left = TAB_TRACK_PAD + slider_position * (tab_width + TAB_ITEM_GAP);
    let fh_changes = focus_rings.handle("tab-right-changes", cx);
    let fh_files = focus_rings.handle("tab-right-files", cx);
    let fh_session = focus_rings.handle("tab-right-session", cx);
    div()
        .relative()
        .p(px(TAB_TRACK_PAD))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(TAB_ITEM_GAP))
        .flex_shrink_0()
        // Sliding active pill plate underneath tab labels
        .child(
            div()
                .absolute()
                .top(px(TAB_TRACK_PAD))
                .left(px(slider_left))
                .w(px(tab_width))
                .h(px(28.))
                .rounded(theme.r_control)
                .bg(match theme.mode {
                    ThemeMode::Dark => theme.active,
                    ThemeMode::Light => theme.panel,
                })
                .border_1()
                .border_color(theme.line_strong),
        )
        .child(tab_button(
            "tab-right-changes",
            show_icon.then_some(IconName::GitCompare),
            RightPanelTab::Changes,
            active_tab == RightPanelTab::Changes,
            tab_width,
            (confirmed_file_count > 0).then_some(confirmed_file_count),
            has_unread_changes,
            &fh_changes,
            theme,
            cx,
        ))
        .child(tab_button(
            "tab-right-files",
            show_icon.then_some(IconName::Folder),
            RightPanelTab::Files,
            active_tab == RightPanelTab::Files,
            tab_width,
            None,
            false,
            &fh_files,
            theme,
            cx,
        ))
        .child(tab_button(
            "tab-right-session",
            show_icon.then_some(IconName::Info),
            RightPanelTab::Session,
            active_tab == RightPanelTab::Session,
            tab_width,
            None,
            false,
            &fh_session,
            theme,
            cx,
        ))
}

#[allow(clippy::too_many_arguments)]
fn tab_button(
    id: &'static str,
    icon: Option<IconName>,
    tab: RightPanelViewTab,
    selected: bool,
    tab_width: f32,
    badge_count: Option<usize>,
    unread_dot: bool,
    focus_handle: &gpui::FocusHandle,
    theme: &GpuiTheme,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let fg = if selected {
        theme.text
    } else {
        theme.text_muted
    };
    let icon_color = if selected {
        theme.text
    } else {
        theme.text_faint
    };
    let badge_text = badge_count.map(|c| {
        if c > 99 {
            "99+".to_string()
        } else {
            c.to_string()
        }
    });
    let press_bg = theme.press_bg();

    crate::theme::with_neutral_focus(
        div()
            .id(id)
            .relative()
            .w(px(tab_width))
            .h(px(28.))
            .rounded(theme.r_control)
            .cursor_pointer()
            .hover(|s| s.bg(theme.hover))
            .active(move |s| s.bg(press_bg))
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(3.))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_right_tab(tab, window, cx);
            }))
            .when_some(icon, |row, ic| {
                row.child(svg().path(ic.path()).size(px(12.)).text_color(icon_color))
            })
            .child(
                div()
                    .text_size(px(theme.typo.ui_sm_size))
                    .font_weight(if selected {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::MEDIUM
                    })
                    .text_color(fg)
                    .child(tab.label()),
            )
            .when_some(badge_text, |row, text| {
                row.child(
                    div()
                        .px(px(5.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .font_features(theme.tabular_nums())
                                .child(text),
                        ),
                )
            })
            // Electric cyan unread-changes dot in the top-right corner of the "改动" tab (`M1-06`).
            .when(unread_dot, |row| {
                row.child(
                    div()
                        .id("right-changes-unread-dot")
                        .absolute()
                        .top(px(3.))
                        .right(px(4.))
                        .w(px(7.))
                        .h(px(7.))
                        .rounded_full()
                        .bg(theme.signal_running),
                )
            }),
        focus_handle,
        theme,
    )
}

fn render_session_tab(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    active_thread: Option<&ThreadSummary>,
    agy_background_expanded: bool,
    copied_key: Option<&str>,
    focus_rings: &crate::theme::FocusRingRegistry,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let ctx = build_session_context(store);
    let session_id_copied = copied_key == Some("right-session-id");
    let fh_copy_sid = focus_rings.handle("btn-copy-session-id", cx);
    let fh_open_monitor = focus_rings.handle("btn-session-open-monitor", cx);
    let press_bg = theme.press_bg();
    let agy_listening = ctx
        .agy_background
        .as_ref()
        .is_some_and(AgyBackgroundStatus::is_listening);

    let (hero_color, hero_title, hero_subtitle) = match active_thread {
        Some(thread) => {
            if thread.has_pending_interactions() {
                (
                    theme.signal(SignalPriority::Pending).dot,
                    "待审批".to_string(),
                    format!("{} 项挂起交互等待处理", thread.pending_interactions.len()),
                )
            } else if agy_listening {
                let summary = ctx
                    .agy_background
                    .as_ref()
                    .map(|b| b.summary.clone())
                    .unwrap_or_else(|| "后台监听中".to_string());
                (
                    theme.signal(SignalPriority::Pending).dot,
                    "后台监听中".to_string(),
                    summary,
                )
            } else {
                match &thread.state {
                    ThreadRunState::Running { action_summary } => (
                        theme.signal(SignalPriority::Running).dot,
                        "运行中".to_string(),
                        action_summary.clone(),
                    ),
                    ThreadRunState::NeedsAttention => (
                        theme.signal(SignalPriority::Pending).dot,
                        "待审批".to_string(),
                        "等待用户确认".to_string(),
                    ),
                    ThreadRunState::Completed => (
                        theme.signal(SignalPriority::Success).dot,
                        "已完成".to_string(),
                        format!("最近更新 · {}", thread.updated_label),
                    ),
                    ThreadRunState::Idle => (
                        theme.signal(SignalPriority::Idle).dot,
                        "空闲".to_string(),
                        format!("上次活动 · {}", thread.updated_label),
                    ),
                }
            }
        }
        None => (
            theme.signal(SignalPriority::Idle).dot,
            "新会话草稿".to_string(),
            "选择本地工作区并输入任务以建立会话".to_string(),
        ),
    };

    let session_id_for_copy = ctx.session_id.clone();
    let branch_display = match ctx.branch_base_ref.as_deref() {
        Some(base) if !base.trim().is_empty() => format!("{} (base: {base})", ctx.branch_label),
        _ => ctx.branch_label.clone(),
    };

    div()
        .id("right-panel-session-tab")
        .w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        // 1. Live session run-state hero block
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .w(px(38.))
                        .h(px(38.))
                        .rounded_full()
                        .bg(hero_color.opacity(0.16))
                        .border_1()
                        .border_color(hero_color.opacity(0.45))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(div().w(px(14.)).h(px(14.)).rounded_full().bg(hero_color)),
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
                                .text_size(px(16.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(hero_title),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_muted)
                                .truncate()
                                .child(hero_subtitle),
                        ),
                ),
        )
        // 2. Current session authentic context card (engine, mode, host, project, branch, ID + copy)
        .child(
            div()
                .id("card-session-context")
                .rounded(theme.r_shell)
                .bg(theme.raised)
                .border_1()
                .border_color(theme.line)
                .p(px(12.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("会话上下文"),
                        )
                        .child(
                            div()
                                .px(px(7.))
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
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child(ctx.harness.label()),
                                ),
                        ),
                )
                .when_some(ctx.model_thinking_label.clone(), |card, label| {
                    card.child(info_kv_row(theme, "模型 / 思考", label, true))
                })
                .child(info_kv_row(theme, "执行模式", ctx.execution_mode_label.clone(), false))
                .child(info_kv_row(theme, "主机", ctx.host_label.clone(), true))
                .child(info_kv_row(
                    theme,
                    if ctx.is_remote { "共享项目" } else { "项目" },
                    ctx.project_label.clone(),
                    false,
                ))
                .when_some(ctx.project_subpath.clone(), |card, path| {
                    card.child(info_kv_row(theme, "路径", path, true))
                })
                .child(info_kv_row(theme, "分支", branch_display, true))
                // Session ID row with one-click copy button
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child("会话 ID"),
                        )
                        .child(
                            div()
                                .min_w(px(0.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .font_features(theme.tabular_nums())
                                        .truncate()
                                        .child(
                                            session_id_for_copy
                                                .clone()
                                                .unwrap_or_else(|| "未建立".to_string()),
                                        ),
                                )
                                .when_some(session_id_for_copy, |row, sid| {
                                    row.child(
                                        crate::theme::with_neutral_focus(
                                            div()
                                                .id("btn-copy-session-id")
                                                .h(px(26.))
                                                .px(px(6.))
                                                .rounded(theme.r_control)
                                                .bg(if session_id_copied {
                                                    theme.good.opacity(0.12)
                                                } else {
                                                    theme.panel
                                                })
                                                .border_1()
                                                .border_color(if session_id_copied {
                                                    theme.good.opacity(0.45)
                                                } else {
                                                    theme.line
                                                })
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .active(move |s| s.bg(press_bg))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(3.))
                                                .flex_shrink_0()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.copy_text_to_clipboard(
                                                        "right-session-id".to_string(),
                                                        sid.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child(
                                                    svg()
                                                        .path(if session_id_copied {
                                                            IconName::Check.path()
                                                        } else {
                                                            IconName::Copy.path()
                                                        })
                                                        .size(px(10.))
                                                        .text_color(if session_id_copied {
                                                            theme.good_ink
                                                        } else {
                                                            theme.text_muted
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .text_color(if session_id_copied {
                                                            theme.good_ink
                                                        } else {
                                                            theme.text_muted
                                                        })
                                                        .child(if session_id_copied {
                                                            "已复制"
                                                        } else {
                                                            "复制"
                                                        }),
                                                ),
                                            &fh_copy_sid,
                                            theme,
                                        ),
                                    )
                                }),
                        ),
                )
                .when_some(ctx.native_session_id.clone(), |card, native_id| {
                    card.child(info_kv_row(
                        theme,
                        if ctx.is_remote { "规范 URI" } else { "原生会话" },
                        native_id,
                        true,
                    ))
                })
                .when_some(ctx.native_session_file.clone(), |card, file| {
                    card.child(info_kv_row(theme, "会话文件", file, true))
                })
                .when_some(ctx.fork_summary.clone(), |card, fork| {
                    card.child(info_kv_row(theme, "分叉来源", fork, false))
                }),
        )
        // 3. Parent / Child session hierarchy (clickable navigation for local threads)
        .child(render_session_hierarchy_card(theme, &ctx, cx))
        // 4. Background tasks & subagents list with click-to-jump to transcript tool card
        .child(render_session_background_section(
            theme,
            &ctx,
            agy_background_expanded,
            cx,
        ))
        // 5. P0 Red Line 8: zero fabricated per-session memory; link via cx.defer to SettingsSection::Monitor
        .child(
            crate::theme::with_neutral_focus(
                div()
                    .id("btn-session-open-monitor")
                    .w_full()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(theme.r_shell)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .active(move |s| s.bg(press_bg))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_settings(Some(SettingsSection::Monitor), cx);
                    }))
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
                            .min_w(px(0.))
                            .child(
                                svg()
                                    .path(IconName::Activity.path())
                                    .size(px(14.))
                                    .flex_shrink_0()
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.ui_sm_size))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child("查看系统监控 ↗"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .child("全局进程树与内存遥测已移至设置窗口"),
                                    ),
                            ),
                    )
                    .child(
                        svg()
                            .path(IconName::ChevronRight.path())
                            .size(px(13.))
                            .flex_shrink_0()
                            .text_color(theme.text_faint),
                    ),
                &fh_open_monitor,
                theme,
            ),
        )
}

fn render_session_hierarchy_card(
    theme: &GpuiTheme,
    ctx: &RightPanelSessionContext,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let has_links = ctx.parent_thread.is_some() || !ctx.child_threads.is_empty();
    let mut child_rows = Vec::with_capacity(ctx.child_threads.len());
    for (idx, child) in ctx.child_threads.iter().enumerate() {
        child_rows.push(render_hierarchy_row(
            theme,
            SharedString::from(format!("session-child-link-{idx}")),
            "子会话",
            child.clone(),
            cx,
        ));
    }

    div()
        .id("card-session-hierarchy")
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("父子会话层级"),
                )
                .when(!ctx.child_threads.is_empty(), |hdr| {
                    hdr.child(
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
                                    .text_color(theme.text_muted)
                                    .font_features(theme.tabular_nums())
                                    .child(format!("{} 个子会话", ctx.child_threads.len())),
                            ),
                    )
                }),
        )
        .when(!has_links, |card| {
            card.child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child(if ctx.is_remote {
                        "远端单会话视图（无本地父子委派关系）"
                    } else {
                        "独立会话（无关联父/子委派会话）"
                    }),
            )
        })
        .when_some(ctx.parent_thread.clone(), |card, parent| {
            card.child(render_hierarchy_row(
                theme,
                SharedString::from("session-parent-link"),
                "父会话",
                parent,
                cx,
            ))
        })
        .children(child_rows)
}

fn render_hierarchy_row(
    theme: &GpuiTheme,
    id: SharedString,
    role_tag: &'static str,
    item: SessionLinkItem,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let tid = item.thread_id.clone();
    let clickable = item.clickable;

    div()
        .id(id)
        .w_full()
        .px(px(8.))
        .py(px(6.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .when(clickable, |row| {
            row.cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_thread(tid.clone(), None, window, cx);
                }))
        })
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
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
                                .child(role_tag),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(item.title),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .flex_shrink_0()
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child(format!("{} · {}", item.harness.label(), item.status_label)),
                )
                .when(clickable, |row| {
                    row.child(
                        svg()
                            .path(IconName::ChevronRight.path())
                            .size(px(11.))
                            .text_color(theme.text_faint),
                    )
                }),
        )
}

fn render_session_background_section(
    theme: &GpuiTheme,
    ctx: &RightPanelSessionContext,
    agy_background_expanded: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    if let Some(ref bg) = ctx.agy_background {
        return render_agy_background_card(theme, Some(bg), agy_background_expanded, cx)
            .into_any_element();
    }

    let run_sig = theme.signal(SignalPriority::Running);
    let running_count = ctx.running_tools.len();

    div()
        .id("card-session-background-tasks")
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("后台任务"),
                )
                .child(
                    div()
                        .px(px(6.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(if running_count > 0 {
                            run_sig.bg
                        } else {
                            theme.inset
                        })
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(if running_count > 0 {
                                    run_sig.ink
                                } else {
                                    theme.text_faint
                                })
                                .font_features(theme.tabular_nums())
                                .child(if running_count > 0 {
                                    format!("{running_count} 项运行中")
                                } else {
                                    "空闲".to_string()
                                }),
                        ),
                ),
        )
        .when(running_count == 0, |card| {
            card.child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child("当前会话无运行中的后台任务或子代理"),
            )
        })
        .children(ctx.running_tools.iter().enumerate().map(|(idx, item)| {
            let jump_id = item.tool_item_id.clone();
            div()
                .id(SharedString::from(format!("session-running-tool-{idx}")))
                .cursor_pointer()
                .rounded(theme.r_control)
                .px(px(8.))
                .py(px(6.))
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.jump_to_transcript_tool_item(jump_id.clone(), cx);
                }))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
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
                                .path(IconName::Terminal.path())
                                .size(px(11.))
                                .flex_shrink_0()
                                .text_color(run_sig.ink),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .flex_shrink_0()
                                .child(item.tool_name.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .truncate()
                                .child(item.summary.clone()),
                        ),
                )
                .child(
                    svg()
                        .path(IconName::ChevronRight.path())
                        .size(px(11.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                )
        }))
        .into_any_element()
}

fn render_changes_tab(
    theme: &GpuiTheme,
    active_thread: Option<&ThreadSummary>,
    collapsed_diff_files: &BTreeSet<String>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let confirmed_files = active_thread
        .map(ThreadSummary::confirmed_file_changes)
        .unwrap_or_default();
    let total_add: usize = confirmed_files.iter().map(|f| f.additions).sum();
    let total_del: usize = confirmed_files.iter().map(|f| f.deletions).sum();

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .font_features(theme.tabular_nums())
                        .child(if confirmed_files.is_empty() {
                            "本回合已确认改动".to_string()
                        } else {
                            format!("本回合已确认改动（{} 个文件）", confirmed_files.len())
                        }),
                )
                .when(!confirmed_files.is_empty(), |row| {
                    row.child(render_diff_stat_pair(theme, total_add, total_del))
                }),
        )
        .when(confirmed_files.is_empty(), |col| {
            col.child(
                div()
                    .w_full()
                    .px(px(14.))
                    .py(px(26.))
                    .rounded(theme.r_shell)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(34.))
                            .h(px(34.))
                            .rounded(theme.r_control)
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                svg()
                                    .path(IconName::FileDiff.path())
                                    .size(px(16.))
                                    .text_color(theme.text_faint),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child("当前会话暂无已确认改动"),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child("仅展示已成功确认的文件路径、差异与增删统计"),
                    ),
            )
        })
        .children(confirmed_files.iter().enumerate().map(|(ix, file)| {
            let collapsed = collapsed_diff_files.contains(&file.path);
            let thread_scope = active_thread.map_or("active", |t| t.id.as_str());
            let full_key = crate::layout::diff_full_expand_key(thread_scope, &file.path);
            let show_all_lines = collapsed_diff_files.contains(&full_key);
            render_unified_diff_file(
                theme,
                SharedString::from(format!("right-diff-file-{ix}")),
                file,
                collapsed,
                Some((shell.clone(), file.path.clone())),
                true,
                show_all_lines,
                Some((shell.clone(), full_key)),
            )
        }))
}

fn render_agy_background_card(
    theme: &GpuiTheme,
    status: Option<&AgyBackgroundStatus>,
    expanded: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let detached = status.map_or(0, |s| s.detached_task_count);
    let subagents = status.map_or(0, |s| s.running_subagent_count);
    let tasks = status.map(|s| s.tasks.as_slice()).unwrap_or(&[]);
    let subagent_items = status.map(|s| s.subagents.as_slice()).unwrap_or(&[]);
    let detail_count = tasks.len() + subagent_items.len();
    let wake_observing = status.is_some_and(|s| s.wake_observing);
    let native_code = status
        .map(|s| s.native_status.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let keepalive = status.is_some_and(|s| s.keepalive_active);
    let (badge_sig, badge_text) = if status.is_some_and(AgyBackgroundStatus::is_listening) {
        (theme.signal(SignalPriority::Pending), "后台监听中")
    } else if keepalive {
        (theme.signal(SignalPriority::Pending), "状态未知保活")
    } else if status.is_some() {
        (theme.signal(SignalPriority::Success), "已结清")
    } else {
        (theme.signal(SignalPriority::Idle), "未建立会话")
    };
    let run_sig = theme.signal(SignalPriority::Running);
    let native_label = match native_code {
        "idle" => "IDLE（可回收）",
        "running" => "RUNNING（保活）",
        _ => "UNKNOWN（强制保活）",
    };
    let show_items = detail_count > 0 || expanded;
    let toggle_icon = if show_items {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };

    div()
        .id("right-panel-agy-background-card")
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(if keepalive {
            badge_sig.border
        } else {
            theme.line
        })
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .id("btn-toggle-agy-background-card")
                .cursor_pointer()
                .rounded(theme.r_control)
                .px(px(2.))
                .py(px(1.))
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_agy_background_card_expanded(cx);
                }))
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
                        .gap(px(5.))
                        .min_w(px(0.))
                        .child(
                            svg()
                                .path(toggle_icon.path())
                                .size(px(12.))
                                .flex_shrink_0()
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child("后台任务与子代理"),
                        ),
                )
                .child(
                    div()
                        .px(px(6.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(badge_sig.bg)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(badge_sig.ink)
                                .child(badge_text),
                        ),
                ),
        )
        .child(info_kv_row(
            theme,
            "脱离后台任务",
            format!("{detached} 个"),
            true,
        ))
        .child(info_kv_row(
            theme,
            "运行中子代理",
            format!("{subagents} 个"),
            true,
        ))
        .when(show_items, |card| {
            card.child(
                div()
                    .id("right-panel-agy-background-list")
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .p(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when(detail_count == 0, |list| {
                        list.child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("当前无运行中的脱离后台任务或原生子代理"),
                        )
                    })
                    .children(tasks.iter().enumerate().map(|(idx, task)| {
                        let jump_id = task.tool_item_id.clone();
                        div()
                            .id(SharedString::from(format!("agy-bg-task-{idx}")))
                            .cursor_pointer()
                            .rounded(theme.r_control)
                            .px(px(7.))
                            .py(px(6.))
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_to_transcript_tool_item(jump_id.clone(), cx);
                            }))
                            .flex()
                            .flex_col()
                            .gap(px(3.))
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
                                            .gap(px(5.))
                                            .min_w(px(0.))
                                            .flex_1()
                                            .child(
                                                svg()
                                                    .path(IconName::Terminal.path())
                                                    .size(px(11.))
                                                    .flex_shrink_0()
                                                    .text_color(run_sig.ink),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.text)
                                                    .truncate()
                                                    .child(task.summary.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.))
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .px(px(6.))
                                                    .h(px(24.))
                                                    .rounded(theme.r_chip)
                                                    .bg(run_sig.bg)
                                                    .flex()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .text_color(run_sig.ink)
                                                            .child(task.status.clone()),
                                                    ),
                                            )
                                            .child(
                                                svg()
                                                    .path(IconName::ChevronRight.path())
                                                    .size(px(11.))
                                                    .text_color(theme.text_faint),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(format!("后台任务 · {} · {}", task.tool_name, task.task_id)),
                            )
                    }))
                    .children(subagent_items.iter().enumerate().map(|(idx, sub)| {
                        let jump_id = sub.tool_item_id.clone();
                        let role_label = sub
                            .role
                            .as_deref()
                            .filter(|r| !r.trim().is_empty())
                            .map(str::to_string);
                        div()
                            .id(SharedString::from(format!("agy-bg-subagent-{idx}")))
                            .cursor_pointer()
                            .rounded(theme.r_control)
                            .px(px(7.))
                            .py(px(6.))
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_to_transcript_tool_item(jump_id.clone(), cx);
                            }))
                            .flex()
                            .flex_col()
                            .gap(px(3.))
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
                                            .gap(px(5.))
                                            .min_w(px(0.))
                                            .flex_1()
                                            .child(
                                                svg()
                                                    .path(IconName::Bot.path())
                                                    .size(px(11.))
                                                    .flex_shrink_0()
                                                    .text_color(run_sig.ink),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.text)
                                                    .truncate()
                                                    .child(sub.description.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.))
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .px(px(6.))
                                                    .h(px(24.))
                                                    .rounded(theme.r_chip)
                                                    .bg(run_sig.bg)
                                                    .flex()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .text_color(run_sig.ink)
                                                            .child(sub.status.clone()),
                                                    ),
                                            )
                                            .child(
                                                svg()
                                                    .path(IconName::ChevronRight.path())
                                                    .size(px(11.))
                                                    .text_color(theme.text_faint),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.))
                                    .when_some(role_label, |meta, role| {
                                        meta.child(
                                            div()
                                                .px(px(5.))
                                                .h(px(24.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .flex()
                                                .items_center()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_muted)
                                                .child(role),
                                        )
                                    })
                                    .child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .child(format!("agy 子代理 · {}", sub.subagent_id)),
                                    ),
                            )
                    })),
            )
        })
        .child(info_kv_row(
            theme,
            "唤醒观察窗口",
            if wake_observing {
                "监听中（等待唤醒回复）".to_string()
            } else {
                "已结清".to_string()
            },
            false,
        ))
        .child(info_kv_row(
            theme,
            "原生会话状态",
            native_label.to_string(),
            true,
        ))
}

fn info_kv_row(
    theme: &GpuiTheme,
    label: &'static str,
    value: String,
    mono: bool,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .flex_shrink_0()
                .child(label),
        )
        .child(
            div()
                .min_w(px(0.))
                .when(mono, |el| {
                    el.font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                })
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(value),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{
        AgyBackgroundSubagentItem, AgyBackgroundTaskItem, ActiveRemoteThreadState,
        PendingInteractionRef, ThreadWorktreeInfo,
    };
    use workbench_core::peer::RemoteThreadSummary;

    #[test]
    fn v4_20_session_context_builds_local_hierarchy_worktree_and_background_without_memory_telemetry() {
        let mut store = WorkbenchStore::with_demo_data();
        let parent_id = store.active_thread_id.clone().expect("active thread");
        store.set_thread_worktree(
            parent_id.clone(),
            ThreadWorktreeInfo {
                path: "D:/Projects/demo-wt".into(),
                branch: "feat/right-panel-v4".into(),
                base_ref: Some("main".into()),
            },
        );
        let child_id = "thr-child-sub-1".to_string();
        let mut child = store.active_thread().unwrap().clone();
        child.id = child_id.clone();
        child.title = "子代理：校验右栏布局".into();
        child.parent_thread_id = Some(parent_id.clone());
        store.threads.push(child);

        store.apply_agy_background_status_updated(
            parent_id.clone(),
            AgyBackgroundStatus {
                detached_task_count: 1,
                running_subagent_count: 1,
                wake_observing: true,
                native_status: "running".into(),
                keepalive_active: true,
                summary: "后台监听中".into(),
                tasks: vec![AgyBackgroundTaskItem {
                    task_id: "bg-1".into(),
                    tool_item_id: "tool-bg-1".into(),
                    tool_name: "run_command".into(),
                    summary: "cargo test".into(),
                    status: "运行中".into(),
                }],
                subagents: vec![AgyBackgroundSubagentItem {
                    subagent_id: "sub-1".into(),
                    tool_item_id: "tool-sub-1".into(),
                    description: "Audit right panel".into(),
                    role: Some("Auditor".into()),
                    status: "运行中".into(),
                }],
            },
        );

        let ctx = build_session_context(&store);
        assert!(!ctx.is_remote);
        assert_eq!(ctx.session_id.as_deref(), Some(parent_id.as_str()));
        assert_eq!(ctx.branch_label, "feat/right-panel-v4");
        assert_eq!(ctx.branch_base_ref.as_deref(), Some("main"));
        assert_eq!(ctx.child_threads.len(), 1);
        assert_eq!(ctx.child_threads[0].thread_id, child_id);
        assert!(ctx.child_threads[0].clickable);

        // P0 Red Line 8: ensure no global/fake memory strings remain in right_panel/mod.rs UI.
        let src = include_str!("mod.rs");
        let ui_src = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(!ui_src.contains("app.exe 私有工作集"));
        assert!(!ui_src.contains("Harness 进程树"));
        assert!(!ui_src.contains("btn-reclaim-idle-process"));
        assert!(!ui_src.contains("btn-toggle-background-host-mode"));
        assert!(ui_src.contains("查看系统监控 ↗"));
        assert!(ui_src.contains("SettingsSection::Monitor"));
    }

    #[test]
    fn v4_21_remote_session_context_never_leaks_local_workspace_or_children() {
        let mut store = WorkbenchStore::with_demo_data();
        let local_tid = store.active_thread_id.clone().expect("local thread");
        store.set_thread_worktree(
            local_tid.clone(),
            ThreadWorktreeInfo {
                path: "D:/LocalOnly/wt".into(),
                branch: "local-secret-branch".into(),
                base_ref: None,
            },
        );

        // Attach a remote thread while local thread remains selected in `active_thread_id`.
        store.active_remote_thread = Some(ActiveRemoteThreadState {
            host_id: "host-remote-01".into(),
            host_display_name: "Office-PC".into(),
            shared_workspace_id: "sws-remote-repo".into(),
            subscription_id: 42,
            summary: RemoteThreadSummary {
                host_id: "host-remote-01".into(),
                shared_workspace_id: "sws-remote-repo".into(),
                thread_id: "rthr-99".into(),
                title: "远端构建任务".into(),
                harness: HarnessKind::Pi,
                state: ThreadRunState::Running {
                    action_summary: "运行中".into(),
                },
                updated_label: "刚刚".into(),
                updated_at_ms: 1000,
                total_transcript_items: 0,
                parent_thread_id: None,
                delegation_request_id: None,
                delegation_phase: None,
                pending_interaction_count: 0,
            },
            items_by_seq: Default::default(),
            thread: ThreadSummary {
                id: "rthr-99".into(),
                workspace_id: "sws-remote-repo".into(),
                title: "远端构建任务".into(),
                harness: HarnessKind::Pi,
                native_session_id: None,
                model_id: None,
                thinking_level: None,
                state: ThreadRunState::Running {
                    action_summary: "运行中".into(),
                },
                updated_label: "刚刚".into(),
                updated_at_ms: 1000,
                turn_metrics: Default::default(),
                pending_interactions: Vec::<PendingInteractionRef>::new(),
                transcript: Vec::new(),
                archived_history_pages: Vec::new(),
                total_transcript_items: 0,
                earliest_loaded_seq: None,
                has_older_history: false,
                transcript_loaded: true,
                turn_changes: Vec::new(),
                has_unread_changes: false,
                parent_thread_id: None,
                delegation_request_id: None,
                delegation_phase: None,
                permission_mode: None,
            },
            resync_notice: None,
        });

        let ctx = build_session_context(&store);
        assert!(ctx.is_remote);
        assert_eq!(ctx.harness, HarnessKind::Pi);
        assert_eq!(ctx.project_label, "sws-remote-repo");
        assert_eq!(ctx.project_subpath, None);
        assert_eq!(ctx.branch_label, "远端工作区");
        assert_eq!(ctx.session_id.as_deref(), Some("rthr-99"));
        assert!(ctx.host_label.contains("Office-PC"));
        assert!(ctx.child_threads.is_empty());
        assert!(ctx.agy_background.is_none());
        assert_ne!(ctx.branch_label, "local-secret-branch");
    }
}
