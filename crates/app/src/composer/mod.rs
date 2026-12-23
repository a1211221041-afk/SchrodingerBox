//! Shared v4 floating composer and centered new-session editor.
//! All actions operate on the live shell. The tray is a single row of summaries,
//! with the full editing controls in a bounded popover above the editor.

pub mod mention;
pub mod slash;
pub mod usage_bar;

pub use usage_bar::{
    COMPOSER_USAGE_BAR_HEIGHT, ComposerCodexRateLimitsState, ComposerLongSessionState,
    ComposerUsageMetricsState, UsagePopoverKind,
};

// Borderless Textarea still applies Size::default().input_py() on both edges.
const TEXTAREA_VERTICAL_PADDING: f32 = 16.0;
const COMPOSER_TOOLBAR_GAP: f32 = 4.0;

/// Card borders and padding, toolbar, editor insets, gap and session-bottom usage bar (DIP).
pub const COMPOSER_FIXED_CHROME_HEIGHT: f32 = 2.0 * (1.0 + 3.0)
    + 40.0
    + TEXTAREA_VERTICAL_PADDING
    + COMPOSER_TOOLBAR_GAP
    + COMPOSER_USAGE_BAR_HEIGHT;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gpui::{
    ClickEvent, Context, Entity, Focusable as _, Global, Image, InteractiveElement, IntoElement,
    ObjectFit, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    StyledImage as _, Window, div, img, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::layout::{MAIN_CONTENT_COMPOSER_EXTRA, MAIN_CONTENT_DEFAULT_WIDTH};
use workbench_core::model::{
    AgyActiveModeView, AgyModeOption, AgyPlanSnapshot, AgyPlanStepStatus, CODEX_MODE_AUTO,
    DraftAnnotation, FilePathAttachment, HarnessKind, ImageAttachment, ModelOption, ThinkingLevel,
    ThreadReference, TurnMetrics, agy_mode_label, codex_permission_catalog, format_compact_tokens,
    is_codex_full_access_mode, normalize_codex_permission_mode,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Drag payload emitted by left-sidebar thread rows and accepted by the composer dock (`M4-08`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraggedThreadRef(pub ThreadReference);

/// Compact floating drag ghost displayed while dragging a thread (local or remote)
/// into the composer (`M4-08`/`M6-06`).
pub struct ThreadDragPreview {
    reference: ThreadReference,
    host_label: Option<String>,
    theme: GpuiTheme,
}

impl ThreadDragPreview {
    pub fn new(reference: ThreadReference, theme: GpuiTheme) -> Self {
        Self {
            reference,
            host_label: None,
            theme,
        }
    }

    pub fn with_host_label(
        reference: ThreadReference,
        host_label: Option<String>,
        theme: GpuiTheme,
    ) -> Self {
        Self {
            reference,
            host_label,
            theme,
        }
    }
}

impl Render for ThreadDragPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let remote_tag = self
            .reference
            .host_id
            .as_deref()
            .filter(|_| self.reference.is_remote())
            .map(|hid| {
                let raw = self.host_label.as_deref().unwrap_or(hid);
                format!("@{}", crate::sidebar::format_short_host_tag(raw))
            });
        div()
            .px(px(10.))
            .py(px(6.))
            .max_w(px(280.))
            .rounded(theme.r_control)
            .bg(theme.floating)
            .border_1()
            .border_color(theme.line_strong)
            .shadow(theme.sh_floating.clone())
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
                            .child(self.reference.harness.label()),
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
                    .child(self.reference.title.clone()),
            )
    }
}

/// Visual placement of the shared composer card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerPlacement {
    /// Centered hero composer inside the new-thread empty state.
    CenteredEmpty,
    /// Bottom floating dock inside an active thread sheet.
    BottomDock,
}

/// Height (DIP) of the Scheme A Unified Dock top status cap when visible (`WO-104`).
pub const COMPOSER_DOCK_CAP_HEIGHT: f32 = 44.0;

/// Fixed square size (DIP) shared by icon-only Send / Queue / Submitting / Stop primary buttons
/// so stage-5 `V4-11` status transitions never cause horizontal toolbar jitter (`WO-016`).
pub const COMPOSER_PRIMARY_BTN_WIDTH: f32 = 32.0;

/// Maximum width (DIP) of the bottom-toolbar model picker capsule so ultra-long model labels
/// truncate cleanly instead of wrapping the thinking / agy-mode capsules onto a second row (`WO-016`).
pub const COMPOSER_MODEL_CAPSULE_MAX_WIDTH: f32 = 240.0;

/// Leading Harness SVG icon size and icon-to-label gap (DIP) inside the model picker button (`WO-016`).
pub const COMPOSER_MODEL_ICON_SIZE: f32 = 15.0;
pub const COMPOSER_MODEL_ICON_GAP: f32 = 6.0;
/// Extra horizontal width (DIP) reserved for the leading Harness icon + gap in `toolbar_layout`.
pub const COMPOSER_MODEL_ICON_EXTRA_WIDTH: f32 = COMPOSER_MODEL_ICON_SIZE + COMPOSER_MODEL_ICON_GAP;

/// Preferred & maximum widths and scrollable list max-heights (DIP) for composer floating popovers (`WO-016`).
pub const COMPOSER_MODEL_POPOVER_WIDTH: f32 = 380.0;
pub const COMPOSER_MODEL_POPOVER_MAX_WIDTH: f32 = 420.0;
pub const COMPOSER_MODEL_POPOVER_LIST_MAX_HEIGHT: f32 = 320.0;

pub const COMPOSER_AGY_MODE_POPOVER_WIDTH: f32 = 400.0;
pub const COMPOSER_AGY_MODE_POPOVER_MAX_WIDTH: f32 = 420.0;
pub const COMPOSER_AGY_MODE_POPOVER_LIST_MAX_HEIGHT: f32 = 360.0;

pub const COMPOSER_PLUS_POPOVER_WIDTH: f32 = 280.0;
pub const COMPOSER_PLUS_POPOVER_MAX_WIDTH: f32 = 320.0;
pub const COMPOSER_PLUS_POPOVER_LIST_MAX_HEIGHT: f32 = 320.0;

pub const COMPOSER_HARNESS_POPOVER_WIDTH: f32 = 264.0;
pub const COMPOSER_HARNESS_POPOVER_MAX_WIDTH: f32 = 320.0;
pub const COMPOSER_HARNESS_POPOVER_LIST_MAX_HEIGHT: f32 = 300.0;

pub const COMPOSER_THINKING_POPOVER_WIDTH: f32 = 236.0;
pub const COMPOSER_THINKING_POPOVER_MAX_WIDTH: f32 = 280.0;
pub const COMPOSER_THINKING_POPOVER_LIST_MAX_HEIGHT: f32 = 300.0;

/// Hover tooltip strings for the icon-only primary composer action buttons (`WO-016` / `005` D1).
pub const COMPOSER_SEND_TOOLTIP: &str = "发送 (Enter)";
pub const COMPOSER_SUBMITTING_TOOLTIP: &str = "发送中…";
pub const COMPOSER_STOP_TOOLTIP: &str = "停止当前回合";
#[cfg(target_os = "macos")]
pub const COMPOSER_QUEUE_TOOLTIP: &str = "加入排队 (Cmd+Enter)";
#[cfg(not(target_os = "macos"))]
pub const COMPOSER_QUEUE_TOOLTIP: &str = "加入排队 (Ctrl+Enter)";

/// Unified primary action state for the composer dock (`005` / D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ComposerPrimaryAction {
    #[default]
    Send,
    Queue,
    Stop,
    GoPending,
    Submitting,
    Stopping,
    Blocked,
}

/// Pure, side-effect-free composer action & safety projection (`005` / D1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerActions {
    pub primary: ComposerPrimaryAction,
    pub enter_hint: &'static str,
    pub can_send_or_queue: bool,
    pub can_stop: bool,
    pub stop_pending: bool,
    pub blocked_reason: Option<String>,
    pub queued_count: usize,
}

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
pub fn resolve_composer_actions(
    is_archived: bool,
    is_remote: bool,
    remote_disconnected: bool,
    has_draft_images: bool,
    has_stale_annotations: bool,
    has_valid_draft: bool,
    has_only_references: bool,
    is_submitting: bool,
    stop_pending: bool,
    is_local_running: bool,
    is_remote_running: bool,
    is_optimistic_local: bool,
    has_pending_interaction: bool,
    queued_count: usize,
) -> ComposerActions {
    let can_stop_active = !is_archived
        && ((!is_remote && is_local_running && !is_optimistic_local)
            || (is_remote && is_remote_running && !remote_disconnected));

    if is_archived {
        return ComposerActions {
            primary: ComposerPrimaryAction::Blocked,
            enter_hint: "会话已归档",
            can_send_or_queue: false,
            can_stop: false,
            stop_pending: false,
            blocked_reason: Some("已归档会话，取消归档后可继续发送".into()),
            queued_count,
        };
    }
    if is_remote && remote_disconnected {
        return ComposerActions {
            primary: ComposerPrimaryAction::Blocked,
            enter_hint: "远端未连接",
            can_send_or_queue: false,
            can_stop: false,
            stop_pending: false,
            blocked_reason: Some("远端主机已断开，请检查连接".into()),
            queued_count,
        };
    }
    if is_remote && has_draft_images {
        return ComposerActions {
            primary: ComposerPrimaryAction::Blocked,
            enter_hint: "远端暂不支持附图",
            can_send_or_queue: false,
            can_stop: can_stop_active,
            stop_pending: stop_pending && can_stop_active,
            blocked_reason: Some("远端暂不支持发送图片，请先移除图片".into()),
            queued_count,
        };
    }
    if has_stale_annotations {
        return ComposerActions {
            primary: ComposerPrimaryAction::Blocked,
            enter_hint: "批注已过期",
            can_send_or_queue: false,
            can_stop: can_stop_active,
            stop_pending: stop_pending && can_stop_active,
            blocked_reason: Some("草稿含过期批注，请重绑或移除后再发送".into()),
            queued_count,
        };
    }
    if stop_pending && can_stop_active {
        return ComposerActions {
            primary: ComposerPrimaryAction::Stopping,
            enter_hint: "停止中…",
            can_send_or_queue: false,
            can_stop: true,
            stop_pending: true,
            blocked_reason: None,
            queued_count,
        };
    }
    if is_submitting {
        return ComposerActions {
            primary: ComposerPrimaryAction::Submitting,
            enter_hint: "发送中…",
            can_send_or_queue: false,
            can_stop: false,
            stop_pending: false,
            blocked_reason: None,
            queued_count,
        };
    }
    if has_pending_interaction {
        return ComposerActions {
            primary: ComposerPrimaryAction::GoPending,
            enter_hint: "请先处理待交互",
            can_send_or_queue: false,
            can_stop: can_stop_active,
            stop_pending: false,
            blocked_reason: Some("当前有待处理交互，请在待处理面板或问题卡中操作".into()),
            queued_count,
        };
    }
    if can_stop_active {
        return ComposerActions {
            primary: ComposerPrimaryAction::Stop,
            enter_hint: if has_valid_draft {
                "Enter 排队"
            } else if is_remote {
                "远端运行中 · 可输入排队"
            } else {
                "运行中 · 可输入排队"
            },
            can_send_or_queue: has_valid_draft,
            can_stop: true,
            stop_pending: false,
            blocked_reason: has_only_references.then(|| "补充任务内容后可加入排队".into()),
            queued_count,
        };
    }
    if has_only_references {
        return ComposerActions {
            primary: ComposerPrimaryAction::Blocked,
            enter_hint: "补充任务后发送",
            can_send_or_queue: false,
            can_stop: false,
            stop_pending: false,
            blocked_reason: Some("仅含会话引用，请补充具体任务或指令".into()),
            queued_count,
        };
    }
    ComposerActions {
        primary: ComposerPrimaryAction::Send,
        enter_hint: if has_valid_draft {
            "Enter 发送"
        } else {
            "Enter 发送 · Shift+Enter 换行"
        },
        can_send_or_queue: has_valid_draft,
        can_stop: false,
        stop_pending: false,
        blocked_reason: None,
        queued_count,
    }
}

/// Shared height & tray budget for the composer textarea and dock (`005` / D2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ComposerGeometry {
    pub line_h: f32,
    pub max_rows: usize,
    pub tray_budget: f32,
    pub dense: bool,
}

impl ComposerGeometry {
    pub fn min_height(self) -> f32 {
        (2.0 * self.line_h).round()
    }

    pub fn max_height(self) -> f32 {
        (self.max_rows as f32 * self.line_h).round()
    }
}

// Match gpui-base's auto-grow minimum before adding the editor's own padding.
fn textarea_frame_height(text_height: f32, scale: f32) -> f32 {
    (text_height * scale).ceil() / scale + TEXTAREA_VERTICAL_PADDING
}

impl Default for ComposerGeometry {
    fn default() -> Self {
        compute_composer_geometry(804.0, 24.0, COMPOSER_FIXED_CHROME_HEIGHT, 0.0, false)
    }
}

/// Shared per-frame `ComposerGeometry` published by `WorkbenchShell::render` so
/// `TextareaState::set_auto_grow` and `render_composer_card`'s outer min/max height
/// stay 100% locked to the exact same calculation (`005` / D2).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ComposerGeometryState(pub ComposerGeometry);

impl Global for ComposerGeometryState {}

/// Shared per-frame collapsed state for the redesigned composer Annotation Shelf (`WO-120A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ComposerAnnotationShelfState {
    pub collapsed: bool,
}

impl Global for ComposerAnnotationShelfState {}

/// Estimates the vertical height (DIP) currently consumed by the dock shelf (execution plan,
/// queued rows, inline annotations) and composer tray chips so `ComposerGeometry` reserves
/// the real height consistently across both `TextareaState` and outer layout (`005` / D2).
pub fn estimate_composer_tray_height(
    has_execution_plan: bool,
    queued_count: usize,
    annotation_count: usize,
    has_tray_chips: bool,
    is_empty: bool,
) -> f32 {
    let mut h = 0.0_f32;
    if !is_empty {
        if has_execution_plan {
            h += 38.0;
        }
        if queued_count > 0 {
            h += (queued_count.min(3) as f32) * 32.0 + 12.0;
        }
        if annotation_count > 0 {
            h += 36.0;
        }
    }
    if has_tray_chips {
        h += 32.0;
    }
    h
}

pub fn compute_composer_geometry(
    available_h: f32,
    ui_line_h: f32,
    fixed_chrome_h: f32,
    actual_tray_h: f32,
    is_empty: bool,
) -> ComposerGeometry {
    // GPUI rounds each line before Textarea multiplies by the visible row count.
    let line_h = ui_line_h.max(24.0).round();
    let reserve_prose = if is_empty { 0.0 } else { 144.0 };
    let tray_budget = (available_h - reserve_prose - fixed_chrome_h - 2.0 * line_h)
        .clamp(0.0, 112.0);
    let free_for_input = available_h - reserve_prose - fixed_chrome_h - actual_tray_h.min(tray_budget);
    let max_rows = (free_for_input / line_h).floor().clamp(2.0, 6.0) as usize;
    ComposerGeometry {
        line_h,
        max_rows,
        tray_budget,
        dense: available_h < 560.0 || max_rows <= 3,
    }
}

/// Per-render viewport bounds synced from `WorkbenchShell::render` so floating composer popovers
/// clamp both their width and horizontal/vertical extents inside the visible window (`WO-016`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ComposerPopoverViewportState {
    pub main_width: f32,
    pub content_width: f32,
    pub viewport_height: f32,
    pub is_drawer_mode: bool,
}

impl Default for ComposerPopoverViewportState {
    fn default() -> Self {
        Self {
            main_width: 760.0,
            content_width: MAIN_CONTENT_DEFAULT_WIDTH,
            viewport_height: 900.0,
            is_drawer_mode: false,
        }
    }
}

impl Global for ComposerPopoverViewportState {}

/// Estimates the rendered width (DIP) of the composer card host container for popover clamping (`WO-016`).
pub fn estimate_composer_host_width(
    placement: ComposerPlacement,
    viewport: ComposerPopoverViewportState,
) -> f32 {
    let main_w = if viewport.main_width.is_finite() && viewport.main_width > 0.0 {
        viewport.main_width
    } else {
        760.0
    };
    let content_w = if viewport.content_width.is_finite() && viewport.content_width > 0.0 {
        viewport.content_width
    } else {
        MAIN_CONTENT_DEFAULT_WIDTH
    };
    match placement {
        ComposerPlacement::CenteredEmpty => {
            let side_pad = if viewport.is_drawer_mode { 14.0 } else { 28.0 };
            let max_w = content_w.max(240.0);
            (main_w - side_pad * 2.0).clamp(240.0, max_w)
        }
        ComposerPlacement::BottomDock => {
            let max_w = (content_w + MAIN_CONTENT_COMPOSER_EXTRA).max(240.0);
            (main_w - 24.0).clamp(240.0, max_w)
        }
    }
}

/// Clamps a floating composer popover's `(left_px, width_px)` so it stays cleanly inside the
/// composer card host even when widened for 15px typography or rendered on narrow panes (`WO-016`).
pub fn clamp_composer_popover_horizontal(
    preferred_left: f32,
    preferred_width: f32,
    max_width: f32,
    host_width: f32,
) -> (f32, f32) {
    let safe_host = if host_width.is_finite() && host_width > 0.0 {
        host_width
    } else {
        760.0
    };
    let clamped_width = preferred_width.min(max_width).min(safe_host).max(200.0);
    let max_left = (safe_host - clamped_width).max(0.0);
    let clamped_left = preferred_left.clamp(0.0, max_left);
    (clamped_left, clamped_width)
}

/// Clamps a composer popover's scrollable list `max_h` so long lists stay inside the viewport
/// height without shooting past the top window edge (`WO-016`).
pub fn clamp_composer_popover_list_max_height(
    preferred_max_h: f32,
    viewport_height: f32,
    placement: ComposerPlacement,
) -> f32 {
    let vh = if viewport_height.is_finite() && viewport_height > 0.0 {
        viewport_height
    } else {
        900.0
    };
    let available = match placement {
        ComposerPlacement::CenteredEmpty => (vh * 0.45 - 64.0).max(160.0),
        ComposerPlacement::BottomDock => (vh - 240.0).max(180.0),
    };
    preferred_max_h.min(available)
}

/// Which floating picker menu is currently open above the composer dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerPopupMenu {
    Plus,
    More,
    Tray,
    Harness,
    Model,
    Thinking,
    AgyMode,
    Usage(UsagePopoverKind),
}

/// Default composer placeholder when idle with no queued messages.
pub const COMPOSER_PLACEHOLDER_DEFAULT: &str = "输入任务或指令…";
/// Composer placeholder while the active thread is running with an empty queue (`WO-014`).
pub const COMPOSER_PLACEHOLDER_RUNNING: &str = "任务运行中，Enter 加入排队…";
/// Composer placeholder when the active thread has one or more queued messages (`WO-014` / `WO-104`).
#[cfg(target_os = "macos")]
pub const COMPOSER_PLACEHOLDER_QUEUED: &str = "Cmd+Enter 继续排队，点击顶盖管理队列";
/// Composer placeholder when the active thread has one or more queued messages (`WO-014` / `WO-104`).
#[cfg(not(target_os = "macos"))]
pub const COMPOSER_PLACEHOLDER_QUEUED: &str = "Ctrl+Enter 继续排队，点击顶盖管理队列";

/// Computes the dynamic composer placeholder reflecting running & queued state (`WO-014`).
pub const fn build_composer_placeholder(is_running: bool, queued_count: usize) -> &'static str {
    if queued_count > 0 {
        COMPOSER_PLACEHOLDER_QUEUED
    } else if is_running {
        COMPOSER_PLACEHOLDER_RUNNING
    } else {
        COMPOSER_PLACEHOLDER_DEFAULT
    }
}

/// Compact per-row render view for one queued message displayed above the bottom composer dock
/// (`WO-014`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessagePreview {
    pub id: u64,
    pub summary: String,
    pub image_count: usize,
    pub reference_count: usize,
    pub annotation_count: usize,
}

/// Compact execution-plan snapshot projected into the collapsible shelf directly above the
/// bottom composer dock (`WO-050` AC-3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerExecutionPlanState {
    pub thread_id: String,
    pub plan: AgyPlanSnapshot,
}

/// UI-local expansion state for the collapsible execution plan bar above the main composer
/// (`WO-050` AC-3). Defaults to collapsed per thread.
#[derive(Debug, Clone, Default)]
pub struct ComposerPlanExpansionState {
    pub expanded_threads: BTreeSet<String>,
}

impl Global for ComposerPlanExpansionState {}

/// UI-local collapse state for the Scheme A embedded queue drawer (`WO-104`).
/// Defaults to expanded so newly queued messages are immediately visible; users can fold/unfold
/// the drawer per thread via the top-cap queue toggle button.
#[derive(Debug, Clone, Default)]
pub struct ComposerQueueDrawerState {
    pub collapsed_threads: BTreeSet<String>,
}

impl Global for ComposerQueueDrawerState {}

impl ComposerQueueDrawerState {
    pub fn is_expanded(&self, thread_id: &str) -> bool {
        !self.collapsed_threads.contains(thread_id)
    }

    pub fn toggle(&mut self, thread_id: &str) -> bool {
        if self.collapsed_threads.remove(thread_id) {
            true
        } else {
            self.collapsed_threads.insert(thread_id.to_string());
            false
        }
    }
}

/// Per-render active-turn status snapshot projected into the Scheme A Unified Dock top cap
/// (`WO-104`), replacing the external floating running row in `thread/mod.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerDockStatusState {
    pub thread_id: String,
    pub active: bool,
    pub elapsed_secs: u64,
    pub waiting_user: bool,
    pub has_active_tools: bool,
    pub footer_key: String,
    pub pending_summary: Option<String>,
}

impl Global for ComposerDockStatusState {}

