//! Right paper sheet (`default 420 DIP`, `min 360 DIP`, sliding-pill "信息 / 改动 / 文件" tabs, M0-11 & V3-17).
//!
//! - Preserves fixed panel width (zero width jitter across tab switches), sliding active pill
//!   background, and collapse/window controls.
//! - "信息" tab: live selected thread run state, workspace & Harness metadata, and Oryn-style
//!   big-number memory cards (`app.exe` / Harness / process-tree peak, truthfully showing
//!   "0 进程 / 待采样" when no active Harness is running).
//! - "改动" tab: file-grouped read-only inline unified Diffs sourced exclusively from confirmed
//!   succeeded tool changes, with `+N -M` totals, per-file collapse/expand, and clean empty state.
//! - "文件" tab: local-only single-level lazy workspace file tree, bounded read-only Markdown/code
//!   preview (`TextView` + `syntect`), right-click `@` path mention, and V3-11 annotation reuse.

pub mod files;

use std::collections::BTreeSet;

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
    svg,
};
use gpui_kit_assets::IconName;
use workbench_core::layout::{
    LayoutMetrics, RightPanelTab, THREAD_HEADER_HEIGHT, WINDOW_CONTROL_SIZE, WindowChromeMode,
    WindowControlsSlot,
};
use workbench_core::lifecycle::{ProcessReclaimReport, ReclaimPhase};
use workbench_core::model::{
    AgyBackgroundStatus, HarnessKind, MemoryReadings, ThreadRunState, ThreadSummary, WorkbenchStore,
};
use workbench_core::theme::{SignalPriority, ThemeMode};

use crate::cards::{render_diff_stat_pair, render_unified_diff_file};
use crate::layout::WorkbenchShell;
use crate::right_panel::files::{FilesTabRenderProps, RightPanelFilesState, render_files_tab};
use crate::theme::GpuiTheme;
use crate::window::{drag_spacer, render_window_controls};

const TAB_ITEM_WIDTH: f32 = 66.0;
const TAB_TRACK_PAD: f32 = 3.0;
const TAB_ITEM_GAP: f32 = 2.0;

/// Active tab inside the right panel paper sheet (`信息` / `改动` / `文件`, `V3-17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPanelViewTab {
    #[default]
    Info,
    Changes,
    Files,
}

impl RightPanelViewTab {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Info => "信息",
            Self::Changes => "改动",
            Self::Files => "文件",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::Info => 0,
            Self::Changes => 1,
            Self::Files => 2,
        }
    }

    pub const fn to_core_tab(self) -> Option<RightPanelTab> {
        match self {
            Self::Info => Some(RightPanelTab::Info),
            Self::Changes => Some(RightPanelTab::Changes),
            Self::Files => None,
        }
    }
}

impl From<RightPanelTab> for RightPanelViewTab {
    fn from(tab: RightPanelTab) -> Self {
        match tab {
            RightPanelTab::Info => Self::Info,
            RightPanelTab::Changes => Self::Changes,
        }
    }
}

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
    pub shell: WeakEntity<WorkbenchShell>,
}