/// Visual mode of the Scheme A Unified Dock top cap (`WO-104`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockCapKind {
    Hidden,
    WaitingUser,
    Running,
    QueuedIdle,
}

/// Pure, GPUI-free projection of the Scheme A Unified Dock top cap (`WO-104`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockCapPresentation {
    pub kind: DockCapKind,
    pub status_text: String,
    pub pending_summary: Option<String>,
    pub queued_count: usize,
    pub show_go_pending: bool,
    pub show_queue_toggle: bool,
    pub show_enter_queue_hint: bool,
}

/// Projects active-turn running/waiting status and queue count into the Scheme A Unified Dock
/// top cap while preserving `WO-095`'s `Running` / `Thinking` / `WaitingUser` humor routing and
/// standard-copy fallback.
pub fn build_dock_cap_presentation(
    placement: ComposerPlacement,
    status: &ComposerDockStatusState,
    queued_count: usize,
    has_pending_action: bool,
    humorous_process_copy: bool,
) -> DockCapPresentation {
    if placement == ComposerPlacement::CenteredEmpty {
        return DockCapPresentation {
            kind: DockCapKind::Hidden,
            status_text: String::new(),
            pending_summary: None,
            queued_count: 0,
            show_go_pending: false,
            show_queue_toggle: false,
            show_enter_queue_hint: false,
        };
    }

    if status.waiting_user || has_pending_action {
        let elapsed = crate::thread::format_running_footer_elapsed(status.elapsed_secs);
        let status_text = if humorous_process_copy {
            let key = if status.footer_key.is_empty() {
                "running-footer:dock:waiting"
            } else {
                status.footer_key.as_str()
            };
            crate::cards::format_running_footer_humor(key, true, status.has_active_tools, &elapsed)
        } else {
            format!("等待确认 · {elapsed}")
        };
        return DockCapPresentation {
            kind: DockCapKind::WaitingUser,
            status_text,
            pending_summary: status.pending_summary.clone(),
            queued_count,
            show_go_pending: has_pending_action,
            show_queue_toggle: queued_count > 0,
            show_enter_queue_hint: false,
        };
    }

    if status.active {
        let elapsed = crate::thread::format_running_footer_elapsed(status.elapsed_secs);
        let status_text = if humorous_process_copy {
            let key = if status.footer_key.is_empty() {
                "running-footer:dock:running"
            } else {
                status.footer_key.as_str()
            };
            crate::cards::format_running_footer_humor(key, false, status.has_active_tools, &elapsed)
        } else {
            crate::thread::format_running_footer_text(status.elapsed_secs)
        };
        return DockCapPresentation {
            kind: DockCapKind::Running,
            status_text,
            pending_summary: None,
            queued_count,
            show_go_pending: false,
            show_queue_toggle: queued_count > 0,
            show_enter_queue_hint: queued_count == 0,
        };
    }

    if queued_count > 0 {
        return DockCapPresentation {
            kind: DockCapKind::QueuedIdle,
            status_text: "队列待发送".to_string(),
            pending_summary: None,
            queued_count,
            show_go_pending: false,
            show_queue_toggle: true,
            show_enter_queue_hint: false,
        };
    }

    DockCapPresentation {
        kind: DockCapKind::Hidden,
        status_text: String::new(),
        pending_summary: None,
        queued_count: 0,
        show_go_pending: false,
        show_queue_toggle: false,
        show_enter_queue_hint: false,
    }
}

/// Per-render GPUI global snapshot of the active thread's queued messages (`WO-014`).
///
/// Populated in `WorkbenchShell::render` before rendering `render_thread_sheet` so
/// `render_composer_card` can render the docked queue tray without altering `ComposerCardProps`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerQueuedMessagesState {
    pub is_running: bool,
    pub items: Vec<QueuedMessagePreview>,
    pub stale: Vec<String>,
    pub target: String,
    pub permission: Option<String>,
    pub execution_plan: Option<ComposerExecutionPlanState>,
    pub actions: ComposerActions,
}

impl Global for ComposerQueuedMessagesState {}

/// Formats a single-line summary preview for a queued message row (`WO-014`).
pub fn format_queued_message_preview(
    text: &str,
    confirmed_slash: Option<&slash::ConfirmedSlashCommand>,
    image_count: usize,
    reference_count: usize,
    annotation_count: usize,
) -> String {
    let single_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut combined = match confirmed_slash {
        Some(cmd) if single_line.is_empty() => cmd.display_command(),
        Some(cmd) => format!("{} {}", cmd.display_command(), single_line),
        None => single_line,
    };
    if combined.is_empty() {
        let mut parts = Vec::new();
        if image_count > 0 {
            parts.push(format!("{image_count} 张图片"));
        }
        if annotation_count > 0 {
            parts.push(format!("{annotation_count} 条批注"));
        }
        if reference_count > 0 {
            parts.push(format!("{reference_count} 个引用"));
        }
        combined = if parts.is_empty() {
            "排队消息".to_string()
        } else {
            parts.join(" · ")
        };
    }
    combined
}

/// Render-frame snapshot indicating whether the active harness is currently syncing models (`WO-001`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ComposerModelSyncState {
    pub syncing_harness: Option<HarnessKind>,
}

impl Global for ComposerModelSyncState {}

/// Render-frame snapshot of the active local permission / execution mode state (`V3-09`, `WO-091`).
///
/// Populated synchronously in `WorkbenchShell::render` before rendering the thread sheet and read
/// by [`render_composer_card`]. Visible for local `Agy` and `Codex` sessions; strictly hidden
/// (`visible = false`) for `Pi` and remote threads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerAgyModeState {
    pub visible: bool,
    pub harness: HarnessKind,
    pub current_mode_id: String,
    pub is_confirmed: bool,
    pub allow_auto: bool,
    pub pending_mode_id: Option<String>,
    pub available_modes: Vec<AgyModeOption>,
}

impl Global for ComposerAgyModeState {}

impl ComposerAgyModeState {
    pub fn from_view(
        harness: HarnessKind,
        view: Option<AgyActiveModeView>,
        pending_mode_id: Option<String>,
    ) -> Self {
        match view {
            Some(v) => Self {
                visible: true,
                harness,
                current_mode_id: v.mode_id,
                is_confirmed: v.is_confirmed,
                allow_auto: v.allow_auto,
                pending_mode_id,
                available_modes: v.available_modes,
            },
            None => Self {
                harness,
                ..Self::default()
            },
        }
    }

    /// Returns the human-readable label for the capsule button.
    pub fn current_label(&self) -> &str {
        if self.harness == HarnessKind::Codex && self.current_mode_id.trim().is_empty() {
            return "默认";
        }
        self.available_modes
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(&self.current_mode_id))
            .map(AgyModeOption::display_label)
            .unwrap_or_else(|| agy_mode_label(&self.current_mode_id))
    }
}

/// Parameters for rendering the unified composer card.
pub struct ComposerCardProps<'a> {
    pub placement: ComposerPlacement,
    pub textarea: &'a Entity<TextareaState>,
    pub can_send: bool,
    pub is_running: bool,
    pub is_submitting: bool,
    pub is_composing: bool,
    pub workspace_name: &'a str,
    pub active_harness: HarnessKind,
    pub is_remote: bool,
    pub selected_model: Option<&'a ModelOption>,
    pub available_models: &'a [ModelOption],
    pub thinking_level: ThinkingLevel,
    pub available_thinking_levels: &'a [ThinkingLevel],
    pub open_menu: Option<ComposerPopupMenu>,
    pub references: &'a [ThreadReference],
    pub annotations: &'a [DraftAnnotation],
    pub images: &'a [ImageAttachment],
    pub files: &'a [FilePathAttachment],
    pub image_thumbnails: &'a BTreeMap<String, Arc<Image>>,
    pub paired_peers: &'a [workbench_core::peer::PairedPeerRecord],
    pub turn_metrics: &'a TurnMetrics,
    pub status_left: String,
    pub status_right: String,
}

/// Builds the truthful left & right strings for the `11 DIP` composer bottom status row.
///
/// Missing metrics (`None`) are strictly omitted rather than fabricated.
pub fn format_composer_status_strip(
    turn_metrics: &TurnMetrics,
    state_label: Option<&str>,
    remote_host_name: Option<&str>,
    is_empty_state: bool,
) -> (String, String) {
    let mut left_parts = Vec::new();
    if is_empty_state {
        left_parts.push("新会话草稿".to_string());
    } else if let Some(label) = state_label {
        left_parts.push(label.to_string());
    }
    if let Some(elapsed) = turn_metrics.format_elapsed() {
        left_parts.push(format!("运行 {elapsed}"));
    }
    if let Some(context) = turn_metrics.format_context_usage() {
        left_parts.push(context);
    }

    let left = if left_parts.is_empty() {
        "就绪".to_string()
    } else {
        left_parts.join(" · ")
    };

    let right = match remote_host_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(host) => format!("@{host}"),
        None => "本机".to_string(),
    };

    (left, right)
}

// Horizontal insets (15px padding * 2 + 1px border * 2) and standard gaps inside the toolbar row.
const TOOLBAR_CARD_INSETS: f32 = 32.0;
const TOOLBAR_GAP: f32 = 4.0;
const TOOLBAR_COMPACT_CONFIG_WIDTH: f32 = 62.0;
const TOOLBAR_MODEL_MIN_WIDTH: f32 = 80.0 + COMPOSER_MODEL_ICON_EXTRA_WIDTH;
const TOOLBAR_HINT_MIN_HOST_WIDTH: f32 = 420.0;
const TOOLBAR_HINT_SAFETY_MARGIN: f32 = 12.0;

/// Computes the fixed horizontal width (DIP) consumed by the composer card insets, left `+` button,
/// right `⋯` button, active primary/queue/go-pending buttons, and all outer flex gaps between them
/// (excluding any optional enter-hint slot).
fn toolbar_fixed_chrome(
    show_queue_btn: bool,
    show_go_pending: bool,
    show_primary_btn: bool,
    go_pending_width: f32,
) -> f32 {
    // Card insets + left `+` (32 + gap) + right `⋯` (gap + 32).
    let mut fixed =
        TOOLBAR_CARD_INSETS + 2.0 * (COMPOSER_PRIMARY_BTN_WIDTH + TOOLBAR_GAP);
    if show_queue_btn {
        // Queue button has an extra `mr(px(4.))` in addition to the parent `gap(px(4.))`.
        fixed += COMPOSER_PRIMARY_BTN_WIDTH + 4.0 + TOOLBAR_GAP;
    }
    if show_go_pending {
        fixed += go_pending_width + TOOLBAR_GAP;
    }
    if show_primary_btn {
        fixed += COMPOSER_PRIMARY_BTN_WIDTH + TOOLBAR_GAP;
    }
    fixed
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ToolbarLayout {
    harness: f32,
    model: f32,
    thinking: f32,
    compact_config: bool,
    mode: f32,
    enter_hint: f32,
}

impl ToolbarLayout {
    fn middle_used_width(&self) -> f32 {
        let mut width = 0.0_f32;
        let mut count = 0usize;
        for item in [
            self.harness,
            self.model,
            self.thinking,
            if self.compact_config {
                TOOLBAR_COMPACT_CONFIG_WIDTH
            } else {
                0.0
            },
            self.mode,
        ] {
            if item > 0.0 {
                width += item;
                count += 1;
            }
        }
        if count > 1 {
            width += (count - 1) as f32 * TOOLBAR_GAP;
        }
        width
    }

    fn used_width(&self, fixed_chrome: f32) -> f32 {
        let hint = if self.enter_hint > 0.0 {
            self.enter_hint + TOOLBAR_GAP
        } else {
            0.0
        };
        fixed_chrome + self.middle_used_width() + hint
    }
}

#[allow(clippy::too_many_arguments)]
fn toolbar_layout(
    host: f32,
    fixed_chrome: f32,
    harness: f32,
    model: f32,
    thinking: f32,
    mode: f32,
    enter_hint: f32,
) -> ToolbarLayout {
    let can_try_hint = enter_hint > 0.0 && host >= TOOLBAR_HINT_MIN_HOST_WIDTH;
    let mut layout = ToolbarLayout {
        harness,
        model,
        thinking,
        compact_config: false,
        mode,
        enter_hint: if can_try_hint { enter_hint } else { 0.0 },
    };

    // 1. Always hide purely decorative status/shortcut hints first so they never squeeze or cover
    //    interactive controls (especially the permission / agy-mode button).
    if layout.enter_hint > 0.0
        && layout.used_width(fixed_chrome) + TOOLBAR_HINT_SAFETY_MARGIN > host
    {
        layout.enter_hint = 0.0;
    }

    // 2. Shrink model capsule down to its compact minimum (preserving icon + readable label)
    //    before dropping thinking.
    if layout.used_width(fixed_chrome) > host && layout.model > 0.0 {
        let excess = layout.used_width(fixed_chrome) - host;
        layout.model = (layout.model - excess).max(model.min(TOOLBAR_MODEL_MIN_WIDTH));
    }

    // 3. Collapse thinking into the `⋯` overflow menu; reclaim freed width for model if helpful.
    if layout.used_width(fixed_chrome) > host && layout.thinking > 0.0 {
        layout.thinking = 0.0;
        if layout.model > 0.0 && layout.model < model {
            let spare = (host - layout.used_width(fixed_chrome)).max(0.0);
            layout.model = (layout.model + spare).min(model);
        }
    }

    // 4. Collapse model into `⋯` as well, and only show the compact `配置 ▾` trigger when it fits.
    if layout.used_width(fixed_chrome) > host && layout.model > 0.0 {
        layout.model = 0.0;
    }
    if layout.model == 0.0 && layout.thinking == 0.0 && (model > 0.0 || thinking > 0.0) {
        layout.compact_config = true;
        if layout.used_width(fixed_chrome) > host {
            layout.compact_config = false;
        }
    }

    // 5. Extreme-narrow fallback: keep harness & mode strictly within available space,
    //    prioritizing the mode / permission control.
    if layout.used_width(fixed_chrome) > host {
        let available = (host - fixed_chrome).max(0.0);
        match (layout.harness > 0.0, layout.mode > 0.0) {
            (true, true) => {
                let usable = (available - TOOLBAR_GAP).max(0.0);
                let target_mode = mode.min(usable * 0.6);
                let target_harness = harness.min((usable - target_mode).max(0.0));
                let leftover = (usable - target_mode - target_harness).max(0.0);
                layout.mode = (target_mode + leftover).min(mode);
                layout.harness = target_harness;
            }
            (true, false) => {
                layout.harness = harness.min(available);
            }
            (false, true) => {
                layout.mode = mode.min(available);
            }
            (false, false) => {}
        }
    }

    layout
}

fn measure_text_width(
    theme: &GpuiTheme,
    window: &Window,
    label: &str,
    font_size: gpui::Pixels,
    weight: gpui::FontWeight,
) -> f32 {
    let label = label.replace(['\r', '\n'], " ");
    let mut run = window.text_style().to_run(label.len());
    run.font = theme.fonts.ui_font.clone();
    run.font.weight = weight;
    let shaped = window
        .text_system()
        .shape_line(label.into(), font_size, &[run], None);
    f32::from(shaped.width).ceil()
}

fn measure_control(theme: &GpuiTheme, window: &Window, label: &str, cap: f32) -> f32 {
    (measure_text_width(
        theme,
        window,
        label,
        px(theme.typo.caption_size),
        gpui::FontWeight::NORMAL,
    ) + 16.0)
        .min(cap)
}

fn model_control_width_from_text_width(text_width: f32, cap: f32) -> f32 {
    (text_width + 16.0 + COMPOSER_MODEL_ICON_EXTRA_WIDTH).min(cap)
}

fn measure_model_control(theme: &GpuiTheme, window: &Window, label: &str, cap: f32) -> f32 {
    model_control_width_from_text_width(
        measure_text_width(
            theme,
            window,
            label,
            px(theme.typo.caption_size),
            gpui::FontWeight::NORMAL,
        ),
        cap,
    )
}

fn measure_permission_control(theme: &GpuiTheme, window: &Window, label: &str, cap: f32) -> f32 {
    // Leading shield icon (14) + gap (5) + text + chevron gap (4) + chevron (12) + horizontal padding (18).
    (measure_text_width(
        theme,
        window,
        label,
        px(theme.typo.caption_size),
        gpui::FontWeight::MEDIUM,
    ) + 53.0)
        .min(cap)
}

fn permission_chip_colors(
    theme: &GpuiTheme,
    mode_id: &str,
    open: bool,
) -> (gpui::Hsla, gpui::Hsla, gpui::Hsla, IconName) {
    let normalized = mode_id.trim().to_ascii_lowercase();
    if normalized == "accept-edits" || normalized == "acceptedits" {
        let bg = theme
            .signal_running
            .opacity(if open { 0.18 } else { 0.12 });
        let border = theme
            .signal_running
            .opacity(if open { 0.55 } else { 0.34 });
        return (bg, border, theme.signal_running_ink, IconName::ShieldCheck);
    }
    let (bg, border, fg) = theme.agy_mode_badge_colors(mode_id, open);
    let icon = if AgyModeOption::is_dangerously_skip_permissions_mode_id(&normalized)
        || is_codex_full_access_mode(&normalized)
        || normalized == "auto"
        || normalize_codex_permission_mode(&normalized).as_deref() == Some(CODEX_MODE_AUTO)
    {
        IconName::ShieldAlert
    } else {
        IconName::ShieldCheck
    };
    (bg, border, fg, icon)
}

#[allow(clippy::too_many_arguments)]
fn render_permission_mode_chip(
    theme: &GpuiTheme,
    id: &'static str,
    mode_id: &str,
    label: &str,
    full_tooltip: String,
    width: f32,
    interactive: bool,
    open: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let (bg, border, fg, icon) = permission_chip_colors(theme, mode_id, open);
    let show_chevron = interactive && width >= 96.0;
    div()
        .id(id)
        .h(px(32.))
        .w(px(width))
        .px(px(9.))
        .flex_shrink_0()
        .overflow_hidden()
        .rounded(px(8.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .justify_center()
        .gap(px(5.))
        .tooltip(move |window, cx| Tooltip::new(full_tooltip.clone()).build(window, cx))
        .when(interactive, |el| {
            el.cursor_pointer()
                .hover(|s| s.opacity(0.92))
                .active(|s| s.bg(theme.active))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_composer_menu(ComposerPopupMenu::AgyMode, cx);
                }))
        })
        .child(
            svg()
                .path(icon.path())
                .size(px(14.))
                .flex_shrink_0()
                .text_color(fg),
        )
        .child(
            div()
                .min_w(px(0.))
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(fg)
                .truncate()
                .child(label.to_string()),
        )
        .when(show_chevron, |el| {
            el.child(
                svg()
                    .path(IconName::ChevronDown.path())
                    .size(px(12.))
                    .flex_shrink_0()
                    .text_color(fg.opacity(0.75)),
            )
        })
}

fn menu_button(
    theme: &GpuiTheme,
    id: &'static str,
    label: &str,
    width: f32,
    menu: ComposerPopupMenu,
    active: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let tip = match menu {
        ComposerPopupMenu::Plus => "插入上下文与指令".to_string(),
        ComposerPopupMenu::More => "更多".to_string(),
        ComposerPopupMenu::Usage(UsagePopoverKind::Quota) => "查看账户额度".to_string(),
        ComposerPopupMenu::Usage(UsagePopoverKind::Context) => {
            "查看上下文与会话明细".to_string()
        }
        ComposerPopupMenu::Usage(UsagePopoverKind::LongSessionHelp) => {
            "了解超长会话自动保养原理".to_string()
        }
        _ => label.to_string(),
    };
    div()
        .id(id)
        .h(px(32.))
        .w(px(width))
        .flex_shrink_0()
        .overflow_hidden()
        .rounded(theme.r_control)
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .when(active, |el| el.bg(theme.active))
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_composer_menu(menu, cx)))
        .child(
            div()
                .min_w(px(0.))
                .px(px(6.))
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(label.to_string()),
        )
}

fn model_menu_button(
    theme: &GpuiTheme,
    id: &'static str,
    harness_icon: crate::sidebar::SidebarHarnessIcon,
    label: &str,
    width: f32,
    active: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let tip = format!("{} · {}", harness_icon.label(), label);
    div()
        .id(id)
        .h(px(30.))
        .w(px(width))
        .px(px(6.))
        .flex_shrink_0()
        .overflow_hidden()
        .rounded(theme.r_control)
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(COMPOSER_MODEL_ICON_GAP))
        .when(active, |el| el.bg(theme.active))
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_click(cx.listener(|this, _, _, cx| {
            this.toggle_composer_menu(ComposerPopupMenu::Model, cx)
        }))
        .child(crate::sidebar::render_harness_icon(
            theme,
            harness_icon,
            COMPOSER_MODEL_ICON_SIZE,
        ))
        .child(
            div()
                .min_w(px(0.))
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(label.to_string()),
        )
}

fn render_dock_top_cap(
    theme: &GpuiTheme,
    cap: &DockCapPresentation,
    thread_id: String,
    queue_drawer_expanded: bool,
    show_go_pending: bool,
    host_width: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (cap_bg, dot_color, text_color) = match cap.kind {
        DockCapKind::WaitingUser => (
            theme.signal_pending.opacity(0.12),
            theme.signal_pending,
            theme.text,
        ),
        DockCapKind::Running => (
            theme.signal_running.opacity(0.10),
            theme.signal_running,
            theme.text,
        ),
        DockCapKind::QueuedIdle | DockCapKind::Hidden => (
            theme.inset.opacity(0.60),
            theme.text_faint,
            theme.text_muted,
        ),
    };
    let show_pending_pill = cap.kind == DockCapKind::WaitingUser && host_width >= 500.0;
    let show_enter_hint = cap.show_enter_queue_hint && host_width >= 480.0;
    let pending_summary = show_pending_pill
        .then_some(cap.pending_summary.clone())
        .flatten();
    let queued_count = cap.queued_count;
    let status_text = cap.status_text.clone();

    div()
        .id("composer-dock-top-cap")
        .w_full()
        .h(px(COMPOSER_DOCK_CAP_HEIGHT))
        .flex_shrink_0()
        .px(px(14.))
        .bg(cap_bg)
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .w(px(8.))
                        .h(px(8.))
                        .rounded_full()
                        .bg(dot_color)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .font_features(theme.tabular_nums())
                        .text_size(theme.fonts.ui_sm())
                        .text_color(text_color)
                        .child(status_text),
                )
                .when_some(pending_summary, |row, cmd| {
                    let tip = cmd.clone();
                    row.child(
                        div()
                            .id("composer-dock-cap-pending-summary")
                            .max_w(px(260.))
                            .min_w(px(0.))
                            .px(px(8.))
                            .py(px(1.))
                            .rounded(px(6.))
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .font(theme.fonts.mono_font.clone())
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .truncate()
                            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                            .child(cmd),
                    )
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .when(show_enter_hint, |bar| {
                    bar.child(
                        div()
                            .id("composer-dock-cap-enter-hint")
                            .flex_shrink_0()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_faint)
                            .whitespace_nowrap()
                            .child("Enter 加入排队"),
                    )
                })
                .when(cap.show_queue_toggle, |bar| {
                    let toggle_tid = thread_id.clone();
                    bar.child(
                        div()
                            .id("btn-composer-queue-drawer-toggle")
                            .h(px(28.))
                            .px(px(9.))
                            .flex_shrink_0()
                            .rounded(theme.r_control)
                            .border_1()
                            .border_color(theme.line)
                            .when(queue_drawer_expanded, |el| el.bg(theme.active))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .tooltip(|window, cx| {
                                Tooltip::new("展开 / 收起排队抽屉").build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_composer_queue_drawer(toggle_tid.clone(), cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .child(
                                svg()
                                    .path(IconName::List.path())
                                    .size(px(14.))
                                    .flex_shrink_0()
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text)
                                    .whitespace_nowrap()
                                    .child(format!("排队 {queued_count}")),
                            )
                            .child(
                                svg()
                                    .path(if queue_drawer_expanded {
                                        IconName::ChevronUp.path()
                                    } else {
                                        IconName::ChevronDown.path()
                                    })
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(theme.text_muted),
                            ),
                    )
                })
                .when(show_go_pending, |bar| {
                    bar.child(
                        div()
                            .id("btn-composer-go-pending")
                            .h(px(28.))
                            .px(px(10.))
                            .flex_shrink_0()
                            .rounded(theme.r_control)
                            .bg(theme.caution)
                            .text_color(theme.brand_fg)
                            .text_size(theme.fonts.caption())
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.92))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_pending_list(window, cx);
                            }))
                            .child("去处理"),
                    )
                }),
        )
}

fn tray_labels(
    props: &ComposerCardProps<'_>,
    queue: &ComposerQueuedMessagesState,
    slash: Option<&slash::ConfirmedSlashCommand>,
) -> Vec<String> {
    let mut labels = Vec::new();
    if !queue.stale.is_empty() {
        labels.push(format!("已过期 · {} 条批注，发送已拦截", queue.stale.len()));
    }
    if let Some(cmd) = slash {
        labels.push(cmd.display_command());
    }
    if let Some(image) = props.images.first() {
        labels.push(if props.images.len() == 1 {
            image.display_name().to_string()
        } else {
            format!("附件 {}", props.images.len())
        });
    }
    if let Some(reference) = props.references.first() {
        labels.push(if props.references.len() == 1 {
            format!("@{}", format_reference_chip_title(&reference.title))
        } else {
            format!("引用 {}", props.references.len())
        });
    }
    labels
}