pub fn render_right_panel(
    theme: &GpuiTheme,
    props: RightPanelRenderProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let metrics = props.metrics;
    let active_tab = props.active_tab;
    let slider_left = TAB_TRACK_PAD + props.slider_position * (TAB_ITEM_WIDTH + TAB_ITEM_GAP);
    let dpi_pct = (window.scale_factor() * 100.0).round() as i32;
    let active_thread = props.store.active_thread();
    let confirmed_file_count = active_thread.map_or(0, |t| t.confirmed_file_changes().len());
    let has_unread_changes = active_thread.is_some_and(|t| t.has_unread_changes);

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
        // 48 DIP tab bar + drag area + Windows controls (or panel close X in native titlebar mode)
        .child(
            div()
                .h(px(THREAD_HEADER_HEIGHT))
                .px(px(10.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .flex_shrink_0()
                // Sliding-pill segmented tab strip ("信息" | "改动" | "文件")
                .child(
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
                                .w(px(TAB_ITEM_WIDTH))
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
                            "tab-right-info",
                            IconName::Info,
                            RightPanelViewTab::Info,
                            active_tab == RightPanelViewTab::Info,
                            None,
                            false,
                            theme,
                            cx,
                        ))
                        .child(tab_button(
                            "tab-right-changes",
                            IconName::GitCompare,
                            RightPanelViewTab::Changes,
                            active_tab == RightPanelViewTab::Changes,
                            (confirmed_file_count > 0).then_some(confirmed_file_count),
                            has_unread_changes,
                            theme,
                            cx,
                        ))
                        .child(tab_button(
                            "tab-right-files",
                            IconName::Folder,
                            RightPanelViewTab::Files,
                            active_tab == RightPanelViewTab::Files,
                            None,
                            false,
                            theme,
                            cx,
                        )),
                )
                .child(drag_spacer(props.chrome_mode))
                // Drawer close X (ultra-narrow drawer mode) or native titlebar panel close X
                // sits to the left of Windows caption controls so top-right Min/Max/Close stay clear.
                .when(metrics.show_right_panel_close_x, |header| {
                    header.child(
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
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_right_panel(window, cx);
                            }))
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(14.))
                                    .text_color(theme.text_muted),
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
        // Fixed-width tab content (switching tabs never alters panel width)
        .child(if active_tab == RightPanelViewTab::Files {
            let active_remote = props.store.active_remote_thread();
            let active_ws = props.store.active_thread_workspace();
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
                .when(active_tab == RightPanelViewTab::Info, |body| {
                    body.child(render_info_tab(
                        theme,
                        props.store,
                        metrics,
                        props.chrome_mode,
                        props.viewport_width,
                        props.viewport_height,
                        dpi_pct,
                        props.agy_background_expanded,
                        cx,
                    ))
                })
                .when(active_tab == RightPanelViewTab::Changes, |body| {
                    body.child(render_changes_tab(
                        theme,
                        active_thread,
                        props.collapsed_diff_files,
                        props.shell.clone(),
                    ))
                })
                .into_any_element()
        })
}

#[allow(clippy::too_many_arguments)]
fn tab_button(
    id: &'static str,
    icon: IconName,
    tab: RightPanelViewTab,
    selected: bool,
    badge_count: Option<usize>,
    unread_dot: bool,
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

    div()
        .id(id)
        .relative()
        .w(px(TAB_ITEM_WIDTH))
        .h(px(28.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_right_tab(tab, window, cx);
        }))
        .child(svg().path(icon.path()).size(px(13.)).text_color(icon_color))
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
        .when_some(badge_count, |row, count| {
            row.child(
                div()
                    .px(px(4.))
                    .h(px(15.))
                    .rounded(theme.r_chip)
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(10.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted)
                            .font_features(theme.tabular_nums())
                            .child(count.to_string()),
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
        })
}