pub fn render_composer_card(
    theme: &GpuiTheme,
    props: ComposerCardProps<'_>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let is_focused = props.textarea.read(cx).focus_handle(cx).is_focused(window);
    let border_color = if is_focused {
        theme.line_strong
    } else {
        theme.line
    };
    let queue_state = cx
        .try_global::<ComposerQueuedMessagesState>()
        .cloned()
        .unwrap_or_default();
    let actions = &queue_state.actions;
    let show_stop = actions.can_stop && props.placement == ComposerPlacement::BottomDock;
    let send_enabled = props.can_send && !props.is_composing && !props.is_submitting;
    let send_enabled = send_enabled && actions.can_send_or_queue;
    let show_queue_btn = show_stop && send_enabled;
    let show_go_pending = actions.primary == ComposerPrimaryAction::GoPending;
    let send_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-send-empty",
        ComposerPlacement::BottomDock => "btn-composer-send-dock",
    };
    let model_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-model-empty",
        ComposerPlacement::BottomDock => "btn-composer-model-dock",
    };
    let thinking_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-thinking-empty",
        ComposerPlacement::BottomDock => "btn-composer-thinking-dock",
    };
    let agy_mode_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-agy-mode-empty",
        ComposerPlacement::BottomDock => "btn-composer-agy-mode-dock",
    };
    let agy_mode_state = cx
        .try_global::<ComposerAgyModeState>()
        .cloned()
        .filter(|st| st.visible && st.harness == props.active_harness);
    let is_empty_placement = props.placement == ComposerPlacement::CenteredEmpty;
    let plus_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-plus-empty",
        ComposerPlacement::BottomDock => "btn-composer-plus-dock",
    };
    let harness_btn_id = "btn-composer-harness-empty";
    let slash_overlay = cx
        .try_global::<slash::SlashMenuOverlayState>()
        .cloned()
        .unwrap_or_default();
    let mention_overlay = cx
        .try_global::<mention::MentionMenuOverlayState>()
        .cloned()
        .unwrap_or_default();
    let confirmed_slash = cx
        .try_global::<slash::ConfirmedSlashCommandState>()
        .and_then(|st| st.active.clone());
    let mention_open = mention_overlay.open && props.open_menu.is_none();
    let slash_open = slash_overlay.open && !mention_open && props.open_menu.is_none();
    let model_label = props
        .selected_model
        .map(|m| m.label.as_str())
        .unwrap_or_else(|| props.active_harness.label());
    let model_harness_icon = crate::sidebar::SidebarHarnessIcon::from_harness_and_model(
        props.active_harness,
        props.selected_model.map(|m| m.id.as_str()),
    );
    let plus_open = props.open_menu == Some(ComposerPopupMenu::Plus);
    let harness_open = is_empty_placement && props.open_menu == Some(ComposerPopupMenu::Harness);
    let model_open = props.open_menu == Some(ComposerPopupMenu::Model);
    let thinking_open = props.open_menu == Some(ComposerPopupMenu::Thinking);
    let agy_mode_open =
        agy_mode_state.is_some() && props.open_menu == Some(ComposerPopupMenu::AgyMode);
    let usage_metrics_state = cx
        .try_global::<ComposerUsageMetricsState>()
        .cloned()
        .unwrap_or_else(|| ComposerUsageMetricsState {
            harness: props.active_harness,
            model_id: props.selected_model.map(|m| m.id.clone()),
            is_remote: props.is_remote,
            turn_metrics: props.turn_metrics.clone(),
            ..Default::default()
        });
    let codex_rate_limits = cx
        .try_global::<ComposerCodexRateLimitsState>()
        .and_then(|st| st.snapshot.clone());
    let long_session_state = cx
        .try_global::<ComposerLongSessionState>()
        .cloned()
        .unwrap_or_default();
    let active_usage_popover = usage_bar::resolve_active_usage_popover_with_long_session(
        props.open_menu,
        usage_metrics_state.supports_quota_popover(codex_rate_limits.as_ref()),
        long_session_state.is_visible(usage_metrics_state.is_remote),
    );
    let popover_viewport = cx
        .try_global::<ComposerPopoverViewportState>()
        .copied()
        .unwrap_or_else(|| {
            let vp = window.viewport_size();
            ComposerPopoverViewportState {
                main_width: f32::from(vp.width),
                content_width: MAIN_CONTENT_DEFAULT_WIDTH,
                viewport_height: f32::from(vp.height),
                is_drawer_mode: f32::from(vp.width) < 760.0,
            }
        });
    let host_width = estimate_composer_host_width(props.placement, popover_viewport);
    let plus_popover_bounds = clamp_composer_popover_horizontal(
        12.0,
        COMPOSER_PLUS_POPOVER_WIDTH,
        COMPOSER_PLUS_POPOVER_MAX_WIDTH,
        host_width,
    );
    let plus_list_max_h = clamp_composer_popover_list_max_height(
        COMPOSER_PLUS_POPOVER_LIST_MAX_HEIGHT,
        popover_viewport.viewport_height,
        props.placement,
    );
    let harness_popover_bounds = clamp_composer_popover_horizontal(
        44.0,
        COMPOSER_HARNESS_POPOVER_WIDTH,
        COMPOSER_HARNESS_POPOVER_MAX_WIDTH,
        host_width,
    );
    let harness_list_max_h = clamp_composer_popover_list_max_height(
        COMPOSER_HARNESS_POPOVER_LIST_MAX_HEIGHT,
        popover_viewport.viewport_height,
        props.placement,
    );
    let model_popover_bounds = clamp_composer_popover_horizontal(
        if is_empty_placement { 122.0 } else { 44.0 },
        COMPOSER_MODEL_POPOVER_WIDTH,
        COMPOSER_MODEL_POPOVER_MAX_WIDTH,
        host_width,
    );
    let model_list_max_h = clamp_composer_popover_list_max_height(
        COMPOSER_MODEL_POPOVER_LIST_MAX_HEIGHT,
        popover_viewport.viewport_height,
        props.placement,
    );
    let thinking_popover_bounds = clamp_composer_popover_horizontal(
        if is_empty_placement { 226.0 } else { 148.0 },
        COMPOSER_THINKING_POPOVER_WIDTH,
        COMPOSER_THINKING_POPOVER_MAX_WIDTH,
        host_width,
    );
    let thinking_list_max_h = clamp_composer_popover_list_max_height(
        COMPOSER_THINKING_POPOVER_LIST_MAX_HEIGHT,
        popover_viewport.viewport_height,
        props.placement,
    );
    let agy_mode_popover_bounds = clamp_composer_popover_horizontal(
        if is_empty_placement { 306.0 } else { 228.0 },
        COMPOSER_AGY_MODE_POPOVER_WIDTH,
        COMPOSER_AGY_MODE_POPOVER_MAX_WIDTH,
        host_width,
    );
    let agy_mode_list_max_h = clamp_composer_popover_list_max_height(
        COMPOSER_AGY_MODE_POPOVER_LIST_MAX_HEIGHT,
        popover_viewport.viewport_height,
        props.placement,
    );
    let harness_label = props.active_harness.label();
    let target_name = if is_empty_placement {
        harness_label
    } else if queue_state.target.is_empty() {
        props.workspace_name
    } else {
        &queue_state.target
    };
    let thinking = format!("思考 · {}", props.thinking_level.label());
    let mode = agy_mode_state.as_ref().map(|state| {
        if state.pending_mode_id.is_some() {
            format!("{} · 切换中", state.current_label())
        } else {
            state.current_label().to_string()
        }
    });
    let permission = queue_state
        .permission
        .as_deref()
        .filter(|mode| !mode.trim().is_empty());
    let mode = mode.or_else(|| permission.map(|mode| agy_mode_label(mode).to_string()));
    let mode_id_for_chip = agy_mode_state
        .as_ref()
        .map(|state| state.current_mode_id.as_str())
        .or(permission)
        .unwrap_or("default")
        .to_string();
    let danger = AgyModeOption::is_skip_permissions_delegation_mode(&mode_id_for_chip)
        || is_codex_full_access_mode(&mode_id_for_chip);
    let dock_status_state = cx
        .try_global::<ComposerDockStatusState>()
        .cloned()
        .unwrap_or_default();
    let dock_cap = build_dock_cap_presentation(
        props.placement,
        &dock_status_state,
        queue_state.items.len(),
        show_go_pending,
        theme.humorous_process_copy,
    );
    let queue_drawer_expanded = !is_empty_placement
        && !queue_state.items.is_empty()
        && cx
            .try_global::<ComposerQueueDrawerState>()
            .is_none_or(|st| st.is_expanded(&dock_status_state.thread_id));
    let fixed_chrome = toolbar_fixed_chrome(
        show_queue_btn,
        false,
        !show_go_pending || show_stop,
        0.0,
    );
    let harness_w = if is_empty_placement {
        measure_control(theme, window, harness_label, 156.)
    } else {
        0.0
    };
    let layout = toolbar_layout(
        host_width,
        fixed_chrome,
        harness_w,
        measure_model_control(theme, window, model_label, COMPOSER_MODEL_CAPSULE_MAX_WIDTH),
        measure_control(theme, window, &thinking, 128.),
        mode.as_ref()
            .map_or(0., |label| measure_permission_control(theme, window, label, 196.)),
        0.0,
    );
    let mut chips = tray_labels(&props, &queue_state, confirmed_slash.as_ref());
    if chips
        .iter()
        .map(|label| measure_control(theme, window, label, 240.) + 6.)
        .sum::<f32>()
        > host_width - 32.
        && chips.len() > 1
    {
        let count = chips.len();
        chips.truncate(1);
        if host_width < 340. {
            chips[0] = if queue_state.stale.is_empty() {
                format!("上下文 · {count} 组")
            } else {
                "批注已过期 · 查看全部".into()
            };
        } else {
            chips.push(format!("+{} · 查看全部", count - 1));
        }
    }
    let status = format!(
        "{} · {} · {}",
        target_name, props.status_right, props.status_left
    );
    let more_open = props.open_menu == Some(ComposerPopupMenu::More);
    let (quote_refs, noted_annotations) =
        crate::thread::annotations::partition_quotes_and_noted_annotations(props.annotations);
    let has_quote_refs = !quote_refs.is_empty();
    let annotation_shelf_collapsed = cx
        .try_global::<ComposerAnnotationShelfState>()
        .is_some_and(|st| st.collapsed);
    let has_tray_chips = !chips.is_empty();
    let has_tray_content =
        has_tray_chips || !props.images.is_empty() || !props.files.is_empty() || has_quote_refs;
    let tray_open = props.open_menu == Some(ComposerPopupMenu::Tray) && has_tray_content;
    let execution_plan = if !is_empty_placement {
        queue_state
            .execution_plan
            .as_ref()
            .filter(|ep| !ep.plan.is_empty())
    } else {
        None
    };
    let execution_plan_expanded = execution_plan.is_some_and(|ep| {
        cx.try_global::<ComposerPlanExpansionState>()
            .is_some_and(|st| st.expanded_threads.contains(&ep.thread_id))
    });
    let show_queued_drawer = !is_empty_placement && !queue_state.items.is_empty();
    let show_inline_annotations = !is_empty_placement && !noted_annotations.is_empty();
    let has_dock_shelf = execution_plan.is_some() || show_inline_annotations;
    let motion_snap = cx
        .try_global::<crate::theme::motion::ShellMotionSnapshot>()
        .cloned()
        .unwrap_or_default();

    div()
        .relative()
        .w_full()
        .flex()
        .flex_col()
        .when(!is_empty_placement, |el| {
            // The thread column supplies 18 DIP gutters (10 in drawer mode) and
            // 14 DIP bottom padding. Keep the v4 dock centered with a 12 DIP minimum
            // gutter even at the 784 DIP canvas breakpoint.
            let main = popover_viewport.main_width;
            let gutters = if popover_viewport.is_drawer_mode || main < 480. {
                20.
            } else {
                36.
            };
            let content_w = if popover_viewport.content_width.is_finite()
                && popover_viewport.content_width > 0.0
            {
                popover_viewport.content_width
            } else {
                MAIN_CONTENT_DEFAULT_WIDTH
            };
            let dock_max = (content_w + MAIN_CONTENT_COMPOSER_EXTRA).max(240.0);
            let parent = (main - gutters).min(dock_max);
            el.w(px(host_width))
                .ml(px((parent - host_width) / 2.))
                .mb(px(2.))
        })
        // Floating L2 picker popover rendered cleanly above the composer dock (unclipped)
        .when(mention_open, |wrap| {
            wrap.child(mention::render_mention_autocomplete_popover(
                theme,
                &mention_overlay,
                window,
                cx,
            ))
        })
        .when(slash_open, |wrap| {
            wrap.child(slash::render_slash_autocomplete_popover(
                theme,
                &slash_overlay,
                window,
                cx,
            ))
        })
        .when(plus_open, |wrap| {
            wrap.child(render_plus_popover(
                theme,
                plus_popover_bounds,
                plus_list_max_h,
                props.is_remote,
                motion_snap.composer_menu_gen,
                window,
                cx,
            ))
        })
        .when(harness_open, |wrap| {
            wrap.child(render_harness_popover(
                theme,
                harness_popover_bounds,
                harness_list_max_h,
                props.active_harness,
                motion_snap.composer_menu_gen,
                window,
                cx,
            ))
        })
        .when(model_open, |wrap| {
            wrap.child(render_model_popover(
                theme,
                model_popover_bounds,
                model_list_max_h,
                props.active_harness,
                props.available_models,
                props.selected_model.map(|m| m.id.as_str()),
                motion_snap.composer_menu_gen,
                window,
                cx,
            ))
        })
        .when(thinking_open, |wrap| {
            wrap.child(render_thinking_popover(
                theme,
                thinking_popover_bounds,
                thinking_list_max_h,
                props.thinking_level,
                props.available_thinking_levels,
                motion_snap.composer_menu_gen,
                window,
                cx,
            ))
        })
        .when(agy_mode_open, |wrap| {
            if let Some(ref mode_state) = agy_mode_state {
                wrap.child(render_agy_mode_popover(
                    theme,
                    agy_mode_popover_bounds,
                    agy_mode_list_max_h,
                    mode_state,
                    motion_snap.composer_menu_gen,
                    window,
                    cx,
                ))
            } else {
                wrap
            }
        })
        .when(more_open, |wrap| {
            let width = host_width.min(304.);
            wrap.child(
                div()
                    .id("composer-more-menu")
                    .absolute()
                    .bottom_full()
                    .right_0()
                    .mb(px(6.))
                    .occlude()
                    .w(px(width))
                    .max_h(px(plus_list_max_h))
                    .overflow_y_scroll()
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .rounded(theme.r_shell)
                    .bg(theme.floating)
                    .border_1()
                    .border_color(theme.line_strong)
                    .shadow(theme.sh_floating.clone())
                    .child(
                        div()
                            .p(px(8.))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child(status.clone()),
                    )
                    .when(layout.model == 0., |el| {
                        el.child(model_menu_button(
                            theme,
                            model_btn_id,
                            model_harness_icon,
                            model_label,
                            width - 14.,
                            false,
                            cx,
                        ))
                    })
                    .when(layout.thinking == 0., |el| {
                        el.child(menu_button(
                            theme,
                            thinking_btn_id,
                            &thinking,
                            width - 14.,
                            ComposerPopupMenu::Thinking,
                            false,
                            cx,
                        ))
                    })
                    .child(
                        div()
                            .id("composer-more-templates")
                            .p(px(8.))
                            .cursor_pointer()
                            .rounded(theme.r_control)
                            .text_color(theme.text)
                            .text_size(px(theme.typo.ui_sm_size))
                            .hover(|s| s.bg(theme.hover))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_slash_template_manager(window, cx)
                            }))
                            .child("管理指令模板…"),
                    )
                    .when(!queue_state.items.is_empty(), |el| {
                        let count = queue_state.items.len();
                        let send_all_blocked = show_go_pending || actions.stop_pending;
                        el.child(
                            div()
                                .id("composer-send-all-queued")
                                .p(px(8.))
                                .rounded(theme.r_control)
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(if send_all_blocked {
                                    theme.text_faint
                                } else {
                                    theme.text
                                })
                                .when(!send_all_blocked, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.send_all_queued(window, cx)
                                        }))
                                })
                                .when(send_all_blocked, |btn| {
                                    let tip = if actions.stop_pending {
                                        "停止中，暂不可发送队列"
                                    } else {
                                        "当前有待处理交互，请先处理后再发送队列"
                                    };
                                    btn.tooltip(move |window, cx| {
                                        Tooltip::new(tip).build(window, cx)
                                    })
                                })
                                .child(if show_stop {
                                    format!("全部插话（含当前草稿 · {count} 条）")
                                } else {
                                    format!("全部发送（含当前草稿 · {count} 条）")
                                }),
                        )
                    })
                    .when(!is_empty_placement && send_enabled, |el| {
                        el.child(
                            div()
                                .id("composer-more-queue")
                                .p(px(8.))
                                .cursor_pointer()
                                .text_color(theme.text)
                                .text_size(px(theme.typo.ui_sm_size))
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_or_steer_all_queued(window, cx)
                                }))
                                .child(COMPOSER_QUEUE_TOOLTIP),
                        )
                    }),
            )
        })
        .when(tray_open, |wrap| {
            wrap.child(
                div()
                    .id("composer-context-details")
                    .absolute()
                    .bottom_full()
                    .left_0()
                    .mb(px(6.))
                    .occlude()
                    .w_full()
                    .max_h(px(model_list_max_h))
                    .overflow_y_scroll()
                    .rounded(theme.r_shell)
                    .bg(theme.floating)
                    .border_1()
                    .border_color(theme.line_strong)
                    .shadow(theme.sh_floating.clone())
                    .p(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .when(is_empty_placement, |col| {
                                col.child(render_annotation_cards_slot(
                                    theme,
                                    props.annotations,
                                    &queue_state.stale,
                                    cx,
                                ))
                            })
                            .child(render_image_chips_slot(
                                theme,
                                props.images,
                                props.image_thumbnails,
                                cx,
                            ))
                            .child(render_file_chips_slot(theme, props.files, cx))
                            .child(render_reference_chips_slot(
                                theme,
                                props.references,
                                props.paired_peers,
                                cx,
                            ))
                            .child(render_confirmed_slash_chip_slot(
                                theme,
                                confirmed_slash.as_ref(),
                                cx,
                            ))
                            .when(!show_queued_drawer && !queue_state.items.is_empty(), |el| {
                                el.child(render_queued_messages_tray(theme, &queue_state, cx))
                            }),
                    ),
            )
        })
        // Auxiliary shelves above the Unified Dock (Execution Plan & inline annotations).
        // Queued messages are embedded directly inside the Unified Dock drawer (`WO-104`).
        .when(has_dock_shelf, |wrap| {
            wrap.child(
                div()
                    .id("composer-dock-shelf")
                    .w_full()
                    .pb(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when_some(execution_plan, |shelf, plan_state| {
                        shelf.child(render_composer_execution_plan_bar(
                            theme,
                            plan_state,
                            execution_plan_expanded,
                            host_width,
                            cx,
                        ))
                    })
                    .when(show_inline_annotations, |shelf| {
                        shelf.child(render_annotation_shelf(
                            theme,
                            &noted_annotations,
                            &queue_state.stale,
                            annotation_shelf_collapsed,
                            cx,
                        ))
                    }),
            )
        })
        .child({
            let drop_border = theme.line_strong;
            let drop_file_border = theme.brand;
            let drop_bg = theme.active;
            let drop_id = match props.placement {
                ComposerPlacement::CenteredEmpty => "composer-drop-zone-empty",
                ComposerPlacement::BottomDock => "composer-drop-zone-dock",
            };
            div()
                .id(drop_id)
                .w_full()
                .rounded(px(16.))
                .bg(theme.floating)
                .when(!is_empty_placement, |dock| {
                    let tint = match theme.mode {
                        workbench_core::theme::ThemeMode::Dark => {
                            gpui::Hsla::from(gpui::rgb(0x1a1c22)).opacity(0.74)
                        }
                        workbench_core::theme::ThemeMode::Light => {
                            gpui::Hsla::from(gpui::rgb(0xffffff)).opacity(0.78)
                        }
                    };
                    dock.backdrop_blur(px(18.)).bg(tint)
                })
                .border_1()
                .border_color(border_color)
                .shadow(if is_focused {
                    let mut sh = theme.sh_dock.clone();
                    sh.push(gpui::BoxShadow {
                        color: theme.brand.opacity(0.32),
                        offset: gpui::point(px(0.), px(0.)),
                        blur_radius: px(0.),
                        spread_radius: px(2.),
                        inset: false,
                    });
                    sh
                } else {
                    theme.sh_dock.clone()
                })
                .can_drop(|value, _, _| {
                    value.is::<DraggedThreadRef>() || value.is::<gpui::ExternalPaths>()
                })
                .drag_over::<DraggedThreadRef>(move |style, _, _, _| {
                    style.border_color(drop_border).bg(drop_bg)
                })
                .drag_over::<gpui::ExternalPaths>(move |style, _, _, _| {
                    style.border_color(drop_file_border).bg(drop_bg)
                })
                .on_drop(cx.listener(|this, dragged: &DraggedThreadRef, _, cx| {
                    this.drop_thread_reference_into_composer(dragged.0.clone(), cx);
                }))
                .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
                    this.drop_external_paths_into_composer(paths.paths(), cx);
                }))
                .flex()
                .flex_col()
                .overflow_hidden()
                .relative()
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(12.))
                        .right(px(12.))
                        .h(px(1.))
                        .bg(theme.glass_edge),
                )
                // V4-10: Empty-state precision ignition top-edge 1px Trim Path sweep (170..350ms)
                .when(
                    is_empty_placement
                        && motion_snap.ignition_active
                        && motion_snap.ignition_dock_trim > 0.0,
                    |card| {
                        card.child(
                            div()
                                .id("composer-ignition-trim-line")
                                .absolute()
                                .top_0()
                                .left_0()
                                .w(gpui::relative(
                                    motion_snap.ignition_dock_trim.clamp(0.0, 1.0),
                                ))
                                .h(px(1.))
                                .bg(theme.brand.opacity(0.75)),
                        )
                    },
                )
                // V4-13: New-turn start 180ms single electric-cyan 1px top-edge sweep (BottomDock only)
                .when_some(
                    (!is_empty_placement)
                        .then_some(motion_snap.turn_start_sweep)
                        .flatten(),
                    |card, progress| {
                        card.child(
                            div()
                                .id("composer-turn-start-cyan-sweep")
                                .absolute()
                                .top_0()
                                .left_0()
                                .w(gpui::relative(progress.clamp(0.0, 1.0)))
                                .h(px(1.))
                                .bg(theme.signal_running),
                        )
                    },
                )
                // Scheme A Band 1: Unified Dock Top Cap (running / waiting / queued-idle; hidden when idle)
                .when(dock_cap.kind != DockCapKind::Hidden, |card| {
                    card.child(render_dock_top_cap(
                        theme,
                        &dock_cap,
                        dock_status_state.thread_id.clone(),
                        queue_drawer_expanded,
                        show_go_pending,
                        host_width,
                        cx,
                    ))
                })
                // Scheme A Band 2: Embedded Collapsible Queue Drawer (flush inset band, no second border)
                .when(show_queued_drawer && queue_drawer_expanded, |card| {
                    card.child(render_queued_messages_tray(theme, &queue_state, cx))
                })
                // Scheme A Band 3 & Band 4: Multiline editor + unified toolbar
                .child(
                    div()
                        .px(px(15.))
                        .py(px(3.))
                        .flex()
                        .flex_col()
                        // Keep the editor's sibling index stable during composition.
                        .child(
                            div()
                                .id("composer-tray")
                                .when(!has_tray_content, |el| el.h(px(0.)))
                                .when(has_tray_content, |el| {
                                    el.min_h(px(30.)).py(px(2.)).mb(px(2.))
                                })
                                .flex_shrink_0()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.))
                                .overflow_hidden()
                                // D5: Up to 3 inline 24 DIP image thumbnails + `+N` overflow badge.
                                .when(!props.images.is_empty(), |tray| {
                                    let overflow = props.images.len().saturating_sub(3);
                                    tray.children(props.images.iter().take(3).enumerate().map(
                                        |(i, att)| {
                                            let thumb =
                                                props.image_thumbnails.get(&att.sha256).cloned();
                                            div()
                                                .id(SharedString::from(format!(
                                                    "composer-tray-thumb-{i}"
                                                )))
                                                .size(px(24.))
                                                .flex_shrink_0()
                                                .rounded(px(5.))
                                                .overflow_hidden()
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_composer_menu(
                                                        ComposerPopupMenu::Tray,
                                                        cx,
                                                    );
                                                }))
                                                .when_some(thumb, |box_el, image| {
                                                    box_el.child(
                                                        gpui::img(image)
                                                            .size_full()
                                                            .object_fit(gpui::ObjectFit::Cover),
                                                    )
                                                })
                                                .when(
                                                    !props
                                                        .image_thumbnails
                                                        .contains_key(&att.sha256),
                                                    |box_el| {
                                                        box_el.child(
                                                            svg()
                                                                .path(IconName::Palette.path())
                                                                .size(px(12.))
                                                                .text_color(theme.text_muted),
                                                        )
                                                    },
                                                )
                                        },
                                    ))
                                    .when(overflow > 0, |t| {
                                        t.child(
                                            div()
                                                .h(px(22.))
                                                .px(px(5.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .flex()
                                                .items_center()
                                                .text_size(theme.fonts.meta())
                                                .text_color(theme.text_muted)
                                                .child(format!("+{overflow}")),
                                        )
                                    })
                                })
                                // WO-012: Inline file/directory path attachment chips with icon,
                                // basename, hover full-path tooltip, and one-click `×` removal.
                                .when(!props.files.is_empty(), |tray| {
                                    tray.children(props.files.iter().enumerate().map(
                                        |(idx, file)| {
                                            let full_path = file.path.clone();
                                            let remove_path = file.path.clone();
                                            let display_name = file.display_name();
                                            let icon_path = if file.is_dir {
                                                IconName::Folder.path()
                                            } else {
                                                IconName::FileText.path()
                                            };
                                            div()
                                                .id(SharedString::from(format!(
                                                    "composer-file-chip-{idx}"
                                                )))
                                                .h(px(24.))
                                                .pl(px(6.))
                                                .pr(px(4.))
                                                .max_w(px(220.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .tooltip(move |window, cx| {
                                                    Tooltip::new(full_path.clone())
                                                        .build(window, cx)
                                                })
                                                .child(
                                                    svg()
                                                        .path(icon_path)
                                                        .size(px(12.))
                                                        .flex_shrink_0()
                                                        .text_color(theme.text_muted),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w(px(0.))
                                                        .text_size(theme.fonts.caption())
                                                        .text_color(theme.text)
                                                        .truncate()
                                                        .child(display_name),
                                                )
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "btn-remove-file-{idx}"
                                                        )))
                                                        .w(px(16.))
                                                        .h(px(16.))
                                                        .rounded(theme.r_chip)
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.hover))
                                                        .active(|s| s.bg(theme.active))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .flex_shrink_0()
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.remove_draft_file(
                                                                    remove_path.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            svg()
                                                                .path(IconName::X.path())
                                                                .size(px(10.))
                                                                .text_color(theme.text_faint),
                                                        ),
                                                )
                                        },
                                    ))
                                })
                                // WO-120A / WO-120B: Pure excerpt quote reference chips ("添加到会话" & `/btw` conclusion cite).
                                // Clicking jumps back to the source message (or opens `/btw` for side conclusions); clicking `×` removes it.
                                .when(has_quote_refs, |tray| {
                                    tray.children(quote_refs.iter().enumerate().map(|(idx, ann)| {
                                        let jump_id = ann.id.clone();
                                        let remove_id = ann.id.clone();
                                        let preview = ann.compact_quote(26);
                                        let full_tip = ann.compact_quote(140);
                                        let is_btw_conclusion =
                                            ann.target_item_id == crate::right_panel::BTW_CONCLUSION_TARGET_ID;
                                        let ref_icon_path = if is_btw_conclusion {
                                            IconName::Sparkles.path()
                                        } else {
                                            IconName::ArrowUpRight.path()
                                        };
                                        let source_tag = if is_btw_conclusion {
                                            "旁白结论".to_string()
                                        } else {
                                            workbench_core::model::parse_file_preview_annotation_target(
                                                &ann.target_item_id,
                                            )
                                            .and_then(|p| p.rsplit(['/', '\\']).next())
                                            .map(str::to_string)
                                            .unwrap_or_else(|| "引用".to_string())
                                        };
                                        let tip_text = if is_btw_conclusion {
                                            format!("旁白 /btw 结论摘录 · 「{full_tip}」")
                                        } else {
                                            format!("点击跳回原文 · 「{full_tip}」")
                                        };

                                        div()
                                            .id(SharedString::from(format!(
                                                "composer-quote-ref-chip-{idx}"
                                            )))
                                            .h(px(24.))
                                            .pl(px(7.))
                                            .pr(px(3.))
                                            .max_w(px(268.))
                                            .rounded(px(7.))
                                            .bg(if is_btw_conclusion {
                                                theme.aside_soft()
                                            } else {
                                                theme.raised
                                            })
                                            .border_1()
                                            .border_color(if is_btw_conclusion {
                                                theme.aside_border()
                                            } else {
                                                theme.line_strong
                                            })
                                            .overflow_hidden()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-quote-ref-jump-{idx}"
                                                    )))
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .h_full()
                                                    .cursor_pointer()
                                                    .hover(|s| s.text_color(theme.text))
                                                    .tooltip(move |window, cx| {
                                                        Tooltip::new(tip_text.clone())
                                                            .build(window, cx)
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.jump_to_draft_annotation_by_id(
                                                            &jump_id, cx,
                                                        );
                                                    }))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.))
                                                    .child(
                                                        svg()
                                                            .path(ref_icon_path)
                                                            .size(px(12.))
                                                            .text_color(if is_btw_conclusion {
                                                                theme.aside_accent()
                                                            } else {
                                                                theme.text_muted
                                                            })
                                                            .flex_shrink_0(),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w(px(0.))
                                                            .text_size(theme.fonts.caption())
                                                            .text_color(theme.text)
                                                            .truncate()
                                                            .child(preview),
                                                    )
                                                    .child(
                                                        div()
                                                            .font(theme.fonts.mono_font.clone())
                                                            .text_size(theme.fonts.meta())
                                                            .text_color(if is_btw_conclusion {
                                                                theme.aside_accent()
                                                            } else {
                                                                theme.text_faint
                                                            })
                                                            .flex_shrink_0()
                                                            .child(source_tag),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-remove-quote-ref-{idx}"
                                                    )))
                                                    .w(px(18.))
                                                    .h(px(18.))
                                                    .rounded(px(5.))
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .active(|s| s.bg(theme.active))
                                                    .tooltip(|window, cx| {
                                                        Tooltip::new("移除引用摘录").build(window, cx)
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .flex_shrink_0()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.remove_draft_annotation(
                                                            remove_id.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child(
                                                        svg()
                                                            .path(IconName::X.path())
                                                            .size(px(11.))
                                                            .text_color(theme.text_faint),
                                                    ),
                                            )
                                    }))
                                })
                                .children(chips.into_iter().enumerate().map(|(idx, label)| {
                                    let stale = idx == 0 && !queue_state.stale.is_empty();
                                    div()
                                        .id(SharedString::from(format!("composer-tray-{idx}")))
                                        .min_w(px(0.))
                                        .max_w(px(240.))
                                        .h(px(24.))
                                        .px(px(7.))
                                        .rounded(theme.r_chip)
                                        .bg(if stale {
                                            theme.signal_error.opacity(0.14)
                                        } else {
                                            theme.inset
                                        })
                                        .text_color(if stale {
                                            theme.signal_error_ink
                                        } else {
                                            theme.text_muted
                                        })
                                        .text_size(theme.fonts.caption())
                                        .line_height(px(24.))
                                        .truncate()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_composer_menu(ComposerPopupMenu::Tray, cx)
                                        }))
                                        .child(label)
                                })),
                        )
                        .child({
                            let paste_shell = cx.weak_entity();
                            let actual_tray_h = estimate_composer_tray_height(
                                execution_plan.is_some(),
                                if queue_drawer_expanded {
                                    queue_state.items.len()
                                } else {
                                    0
                                },
                                noted_annotations.len(),
                                has_tray_content,
                                is_empty_placement,
                            ) + if dock_cap.kind != DockCapKind::Hidden {
                                COMPOSER_DOCK_CAP_HEIGHT
                            } else {
                                0.0
                            };
                            let geom = cx
                                .try_global::<ComposerGeometryState>()
                                .map(|s| s.0)
                                .unwrap_or_else(|| {
                                    compute_composer_geometry(
                                        popover_viewport.viewport_height - 96.0,
                                        (theme.typo.ui_size * 1.5).max(24.0),
                                        COMPOSER_FIXED_CHROME_HEIGHT,
                                        actual_tray_h,
                                        is_empty_placement,
                                    )
                                });
                            let scale = window.scale_factor();
                            div()
                                .w_full()
                                .flex_shrink_0()
                                .text_size(px(theme.typo.ui_size))
                                .line_height(px(geom.line_h))
                                .min_h(px(textarea_frame_height(geom.min_height(), scale)))
                                .max_h(px(textarea_frame_height(geom.max_height(), scale)))
                                .overflow_hidden()
                                .mb(px(COMPOSER_TOOLBAR_GAP))
                                .child(
                                    Textarea::new(props.textarea)
                                        .appearance(false)
                                        .bordered(false)
                                        .text_size(px(theme.typo.ui_size))
                                        .line_height(px(geom.line_h))
                                        .text_color(theme.text)
                                        .bg(gpui::transparent_black())
                                        .on_paste(move |clipboard, _window, cx| {
                                            paste_shell
                                                .update(cx, |this, cx| {
                                                    this.paste_clipboard_item_into_composer(
                                                        clipboard, cx,
                                                    )
                                                })
                                                .unwrap_or(false)
                                        }),
                                )
                        })
                        .when_some(actions.blocked_reason.clone(), |col, reason| {
                            let show_remove_imgs = props.is_remote && !props.images.is_empty();
                            col.child(
                                div()
                                    .id("composer-blocked-reason")
                                    .pb(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.signal_pending_ink)
                                            .truncate()
                                            .child(reason),
                                    )
                                    .when(show_remove_imgs, |row| {
                                        row.child(
                                            div()
                                                .id("btn-composer-clear-remote-imgs")
                                                .px(px(6.))
                                                .h(px(20.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .flex()
                                                .items_center()
                                                .text_size(theme.fonts.meta())
                                                .text_color(theme.text)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.clear_active_draft_images(cx);
                                                }))
                                                .child("移除图片"),
                                        )
                                    }),
                            )
                        })
                        .child({
                            let has_harness_seg = is_empty_placement && layout.harness > 0.;
                            let has_model_seg = layout.model > 0.;
                            let has_thinking_seg = layout.thinking > 0.;
                            let has_engine_pill = has_harness_seg
                                || layout.compact_config
                                || has_model_seg
                                || has_thinking_seg;
                            div()
                                .h(px(40.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .child(menu_button(
                                    theme,
                                    plus_btn_id,
                                    "＋",
                                    32.,
                                    ComposerPopupMenu::Plus,
                                    plus_open,
                                    cx,
                                ))
                                .child(
                                    div()
                                        .id("composer-toolbar-controls")
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .overflow_hidden()
                                        .when(has_engine_pill, |el| {
                                            el.child(
                                                div()
                                                    .id("composer-engine-seg-pill")
                                                    .h(px(32.))
                                                    .flex_shrink_0()
                                                    .rounded(px(8.))
                                                    .border_1()
                                                    .border_color(theme.line)
                                                    .overflow_hidden()
                                                    .flex()
                                                    .items_center()
                                                    .when(has_harness_seg, |pill| {
                                                        pill.child(menu_button(
                                                            theme,
                                                            harness_btn_id,
                                                            harness_label,
                                                            layout.harness,
                                                            ComposerPopupMenu::Harness,
                                                            harness_open,
                                                            cx,
                                                        ))
                                                    })
                                                    .when(
                                                        has_harness_seg
                                                            && (layout.compact_config
                                                                || has_model_seg
                                                                || has_thinking_seg),
                                                        |pill| {
                                                            pill.child(
                                                                div()
                                                                    .w(px(1.))
                                                                    .h(px(16.))
                                                                    .flex_shrink_0()
                                                                    .bg(theme.line_strong),
                                                            )
                                                        },
                                                    )
                                                    .when(layout.compact_config, |pill| {
                                                        // D3: Compact 1-click config trigger when both model and thinking collapse.
                                                        pill.child(menu_button(
                                                            theme,
                                                            "btn-composer-compact-config",
                                                            "配置 ▾",
                                                            TOOLBAR_COMPACT_CONFIG_WIDTH,
                                                            ComposerPopupMenu::Model,
                                                            model_open,
                                                            cx,
                                                        ))
                                                    })
                                                    .when(has_model_seg, |pill| {
                                                        pill.child(
                                                            div()
                                                                .max_w(px(COMPOSER_MODEL_CAPSULE_MAX_WIDTH))
                                                                .flex_shrink_0()
                                                                .overflow_hidden()
                                                                .child(model_menu_button(
                                                                    theme,
                                                                    model_btn_id,
                                                                    model_harness_icon,
                                                                    model_label,
                                                                    layout.model,
                                                                    model_open,
                                                                    cx,
                                                                )),
                                                        )
                                                    })
                                                    .when(has_model_seg && has_thinking_seg, |pill| {
                                                        pill.child(
                                                            div()
                                                                .w(px(1.))
                                                                .h(px(16.))
                                                                .flex_shrink_0()
                                                                .bg(theme.line_strong),
                                                        )
                                                    })
                                                    .when(has_thinking_seg, |pill| {
                                                        pill.child(menu_button(
                                                            theme,
                                                            thinking_btn_id,
                                                            &thinking,
                                                            layout.thinking,
                                                            ComposerPopupMenu::Thinking,
                                                            thinking_open,
                                                            cx,
                                                        ))
                                                    }),
                                            )
                                        })
                                        .when(layout.mode > 0., |el| {
                                            el.when_some(mode, |el, label| {
                                                let short = if danger && layout.mode < 94. {
                                                    "危险"
                                                } else {
                                                    &label
                                                };
                                                let tip = if props.active_harness
                                                    == HarnessKind::Codex
                                                {
                                                    format!("Codex 权限模式 · {label}")
                                                } else {
                                                    format!("agy 执行模式 · {label}")
                                                };
                                                let interactive = agy_mode_state.is_some();
                                                el.child(render_permission_mode_chip(
                                                    theme,
                                                    if interactive {
                                                        agy_mode_btn_id
                                                    } else {
                                                        "composer-permission"
                                                    },
                                                    &mode_id_for_chip,
                                                    short,
                                                    tip,
                                                    layout.mode,
                                                    interactive,
                                                    agy_mode_open,
                                                    cx,
                                                ))
                                            })
                                        }),
                                )
                                .child(menu_button(
                                    theme,
                                    "btn-composer-more",
                                    "⋯",
                                    32.,
                                    ComposerPopupMenu::More,
                                    more_open,
                                    cx,
                                ))
                                .when(show_queue_btn, |bar| {
                                    bar.child(
                                        div()
                                            .id("btn-composer-queue-dock")
                                            .mr(px(2.))
                                            .size(px(COMPOSER_PRIMARY_BTN_WIDTH))
                                            .flex_shrink_0()
                                            .rounded(px(8.))
                                            .bg(theme.brand)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .shadow(theme.primary_button_metallic_shadow())
                                            .hover(|s| s.bg(theme.brand_hover))
                                            .active(|s| s.bg(theme.brand_press).shadow(Vec::new()))
                                            .tooltip(|window, cx| {
                                                Tooltip::new("加入排队 (Enter)").build(window, cx)
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_composer(window, cx);
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::ArrowUp.path())
                                                    .size(px(17.))
                                                    .text_color(theme.brand_fg),
                                            ),
                                    )
                                })
                                .when(!show_go_pending || show_stop, |bar| {
                                    bar.child(
                                        div()
                                            .id(if show_stop {
                                                "btn-composer-stop-turn"
                                            } else {
                                                send_btn_id
                                            })
                                            .size(px(COMPOSER_PRIMARY_BTN_WIDTH))
                                            .flex_shrink_0()
                                            .rounded(px(8.))
                                            .relative()
                                            .overflow_hidden()
                                            .when_some(motion_snap.send_button_sweep, |el, p| {
                                                el.child(
                                                    div()
                                                        .id("composer-send-bottom-sweep")
                                                        .absolute()
                                                        .bottom_0()
                                                        .left(gpui::relative(
                                                            (-0.36 + 1.36 * p).clamp(0., 1.),
                                                        ))
                                                        .w(gpui::relative(0.36))
                                                        .h(px(1.5))
                                                        .bg(theme.signal_running),
                                                )
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(show_stop, |el| {
                                                el.border_1().border_color(theme.line_strong)
                                            })
                                            .bg(if show_stop {
                                                theme.raised
                                            } else if send_enabled {
                                                theme.brand
                                            } else {
                                                theme.raised
                                            })
                                            .tooltip({
                                                let tip = if show_stop {
                                                    if actions.stop_pending {
                                                        "停止中，等待引擎确认…"
                                                    } else {
                                                        COMPOSER_STOP_TOOLTIP
                                                    }
                                                } else if props.is_submitting {
                                                    COMPOSER_SUBMITTING_TOOLTIP
                                                } else if !queue_state.stale.is_empty() {
                                                    "批注已过期，请重绑或移除"
                                                } else if actions.primary
                                                    == ComposerPrimaryAction::Queue
                                                {
                                                    COMPOSER_QUEUE_TOOLTIP
                                                } else {
                                                    COMPOSER_SEND_TOOLTIP
                                                };
                                                move |window, cx| Tooltip::new(tip).build(window, cx)
                                            })
                                            .when(show_stop && !actions.stop_pending, |el| {
                                                el.cursor_pointer()
                                                    .hover(|s| {
                                                        s.bg(theme.signal_error.opacity(0.14))
                                                            .border_color(
                                                                theme.signal_error.opacity(0.45),
                                                            )
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.stop_active_turn(cx)
                                                    }))
                                            })
                                            .when(!show_stop && send_enabled, |el| {
                                                el.cursor_pointer()
                                                    .shadow(theme.primary_button_metallic_shadow())
                                                    .hover(|s| s.bg(theme.brand_hover))
                                                    .active(|s| {
                                                        s.bg(theme.brand_press).shadow(Vec::new())
                                                    })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.submit_composer(window, cx)
                                                    }))
                                            })
                                            .child(
                                                svg()
                                                    .path(if show_stop {
                                                        IconName::Square.path()
                                                    } else {
                                                        IconName::ArrowUp.path()
                                                    })
                                                    .size(px(17.))
                                                    .text_color(if show_stop {
                                                        theme.text
                                                    } else if send_enabled {
                                                        theme.brand_fg
                                                    } else {
                                                        theme.text_ghost
                                                    }),
                                            ),
                                    )
                                })
                        })
                )
                // Scheme A Band 5: Integrated Dock Footer Telemetry Strip (3 core meters + offload switch)
                .child(usage_bar::render_usage_metrics_bar(
                    theme,
                    &usage_metrics_state,
                    active_usage_popover,
                    host_width,
                    cx,
                ))
        })
        // Mount the usage popover AFTER the Unified Dock (containing `render_usage_metrics_bar`)
        // so GPUI capture-phase dispatch runs the trigger's `capture_any_mouse_down` BEFORE the
        // popover's `on_mouse_down_out`, preventing close-then-reopen races and keeping top z-order.
        .when_some(active_usage_popover, |wrap, kind| {
            wrap.child(usage_bar::render_usage_metrics_popover(
                theme,
                &usage_metrics_state,
                kind,
                host_width,
                model_list_max_h,
                window,
                cx,
            ))
        })
}

/// Renders the v7.2 collapsible `执行计划 n/m` progress bar directly above the main composer
/// (`WO-050` AC-3). Defaults to a single-line summary and expands cleanly into the full checklist.
fn render_composer_execution_plan_bar(
    theme: &GpuiTheme,
    state: &ComposerExecutionPlanState,
    expanded: bool,
    host_width: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let plan = &state.plan;
    let completed = plan.completed_count();
    let total = plan.total_count();
    let all_done = total > 0 && completed == total;
    let summary_text = if let Some(focus) = plan.focus_entry() {
        let single_line = focus
            .content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        match focus.status {
            AgyPlanStepStatus::InProgress => format!("进行中：{single_line}"),
            _ => format!("待完成：{single_line}"),
        }
    } else if all_done {
        "全部完成".to_string()
    } else {
        plan.header_summary()
    };
    let show_segments = host_width >= 360.0 && total > 0;
    let segment_colors: Vec<gpui::Hsla> = if plan.entries.len() <= 10 {
        plan.entries
            .iter()
            .map(|entry| match entry.status {
                AgyPlanStepStatus::Completed => theme.signal_success,
                AgyPlanStepStatus::InProgress => theme.signal_running,
                AgyPlanStepStatus::Failed => theme.signal_error,
                AgyPlanStepStatus::Pending | AgyPlanStepStatus::Skipped => theme.line_strong,
            })
            .collect()
    } else {
        (0..8)
            .map(|i| {
                if completed * 8 >= (i + 1) * total {
                    theme.signal_success
                } else {
                    theme.line_strong
                }
            })
            .collect()
    };
    let thread_id = state.thread_id.clone();

    div()
        .id("composer-plan-shelf")
        .w_full()
        .rounded(px(9.))
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .id("btn-composer-plan-toggle")
                .w_full()
                .h(px(34.))
                .px(px(12.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_composer_plan_expanded(thread_id.clone(), cx);
                }))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    svg()
                        .path(IconName::SquareCheck.path())
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(if all_done {
                            theme.good_ink
                        } else {
                            theme.text_muted
                        }),
                )
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .flex_shrink_0()
                        .child("执行计划"),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(theme.fonts.caption())
                        .text_color(theme.good_ink)
                        .flex_shrink_0()
                        .child(format!("{completed}/{total}")),
                )
                .when(show_segments, |row| {
                    row.child(
                        div()
                            .w(px(62.))
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.))
                            .children(segment_colors.into_iter().map(|color| {
                                div().flex_1().h(px(4.)).rounded_full().bg(color)
                            })),
                    )
                })
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .text_color(theme.text_faint)
                        .flex_shrink_0()
                        .child("·"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(theme.fonts.caption())
                        .text_color(theme.text_muted)
                        .truncate()
                        .child(summary_text),
                )
                .child(
                    svg()
                        .path(if expanded {
                            IconName::ChevronUp.path()
                        } else {
                            IconName::ChevronDown.path()
                        })
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(theme.text_muted),
                ),
        )
        .when(expanded, |bar| {
            bar.child(
                div()
                    .id("composer-plan-steps")
                    .w_full()
                    .max_h(px(196.))
                    .overflow_y_scroll()
                    .border_t_1()
                    .border_color(theme.line_subtle)
                    .px(px(12.))
                    .py(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(plan.entries.iter().enumerate().map(|(idx, entry)| {
                        let (check_bg, check_border, check_icon, icon_color, text_color) =
                            match entry.status {
                                AgyPlanStepStatus::Completed => (
                                    theme.signal_success.opacity(0.14),
                                    theme.signal_success.opacity(0.42),
                                    Some(IconName::Check),
                                    theme.good_ink,
                                    theme.text_muted,
                                ),
                                AgyPlanStepStatus::InProgress => (
                                    theme.signal_running.opacity(0.14),
                                    theme.signal_running.opacity(0.48),
                                    Some(IconName::CircleDot),
                                    theme.signal_running,
                                    theme.text,
                                ),
                                AgyPlanStepStatus::Failed => (
                                    theme.signal_error.opacity(0.14),
                                    theme.signal_error.opacity(0.45),
                                    Some(IconName::X),
                                    theme.signal_error_ink,
                                    theme.signal_error_ink,
                                ),
                                AgyPlanStepStatus::Skipped => (
                                    theme.inset,
                                    theme.line,
                                    Some(IconName::X),
                                    theme.text_faint,
                                    theme.text_faint,
                                ),
                                AgyPlanStepStatus::Pending => (
                                    gpui::transparent_black(),
                                    theme.line_strong,
                                    None,
                                    theme.text_faint,
                                    theme.text,
                                ),
                            };
                        let status_tag = match entry.status {
                            AgyPlanStepStatus::InProgress => Some(("进行中", theme.signal_running_ink)),
                            AgyPlanStepStatus::Failed => Some(("失败", theme.signal_error_ink)),
                            AgyPlanStepStatus::Skipped => Some(("已跳过", theme.text_faint)),
                            AgyPlanStepStatus::Completed | AgyPlanStepStatus::Pending => None,
                        };
                        div()
                            .id(SharedString::from(format!("composer-plan-step-{idx}")))
                            .w_full()
                            .py(px(3.))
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
                                    .gap(px(9.))
                                    .child(
                                        div()
                                            .size(px(16.))
                                            .flex_shrink_0()
                                            .rounded(px(5.))
                                            .bg(check_bg)
                                            .border_1()
                                            .border_color(check_border)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when_some(check_icon, |box_el, icon| {
                                                box_el.child(
                                                    svg()
                                                        .path(icon.path())
                                                        .size(px(11.))
                                                        .text_color(icon_color),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(theme.fonts.ui_sm())
                                            .font_weight(
                                                if entry.status == AgyPlanStepStatus::InProgress {
                                                    gpui::FontWeight::MEDIUM
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                },
                                            )
                                            .text_color(text_color)
                                            .truncate()
                                            .child(entry.content.clone()),
                                    ),
                            )
                            .when_some(status_tag, |row, (label, color)| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(theme.fonts.meta())
                                        .text_color(color)
                                        .child(label),
                                )
                            })
                    })),
            )
        })
}

/// Renders the redesigned collapsible Annotation Shelf above the composer Unified Dock (`WO-120A`).
/// - Collapsed: amber status bar `已挂入 N 条批注 · 展开` + compact `#n` mini chips
/// - Expanded: scrollable list of noted annotations with `#n` amber jump badge, 2px amber-bordered
///   excerpt line, note text, and edit/delete actions.
fn render_annotation_shelf(
    theme: &GpuiTheme,
    noted_annotations: &[(usize, &DraftAnnotation)],
    stale: &[String],
    collapsed: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let count = noted_annotations.len();
    let amber = theme.annotation_amber();
    let amber_ink = theme.annotation_amber_ink();
    let amber_soft = theme.annotation_amber_soft();
    let amber_line = theme.annotation_amber_line();

    div()
        .id("composer-annotation-shelf")
        .w_full()
        .rounded(px(12.))
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line_strong)
        .overflow_hidden()
        .flex()
        .flex_col()
        // Header bar: toggle collapse/expand + count + clear button
        .child(
            div()
                .id("btn-composer-annotation-shelf-toggle")
                .w_full()
                .px(px(10.))
                .py(px(6.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_annotation_shelf_collapsed(cx);
                }))
                .child(
                    svg()
                        .path(if collapsed {
                            IconName::ChevronRight.path()
                        } else {
                            IconName::ChevronDown.path()
                        })
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded_full()
                        .bg(amber)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(if collapsed {
                            format!("已挂入 {count} 条批注 · 展开")
                        } else {
                            format!("已挂入 {count} 条批注 · 收起")
                        }),
                )
                .child(
                    div()
                        .h(px(18.))
                        .px(px(6.))
                        .rounded(px(9.))
                        .bg(amber_soft)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(amber_ink)
                                .child(format!("{count}")),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .truncate()
                        .child("随下一条消息一并发送"),
                )
                .child(
                    div()
                        .id("btn-composer-annotation-shelf-clear")
                        .h(px(22.))
                        .px(px(7.))
                        .rounded(px(5.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.clear_draft_noted_annotations(cx);
                        }))
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_muted)
                                .child("清空"),
                        ),
                ),
        )
        // Collapsed mini chip strip
        .when(collapsed, |shelf| {
            shelf.child(
                div()
                    .id("composer-annotation-shelf-mini")
                    .px(px(10.))
                    .pb(px(7.))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .children(noted_annotations.iter().map(|&(num, ann)| {
                        let jump_id = ann.id.clone();
                        let expired = stale.contains(&ann.id);
                        let summary = ann.compact_note(20);
                        div()
                            .id(SharedString::from(format!(
                                "composer-shelf-mini-chip-{num}"
                            )))
                            .h(px(22.))
                            .pl(px(3.))
                            .pr(px(7.))
                            .max_w(px(204.))
                            .rounded(px(6.))
                            .bg(if expired {
                                theme.signal_error.opacity(0.14)
                            } else {
                                amber_soft
                            })
                            .border_1()
                            .border_color(if expired {
                                theme.signal_error
                            } else {
                                amber_line
                            })
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.jump_to_draft_annotation_by_id(&jump_id, cx);
                            }))
                            .child(
                                div()
                                    .h(px(16.))
                                    .min_w(px(20.))
                                    .px(px(3.))
                                    .rounded(px(4.))
                                    .bg(if expired { theme.signal_error } else { amber })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .font_features(theme.tabular_nums())
                                            .text_size(theme.fonts.meta())
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(gpui::Hsla::from(gpui::rgb(0x1A1307)))
                                            .child(format!("#{num}")),
                                    ),
                            )
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .text_size(theme.fonts.meta())
                                    .text_color(if expired {
                                        theme.signal_error_ink
                                    } else {
                                        theme.text_muted
                                    })
                                    .truncate()
                                    .child(summary),
                            )
                    })),
            )
        })
        // Expanded scrollable shelf list
        .when(!collapsed, |shelf| {
            shelf.child(
                div()
                    .id("composer-annotation-shelf-list")
                    .w_full()
                    .max_h(px(178.))
                    .overflow_y_scroll()
                    .px(px(6.))
                    .pb(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .children(noted_annotations.iter().map(|&(num, ann)| {
                        let jump_id = ann.id.clone();
                        let edit_id = ann.id.clone();
                        let remove_id = ann.id.clone();
                        let expired = stale.contains(&ann.id);
                        let quote_preview = if expired {
                            format!("已过期 · 点击微调 · {}", ann.compact_quote(60))
                        } else {
                            ann.compact_quote(72)
                        };
                        let note_text = ann.compact_note(140);

                        div()
                            .id(SharedString::from(format!("composer-shelf-row-{num}")))
                            .w_full()
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(8.))
                            // #n amber jump badge
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "btn-shelf-ann-jump-{num}"
                                    )))
                                    .h(px(18.))
                                    .min_w(px(24.))
                                    .px(px(4.))
                                    .mt(px(1.))
                                    .rounded(px(4.))
                                    .bg(if expired { theme.signal_error } else { amber })
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .tooltip(|window, cx| {
                                        Tooltip::new("跳回原文并高亮").build(window, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.jump_to_draft_annotation_by_id(&jump_id, cx);
                                    }))
                                    .child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .font_features(theme.tabular_nums())
                                            .text_size(theme.fonts.meta())
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(gpui::Hsla::from(gpui::rgb(0x1A1307)))
                                            .child(format!("#{num}")),
                                    ),
                            )
                            // Quote strip (2px amber left border) + note text
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.))
                                    .child(
                                        div()
                                            .pl(px(7.))
                                            .border_l_2()
                                            .border_color(if expired {
                                                theme.signal_error
                                            } else {
                                                amber_line
                                            })
                                            .text_size(theme.fonts.caption())
                                            .text_color(if expired {
                                                theme.signal_error_ink
                                            } else {
                                                theme.text_faint
                                            })
                                            .truncate()
                                            .child(quote_preview),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.ui_sm_size))
                                            .text_color(theme.text)
                                            .line_clamp(2)
                                            .child(note_text),
                                    ),
                            )
                            // Edit & Delete buttons
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "btn-shelf-ann-edit-{num}"
                                            )))
                                            .w(px(24.))
                                            .h(px(24.))
                                            .rounded(px(6.))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.active))
                                            .tooltip(|window, cx| {
                                                Tooltip::new("编辑批注").build(window, cx)
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .on_click(cx.listener(
                                                move |this, event: &ClickEvent, window, cx| {
                                                    cx.stop_propagation();
                                                    this.open_edit_draft_annotation_at(
                                                        edit_id.clone(),
                                                        event.position(),
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .child(
                                                svg()
                                                    .path(IconName::Pencil.path())
                                                    .size(px(12.))
                                                    .text_color(theme.text_muted),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "btn-shelf-ann-del-{num}"
                                            )))
                                            .w(px(24.))
                                            .h(px(24.))
                                            .rounded(px(6.))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.signal_error.opacity(0.16)))
                                            .tooltip(|window, cx| {
                                                Tooltip::new("删除批注并重排序号").build(window, cx)
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.remove_draft_annotation(
                                                    remove_id.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::X.path())
                                                    .size(px(12.))
                                                    .text_color(if expired {
                                                        theme.signal_error_ink
                                                    } else {
                                                        theme.text_faint
                                                    }),
                                            ),
                                    ),
                            )
                    })),
            )
        })
}

fn render_queued_messages_tray(
    theme: &GpuiTheme,
    state: &ComposerQueuedMessagesState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let is_running = state.is_running;
    let steer_blocked = state.actions.primary == ComposerPrimaryAction::GoPending
        || state.actions.stop_pending;
    let stop_pending = state.actions.stop_pending;
    let press_bg = theme.press_bg();
    let press_danger_bg = theme.press_danger_bg();

    // Scheme A embedded collapsible queue drawer: flush inset band separated by a 1px hairline
    // divider inside the Unified Dock (no second rounded outer border).
    div()
        .id("composer-queued-tray")
        .w_full()
        .flex_shrink_0()
        .bg(theme.inset)
        .border_b_1()
        .border_color(theme.line)
        .px(px(8.))
        .py(px(5.))
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .id("composer-queued-tray-list")
                .w_full()
                .max_h(px(176.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(state.items.iter().enumerate().map(|(idx, item)| {
                    let msg_id = item.id;
                    let summary = item.summary.clone();
                    let image_count = item.image_count;
                    let reference_count = item.reference_count;
                    let annotation_count = item.annotation_count;
                    let steer_tooltip = if is_running {
                        "立即插话（Steer）发送"
                    } else {
                        "立即发送"
                    };

                    div()
                        .id(SharedString::from(format!("composer-queued-row-{idx}")))
                        .w_full()
                        .min_h(px(40.))
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(theme.r_control)
                        .hover(|s| s.bg(theme.hover))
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
                                .gap(px(8.))
                                .child(
                                    div()
                                        .min_w(px(24.))
                                        .h(px(24.))
                                        .px(px(6.))
                                        .rounded(px(6.))
                                        .bg(theme.active)
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            div()
                                                .font(theme.fonts.mono_font.clone())
                                                .font_features(theme.tabular_nums())
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_muted)
                                                .child(format!("{}", idx + 1)),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(summary),
                                )
                                .when(image_count > 0, |row| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.floating)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .font_features(theme.tabular_nums())
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text_muted)
                                                    .child(format!("图 {image_count}")),
                                            ),
                                    )
                                })
                                .when(reference_count > 0, |row| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.floating)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .font_features(theme.tabular_nums())
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text_muted)
                                                    .child(format!("引 {reference_count}")),
                                            ),
                                    )
                                })
                                .when(annotation_count > 0, |row| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.floating)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .font_features(theme.tabular_nums())
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text_muted)
                                                    .child(format!("注 {annotation_count}")),
                                            ),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                // 1. Edit: remove from queue & restore into composer
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-queued-edit-{idx}")))
                                        .w(px(28.))
                                        .h(px(28.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.active))
                                        .active(move |s| s.bg(press_bg))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("编辑（移出队列并回填输入框）")
                                                .build(window, cx)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.edit_queued_message(msg_id, window, cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::Pencil.path())
                                                .size(px(14.))
                                                .text_color(theme.text_muted),
                                        ),
                                )
                                // 2. Delete: remove from queue directly
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-queued-delete-{idx}")))
                                        .w(px(28.))
                                        .h(px(28.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.signal_error.opacity(0.14)))
                                        .active(move |s| s.bg(press_danger_bg))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("从队列删除").build(window, cx)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.delete_queued_message(msg_id, window, cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::X.path())
                                                .size(px(14.))
                                                .text_color(theme.text_muted),
                                        ),
                                )
                                // 3. Immediate Steer / Send (disabled while NeedsAttention / pending interaction / stopping)
                                .child({
                                    let effective_tip = if stop_pending {
                                        "停止中，暂不可立即发送"
                                    } else if steer_blocked {
                                        "当前有待处理交互，请先处理后再发送"
                                    } else {
                                        steer_tooltip
                                    };
                                    div()
                                        .id(SharedString::from(format!("btn-queued-steer-{idx}")))
                                        .w(px(28.))
                                        .h(px(28.))
                                        .rounded(theme.r_control)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(if steer_blocked {
                                            theme.line
                                        } else {
                                            theme.line_strong
                                        })
                                        .when(!steer_blocked, |btn| {
                                            btn.cursor_pointer()
                                                .hover(|s| s.bg(theme.active))
                                                .active(move |s| s.bg(press_bg))
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.steer_queued_message(msg_id, window, cx);
                                                }))
                                        })
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(effective_tip).build(window, cx)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            svg()
                                                .path(IconName::ArrowUp.path())
                                                .size(px(14.))
                                                .text_color(if steer_blocked {
                                                    theme.text_faint
                                                } else {
                                                    theme.text
                                                }),
                                        )
                                }),
                        )
                })),
        )
}