#[allow(clippy::too_many_arguments)]
fn render_info_tab(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    metrics: &LayoutMetrics,
    chrome_mode: WindowChromeMode,
    viewport_width: f32,
    viewport_height: f32,
    dpi_pct: i32,
    agy_background_expanded: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let active_remote = store.active_remote_thread();
    let active_thread = store.active_display_thread();
    let workspace = store.active_thread_workspace();
    let readings = &store.memory_readings;
    let active_agy_bg = store
        .active_thread()
        .filter(|t| t.harness == HarnessKind::Agy)
        .and_then(|t| store.agy_background_status_for(&t.id));

    let (hero_color, hero_title, hero_subtitle) = match active_thread {
        Some(thread) => {
            if thread.has_pending_interactions() {
                (
                    theme.signal(SignalPriority::Pending).dot,
                    "待审批".to_string(),
                    format!("{} 项挂起交互等待你处理", thread.pending_interactions.len()),
                )
            } else if let Some(bg) = active_agy_bg
                && bg.is_listening()
            {
                (
                    theme.signal(SignalPriority::Pending).dot,
                    "后台监听中".to_string(),
                    bg.summary.clone(),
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
            "选择本地工作区并输入第一条任务".to_string(),
        ),
    };

    let ws_name = active_remote
        .map(|r| r.shared_workspace_id.as_str())
        .or_else(|| workspace.map(|w| w.name.as_str()))
        .unwrap_or("未选择工作区");
    let ws_path = if let Some(remote) = active_remote {
        format!("远程主机 · {} ({})", remote.host_display_name, remote.host_id)
    } else {
        workspace
            .map(|w| w.path.clone())
            .unwrap_or_else(|| "-".to_string())
    };
    let active_harness = store.active_harness();
    let harness_label = active_harness.label();
    let reclaim_report = store.process_reclaim_for(active_harness);
    let native_session_label = active_remote
        .map(|r| format!("thread://{}/{}", r.host_id, r.summary.thread_id))
        .or_else(|| {
            active_thread
                .and_then(|t| t.native_session_id.as_deref())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "未建立".to_string());
    let native_session_file = store
        .active_thread()
        .and_then(|t| store.native_session_file_for(&t.id));
    let item_count = active_thread.map_or(0, |t| t.transcript.len());
    let (changed_files, changed_add, changed_del) = active_thread
        .map(ThreadSummary::confirmed_diff_totals)
        .unwrap_or((0, 0, 0));

    let chrome_label = match chrome_mode {
        WindowChromeMode::Custom => "自绘无边框（WindowControlArea）",
        WindowChromeMode::Native => "原生系统标题栏回退",
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        // Live thread status hero block (Oryn Info panel aesthetic)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .w(px(40.))
                        .h(px(40.))
                        .rounded_full()
                        .bg(hero_color.opacity(0.16))
                        .border_1()
                        .border_color(hero_color.opacity(0.45))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(div().w(px(16.)).h(px(16.)).rounded_full().bg(hero_color)),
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
                                .text_size(px(18.))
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
        // Oryn-style big-number memory reading cards (app.exe + Harness / process tree)
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.))
                .child(metric_card(
                    theme,
                    IconName::MemoryStick,
                    "app.exe 私有工作集",
                    MemoryReadings::format_mib(readings.app_private_ws_kib),
                    if let Some(kib) = readings.app_private_ws_kib {
                        if kib <= 100 * 1024 {
                            "桌面与核心同进程 · 符合 ≤100 MiB".to_string()
                        } else {
                            "桌面与核心同进程 · 超 100 MiB 目标".to_string()
                        }
                    } else {
                        "待采样 · 目标 ≤100 MiB".to_string()
                    },
                ))
                .child(metric_card(
                    theme,
                    IconName::Activity,
                    "Harness 进程树",
                    readings.harness_headline(),
                    readings.harness_subtitle(),
                )),
        )
        // Process tree peak breakdown strip (strictly factual, zero fabricated numbers)
        .child(
            div()
                .rounded(theme.r_shell)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .px(px(12.))
                .py(px(9.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("整树峰值"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .font_features(theme.tabular_nums())
                                .child(if readings.active_harness_processes > 0 {
                                    format!(
                                        "当前 {} · 峰值 {} · {} 进程",
                                        MemoryReadings::format_mib(readings.tree_current_kib),
                                        MemoryReadings::format_mib(readings.tree_peak_kib),
                                        readings.active_harness_processes
                                    )
                                } else {
                                    format!(
                                        "{} · 活跃子进程 {}",
                                        MemoryReadings::format_mib(readings.tree_peak_kib),
                                        readings.active_harness_processes
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id("btn-refresh-memory-sample")
                                .w(px(22.))
                                .h(px(22.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_memory_sample(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::RotateCcw.path())
                                        .size(px(11.))
                                        .text_color(theme.text_faint),
                                ),
                        ),
                ),
        )
        // Idle-process reclaim gate & cold-resume latency card (`M1-08` Codex / `M2-04` Pi / `M3-04` agy)
        .child(render_idle_reclaim_card(
            theme,
            active_harness,
            &reclaim_report,
            readings.active_harness_processes,
            cx,
        ))
        // Live agy background task / subagent / wake-observer keepalive card (`M3-03` / `M3-04` / `V3-13`)
        .when(active_harness == HarnessKind::Agy, |col| {
            col.child(render_agy_background_card(
                theme,
                active_agy_bg,
                agy_background_expanded,
                cx,
            ))
        })
        // Optional close-to-tray background host mode policy card (`M5-04` / `M5-05`)
        .child(render_background_host_mode_card(
            theme,
            store.background_host_mode,
            cx,
        ))
        // Multi-host pairing & shared-workspace summary card (`M6-06`)
        .child(render_multi_host_summary_card(theme, store, cx))
        // Workspace & Harness context card
        .child(
            div()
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
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("会话与工作区"),
                        )
                        .child(
                            div()
                                .px(px(7.))
                                .h(px(20.))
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
                                        .child(harness_label),
                                ),
                        ),
                )
                .child(info_kv_row(
                    theme,
                    if active_remote.is_some() {
                        "共享工作区"
                    } else {
                        "工作区"
                    },
                    ws_name.to_string(),
                    false,
                ))
                .child(info_kv_row(
                    theme,
                    if active_remote.is_some() {
                        "所属主机"
                    } else {
                        "本地路径"
                    },
                    ws_path,
                    true,
                ))
                .child(info_kv_row(
                    theme,
                    if active_remote.is_some() {
                        "规范 URI"
                    } else {
                        "原生会话"
                    },
                    native_session_label,
                    true,
                ))
                .when_some(native_session_file, |card, path| {
                    card.child(info_kv_row(theme, "会话文件", path.to_string(), true))
                })
                .child(info_kv_row(
                    theme,
                    "转录条目",
                    format!("{item_count} 项"),
                    false,
                ))
                .child(info_kv_row(
                    theme,
                    "已确认改动",
                    if changed_files == 0 {
                        "无".to_string()
                    } else {
                        format!("{changed_files} 文件 (+{changed_add} -{changed_del})")
                    },
                    true,
                )),
        )
        // Viewport / DPI & quick visual debug actions
        .child(
            div()
                .rounded(theme.r_shell)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .p(px(10.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_faint)
                                .child("窗口与布局"),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .font_features(theme.tabular_nums())
                                .child(format!(
                                    "{}×{} · {}% · 右栏 {} DIP",
                                    viewport_width.round() as i32,
                                    viewport_height.round() as i32,
                                    dpi_pct,
                                    metrics.right_panel_width.round() as i32
                                )),
                        ),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme.text_faint)
                        .child(format!("窗框策略：{chrome_label}")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("btn-info-toggle-theme")
                                .flex_1()
                                .h(px(30.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_theme(window, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .text_color(theme.text)
                                        .child(format!("切至{}主题", theme.mode.toggle().label())),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-info-reset-width")
                                .flex_1()
                                .h(px(30.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_right_panel_width(window, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .text_color(theme.text)
                                        .child("复位 420 DIP"),
                                ),
                        ),
                ),
        )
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
            render_unified_diff_file(
                theme,
                SharedString::from(format!("right-diff-file-{ix}")),
                file,
                collapsed,
                Some((shell.clone(), file.path.clone())),
                true,
            )
        }))
}

fn render_multi_host_summary_card(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let active_peers = store.paired_peers.iter().filter(|p| !p.revoked).count();
    let total_peers = store.paired_peers.len();
    let enabled_shared = store.shared_workspaces.iter().filter(|w| w.enabled).count();
    let local_id = store
        .local_host_identity
        .as_ref()
        .map(|id| id.host_id.clone())
        .unwrap_or_else(|| "待初始化".to_string());

    div()
        .id("card-multi-host-summary")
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
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::Globe.path())
                                .size(px(13.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("多主机联动（Tailscale / mTLS）"),
                        ),
                )
                .child(
                    div()
                        .px(px(6.))
                        .h(px(18.))
                        .rounded(theme.r_chip)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(10.))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .font_features(theme.tabular_nums())
                                .child(format!("{active_peers}/{total_peers} 主机")),
                        ),
                ),
        )
        .child(info_kv_row(theme, "本机 ID", local_id, true))
        .child(info_kv_row(
            theme,
            "共享白名单",
            format!("{enabled_shared} 个本机工作区已开放"),
            true,
        ))
        .child(
            div()
                .id("btn-right-panel-open-peer-manager")
                .h(px(28.))
                .px(px(10.))
                .rounded(theme.r_control)
                .bg(theme.panel)
                .border_1()
                .border_color(theme.line)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_peer_manager_modal(window, cx);
                }))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("管理配对码、远程主机与共享工作区"),
                ),
        )
}