fn render_annotation_cards_slot(
    theme: &GpuiTheme,
    annotations: &[DraftAnnotation],
    stale: &[String],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (_, noted) = crate::thread::annotations::partition_quotes_and_noted_annotations(annotations);
    div()
        .id("composer-annotations-slot")
        .w_full()
        .when(!noted.is_empty(), |slot| {
            slot.flex()
                .flex_col()
                .gap(px(5.))
                .children(noted.into_iter().map(|(num, ann)| {
                    let idx = num - 1;
                    let jump_id = ann.id.clone();
                    let edit_id = ann.id.clone();
                    let remove_id = ann.id.clone();
                    let expired = stale.contains(&ann.id);
                    let quote_preview = if expired {
                        format!("已过期 · {}", ann.compact_quote(52))
                    } else {
                        ann.compact_quote(52)
                    };
                    let note_preview = ann.compact_note(88);

                    div()
                        .id(SharedString::from(format!("composer-ann-card-{idx}")))
                        .w_full()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(if expired {
                            theme.signal_error
                        } else {
                            theme.annotation_amber_line()
                        })
                        .flex()
                        .flex_row()
                        .items_start()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .min_w(px(0.))
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-jump-draft-ann-{idx}"
                                                )))
                                                .px(px(6.))
                                                .h(px(24.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.annotation_amber_soft())
                                                .border_1()
                                                .border_color(theme.annotation_amber_line())
                                                .cursor_pointer()
                                                .hover(|s| {
                                                    s.bg(theme.annotation_amber().opacity(0.25))
                                                })
                                                .active(|s| {
                                                    s.bg(theme.annotation_amber().opacity(0.34))
                                                })
                                                .flex()
                                                .items_center()
                                                .flex_shrink_0()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.jump_to_draft_annotation_by_id(
                                                        &jump_id, cx,
                                                    );
                                                }))
                                                .child(
                                                    div()
                                                        .font_features(theme.tabular_nums())
                                                        .text_size(px(theme.typo.caption_size))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.annotation_amber_ink())
                                                        .child(format!("#{num}")),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_faint)
                                                .truncate()
                                                .child(format!("「{quote_preview}」")),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(note_preview),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-edit-ann-{idx}")))
                                        .w(px(20.))
                                        .h(px(20.))
                                        .rounded(theme.r_chip)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_edit_draft_annotation(
                                                edit_id.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::Pencil.path())
                                                .size(px(11.))
                                                .text_color(theme.text_muted),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-remove-ann-{idx}")))
                                        .w(px(20.))
                                        .h(px(20.))
                                        .rounded(theme.r_chip)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_draft_annotation(remove_id.clone(), cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::X.path())
                                                .size(px(11.))
                                                .text_color(theme.text_faint),
                                        ),
                                ),
                        )
                }))
        })
}

fn render_image_chips_slot(
    theme: &GpuiTheme,
    images: &[ImageAttachment],
    thumbnails: &BTreeMap<String, Arc<Image>>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id("composer-image-chips-slot")
        .w_full()
        .when(!images.is_empty(), |slot| {
            slot.flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .children(images.iter().enumerate().map(|(idx, att)| {
                    let remove_id = att.id.clone();
                    let preview_att = att.clone();
                    let thumb = thumbnails.get(&att.sha256).cloned();
                    let name = att.display_name();
                    let meta_label =
                        format!("{}×{} · {}", att.width, att.height, att.format_size());

                    div()
                        .id(SharedString::from(format!("composer-img-chip-{idx}")))
                        .p(px(5.))
                        .pr(px(7.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .id(SharedString::from(format!("composer-img-preview-{idx}")))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .rounded(theme.r_chip)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.9))
                                .tooltip(|window, cx| {
                                    Tooltip::new("点击预览大图").build(window, cx)
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.preview_draft_image(preview_att.clone(), window, cx);
                                }))
                                .child(
                                    div()
                                        .w(px(44.))
                                        .h(px(44.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.raised)
                                        .border_1()
                                        .border_color(theme.line)
                                        .overflow_hidden()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when_some(thumb, |box_el, thumb_img| {
                                            box_el.child(
                                                img(thumb_img)
                                                    .w(px(44.))
                                                    .h(px(44.))
                                                    .object_fit(ObjectFit::Cover),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .max_w(px(148.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .truncate()
                                                .child(name),
                                        )
                                        .child(
                                            div()
                                                .font_features(theme.tabular_nums())
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_faint)
                                                .truncate()
                                                .child(meta_label),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-remove-img-{idx}")))
                                .w(px(20.))
                                .h(px(20.))
                                .rounded(theme.r_chip)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.remove_draft_image(remove_id.clone(), cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(11.))
                                        .text_color(theme.text_faint),
                                ),
                        )
                }))
        })
}

fn render_file_chips_slot(
    theme: &GpuiTheme,
    files: &[FilePathAttachment],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id("composer-file-chips-slot")
        .w_full()
        .when(!files.is_empty(), |slot| {
            slot.flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .children(files.iter().enumerate().map(|(idx, file)| {
                    let remove_path = file.path.clone();
                    let full_path = file.path.clone();
                    let name = file.display_name();
                    let icon_path = if file.is_dir {
                        IconName::Folder.path()
                    } else {
                        IconName::FileText.path()
                    };

                    div()
                        .id(SharedString::from(format!("composer-tray-file-chip-{idx}")))
                        .p(px(5.))
                        .pl(px(8.))
                        .pr(px(6.))
                        .max_w(px(340.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .tooltip(move |window, cx| {
                            Tooltip::new(full_path.clone()).build(window, cx)
                        })
                        .child(
                            svg()
                                .path(icon_path)
                                .size(px(14.))
                                .flex_shrink_0()
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_faint)
                                        .truncate()
                                        .child(file.path.clone()),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-remove-tray-file-{idx}")))
                                .w(px(20.))
                                .h(px(20.))
                                .rounded(theme.r_chip)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.remove_draft_file(remove_path.clone(), cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(11.))
                                        .text_color(theme.text_faint),
                                ),
                        )
                }))
        })
}

fn render_confirmed_slash_chip_slot(
    theme: &GpuiTheme,
    confirmed: Option<&slash::ConfirmedSlashCommand>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id("composer-confirmed-slash-slot")
        .w_full()
        .when_some(confirmed, |slot, cmd| {
            let summary = cmd.config_summary().map(str::to_string);
            let kind_badge = cmd.kind_badge().to_string();
            slot.flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .id("composer-confirmed-slash-chip")
                        .h(px(30.))
                        .pl(px(8.))
                        .pr(px(5.))
                        .max_w(px(520.))
                        .rounded(theme.r_control)
                        .bg(theme.active)
                        .border_1()
                        .border_color(theme.line_strong)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .px(px(5.))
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
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child(kind_badge),
                                ),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .flex_shrink_0()
                                .child(cmd.display_command()),
                        )
                        .when_some(summary, |chip, cfg| {
                            chip.child(
                                div()
                                    .px(px(6.))
                                    .h(px(24.))
                                    .rounded(theme.r_chip)
                                    .bg(theme.inset)
                                    .border_1()
                                    .border_color(theme.line)
                                    .flex()
                                    .items_center()
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_muted)
                                            .truncate()
                                            .child(cfg),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .id("btn-remove-confirmed-slash-chip")
                                .w(px(17.))
                                .h(px(17.))
                                .rounded(theme.r_chip)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_active_confirmed_slash_command(window, cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(10.5))
                                        .text_color(theme.text_muted),
                                ),
                        ),
                )
        })
}

fn render_reference_chips_slot(
    theme: &GpuiTheme,
    references: &[ThreadReference],
    paired_peers: &[workbench_core::peer::PairedPeerRecord],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id("composer-reference-chips-slot")
        .w_full()
        .when(!references.is_empty(), |slot| {
            slot.flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .children(references.iter().enumerate().map(|(idx, reference)| {
                    let remove_uri = reference.uri.clone();
                    let excerpt_ref = reference.clone();
                    let short_title = format_reference_chip_title(&reference.title);
                    let remote_host_tag = format_reference_host_tag(reference, paired_peers);
                    let pinned_badge = reference.pinned_badge_label();
                    div()
                        .id(SharedString::from(format!("composer-ref-chip-{idx}")))
                        .h(px(30.))
                        .pl(px(6.))
                        .pr(px(4.))
                        .max_w(px(440.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line_strong)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .when_some(remote_host_tag, |chip, host_tag| {
                            chip.child(
                                div()
                                    .px(px(5.))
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
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text_muted)
                                            .child(host_tag),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .px(px(5.))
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
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child(reference.harness.label()),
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
                                .child(short_title),
                        )
                        .when_some(pinned_badge, |chip, seq_label| {
                            chip.child(
                                div()
                                    .px(px(5.))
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
                                            .font(theme.fonts.mono_font.clone())
                                            .font_features(theme.tabular_nums())
                                            .text_size(px(theme.typo.caption_size))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text_muted)
                                            .child(seq_label),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-insert-ref-excerpt-{idx}")))
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.request_insert_thread_reference_excerpt(
                                        excerpt_ref.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("插入摘录"),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-remove-ref-chip-{idx}")))
                                .w(px(16.))
                                .h(px(16.))
                                .rounded(theme.r_chip)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_draft_reference(remove_uri.clone(), cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(10.5))
                                        .text_color(theme.text_faint),
                                ),
                        )
                }))
        })
}

/// Resolves the compact remote host tag (`@<short_name>`) for a remote [`ThreadReference`].
pub fn format_reference_host_tag(
    reference: &ThreadReference,
    paired_peers: &[workbench_core::peer::PairedPeerRecord],
) -> Option<String> {
    reference
        .host_id
        .as_deref()
        .filter(|_| reference.is_remote())
        .map(|hid| {
            let label = paired_peers
                .iter()
                .find(|p| p.host_id == hid)
                .map(|p| p.display_name.as_str())
                .unwrap_or(hid);
            format!("@{}", crate::sidebar::format_short_host_tag(label))
        })
}

/// Formats a concise display label for a Thread Reference Chip without losing readability.
pub fn format_reference_chip_title(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return "未命名会话".to_string();
    }
    const MAX_CHARS: usize = 24;
    let mut chars = trimmed.chars();
    let short: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn render_plus_popover(
    theme: &GpuiTheme,
    (left_px, width_px): (f32, f32),
    list_max_h: f32,
    is_remote: bool,
    pulse_gen: u64,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pulse = crate::theme::motion::sample_popover_pulse(
        "popover-pulse-composer-plus",
        pulse_gen,
        window,
        cx,
    );
    div()
        .id("composer-plus-popover")
        .absolute()
        .bottom_full()
        .left(px(left_px))
        .mb(px(6.0 - 4.0 * (1.0 - pulse)))
        .opacity(0.88 + 0.12 * pulse)
        .w(px(width_px))
        .max_w(px(COMPOSER_PLUS_POPOVER_MAX_WIDTH))
        .p(px(6.))
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_shrink_0()
                .px(px(8.))
                .py(px(4.))
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_faint)
                .truncate()
                .child("插入上下文与指令"),
        )
        .child(
            div()
                .id("composer-plus-popover-list")
                .w_full()
                .min_w(px(0.))
                .max_h(px(list_max_h))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .id("btn-composer-plus-slash")
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_shrink_0()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_slash_menu_manual(window, cx);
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
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.))
                                .child(
                                    div()
                                        .w(px(24.))
                                        .h(px(24.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .flex_shrink_0()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child("/"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child("指令、Skills 与模板"),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("/"),
                        ),
                )
                .child(
                    div()
                        .id("btn-composer-plus-mention")
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_shrink_0()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_mention_menu_manual(window, cx);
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
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.))
                                .child(
                                    div()
                                        .w(px(24.))
                                        .h(px(24.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .flex_shrink_0()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child("@"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child("引用文件 / 会话"),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("@"),
                        ),
                )
                .child(
                    div()
                        .id("btn-composer-plus-tpl-mgr")
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_shrink_0()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_slash_template_manager(window, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            div()
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .child(
                                    svg()
                                        .path(IconName::SlidersHorizontal.path())
                                        .size(px(12.))
                                        .text_color(theme.text_muted),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_muted)
                                .truncate()
                                .child("管理本地 / 模板…"),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_shrink_0()
                .mt(px(2.))
                .px(px(8.))
                .pt(px(5.))
                .pb(px(3.))
                .border_t_1()
                .border_color(theme.line)
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child(if is_remote {
                    "远端会话仅支持文字与会话引用".to_owned()
                } else {
                    crate::shortcut_label("提示：支持 Ctrl+V 直接粘贴截图附件")
                }),
        )
}

fn render_harness_popover(
    theme: &GpuiTheme,
    (left_px, width_px): (f32, f32),
    list_max_h: f32,
    active_harness: HarnessKind,
    pulse_gen: u64,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pulse = crate::theme::motion::sample_popover_pulse(
        "popover-pulse-composer-harness",
        pulse_gen,
        window,
        cx,
    );
    let items = [
        (HarnessKind::Codex, "Codex App Server"),
        (HarnessKind::Pi, "Pi RPC"),
        (HarnessKind::Agy, "agy ACP"),
    ];
    div()
        .id("composer-harness-popover")
        .absolute()
        .bottom_full()
        .left(px(left_px))
        .mb(px(6.0 - 4.0 * (1.0 - pulse)))
        .opacity(0.88 + 0.12 * pulse)
        .w(px(width_px))
        .max_w(px(COMPOSER_HARNESS_POPOVER_MAX_WIDTH))
        .p(px(6.))
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_shrink_0()
                .px(px(8.))
                .py(px(4.))
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_faint)
                .truncate()
                .child("选择新会话引擎"),
        )
        .child(
            div()
                .id("composer-harness-popover-list")
                .w_full()
                .min_w(px(0.))
                .max_h(px(list_max_h))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(items.into_iter().map(|(harness, subtitle)| {
                    let is_selected = harness == active_harness;
                    div()
                        .id(SharedString::from(format!(
                            "btn-composer-harness-opt-{}",
                            harness.code()
                        )))
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_shrink_0()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .when(is_selected, |row| row.bg(theme.active))
                        .when(!is_selected, |row| row.hover(|s| s.bg(theme.hover)))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_new_thread_harness(harness, cx);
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
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.))
                                .child(
                                    svg()
                                        .path(IconName::Bot.path())
                                        .size(px(13.))
                                        .flex_shrink_0()
                                        .text_color(if is_selected {
                                            theme.text
                                        } else {
                                            theme.text_muted
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .flex()
                                        .flex_col()
                                        .gap(px(1.))
                                        .child(
                                            div()
                                                .w_full()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .font_weight(if is_selected {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                })
                                                .text_color(theme.text)
                                                .truncate()
                                                .child(harness.label()),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .font(theme.fonts.mono_font.clone())
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_faint)
                                                .truncate()
                                                .child(subtitle),
                                        ),
                                ),
                        )
                        .when(is_selected, |row| {
                            row.child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(theme.text),
                            )
                        })
                })),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_model_popover(
    theme: &GpuiTheme,
    (left_px, width_px): (f32, f32),
    list_max_h: f32,
    active_harness: HarnessKind,
    models: &[ModelOption],
    selected_id: Option<&str>,
    pulse_gen: u64,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pulse = crate::theme::motion::sample_popover_pulse(
        "popover-pulse-composer-model",
        pulse_gen,
        window,
        cx,
    );
    let harness_label = active_harness.label();
    let is_syncing = cx
        .try_global::<ComposerModelSyncState>()
        .is_some_and(|st| st.syncing_harness == Some(active_harness));
    let refresh_label = if is_syncing {
        format!("同步 {harness_label} 中…")
    } else {
        format!("同步 {harness_label}")
    };
    div()
        .id("composer-model-popover")
        .absolute()
        .bottom_full()
        .left(px(left_px))
        .mb(px(6.0 - 4.0 * (1.0 - pulse)))
        .opacity(0.88 + 0.12 * pulse)
        .w(px(width_px))
        .max_w(px(COMPOSER_MODEL_POPOVER_MAX_WIDTH))
        .p(px(6.))
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_shrink_0()
                .px(px(8.))
                .py(px(4.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(format!("选择 {harness_label} 模型")),
                )
                .child(
                    div()
                        .id("btn-refresh-harness-models")
                        .px(px(6.))
                        .h(px(26.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.refresh_active_harness_models(active_harness, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.))
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .flex_shrink_0()
                                .text_color(theme.text_faint),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(refresh_label),
                        ),
                ),
        )
        .child(
            div()
                .id("composer-model-popover-list")
                .w_full()
                .min_w(px(0.))
                .max_h(px(list_max_h))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(models.iter().map(|opt| {
                    let is_selected = selected_id == Some(opt.id.as_str());
                    let model_id = opt.id.clone();
                    let meta = match opt.context_window_tokens {
                        Some(win) => {
                            format!("{} · {}", opt.harness.label(), format_compact_tokens(win))
                        }
                        None => opt.harness.label().to_string(),
                    };
                    div()
                        .id(SharedString::from(format!("model-opt-{}", opt.id)))
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_shrink_0()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .when(is_selected, |row| row.bg(theme.active))
                        .when(!is_selected, |row| row.hover(|s| s.bg(theme.hover)))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_model(model_id.clone(), cx);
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
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(if is_selected {
                                            gpui::FontWeight::SEMIBOLD
                                        } else {
                                            gpui::FontWeight::NORMAL
                                        })
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(opt.label.clone()),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .truncate()
                                        .child(meta),
                                ),
                        )
                        .when(is_selected, |row| {
                            row.child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(theme.text),
                            )
                        })
                })),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_thinking_popover(
    theme: &GpuiTheme,
    (left_px, width_px): (f32, f32),
    list_max_h: f32,
    active_level: ThinkingLevel,
    available_levels: &[ThinkingLevel],
    pulse_gen: u64,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pulse = crate::theme::motion::sample_popover_pulse(
        "popover-pulse-composer-thinking",
        pulse_gen,
        window,
        cx,
    );
    let levels = if available_levels.is_empty() {
        ThinkingLevel::ALL
    } else {
        available_levels
    };
    div()
        .id("composer-thinking-popover")
        .absolute()
        .bottom_full()
        .left(px(left_px))
        .mb(px(6.0 - 4.0 * (1.0 - pulse)))
        .opacity(0.88 + 0.12 * pulse)
        .w(px(width_px))
        .max_w(px(COMPOSER_THINKING_POPOVER_MAX_WIDTH))
        .p(px(6.))
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_shrink_0()
                .px(px(8.))
                .py(px(4.))
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_faint)
                .truncate()
                .child("思考档位"),
        )
        .child(
            div()
                .id("composer-thinking-popover-list")
                .w_full()
                .min_w(px(0.))
                .max_h(px(list_max_h))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(levels.iter().copied().map(|level| {
                    let is_selected = active_level == level;
                    div()
                        .id(SharedString::from(format!("thinking-opt-{}", level.code())))
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_shrink_0()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .when(is_selected, |row| row.bg(theme.active))
                        .when(!is_selected, |row| row.hover(|s| s.bg(theme.hover)))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_thinking_level(level, cx);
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
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(if is_selected {
                                            gpui::FontWeight::SEMIBOLD
                                        } else {
                                            gpui::FontWeight::NORMAL
                                        })
                                        .text_color(theme.text)
                                        .child(level.label()),
                                )
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .truncate()
                                        .child(level.code()),
                                ),
                        )
                        .when(is_selected, |row| {
                            row.child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(theme.text),
                            )
                        })
                })),
        )
}

fn render_agy_mode_popover(
    theme: &GpuiTheme,
    (left_px, width_px): (f32, f32),
    list_max_h: f32,
    state: &ComposerAgyModeState,
    pulse_gen: u64,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pulse = crate::theme::motion::sample_popover_pulse(
        "popover-pulse-composer-agy-mode",
        pulse_gen,
        window,
        cx,
    );
    let is_codex = state.harness == HarnessKind::Codex;
    let modes = if is_codex {
        if state.available_modes.is_empty() {
            codex_permission_catalog()
        } else {
            state.available_modes.clone()
        }
    } else if state.available_modes.is_empty() {
        AgyModeOption::default_catalog()
    } else {
        AgyModeOption::ensure_dangerously_skip_permissions(state.available_modes.clone())
    };
    let current_is_skip_perms = if is_codex {
        is_codex_full_access_mode(&state.current_mode_id)
    } else {
        AgyModeOption::is_dangerously_skip_permissions_mode_id(&state.current_mode_id)
    };
    let header_title = if is_codex {
        "Codex 权限模式"
    } else {
        "agy 执行模式"
    };
    let status_badge = if is_codex {
        if state.pending_mode_id.is_some() {
            "下一条消息生效…"
        } else if state.is_confirmed {
            "已应用（下一条消息生效）"
        } else {
            "新会话预设"
        }
    } else if state.pending_mode_id.is_some() {
        "等待 ACP 确认…"
    } else if state.is_confirmed {
        if current_is_skip_perms {
            "跳过权限已启用"
        } else {
            "ACP 已确认"
        }
    } else if current_is_skip_perms {
        "新会话预设 · 跳过权限"
    } else {
        "未确认 · 安全默认"
    };

    div()
        .id("composer-agy-mode-popover")
        .absolute()
        .bottom_full()
        .left(px(left_px))
        .mb(px(6.0 - 4.0 * (1.0 - pulse)))
        .opacity(0.88 + 0.12 * pulse)
        .w(px(width_px))
        .max_w(px(COMPOSER_AGY_MODE_POPOVER_MAX_WIDTH))
        .p(px(6.))
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_shrink_0()
                .px(px(8.))
                .py(px(4.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(header_title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(if current_is_skip_perms {
                            theme.signal_error_ink
                        } else if state.is_confirmed {
                            theme.signal_success_ink
                        } else {
                            theme.text_faint
                        })
                        .child(status_badge),
                ),
        )
        .child(
            div()
                .id("composer-agy-mode-popover-list")
                .w_full()
                .min_w(px(0.))
                .max_h(px(list_max_h))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(modes.into_iter().map(|opt| {
                    let is_selected = if is_codex {
                        normalize_codex_permission_mode(&opt.id)
                            .zip(normalize_codex_permission_mode(&state.current_mode_id))
                            .is_some_and(|(a, b)| a == b)
                    } else {
                        opt.id.eq_ignore_ascii_case(&state.current_mode_id)
                            || (AgyModeOption::is_dangerously_skip_permissions_mode_id(&opt.id)
                                && current_is_skip_perms)
                    };
                    let is_auto = if is_codex {
                        normalize_codex_permission_mode(&opt.id).as_deref() == Some(CODEX_MODE_AUTO)
                    } else {
                        AgyModeOption::is_auto_mode_id(&opt.id)
                    };
                    let is_skip_perms = if is_codex {
                        is_codex_full_access_mode(&opt.id)
                    } else {
                        AgyModeOption::is_dangerously_skip_permissions_mode_id(&opt.id)
                    };
                    let disabled = !is_codex && is_auto && !state.allow_auto;
                    let mode_id = opt.id.clone();
                    let label = opt.display_label().to_string();
                    let code_tag = opt.code_tag().to_string();
                    let desc = if disabled {
                        "新会话未确认前禁止自动升权，请先发送进入会话再切换".to_string()
                    } else {
                        opt.description.clone().unwrap_or_default()
                    };
                    let (sel_bg, _, sel_fg) = theme.agy_mode_badge_colors(&opt.id, true);

                    div()
                        .id(SharedString::from(format!("agy-mode-opt-{}", opt.id)))
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex_shrink_0()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .when(disabled, |row| row.opacity(0.55))
                        .when(!disabled, |row| {
                            row.cursor_pointer()
                                .when(is_selected, |r| r.bg(sel_bg))
                                .when(!is_selected, |r| r.hover(|s| s.bg(theme.hover)))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_agy_session_mode(mode_id.clone(), cx);
                                }))
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .max_w_full()
                                                .overflow_hidden()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .font_weight(if is_selected {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                })
                                                .text_color(if is_selected {
                                                    sel_fg
                                                } else if is_skip_perms {
                                                    theme.signal_error_ink
                                                } else if is_auto && !disabled {
                                                    theme.signal_pending_ink
                                                } else {
                                                    theme.text
                                                })
                                                .truncate()
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .min_w(px(0.))
                                                .max_w_full()
                                                .overflow_hidden()
                                                .font(theme.fonts.mono_font.clone())
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(if is_skip_perms {
                                                    theme.signal_error_ink.opacity(0.85)
                                                } else {
                                                    theme.text_faint
                                                })
                                                .truncate()
                                                .child(code_tag),
                                        ),
                                )
                                .when(!desc.is_empty(), |col| {
                                    col.child(
                                        div()
                                            .w_full()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(if is_skip_perms {
                                                theme.signal_error_ink.opacity(0.8)
                                            } else {
                                                theme.text_faint
                                            })
                                            .child(desc),
                                    )
                                }),
                        )
                        .when(is_selected && !disabled, |row| {
                            row.child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(sel_fg),
                            )
                        })
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_reserves_editor_padding_and_toolbar_gap_before_adding_a_row() {
        let padding = 2.0 * f32::from(gpui_component::Size::default().input_py());
        let fixed = 2.0 * (1.0 + 3.0) + 40.0 + 4.0 + padding + COMPOSER_USAGE_BAR_HEIGHT;
        assert_eq!(COMPOSER_FIXED_CHROME_HEIGHT, fixed);

        let six_rows = 144.0 + fixed + 6.0 * 24.0;
        let geometry = |h| compute_composer_geometry(h, 24.0, fixed, 0.0, false);
        let full = geometry(six_rows);
        assert_eq!(full.max_rows, 6);
        assert_eq!(
            textarea_frame_height(full.min_height(), 1.0),
            48.0 + padding
        );
        assert_eq!(
            textarea_frame_height(full.max_height(), 1.0),
            144.0 + padding
        );
        assert_eq!(geometry(six_rows - 1.0).max_rows, 5);
    }

    #[test]
    fn composer_matches_gpui_row_and_device_pixel_rounding() {
        let fixed = COMPOSER_FIXED_CHROME_HEIGHT;
        let geom = compute_composer_geometry(fixed + 78.0, 25.5, fixed, 0.0, true);
        assert_eq!(geom.max_rows, 3);
        assert_eq!(geom.max_height(), 78.0);
        assert_eq!(textarea_frame_height(geom.max_height(), 1.25), 78.4 + 16.0);
    }

    #[test]
    fn measured_toolbar_keeps_anchors_and_reduces_low_priority_controls_first() {
        let canvas = ComposerPopoverViewportState {
            main_width: 784.,
            content_width: MAIN_CONTENT_DEFAULT_WIDTH,
            viewport_height: 680.,
            is_drawer_mode: false,
        };
        assert_eq!(
            estimate_composer_host_width(ComposerPlacement::BottomDock, canvas),
            752.
        );

        let default_chrome = toolbar_fixed_chrome(false, false, true, 0.0);
        assert_eq!(default_chrome, 140.0);
        let queue_chrome = toolbar_fixed_chrome(true, false, true, 0.0);
        assert_eq!(queue_chrome, 180.0);
        let pending_stop_chrome = toolbar_fixed_chrome(false, true, true, 64.0);
        assert_eq!(pending_stop_chrome, 208.0);

        // Wide dock: model, thinking, permission mode AND enter_hint ("运行中 · 可输入排队")
        // all fit with safety breathing room and zero overlap.
        let wide = toolbar_layout(752., default_chrome, 0., 205., 82., 106., 130.);
        assert_eq!(wide.model, 205.);
        assert_eq!(wide.thinking, 82.);
        assert_eq!(wide.mode, 106.);
        assert_eq!(wide.enter_hint, 130.);
        assert!(wide.used_width(default_chrome) + TOOLBAR_HINT_SAFETY_MARGIN <= 752.);

        // Medium dock: enter_hint hides FIRST before model, thinking, or permission mode is touched.
        let medium = toolbar_layout(620., default_chrome, 0., 205., 82., 106., 130.);
        assert_eq!(medium.enter_hint, 0.);
        assert_eq!(medium.model, 205.);
        assert_eq!(medium.thinking, 82.);
        assert_eq!(medium.mode, 106.);
        assert!(medium.used_width(default_chrome) <= 620.);

        // Running with Queue + Stop buttons active: enter_hint hides before shrinking model or
        // clipping the permission ("跳过权限确认") button.
        let running_queue = toolbar_layout(660., queue_chrome, 0., 205., 82., 106., 130.);
        assert_eq!(running_queue.enter_hint, 0.);
        assert_eq!(running_queue.mode, 106.);
        assert!(running_queue.used_width(queue_chrome) <= 660.);

        // Narrower dock: model shrinks next while permission mode stays full-width.
        let narrow = toolbar_layout(460., default_chrome, 0., 205., 82., 106., 130.);
        assert_eq!(narrow.enter_hint, 0.);
        assert!(narrow.model > 0. && narrow.model < 205.);
        assert_eq!(narrow.mode, 106.);
        assert!(narrow.used_width(default_chrome) <= 460.);

        // Exhaustive width sweep across BottomDock, CenteredEmpty, and dynamic right buttons:
        // total toolbar width must NEVER exceed host width, and enter_hint must NEVER appear
        // unless every interactive control fits at full width with safety margin.
        let scenarios = [
            (default_chrome, 0.0_f32),
            (queue_chrome, 0.0_f32),
            (pending_stop_chrome, 0.0_f32),
            (default_chrome, 76.0_f32),
        ];
        for (chrome, harness_w) in scenarios {
            for width in 240..=752 {
                let host = width as f32;
                let layout = toolbar_layout(host, chrome, harness_w, 240., 90., 120., 148.);
                assert!(
                    layout.used_width(chrome) <= host + 0.001,
                    "overflow at host={host} chrome={chrome} harness={harness_w}: used={}",
                    layout.used_width(chrome)
                );
                assert!(
                    layout.mode > 0.,
                    "permission/mode button must remain visible at host={host}"
                );
                if layout.enter_hint > 0. {
                    assert_eq!(layout.model, 240.);
                    assert_eq!(layout.thinking, 90.);
                    assert_eq!(layout.mode, 120.);
                    assert_eq!(layout.harness, harness_w);
                    assert!(
                        layout.used_width(chrome) + TOOLBAR_HINT_SAFETY_MARGIN <= host + 0.001,
                        "enter_hint lacked safety margin at host={host}"
                    );
                }
            }
        }
    }

    #[test]
    fn wo_011_bottom_toolbar_omits_quick_insert_and_target_chip_while_preserving_plus_and_harness()
    {
        let prod_src = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("composer production source before #[cfg(test)]");

        // Bottom toolbar must no longer render `@`, `/`, or `发送至 ...` target chip.
        assert!(!prod_src.contains("\"dock-mention\""));
        assert!(!prod_src.contains("\"dock-slash\""));
        assert!(!prod_src.contains("\"composer-target\""));
        assert!(!prod_src.contains("发送至 {}"));

        // Left `+` button, `+` popover `@`/`/` items, and empty-state harness selector stay intact.
        assert!(prod_src.contains("btn-composer-plus-empty"));
        assert!(prod_src.contains("btn-composer-plus-dock"));
        assert!(prod_src.contains("btn-composer-plus-slash"));
        assert!(prod_src.contains("btn-composer-plus-mention"));
        assert!(prod_src.contains("btn-composer-harness-empty"));

        // Toolbar controls container stays unified; redundant `composer-enter-action-hint` is removed (`WO-104`).
        assert!(prod_src.contains("composer-toolbar-controls"));
        assert!(!prod_src.contains("composer-enter-action-hint"));
    }

    #[test]
    fn status_strip_omits_unmeasured_metrics_and_formats_real_values() {
        let empty = TurnMetrics::empty();
        let (left_empty, right_empty) = format_composer_status_strip(&empty, None, None, true);
        assert_eq!(left_empty, "新会话草稿");
        assert!(!left_empty.contains("0s"));
        assert!(!left_empty.contains("上下文"));
        assert_eq!(right_empty, "本机");

        let real = TurnMetrics {
            elapsed_secs: Some(14),
            context_used_tokens: Some(38_400),
            context_window_tokens: Some(200_000),
        };
        let (left_real, right_remote) =
            format_composer_status_strip(&real, Some("运行中"), Some("办公室主机"), false);
        assert_eq!(left_real, "运行中 · 运行 14s · 上下文 38.4k / 200k (19%)");
        assert_eq!(right_remote, "@办公室主机");
    }

    #[test]
    fn reference_chip_title_truncates_cleanly_and_handles_empty() {
        assert_eq!(format_reference_chip_title("   "), "未命名会话");
        assert_eq!(format_reference_chip_title("短标题"), "短标题");
        let long = "这是一个非常非常非常非常非常非常非常非常长的子会话标题用于测试截断";
        let formatted = format_reference_chip_title(long);
        assert!(formatted.ends_with('…'));
        assert_eq!(formatted.chars().count(), 25);
    }

    #[test]
    fn wo_032_reference_host_tag_resolves_paired_peer_display_name_and_local_none() {
        use workbench_core::peer::PairedPeerRecord;

        let local_ref = ThreadReference::local("thr-local-1", "本地会话", HarnessKind::Pi);
        let remote_named =
            ThreadReference::remote("wb-office-01", "rthr-1", "远端会话", HarnessKind::Codex);
        let remote_fallback = ThreadReference::remote(
            "wb-unlisted-host-abcdef",
            "rthr-2",
            "未命名节点会话",
            HarnessKind::Agy,
        );
        let peers = vec![PairedPeerRecord {
            host_id: "wb-office-01".into(),
            display_name: "Office Workstation".into(),
            cert_sha256: "a".repeat(64),
            endpoints: vec!["100.64.0.10:49152".into()],
            relay_url: None,
            paired_at_ms: 1000,
            updated_at_ms: 2000,
            revoked: false,
        }];

        assert_eq!(format_reference_host_tag(&local_ref, &peers), None);
        assert_eq!(
            format_reference_host_tag(&remote_named, &peers),
            Some("@Office Works…".to_string())
        );
        let fallback_tag = format_reference_host_tag(&remote_fallback, &peers)
            .expect("remote fallback tag must be present");
        assert!(fallback_tag.starts_with('@'));
        assert!(fallback_tag.ends_with('…'));
    }

    #[test]
    fn manual_excerpt_insertion_formats_quote_and_bumps_draft_version() {
        use workbench_core::model::{
            WorkbenchStore, append_excerpt_to_draft_text, format_manual_thread_excerpt_block,
        };

        let mut store = WorkbenchStore::with_demo_data();
        let active_id = store.active_thread_id.clone();
        let chip = ThreadReference::local("thr-ref-9", "排障记录", HarnessKind::Codex);
        let p1 = store
            .attach_draft_reference(active_id.as_deref(), chip.clone())
            .expect("attach chip");
        let v1 = p1.version;

        let block = format_manual_thread_excerpt_block(
            &chip.title,
            &chip.canonical_uri(),
            "根因是未关闭旧句柄。",
            true,
        );
        assert!(block.contains("thread://thr-ref-9"));
        assert!(block.contains("已按字节上限截断"));

        let merged = append_excerpt_to_draft_text("请继续核对：", &block);
        let p2 = store.set_draft_text(active_id.as_deref(), merged.clone());
        assert_eq!(p2.version, v1 + 1);
        assert_eq!(p2.references.len(), 1);
        assert!(p2.text.contains("根因是未关闭旧句柄。"));
    }

    #[test]
    fn cross_host_reference_chip_canonical_uri_dedup_draft_version_and_offline_cached_excerpt() {
        use workbench_core::model::{
            SequencedTranscriptItem, ThreadRunState, TranscriptItem, TranscriptPage,
            WorkbenchStore, append_excerpt_to_draft_text, format_manual_thread_excerpt_block,
        };
        use workbench_core::peer::RemoteThreadSummary;

        let mut store = WorkbenchStore::with_demo_data();
        let active_local = store.active_thread_id.clone();

        let remote_summary = RemoteThreadSummary {
            host_id: "wb-office-01".into(),
            shared_workspace_id: "sws-alpha".into(),
            thread_id: "rthr-42".into(),
            title: "远端性能优化报告".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 3000,
            total_transcript_items: 1,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let remote_ref = remote_summary.to_reference();
        assert!(remote_ref.is_remote());
        assert_eq!(remote_ref.uri, "thread://wb-office-01/rthr-42");
        assert_eq!(remote_ref.canonical_uri(), "thread://wb-office-01/rthr-42");

        // Drag/right-click remote thread into local composer: bumps draft_version and deduplicates.
        let p1 = store
            .attach_draft_reference(active_local.as_deref(), remote_ref.clone())
            .expect("attach remote chip");
        assert_eq!(p1.version, 1);
        assert_eq!(p1.references.len(), 1);
        assert_eq!(
            p1.references[0].canonical_uri(),
            "thread://wb-office-01/rthr-42"
        );
        assert!(
            store
                .attach_draft_reference(active_local.as_deref(), remote_ref.clone())
                .is_none(),
            "duplicate cross-host chip must be deduplicated"
        );
        assert_eq!(store.draft_version_for(active_local.as_deref()), 1);

        // Open remote thread to cache a local view, then verify bounded offline excerpt insertion.
        store.apply_remote_thread_opened(
            "wb-office-01".into(),
            remote_summary,
            TranscriptPage {
                thread_id: "rthr-42".into(),
                items: vec![SequencedTranscriptItem {
                    item_seq: 1,
                    item: TranscriptItem::assistant(
                        "r-ans-1",
                        "优化后 Release 私有工作集降至 24.1 MiB。",
                        "刚刚",
                        false,
                    ),
                }],
                earliest_seq: Some(1),
                latest_seq: Some(1),
                total_items: 1,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            },
            101,
        );
        let (snippet, seq, truncated) = store
            .extract_cached_remote_excerpt(&remote_ref, 512)
            .expect("offline cached excerpt available");
        assert_eq!(seq, Some(1));
        assert!(!truncated);
        assert!(snippet.contains("24.1 MiB"));

        let remote_draft_key = store.active_composer_draft_key();
        let block = format_manual_thread_excerpt_block(
            &remote_ref.title,
            &remote_ref.canonical_uri(),
            &snippet,
            truncated,
        );
        assert!(block.contains("thread://wb-office-01/rthr-42"));
        let p_remote = store.set_draft_text(
            remote_draft_key.as_deref(),
            append_excerpt_to_draft_text("", &block),
        );
        assert_eq!(p_remote.version, 1);
        assert!(p_remote.text.contains("24.1 MiB"));
    }

    #[test]
    fn v3_09_composer_agy_mode_capsule_visibility_respects_harness_and_remote_boundary() {
        use workbench_core::model::{
            CODEX_MODE_ASK, CODEX_MODE_AUTO, CODEX_MODE_FULL_ACCESS, ThreadRunState,
            TranscriptPage, WorkbenchStore,
        };
        use workbench_core::peer::RemoteThreadSummary;

        let mut store = WorkbenchStore::with_demo_data();
        let fonts = crate::theme::FontConfig {
            ui_font: gpui::Font {
                family: SharedString::from("Segoe UI"),
                features: gpui::FontFeatures::default(),
                fallbacks: Some(gpui::FontFallbacks::default()),
                weight: gpui::FontWeight::NORMAL,
                style: gpui::FontStyle::Normal,
            },
            mono_font: gpui::Font {
                family: SharedString::from("Consolas"),
                features: gpui::FontFeatures::default(),
                fallbacks: Some(gpui::FontFallbacks::default()),
                weight: gpui::FontWeight::NORMAL,
                style: gpui::FontStyle::Normal,
            },
        };
        let theme = crate::theme::GpuiTheme::new(workbench_core::theme::ThemeMode::Dark, fonts);

        // 1. Local Codex draft: shows 3-tier permission capsule (`codex-ask` / `codex-auto` / `codex-full-access`)
        //    and NEVER fabricates agy's `--dangerously-skip-permissions` option.
        store.start_new_thread_with_harness(None, HarnessKind::Codex);
        assert!(store.active_agy_mode_view().is_none());
        let codex_state = ComposerAgyModeState::from_view(
            HarnessKind::Codex,
            store.active_codex_permission_view(),
            None,
        );
        assert!(codex_state.visible);
        assert_eq!(codex_state.harness, HarnessKind::Codex);
        assert_eq!(codex_state.current_label(), "默认");
        assert!(!codex_state.is_confirmed);
        assert!(codex_state.allow_auto);
        let codex_ids: Vec<&str> = codex_state
            .available_modes
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(
            codex_ids,
            vec![CODEX_MODE_ASK, CODEX_MODE_AUTO, CODEX_MODE_FULL_ACCESS]
        );
        store
            .set_codex_new_thread_permission_pref(Some(CODEX_MODE_FULL_ACCESS))
            .expect("new codex draft must accept codex-full-access");
        let codex_full = ComposerAgyModeState::from_view(
            HarnessKind::Codex,
            store.active_codex_permission_view(),
            None,
        );
        assert_eq!(codex_full.current_mode_id, CODEX_MODE_FULL_ACCESS);
        assert_eq!(codex_full.current_label(), "完全访问");
        let (_, _, codex_full_fg) = theme.agy_mode_badge_colors(CODEX_MODE_FULL_ACCESS, false);
        let (_, _, codex_auto_fg) = theme.agy_mode_badge_colors(CODEX_MODE_AUTO, false);
        let (_, _, codex_ask_fg) = theme.agy_mode_badge_colors(CODEX_MODE_ASK, false);
        assert_eq!(codex_full_fg, theme.signal_error_ink);
        assert_eq!(codex_auto_fg, theme.signal_pending_ink);
        assert_eq!(codex_ask_fg, theme.text_muted);

        // 2. Pi thread: permission mode capsule MUST stay hidden.
        store.start_new_thread_with_harness(None, HarnessKind::Pi);
        assert!(store.active_agy_mode_view().is_none());
        assert!(store.active_codex_permission_view().is_none());
        let pi_state = ComposerAgyModeState::from_view(HarnessKind::Pi, None, None);
        assert!(!pi_state.visible);
        assert_eq!(pi_state.harness, HarnessKind::Pi);

        // 3. Local Agy unconfirmed new thread: visible, safe default, auto disallowed,
        //    but `--dangerously-skip-permissions` MUST be visible and selectable (`WO-002`).
        store.start_new_thread_with_harness(None, HarnessKind::Agy);
        let agy_draft_state = ComposerAgyModeState::from_view(
            HarnessKind::Agy,
            store.active_agy_mode_view(),
            None,
        );
        assert!(agy_draft_state.visible);
        assert_eq!(agy_draft_state.harness, HarnessKind::Agy);
        assert_eq!(agy_draft_state.current_mode_id, "default");
        assert_eq!(agy_draft_state.current_label(), "Default");
        assert!(!agy_draft_state.is_confirmed);
        assert!(!agy_draft_state.allow_auto);
        assert_eq!(agy_draft_state.available_modes.len(), 5);
        let skip_opt = agy_draft_state
            .available_modes
            .iter()
            .find(|m| AgyModeOption::is_dangerously_skip_permissions_mode_id(&m.id))
            .expect("default catalog must include dangerously-skip-permissions");
        assert_eq!(skip_opt.code_tag(), "--dangerously-skip-permissions");
        assert!(!AgyModeOption::is_auto_mode_id(&skip_opt.id));

        // Selecting `--dangerously-skip-permissions` on an unconfirmed new draft succeeds and
        // updates capsule label & danger badge colors.
        store
            .set_agy_new_thread_mode_pref("dangerously-skip-permissions")
            .expect("new agy draft must allow selecting dangerously-skip-permissions");
        let skip_draft_state = ComposerAgyModeState::from_view(
            HarnessKind::Agy,
            store.active_agy_mode_view(),
            None,
        );
        assert_eq!(
            skip_draft_state.current_mode_id,
            "dangerously-skip-permissions"
        );
        assert_eq!(skip_draft_state.current_label(), "跳过权限确认");
        let (skip_bg, _, skip_fg) =
            theme.agy_mode_badge_colors(&skip_draft_state.current_mode_id, false);
        let (default_bg, _, default_fg) = theme.agy_mode_badge_colors("default", false);
        assert_ne!(skip_bg, default_bg);
        assert_ne!(skip_fg, default_fg);
        assert_eq!(skip_fg, theme.signal_error_ink);

        // 4. Remote Agy / Codex threads: MUST hide local permission mode capsule to prevent remote escalation.
        let remote_agy = RemoteThreadSummary {
            host_id: "wb-remote-01".into(),
            shared_workspace_id: "sws-alpha".into(),
            thread_id: "rthr-agy-1".into(),
            title: "远端 agy 会话".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 4000,
            total_transcript_items: 0,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        store.apply_remote_thread_opened(
            "wb-remote-01".into(),
            remote_agy,
            TranscriptPage {
                thread_id: "rthr-agy-1".into(),
                items: Vec::new(),
                earliest_seq: None,
                latest_seq: None,
                total_items: 0,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            },
            77,
        );
        assert_eq!(store.active_harness(), HarnessKind::Agy);
        let remote_state = ComposerAgyModeState::from_view(
            HarnessKind::Agy,
            store.active_agy_mode_view(),
            None,
        );
        assert!(
            !remote_state.visible,
            "remote agy thread must hide local agy mode escalation capsule"
        );
        assert!(store.active_codex_permission_view().is_none());
    }

    #[test]
    fn wo_014_composer_placeholder_and_queued_preview_formatting() {
        assert_eq!(
            build_composer_placeholder(false, 0),
            COMPOSER_PLACEHOLDER_DEFAULT
        );
        assert_eq!(
            build_composer_placeholder(true, 0),
            COMPOSER_PLACEHOLDER_RUNNING
        );
        assert_eq!(
            build_composer_placeholder(true, 2),
            COMPOSER_PLACEHOLDER_QUEUED
        );
        assert_eq!(
            build_composer_placeholder(false, 1),
            COMPOSER_PLACEHOLDER_QUEUED
        );

        let slash = slash::ConfirmedSlashCommand {
            name: "review".into(),
            kind: slash::ConfirmedSlashKind::AgyCommand,
        };
        assert_eq!(
            format_queued_message_preview("第一行\n  第二行", None, 0, 0, 0),
            "第一行 第二行"
        );
        assert_eq!(
            format_queued_message_preview("检查边界", Some(&slash), 1, 0, 0),
            "/review 检查边界"
        );
        assert_eq!(
            format_queued_message_preview("   ", Some(&slash), 0, 0, 0),
            "/review"
        );
        assert_eq!(
            format_queued_message_preview("   ", None, 2, 1, 1),
            "2 张图片 · 1 条批注 · 1 个引用"
        );
    }

    #[test]
    fn wo_016_popover_layout_constants_and_viewport_clamping() {
        const _: () = assert!(COMPOSER_MODEL_CAPSULE_MAX_WIDTH >= 200.0);
        const _: () = assert!(COMPOSER_MODEL_CAPSULE_MAX_WIDTH <= 260.0);
        const _: () = assert!(COMPOSER_MODEL_POPOVER_WIDTH >= 360.0);
        const _: () = assert!(COMPOSER_MODEL_POPOVER_WIDTH <= COMPOSER_MODEL_POPOVER_MAX_WIDTH);
        const _: () = assert!(COMPOSER_AGY_MODE_POPOVER_WIDTH >= 380.0);
        const _: () =
            assert!(COMPOSER_AGY_MODE_POPOVER_WIDTH <= COMPOSER_AGY_MODE_POPOVER_MAX_WIDTH);

        assert_eq!(COMPOSER_PRIMARY_BTN_WIDTH, 32.0);
        assert_eq!(COMPOSER_MODEL_CAPSULE_MAX_WIDTH, 240.0);
        assert_eq!(COMPOSER_MODEL_POPOVER_MAX_WIDTH, 420.0);
        assert_eq!(COMPOSER_MODEL_POPOVER_LIST_MAX_HEIGHT, 320.0);
        assert_eq!(COMPOSER_AGY_MODE_POPOVER_MAX_WIDTH, 420.0);
        assert_eq!(COMPOSER_AGY_MODE_POPOVER_LIST_MAX_HEIGHT, 360.0);

        // Wide host preserves preferred width and left offset when it fits cleanly.
        let (left_wide, width_wide) = clamp_composer_popover_horizontal(
            44.0,
            COMPOSER_MODEL_POPOVER_WIDTH,
            COMPOSER_MODEL_POPOVER_MAX_WIDTH,
            720.0,
        );
        assert_eq!(left_wide, 44.0);
        assert_eq!(width_wide, COMPOSER_MODEL_POPOVER_WIDTH);
        assert!(left_wide + width_wide <= 720.0);

        // Agy mode popover anchored on right-hand capsule shifts left so it never overflows host.
        let (left_agy, width_agy) = clamp_composer_popover_horizontal(
            306.0,
            COMPOSER_AGY_MODE_POPOVER_WIDTH,
            COMPOSER_AGY_MODE_POPOVER_MAX_WIDTH,
            620.0,
        );
        assert_eq!(width_agy, COMPOSER_AGY_MODE_POPOVER_WIDTH);
        assert_eq!(left_agy, 220.0);
        assert!(left_agy + width_agy <= 620.0);

        // Ultra-narrow pane shrinks popover width to host width and clamps left to 0.
        let (left_narrow, width_narrow) = clamp_composer_popover_horizontal(
            122.0,
            COMPOSER_MODEL_POPOVER_WIDTH,
            COMPOSER_MODEL_POPOVER_MAX_WIDTH,
            320.0,
        );
        assert_eq!(left_narrow, 0.0);
        assert_eq!(width_narrow, 320.0);

        // Standard 900px viewport preserves full scroll max-height; compact 480px viewport clamps safely.
        assert_eq!(
            clamp_composer_popover_list_max_height(
                COMPOSER_MODEL_POPOVER_LIST_MAX_HEIGHT,
                900.0,
                ComposerPlacement::BottomDock,
            ),
            320.0
        );
        let compact_h = clamp_composer_popover_list_max_height(
            COMPOSER_MODEL_POPOVER_LIST_MAX_HEIGHT,
            480.0,
            ComposerPlacement::BottomDock,
        );
        assert!((180.0..=240.0).contains(&compact_h));

        let empty_host = estimate_composer_host_width(
            ComposerPlacement::CenteredEmpty,
            ComposerPopoverViewportState {
                main_width: 900.0,
                content_width: MAIN_CONTENT_DEFAULT_WIDTH,
                viewport_height: 900.0,
                is_drawer_mode: false,
            },
        );
        assert_eq!(empty_host, 720.0);

        // Dynamic main content width expands both BottomDock and CenteredEmpty host widths cleanly.
        let widened_viewport = ComposerPopoverViewportState {
            main_width: 1200.0,
            content_width: 1000.0,
            viewport_height: 900.0,
            is_drawer_mode: false,
        };
        assert_eq!(
            estimate_composer_host_width(ComposerPlacement::BottomDock, widened_viewport),
            1032.0
        );
        assert_eq!(
            estimate_composer_host_width(ComposerPlacement::CenteredEmpty, widened_viewport),
            1000.0
        );

        let narrowed_viewport = ComposerPopoverViewportState {
            main_width: 1200.0,
            content_width: 520.0,
            viewport_height: 900.0,
            is_drawer_mode: false,
        };
        assert_eq!(
            estimate_composer_host_width(ComposerPlacement::BottomDock, narrowed_viewport),
            552.0
        );
        assert_eq!(
            estimate_composer_host_width(ComposerPlacement::CenteredEmpty, narrowed_viewport),
            520.0
        );
    }

    #[test]
    fn wo_016_popovers_enforce_overflow_scroll_truncation_and_icon_only_primary_buttons() {
        let prod_src = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("composer production source before #[cfg(test)]");

        // All 5 composer popovers must have overflow_hidden, min_w(px(0.)), max_h, and overflow_y_scroll.
        let popover_fns = [
            (
                "fn render_plus_popover(",
                "fn render_harness_popover(",
                "composer-plus-popover-list",
            ),
            (
                "fn render_harness_popover(",
                "fn render_model_popover(",
                "composer-harness-popover-list",
            ),
            (
                "fn render_model_popover(",
                "fn render_thinking_popover(",
                "composer-model-popover-list",
            ),
            (
                "fn render_thinking_popover(",
                "fn render_agy_mode_popover(",
                "composer-thinking-popover-list",
            ),
            (
                "fn render_agy_mode_popover(",
                "",
                "composer-agy-mode-popover-list",
            ),
        ];
        for (start_marker, end_marker, list_id) in popover_fns {
            let start = prod_src
                .find(start_marker)
                .unwrap_or_else(|| panic!("missing {start_marker}"));
            let section = if end_marker.is_empty() {
                &prod_src[start..]
            } else {
                let end = prod_src[start..]
                    .find(end_marker)
                    .map(|off| start + off)
                    .unwrap_or_else(|| panic!("missing {end_marker}"));
                &prod_src[start..end]
            };
            assert!(
                section.contains(list_id),
                "{start_marker} missing {list_id}"
            );
            assert!(
                section.contains(".overflow_hidden()"),
                "{start_marker} missing .overflow_hidden()"
            );
            assert!(
                section.contains(".min_w(px(0.))"),
                "{start_marker} missing .min_w(px(0.))"
            );
            assert!(
                section.contains(".max_h("),
                "{start_marker} missing .max_h("
            );
            assert!(
                section.contains(".overflow_y_scroll()"),
                "{start_marker} missing .overflow_y_scroll()"
            );
            assert!(
                section.contains(".flex_shrink_0()"),
                "{start_marker} missing .flex_shrink_0()"
            );
            assert!(
                section.contains(".truncate()"),
                "{start_marker} missing .truncate()"
            );
        }

        // Agy mode popover must wrap long `label + code_tag` rows instead of overflowing right.
        let agy_start = prod_src
            .find("fn render_agy_mode_popover(")
            .expect("render_agy_mode_popover");
        let agy_section = &prod_src[agy_start..];
        assert!(agy_section.contains(".flex_wrap()"));

        // Bottom toolbar model capsule must clamp width and truncate long names.
        assert!(prod_src.contains(".max_w(px(COMPOSER_MODEL_CAPSULE_MAX_WIDTH))"));

        // Right-side Send / Queue / Stop primary actions must be icon-only with clear tooltips.
        assert!(prod_src.contains("COMPOSER_SEND_TOOLTIP"));
        assert!(prod_src.contains("COMPOSER_QUEUE_TOOLTIP"));
        assert!(prod_src.contains("COMPOSER_STOP_TOOLTIP"));
        assert!(!prod_src.contains(".child(\"发送\")"));
        assert!(!prod_src.contains(".child(\"排队\")"));
        assert!(!prod_src.contains(".child(\"停止\")"));
        assert!(!prod_src.contains(".child(\"发送中…\")"));
    }

    #[test]
    fn wo_016_model_button_reuses_sidebar_harness_icon_and_budgets_icon_width() {
        use crate::sidebar::SidebarHarnessIcon;

        // Width budgeting must include both leading Harness icon size and icon-to-label gap,
        // while still capping cleanly at `COMPOSER_MODEL_CAPSULE_MAX_WIDTH`.
        assert_eq!(
            COMPOSER_MODEL_ICON_EXTRA_WIDTH,
            COMPOSER_MODEL_ICON_SIZE + COMPOSER_MODEL_ICON_GAP
        );
        assert_eq!(TOOLBAR_MODEL_MIN_WIDTH, 80.0 + COMPOSER_MODEL_ICON_EXTRA_WIDTH);
        assert_eq!(
            model_control_width_from_text_width(100.0, COMPOSER_MODEL_CAPSULE_MAX_WIDTH),
            100.0 + 16.0 + COMPOSER_MODEL_ICON_EXTRA_WIDTH
        );
        assert_eq!(
            model_control_width_from_text_width(300.0, COMPOSER_MODEL_CAPSULE_MAX_WIDTH),
            COMPOSER_MODEL_CAPSULE_MAX_WIDTH
        );

        // Verify `toolbar_layout` preserves the icon-inclusive minimum width before dropping
        // thinking, and keeps zero overflow across the full width sweep.
        let default_chrome = toolbar_fixed_chrome(false, false, true, 0.0);
        let model_w = model_control_width_from_text_width(120.0, COMPOSER_MODEL_CAPSULE_MAX_WIDTH);
        let before_drop_thinking =
            toolbar_layout(450.0, default_chrome, 0.0, model_w, 82.0, 106.0, 130.0);
        assert_eq!(before_drop_thinking.enter_hint, 0.0);
        assert_eq!(before_drop_thinking.thinking, 82.0);
        assert!(before_drop_thinking.model >= TOOLBAR_MODEL_MIN_WIDTH);
        assert!(before_drop_thinking.used_width(default_chrome) <= 450.0);

        // Dropping below the icon-inclusive minimum collapses thinking first and restores model width.
        let after_drop_thinking =
            toolbar_layout(430.0, default_chrome, 0.0, model_w, 82.0, 106.0, 130.0);
        assert_eq!(after_drop_thinking.thinking, 0.0);
        assert_eq!(after_drop_thinking.model, model_w);
        assert_eq!(after_drop_thinking.mode, 106.0);
        assert!(after_drop_thinking.used_width(default_chrome) <= 430.0);

        // All 4 engine/model variants resolve to the shared sidebar icon identities.
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(HarnessKind::Codex, Some("gpt-5.3")),
            SidebarHarnessIcon::Codex
        );
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(
                HarnessKind::Agy,
                Some("gemini-4-neon-high")
            ),
            SidebarHarnessIcon::AgyGemini
        );
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(HarnessKind::Pi, Some("claude-sonnet-4")),
            SidebarHarnessIcon::Claude
        );
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(HarnessKind::Pi, Some("gpt-5.3")),
            SidebarHarnessIcon::Pi
        );

        // Production source must reuse sidebar's `SidebarHarnessIcon` + `render_harness_icon`
        // (no duplicated inline SVG paths) and measure model button with `measure_model_control`.
        let prod_src = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("composer production source before #[cfg(test)]");
        assert!(prod_src.contains("SidebarHarnessIcon::from_harness_and_model("));
        assert!(prod_src.contains("crate::sidebar::render_harness_icon("));
        assert!(prod_src.contains("fn model_menu_button("));
        assert!(prod_src.contains("measure_model_control("));
        assert!(!prod_src.contains("HARNESS_SVG_"));
    }

    #[test]
    fn wo_104_scheme_a_unified_dock_top_cap_queue_drawer_and_toolbar_guards() {
        // 1. CenteredEmpty never displays the Unified Dock top cap.
        let running_status = ComposerDockStatusState {
            thread_id: "thr-run".into(),
            active: true,
            elapsed_secs: 15,
            waiting_user: false,
            has_active_tools: true,
            footer_key: "running-footer:thr-run:u1".into(),
            pending_summary: None,
        };
        let empty_cap = build_dock_cap_presentation(
            ComposerPlacement::CenteredEmpty,
            &running_status,
            2,
            true,
            true,
        );
        assert_eq!(empty_cap.kind, DockCapKind::Hidden);

        // 2. Idle BottomDock with empty queue collapses the top cap cleanly (0 height).
        let idle_status = ComposerDockStatusState {
            thread_id: "thr-idle".into(),
            ..Default::default()
        };
        assert_eq!(
            build_dock_cap_presentation(
                ComposerPlacement::BottomDock,
                &idle_status,
                0,
                false,
                true,
            )
            .kind,
            DockCapKind::Hidden
        );

        // 3. Running with active tools routes to WO-095 HUMOR_RUNNING; humor off falls back cleanly.
        let run_cap = build_dock_cap_presentation(
            ComposerPlacement::BottomDock,
            &running_status,
            0,
            false,
            true,
        );
        assert_eq!(run_cap.kind, DockCapKind::Running);
        assert!(run_cap.show_enter_queue_hint);
        assert!(!run_cap.show_queue_toggle);
        let run_quip = run_cap
            .status_text
            .strip_suffix(" · 15秒")
            .expect("running cap must include elapsed suffix");
        assert!(crate::cards::HUMOR_RUNNING.contains(&run_quip));

        let run_std = build_dock_cap_presentation(
            ComposerPlacement::BottomDock,
            &running_status,
            2,
            false,
            false,
        );
        assert_eq!(run_std.kind, DockCapKind::Running);
        assert_eq!(run_std.status_text, "工作中… 15秒");
        assert!(run_std.show_queue_toggle);
        assert!(!run_std.show_enter_queue_hint);

        // 4. Thinking-only turn routes to WO-095 HUMOR_THINKING.
        let thinking_status = ComposerDockStatusState {
            has_active_tools: false,
            elapsed_secs: 4,
            ..running_status.clone()
        };
        let think_cap = build_dock_cap_presentation(
            ComposerPlacement::BottomDock,
            &thinking_status,
            0,
            false,
            true,
        );
        let think_quip = think_cap
            .status_text
            .strip_suffix(" · 4秒")
            .expect("thinking cap must include elapsed suffix");
        assert!(crate::cards::HUMOR_THINKING.contains(&think_quip));

        // 5. WaitingUser routes to WO-095 HUMOR_WAITING_USER, preserves pending summary & go-pending CTA.
        let waiting_status = ComposerDockStatusState {
            thread_id: "thr-wait".into(),
            active: true,
            elapsed_secs: 12,
            waiting_user: true,
            has_active_tools: true,
            footer_key: "running-footer:thr-wait:u1".into(),
            pending_summary: Some("git push origin main".into()),
        };
        let wait_cap = build_dock_cap_presentation(
            ComposerPlacement::BottomDock,
            &waiting_status,
            1,
            true,
            true,
        );
        assert_eq!(wait_cap.kind, DockCapKind::WaitingUser);
        assert!(wait_cap.show_go_pending);
        assert!(wait_cap.show_queue_toggle);
        assert_eq!(
            wait_cap.pending_summary.as_deref(),
            Some("git push origin main")
        );
        let wait_quip = wait_cap
            .status_text
            .strip_suffix(" · 12秒")
            .expect("waiting cap must include elapsed suffix");
        assert!(crate::cards::HUMOR_WAITING_USER.contains(&wait_quip));

        let wait_std = build_dock_cap_presentation(
            ComposerPlacement::BottomDock,
            &waiting_status,
            0,
            true,
            false,
        );
        assert_eq!(wait_std.status_text, "等待确认 · 12秒");

        // 6. Idle thread with queued messages renders QueuedIdle cap with drawer toggle.
        let queued_idle = build_dock_cap_presentation(
            ComposerPlacement::BottomDock,
            &idle_status,
            3,
            false,
            true,
        );
        assert_eq!(queued_idle.kind, DockCapKind::QueuedIdle);
        assert_eq!(queued_idle.status_text, "队列待发送");
        assert!(queued_idle.show_queue_toggle);
        assert_eq!(queued_idle.queued_count, 3);

        // 7. Per-thread collapsible queue drawer state defaults to expanded and toggles cleanly.
        let mut drawer = ComposerQueueDrawerState::default();
        assert!(drawer.is_expanded("thr-a"));
        assert!(!drawer.toggle("thr-a"));
        assert!(!drawer.is_expanded("thr-a"));
        assert!(drawer.is_expanded("thr-b"));
        assert!(drawer.toggle("thr-a"));
        assert!(drawer.is_expanded("thr-a"));

        // 8. Static structural guards for Scheme A Unified Dock, WO-086, and SVG `.text_color(...)`.
        let prod_src = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("composer production source before #[cfg(test)]");
        assert!(prod_src.contains("composer-dock-top-cap"));
        assert!(prod_src.contains("btn-composer-queue-drawer-toggle"));
        assert!(prod_src.contains("composer-engine-seg-pill"));
        assert!(prod_src.contains("render_permission_mode_chip("));
        assert!(!prod_src.contains("composer-enter-action-hint"));

        // Queue drawer lives inside the Unified Dock (no second rounded outer border on the tray).
        let tray_start = prod_src
            .find("fn render_queued_messages_tray(")
            .expect("render_queued_messages_tray");
        let tray_end = prod_src[tray_start..]
            .find("fn render_annotation_cards_slot(")
            .map(|off| tray_start + off)
            .expect("render_annotation_cards_slot");
        let tray_src = &prod_src[tray_start..tray_end];
        assert!(tray_src.contains(".border_b_1()"));
        assert!(!tray_src.contains(".rounded(px(9.))"));

        // Integrated footer mounts inside the Unified Dock before the usage popover.
        let dock_pos = prod_src
            .find("composer-drop-zone-dock")
            .expect("composer-drop-zone-dock");
        let bar_pos = prod_src
            .find("usage_bar::render_usage_metrics_bar(")
            .expect("render_usage_metrics_bar");
        let pop_pos = prod_src
            .find("usage_bar::render_usage_metrics_popover(")
            .expect("render_usage_metrics_popover");
        assert!(dock_pos < bar_pos && bar_pos < pop_pos);

        // Every svg() call in composer/mod.rs production source sets explicit .text_color(...).
        let mut cursor = 0usize;
        while let Some(rel) = prod_src[cursor..].find("svg()") {
            let start = cursor + rel;
            let end = (start + 560).min(prod_src.len());
            let mut safe_end = end;
            while safe_end < prod_src.len() && !prod_src.is_char_boundary(safe_end) {
                safe_end += 1;
            }
            let snippet = &prod_src[start..safe_end];
            assert!(
                snippet.contains(".text_color("),
                "svg() near byte {start} in composer/mod.rs must set explicit .text_color(...): {snippet}"
            );
            cursor = start + 5;
        }
    }
}