fn render_background_host_mode_card(
    theme: &GpuiTheme,
    background_host_mode: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (status_dot, status_text_color, status_label) = if background_host_mode {
        (theme.text_muted, theme.text, "托盘常驻中")
    } else {
        (theme.text_faint, theme.text_faint, "常规桌面")
    };
    let policy_summary = if background_host_mode {
        "关闭主窗仅收进 Windows 系统托盘，保持核心运行时、持久 Watch 与控制面继续存活"
    } else {
        "关闭主窗立即执行 CoreHandle::shutdown() 并清空全部子进程树（0 残留）"
    };
    let quit_sig = theme.signal(SignalPriority::Error);

    div()
        .id("card-background-host-mode")
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(if background_host_mode {
            theme.line_strong
        } else {
            theme.line
        })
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
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::ShieldCheck.path())
                                .size(px(13.))
                                .text_color(if background_host_mode {
                                    theme.text
                                } else {
                                    theme.text_faint
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("关窗后台挂机 / 远程被控"),
                        ),
                )
                .child(
                    div()
                        .px(px(7.))
                        .h(px(20.))
                        .rounded(theme.r_chip)
                        .bg(if background_host_mode {
                            theme.active
                        } else {
                            theme.inset
                        })
                        .border_1()
                        .border_color(if background_host_mode {
                            theme.line_strong
                        } else {
                            theme.line
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .w(px(6.))
                                .h(px(6.))
                                .rounded_full()
                                .bg(status_dot),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(status_text_color)
                                .child(status_label),
                        ),
                ),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child(policy_summary),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .id("btn-toggle-background-host-mode")
                        .flex_1()
                        .h(px(30.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(if background_host_mode {
                            theme.active
                        } else {
                            theme.panel
                        })
                        .border_1()
                        .border_color(if background_host_mode {
                            theme.line_strong
                        } else {
                            theme.line
                        })
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_background_host_mode(cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(if background_host_mode {
                                    "关闭后台被控模式"
                                } else {
                                    "开启后台被控模式"
                                }),
                        ),
                )
                .when(background_host_mode, |row| {
                    row.child(
                        div()
                            .id("btn-explicit-quit-workbench")
                            .h(px(30.))
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(quit_sig.border)
                            .hover(|s| s.bg(theme.close_hover_bg()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_explicit_quit(cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(quit_sig.ink)
                                    .child("彻底退出"),
                            ),
                    )
                }),
        )
}

fn render_idle_reclaim_card(
    theme: &GpuiTheme,
    target_harness: HarnessKind,
    report: &ProcessReclaimReport,
    active_harness_processes: usize,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let is_reclaiming = report.phase == ReclaimPhase::Reclaiming;
    let harness_running = match target_harness {
        HarnessKind::Pi | HarnessKind::Agy => {
            report.process_running || report.alive_child_processes > 0
        }
        HarnessKind::Codex => report.process_running || active_harness_processes > 0,
    };
    let (status_sig, status_label) = match report.phase {
        ReclaimPhase::Reclaiming => (theme.signal(SignalPriority::Running), "回收中"),
        ReclaimPhase::Reclaimed => (
            theme.signal(SignalPriority::Success),
            if report.auto_triggered {
                "已自动回收"
            } else {
                "已回收"
            },
        ),
        ReclaimPhase::Blocked => (theme.signal(SignalPriority::Pending), "门禁拦截"),
        ReclaimPhase::Failed => (theme.signal(SignalPriority::Error), "回收异常"),
        ReclaimPhase::Idle => {
            if harness_running {
                (theme.signal(SignalPriority::Running), "运行中")
            } else {
                (theme.signal(SignalPriority::Idle), "未启动")
            }
        }
    };
    let pending_sig = theme.signal(SignalPriority::Pending);
    let summary_text = if !report.message.trim().is_empty() {
        report.message.clone()
    } else if harness_running {
        match target_harness {
            HarnessKind::Pi => format!(
                "Pi 托管 {} 个子进程 · 支持空闲自动回收门禁与手动触发",
                report.alive_child_processes
            ),
            HarnessKind::Agy => format!(
                "agy ACP 托管 {} 个子进程 · 后台任务与原生状态保活门禁已启用",
                report.alive_child_processes
            ),
            HarnessKind::Codex => {
                format!("当前托管 {active_harness_processes} 个子进程，可随时检验安全门禁并手动回收")
            }
        }
    } else {
        match target_harness {
            HarnessKind::Pi => "零常驻 Pi 进程 · 空闲达阈值自动回收，发消息时冷续原会话".to_string(),
            HarnessKind::Agy => {
                "零常驻 agy 进程 · 全部后台结清且原生确认 IDLE 后自动回收，发消息经 session/load 冷续"
                    .to_string()
            }
            HarnessKind::Codex => "零常驻子进程 · 首次发送任务时按需冷启或恢复".to_string(),
        }
    };
    let visible_blockers = report.blockers.iter().take(4).collect::<Vec<_>>();
    let hidden_blocker_count = report.blockers.len().saturating_sub(visible_blockers.len());

    div()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(if report.phase == ReclaimPhase::Blocked {
            pending_sig.border
        } else {
            theme.line
        })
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
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded_full()
                                .bg(status_sig.dot)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(format!("空闲回收 · {}", target_harness.label())),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(18.))
                                .rounded(theme.r_chip)
                                .bg(status_sig.bg)
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(status_sig.ink)
                                        .child(status_label),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("btn-reclaim-idle-process")
                        .h(px(26.))
                        .px(px(9.))
                        .rounded(theme.r_control)
                        .bg(if is_reclaiming {
                            theme.inset
                        } else {
                            theme.panel
                        })
                        .border_1()
                        .border_color(if is_reclaiming {
                            theme.line
                        } else {
                            theme.line_strong
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .when(!is_reclaiming, |btn| {
                            btn.cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reclaim_idle_process(target_harness, cx);
                                }))
                        })
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .text_color(if is_reclaiming {
                                    theme.text_ghost
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if is_reclaiming {
                                    theme.text_ghost
                                } else {
                                    theme.text
                                })
                                .child(if is_reclaiming {
                                    "回收中…"
                                } else {
                                    match target_harness {
                                        HarnessKind::Pi => "手动回收 Pi",
                                        HarnessKind::Agy => "手动回收 agy",
                                        HarnessKind::Codex => "手动回收空闲进程",
                                    }
                                }),
                        ),
                ),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .font_features(theme.tabular_nums())
                .child(summary_text),
        )
        .when(report.queued_prompts > 0, |card| {
            card.child(
                div()
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(theme.r_control)
                    .bg(pending_sig.bg)
                    .border_1()
                    .border_color(pending_sig.border)
                    .text_size(px(theme.typo.caption_size))
                    .text_color(pending_sig.ink)
                    .font_features(theme.tabular_nums())
                    .child(format!(
                        "回收期间已暂存 {} 条消息，旧进程归零后自动恢复并发送",
                        report.queued_prompts
                    )),
            )
        })
        .when(!visible_blockers.is_empty(), |card| {
            card.child(
                div()
                    .p(px(8.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(pending_sig.border)
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(visible_blockers.into_iter().map(|blocker| {
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .child(
                                svg()
                                    .path(IconName::ShieldAlert.path())
                                    .size(px(11.))
                                    .flex_shrink_0()
                                    .text_color(pending_sig.ink),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(px(10.5))
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(format!("{} · {}", blocker.thread_title, blocker.detail)),
                            )
                    }))
                    .when(hidden_blocker_count > 0, |list| {
                        list.child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme.text_faint)
                                .font_features(theme.tabular_nums())
                                .child(format!("另有 {hidden_blocker_count} 项拦截原因")),
                        )
                    }),
            )
        })
        .when_some(report.last_resume_latency_ms, |card, ms| {
            let label = match report.last_resumed_session_id.as_deref() {
                Some(sid) if !sid.is_empty() => format!("{ms} ms ({sid})"),
                _ => format!("{ms} ms"),
            };
            card.child(info_kv_row(theme, "最近冷续恢复", label, true))
        })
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
    let toggle_icon = if expanded {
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
                                .child("agy 后台与保活门禁"),
                        ),
                )
                .child(
                    div()
                        .px(px(6.))
                        .h(px(18.))
                        .rounded(theme.r_chip)
                        .bg(badge_sig.bg)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(10.))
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
        .when(detail_count > 0 && !expanded, |card| {
            card.child(
                div()
                    .id("btn-expand-agy-background-items")
                    .cursor_pointer()
                    .rounded(theme.r_control)
                    .px(px(8.))
                    .py(px(5.))
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .hover(|s| s.bg(theme.hover))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_agy_background_card_expanded(cx);
                    }))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.text)
                            .font_features(theme.tabular_nums())
                            .child(format!("查看 {detail_count} 项运行中详情并跳转工具卡")),
                    )
                    .child(
                        svg()
                            .path(IconName::ChevronRight.path())
                            .size(px(11.))
                            .text_color(theme.text_muted),
                    ),
            )
        })
        .when(expanded, |card| {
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
                                .text_size(px(11.))
                                .text_color(theme.text_faint)
                                .child("当前无运行中的脱离后台任务或 agy 原生子代理"),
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
                                                    .text_size(px(11.5))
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
                                                    .px(px(5.))
                                                    .h(px(16.))
                                                    .rounded(theme.r_chip)
                                                    .bg(run_sig.bg)
                                                    .flex()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(9.5))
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
                                    .text_size(px(10.))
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
                                                    .text_size(px(11.5))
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
                                                    .px(px(5.))
                                                    .h(px(16.))
                                                    .rounded(theme.r_chip)
                                                    .bg(run_sig.bg)
                                                    .flex()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(9.5))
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
                                                .px(px(4.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .text_size(px(9.5))
                                                .text_color(theme.text_muted)
                                                .child(role),
                                        )
                                    })
                                    .child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(px(10.))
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
        .child(info_kv_row(
            theme,
            "保活门禁策略",
            if keepalive {
                "强制保活（禁止回收）".to_string()
            } else if status.is_some() {
                "已放行（空闲达阈值可回收）".to_string()
            } else {
                "按需冷启（零常驻进程）".to_string()
            },
            false,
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

fn metric_card(
    theme: &GpuiTheme,
    icon: IconName,
    title: &'static str,
    value: String,
    subtitle: String,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(0.))
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(12.))
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(title),
                ),
        )
        .child(
            div()
                .text_size(px(19.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .font_features(theme.tabular_nums())
                .child(value),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(subtitle),
        )
}
