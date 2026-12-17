//! Unified floating composer card shared by the centered empty state and the bottom floating dock
//! (M0-10).
//!
//! Features:
//! - Oryn D-draft L2 floating surface (`r-xl = 22 DIP`), hairline border, focus highlight
//! - Interactive model & thinking-level capsule pickers with L2 floating selection menus
//! - Teal "发送" button when idle and high-contrast "停止" button when the active thread is running
//! - Oryn-positioned `11 DIP` bottom status row displaying only real measured elapsed time &
//!   context usage (never fabricating missing values)
//! - Explicit Chinese IME composition awareness (`is_composing` / `marked_range` guard)

pub mod mention;
pub mod slash;

use std::collections::BTreeMap;
use std::sync::Arc;

use gpui::{
    Context, Entity, Focusable as _, Global, Image, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, StyledImage as _,
    Window, div, img, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    AgyActiveModeView, AgyModeOption, DraftAnnotation, HarnessKind, ImageAttachment, ModelOption,
    ThinkingLevel, ThreadReference, TurnMetrics, agy_mode_label, format_compact_tokens,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Drag payload emitted by left-sidebar thread rows and accepted by the composer dock (`M4-08`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraggedThreadRef(pub ThreadReference);

/// Compact Oryn-styled floating drag ghost displayed while dragging a thread (local or remote)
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

/// Fixed square size (DIP) shared by icon-only Send / Queue / Submitting / Stop primary buttons
/// so stage-5 `V4-11` status transitions never cause horizontal toolbar jitter (`WO-016`).
pub const COMPOSER_PRIMARY_BTN_WIDTH: f32 = 32.0;

/// Maximum width (DIP) of the bottom-toolbar model picker capsule so ultra-long model labels
/// truncate cleanly instead of wrapping the thinking / agy-mode capsules onto a second row (`WO-016`).
pub const COMPOSER_MODEL_CAPSULE_MAX_WIDTH: f32 = 240.0;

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

/// Hover tooltip strings for the icon-only primary composer action buttons (`WO-016`).
pub const COMPOSER_SEND_TOOLTIP: &str = "发送 (Enter)";
pub const COMPOSER_SUBMITTING_TOOLTIP: &str = "发送中…";
pub const COMPOSER_STOP_TOOLTIP: &str = "停止运行 (Esc)";
#[cfg(target_os = "macos")]
pub const COMPOSER_QUEUE_TOOLTIP: &str = "加入排队 (Enter) · Cmd+Enter 立即插话";
#[cfg(not(target_os = "macos"))]
pub const COMPOSER_QUEUE_TOOLTIP: &str = "加入排队 (Enter) · Ctrl+Enter 立即插话";

/// Per-render viewport bounds synced from `WorkbenchShell::render` so floating composer popovers
/// clamp both their width and horizontal/vertical extents inside the visible window (`WO-016`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ComposerPopoverViewportState {
    pub main_width: f32,
    pub viewport_height: f32,
    pub is_drawer_mode: bool,
}

impl Default for ComposerPopoverViewportState {
    fn default() -> Self {
        Self {
            main_width: 760.0,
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
    match placement {
        ComposerPlacement::CenteredEmpty => {
            let side_pad = if viewport.is_drawer_mode { 14.0 } else { 28.0 };
            (main_w - side_pad * 2.0).clamp(240.0, 680.0)
        }
        ComposerPlacement::BottomDock => {
            let side_pad = if viewport.is_drawer_mode || main_w < 480.0 {
                10.0
            } else {
                18.0
            };
            (main_w - side_pad * 2.0).clamp(240.0, 760.0)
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
    Harness,
    Model,
    Thinking,
    AgyMode,
}

/// Default composer placeholder when idle with no queued messages.
pub const COMPOSER_PLACEHOLDER_DEFAULT: &str = "输入任务或指令…";
/// Composer placeholder while the active thread is running with an empty queue (`WO-014`).
pub const COMPOSER_PLACEHOLDER_RUNNING: &str = "任务运行中，Enter 加入排队…";
/// Composer placeholder when the active thread has one or more queued messages (`WO-014`).
#[cfg(target_os = "macos")]
pub const COMPOSER_PLACEHOLDER_QUEUED: &str = "Cmd+Enter 插话发送全部排队消息";
/// Composer placeholder when the active thread has one or more queued messages (`WO-014`).
#[cfg(not(target_os = "macos"))]
pub const COMPOSER_PLACEHOLDER_QUEUED: &str = "Ctrl+Enter 插话发送全部排队消息";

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

/// Per-render GPUI global snapshot of the active thread's queued messages (`WO-014`).
///
/// Populated in `WorkbenchShell::render` before rendering `render_thread_sheet` so
/// `render_composer_card` can render the docked queue tray without altering `ComposerCardProps`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerQueuedMessagesState {
    pub is_running: bool,
    pub items: Vec<QueuedMessagePreview>,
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

/// Render-frame snapshot of the active local `agy` execution mode state (`V3-09`).
///
/// Populated synchronously in `WorkbenchShell::render` before rendering the thread sheet and read
/// by [`render_composer_card`]. Strictly hidden (`visible = false`) for remote threads and for
/// non-`Agy` harnesses (`Codex` / `Pi`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerAgyModeState {
    pub visible: bool,
    pub current_mode_id: String,
    pub is_confirmed: bool,
    pub allow_auto: bool,
    pub pending_mode_id: Option<String>,
    pub available_modes: Vec<AgyModeOption>,
}

impl Global for ComposerAgyModeState {}

impl ComposerAgyModeState {
    pub fn from_view(
        view: Option<AgyActiveModeView>,
        pending_mode_id: Option<String>,
    ) -> Self {
        match view {
            Some(v) => Self {
                visible: true,
                current_mode_id: v.mode_id,
                is_confirmed: v.is_confirmed,
                allow_auto: v.allow_auto,
                pending_mode_id,
                available_modes: v.available_modes,
            },
            None => Self::default(),
        }
    }

    /// Returns the human-readable label for the capsule button.
    pub fn current_label(&self) -> &str {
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
    pub image_thumbnails: &'a BTreeMap<String, Arc<Image>>,
    pub paired_peers: &'a [workbench_core::peer::PairedPeerRecord],
    pub turn_metrics: &'a TurnMetrics,
    pub status_left: String,
    pub status_right: String,
}

/// Builds the truthful left & right strings for the `11 DIP` Oryn composer bottom status row.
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

/// Renders the shared Oryn D-draft floating composer card (L2 surface, `r-xl = 22 DIP`).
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
    let show_stop =
        props.is_running && !props.is_submitting && props.placement == ComposerPlacement::BottomDock;
    let send_enabled = props.can_send && !props.is_composing && !props.is_submitting;
    let send_bg = if send_enabled {
        theme.ink
    } else {
        theme.raised
    };
    let send_fg = if send_enabled {
        theme.ink_fg
    } else {
        theme.text_ghost
    };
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
        .filter(|st| st.visible && props.active_harness == HarnessKind::Agy);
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
    let queue_state = cx
        .try_global::<ComposerQueuedMessagesState>()
        .cloned()
        .unwrap_or_default();
    let effective_running = props.is_running || queue_state.is_running;
    let show_queued_tray = !is_empty_placement && !queue_state.items.is_empty();
    let mention_open = mention_overlay.open && props.open_menu.is_none();
    let slash_open = slash_overlay.open && !mention_open && props.open_menu.is_none();
    let model_label = props
        .selected_model
        .map(|m| m.label.as_str())
        .unwrap_or_else(|| props.active_harness.label());
    let plus_open = props.open_menu == Some(ComposerPopupMenu::Plus);
    let harness_open = is_empty_placement && props.open_menu == Some(ComposerPopupMenu::Harness);
    let model_open = props.open_menu == Some(ComposerPopupMenu::Model);
    let thinking_open = props.open_menu == Some(ComposerPopupMenu::Thinking);
    let agy_mode_open =
        agy_mode_state.is_some() && props.open_menu == Some(ComposerPopupMenu::AgyMode);
    let popover_viewport = cx
        .try_global::<ComposerPopoverViewportState>()
        .copied()
        .unwrap_or_else(|| {
            let vp = window.viewport_size();
            ComposerPopoverViewportState {
                main_width: f32::from(vp.width),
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
    let model_tooltip = model_label.to_string();
    let press_bg = theme.press_bg();
    let press_ink_bg = theme.press_ink_bg();
    let press_danger_bg = theme.press_danger_bg();
    let motion_snap = cx
        .try_global::<crate::theme::motion::ShellMotionSnapshot>()
        .cloned()
        .unwrap_or_default();
    let send_metallic_shadow = theme.primary_button_metallic_shadow();
    let _ = (props.workspace_name, props.turn_metrics);

    div()
        .relative()
        .w_full()
        .flex()
        .flex_col()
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
        // Queued message tray docked cleanly above the bottom composer card (`WO-014`)
        .when(show_queued_tray, |wrap| {
            wrap.child(render_queued_messages_tray(theme, &queue_state, cx))
        })
        // Main L2 composer card (also serves as GPUI on_drop target for DraggedThreadRef, M4-08)
        .child({
            let drop_border = theme.line_strong;
            let drop_bg = theme.active;
            let drop_id = match props.placement {
                ComposerPlacement::CenteredEmpty => "composer-drop-zone-empty",
                ComposerPlacement::BottomDock => "composer-drop-zone-dock",
            };
            div()
                .id(drop_id)
                .w_full()
                .rounded(theme.r_dock)
                .bg(theme.floating)
                .border_1()
                .border_color(border_color)
                .shadow(theme.sh_dock.clone())
                .can_drop(|value, _, _| value.is::<DraggedThreadRef>())
                .drag_over::<DraggedThreadRef>(move |style, _, _, _| {
                    style.border_color(drop_border).bg(drop_bg)
                })
                .on_drop(cx.listener(|this, dragged: &DraggedThreadRef, _, cx| {
                    this.drop_thread_reference_into_composer(dragged.0.clone(), cx);
                }))
                .flex()
                .flex_col()
                .overflow_hidden()
                .relative()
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
                                .w(gpui::relative(motion_snap.ignition_dock_trim.clamp(0.0, 1.0)))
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
                // Multiline input + action bar
                .child(
                    div()
                        .px(px(14.))
                        .pt(px(12.))
                        .pb(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        // Always keep stable sibling slots above Textarea so attaching or removing
                        // Thread Reference Chips / Draft Annotation Cards / Image Chips NEVER
                        // shifts Textarea's child slot or breaks IME composition.
                        .child(render_reference_chips_slot(
                            theme,
                            props.references,
                            props.paired_peers,
                            cx,
                        ))
                        .child(render_annotation_cards_slot(theme, props.annotations, cx))
                        .child(render_image_chips_slot(
                            theme,
                            props.images,
                            props.image_thumbnails,
                            cx,
                        ))
                        .child(render_confirmed_slash_chip_slot(
                            theme,
                            confirmed_slash.as_ref(),
                            cx,
                        ))
                        .child({
                            let paste_shell = cx.weak_entity();
                            div()
                                .w_full()
                                .text_size(px(theme.typo.ui_size))
                                .line_height(px(theme.typo.ui_line_height))
                                .child(
                                    Textarea::new(props.textarea)
                                        .appearance(false)
                                        .bordered(false)
                                        .text_size(px(theme.typo.ui_size))
                                        .line_height(px(theme.typo.ui_line_height))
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
                        .child(
                            div()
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
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.))
                                        // Unified `[＋]` quick insert & command menu (`/` / `@`)
                                        .child(
                                            div()
                                                .id(plus_btn_id)
                                                .w(px(26.))
                                                .h(px(26.))
                                                .rounded(theme.r_control)
                                                .bg(if plus_open || slash_open || mention_open {
                                                    theme.active
                                                } else {
                                                    theme.inset
                                                })
                                                .border_1()
                                                .border_color(if plus_open || slash_open || mention_open {
                                                    theme.line_strong
                                                } else {
                                                    theme.line
                                                })
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .active(move |s| s.bg(press_bg))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_composer_menu(
                                                        ComposerPopupMenu::Plus,
                                                        cx,
                                                    );
                                                }))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .flex_shrink_0()
                                                .child(
                                                    svg()
                                                        .path(IconName::Plus.path())
                                                        .size(px(13.))
                                                        .text_color(if plus_open {
                                                            theme.text
                                                        } else {
                                                            theme.text_muted
                                                        }),
                                                ),
                                        )
                                        // Empty-state-only `[引擎 ▾]` capsule (`V4-19`)
                                        .when(is_empty_placement, |row| {
                                            row.child(
                                                div()
                                                    .id(harness_btn_id)
                                                    .px(px(8.))
                                                    .h(px(26.))
                                                    .max_w(px(140.))
                                                    .min_w(px(0.))
                                                    .overflow_hidden()
                                                    .rounded(theme.r_control)
                                                    .bg(if harness_open {
                                                        theme.active
                                                    } else {
                                                        theme.inset
                                                    })
                                                    .border_1()
                                                    .border_color(if harness_open {
                                                        theme.line_strong
                                                    } else {
                                                        theme.line
                                                    })
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .active(move |s| s.bg(press_bg))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.toggle_composer_menu(
                                                            ComposerPopupMenu::Harness,
                                                            cx,
                                                        );
                                                    }))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(4.))
                                                    .flex_shrink_0()
                                                    .child(
                                                        svg()
                                                            .path(IconName::Bot.path())
                                                            .size(px(12.))
                                                            .flex_shrink_0()
                                                            .text_color(if harness_open {
                                                                theme.text
                                                            } else {
                                                                theme.text_muted
                                                            }),
                                                    )
                                                    .child(
                                                        div()
                                                            .min_w(px(0.))
                                                            .overflow_hidden()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .font_weight(gpui::FontWeight::MEDIUM)
                                                            .text_color(if harness_open {
                                                                theme.text
                                                            } else {
                                                                theme.text_muted
                                                            })
                                                            .truncate()
                                                            .child(props.active_harness.label()),
                                                    )
                                                    .child(
                                                        svg()
                                                            .path(IconName::ChevronDown.path())
                                                            .size(px(11.))
                                                            .flex_shrink_0()
                                                            .text_color(theme.text_faint),
                                                    ),
                                            )
                                        })
                                        // Interactive model picker capsule (`WO-016`: bounded width + truncation)
                                        .child(
                                            div()
                                                .id(model_btn_id)
                                                .px(px(9.))
                                                .h(px(26.))
                                                .max_w(px(COMPOSER_MODEL_CAPSULE_MAX_WIDTH))
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .rounded(theme.r_control)
                                                .bg(if model_open {
                                                    theme.active
                                                } else {
                                                    theme.inset
                                                })
                                                .border_1()
                                                .border_color(if model_open {
                                                    theme.line_strong
                                                } else {
                                                    theme.line
                                                })
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .active(move |s| s.bg(press_bg))
                                                .tooltip(move |window, cx| {
                                                    Tooltip::new(model_tooltip.clone())
                                                        .build(window, cx)
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_composer_menu(
                                                        ComposerPopupMenu::Model,
                                                        cx,
                                                    );
                                                }))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .flex_shrink_0()
                                                .child(
                                                    svg()
                                                        .path(IconName::Sparkles.path())
                                                        .size(px(12.))
                                                        .flex_shrink_0()
                                                        .text_color(if model_open {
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
                                                        .text_size(px(theme.typo.caption_size))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(if model_open {
                                                            theme.text
                                                        } else {
                                                            theme.text_muted
                                                        })
                                                        .truncate()
                                                        .child(model_label.to_string()),
                                                )
                                                .child(
                                                    svg()
                                                        .path(IconName::ChevronDown.path())
                                                        .size(px(11.))
                                                        .flex_shrink_0()
                                                        .text_color(theme.text_faint),
                                                ),
                                        )
                                        // Interactive thinking-level capsule
                                        .child(
                                            div()
                                                .id(thinking_btn_id)
                                                .px(px(8.))
                                                .h(px(26.))
                                                .max_w(px(160.))
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .rounded(theme.r_control)
                                                .bg(if thinking_open {
                                                    theme.active
                                                } else {
                                                    theme.inset
                                                })
                                                .border_1()
                                                .border_color(if thinking_open {
                                                    theme.line_strong
                                                } else {
                                                    theme.line
                                                })
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .active(move |s| s.bg(press_bg))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_composer_menu(
                                                        ComposerPopupMenu::Thinking,
                                                        cx,
                                                    );
                                                }))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(4.))
                                                .flex_shrink_0()
                                                .child(
                                                    div()
                                                        .min_w(px(0.))
                                                        .overflow_hidden()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .text_color(if thinking_open {
                                                            theme.text
                                                        } else {
                                                            theme.text_muted
                                                        })
                                                        .truncate()
                                                        .child(format!(
                                                            "思考 · {}",
                                                            props.thinking_level.label()
                                                        )),
                                                )
                                                .child(
                                                    svg()
                                                        .path(IconName::ChevronDown.path())
                                                        .size(px(11.))
                                                        .flex_shrink_0()
                                                        .text_color(theme.text_faint),
                                                ),
                                        )
                                        // Local `agy`-only native 4-mode execution picker capsule (`V3-09`)
                                        // Strictly hidden for remote threads and for Codex / Pi harnesses.
                                        .when_some(agy_mode_state, |row, mode_state| {
                                            let (badge_bg, badge_border, badge_fg) = theme
                                                .agy_mode_badge_colors(
                                                    &mode_state.current_mode_id,
                                                    agy_mode_open,
                                                );
                                            let mode_text =
                                                if mode_state.pending_mode_id.is_some() {
                                                    format!(
                                                        "模式 · {} (切换中…)",
                                                        mode_state.current_label()
                                                    )
                                                } else {
                                                    format!("模式 · {}", mode_state.current_label())
                                                };
                                            row.child(
                                                div()
                                                    .id(agy_mode_btn_id)
                                                    .px(px(8.))
                                                    .h(px(26.))
                                                    .max_w(px(210.))
                                                    .min_w(px(0.))
                                                    .overflow_hidden()
                                                    .rounded(theme.r_control)
                                                    .bg(badge_bg)
                                                    .border_1()
                                                    .border_color(badge_border)
                                                    .cursor_pointer()
                                                    .hover(|s| s.opacity(0.9))
                                                    .active(move |s| s.bg(press_bg))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.toggle_composer_menu(
                                                            ComposerPopupMenu::AgyMode,
                                                            cx,
                                                        );
                                                    }))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(4.))
                                                    .flex_shrink_0()
                                                    .child(
                                                        div()
                                                            .min_w(px(0.))
                                                            .overflow_hidden()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .font_weight(
                                                                if AgyModeOption::is_auto_mode_id(
                                                                    &mode_state.current_mode_id,
                                                                ) || AgyModeOption::is_dangerously_skip_permissions_mode_id(
                                                                    &mode_state.current_mode_id,
                                                                ) || agy_mode_open
                                                                {
                                                                    gpui::FontWeight::SEMIBOLD
                                                                } else {
                                                                    gpui::FontWeight::MEDIUM
                                                                },
                                                            )
                                                            .text_color(badge_fg)
                                                            .truncate()
                                                            .child(mode_text),
                                                    )
                                                    .child(
                                                        svg()
                                                            .path(IconName::ChevronDown.path())
                                                            .size(px(11.))
                                                            .flex_shrink_0()
                                                            .text_color(badge_fg.opacity(0.75)),
                                                    ),
                                            )
                                        }),
                                )
                                // Right-anchored compact icon-only Send / Queue / Stop primary action buttons (`WO-016`)
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .flex_shrink_0()
                                        .when(props.is_composing && !is_empty_placement, |row| {
                                            row.child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.signal_running_ink)
                                                    .flex_shrink_0()
                                                    .child("输入法组合中 · Enter 上屏"),
                                            )
                                        })
                                        .when(show_stop, |row| {
                                            row.when(send_enabled, |row| {
                                                row.child(
                                                    div()
                                                        .id(send_btn_id)
                                                        .w(px(COMPOSER_PRIMARY_BTN_WIDTH))
                                                        .h(px(COMPOSER_PRIMARY_BTN_WIDTH))
                                                        .rounded(theme.r_control)
                                                        .bg(send_bg)
                                                        .border_1()
                                                        .border_color(theme.ink)
                                                        .shadow(send_metallic_shadow.clone())
                                                        .cursor_pointer()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .flex_shrink_0()
                                                        .hover(|s| s.opacity(0.92))
                                                        .active(move |s| {
                                                            s.bg(press_ink_bg)
                                                                .pt(px(1.))
                                                                .shadow(Vec::new())
                                                        })
                                                        .tooltip(|window, cx| {
                                                            Tooltip::new(COMPOSER_QUEUE_TOOLTIP)
                                                                .build(window, cx)
                                                        })
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.submit_composer(window, cx);
                                                            },
                                                        ))
                                                        .child(
                                                            svg()
                                                                .path(IconName::ArrowUp.path())
                                                                .size(px(16.))
                                                                .text_color(send_fg),
                                                        ),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id("btn-composer-stop-turn")
                                                    .w(px(COMPOSER_PRIMARY_BTN_WIDTH))
                                                    .h(px(COMPOSER_PRIMARY_BTN_WIDTH))
                                                    .rounded(theme.r_control)
                                                    .bg(theme.signal_error.opacity(0.14))
                                                    .border_1()
                                                    .border_color(theme.signal_error.opacity(0.5))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .flex_shrink_0()
                                                    .hover(|s| {
                                                        s.bg(theme.signal_error.opacity(0.24))
                                                    })
                                                    .active(move |s| s.bg(press_danger_bg))
                                                    .tooltip(|window, cx| {
                                                        Tooltip::new(COMPOSER_STOP_TOOLTIP)
                                                            .build(window, cx)
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.stop_active_turn(cx);
                                                    }))
                                                    .child(
                                                        svg()
                                                            .path(IconName::Square.path())
                                                            .size(px(14.))
                                                            .text_color(theme.signal_error_ink),
                                                    ),
                                            )
                                        })
                                        .when(!show_stop, |row| {
                                            let sweep = motion_snap.send_button_sweep;
                                            let sweep_active = sweep.is_some();
                                            let show_bevel = send_enabled || sweep_active;
                                            let primary_tooltip = if props.is_submitting {
                                                COMPOSER_SUBMITTING_TOOLTIP
                                            } else if !is_empty_placement && effective_running {
                                                COMPOSER_QUEUE_TOOLTIP
                                            } else {
                                                COMPOSER_SEND_TOOLTIP
                                            };
                                            row.child(
                                                div()
                                                    .id(send_btn_id)
                                                    .relative()
                                                    .overflow_hidden()
                                                    .w(px(COMPOSER_PRIMARY_BTN_WIDTH))
                                                    .h(px(COMPOSER_PRIMARY_BTN_WIDTH))
                                                    .rounded(theme.r_control)
                                                    .bg(send_bg)
                                                    .border_1()
                                                    .border_color(if send_enabled {
                                                        theme.ink
                                                    } else {
                                                        theme.line
                                                    })
                                                    .when(show_bevel, |btn| {
                                                        btn.shadow(send_metallic_shadow.clone())
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .flex_shrink_0()
                                                    .tooltip(move |window, cx| {
                                                        Tooltip::new(primary_tooltip)
                                                            .build(window, cx)
                                                    })
                                                    .when(send_enabled, |btn| {
                                                        btn.cursor_pointer()
                                                            .hover(|s| s.opacity(0.92))
                                                            .active(move |s| {
                                                                s.bg(press_ink_bg)
                                                                    .pt(px(1.))
                                                                    .shadow(Vec::new())
                                                            })
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.submit_composer(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            ))
                                                    })
                                                    .when_some(sweep, |btn, p| {
                                                        let bar_w = 0.36_f32;
                                                        let left = (-bar_w + (1.0 + bar_w) * p)
                                                            .clamp(0.0, 1.0);
                                                        btn.child(
                                                            div()
                                                                .id("composer-send-bottom-sweep")
                                                                .absolute()
                                                                .bottom_0()
                                                                .left(gpui::relative(left))
                                                                .w(gpui::relative(bar_w))
                                                                .h(px(1.5))
                                                                .bg(theme.signal_running),
                                                        )
                                                    })
                                                    .child(
                                                        svg()
                                                            .path(IconName::ArrowUp.path())
                                                            .size(px(16.))
                                                            .text_color(if props.is_submitting {
                                                                theme.text_ghost
                                                            } else {
                                                                send_fg
                                                            }),
                                                    ),
                                            )
                                        }),
                                ),
                        ),
                )
                // Bottom status strip
                .child(
                    div()
                        .px(px(16.))
                        .h(px(34.))
                        .border_t_1()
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
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .when(
                                    !is_empty_placement
                                        && motion_snap.foreground_signal
                                            != crate::theme::motion::ForegroundSignalState::Idle,
                                    |row| {
                                        let dot_color = match motion_snap.foreground_signal {
                                            crate::theme::motion::ForegroundSignalState::Running => {
                                                theme.signal_running
                                            }
                                            crate::theme::motion::ForegroundSignalState::PendingAttention => {
                                                theme.signal_pending
                                            }
                                            crate::theme::motion::ForegroundSignalState::Error => {
                                                theme.signal_error
                                            }
                                            crate::theme::motion::ForegroundSignalState::Idle => {
                                                theme.signal_idle
                                            }
                                        };
                                        row.child(
                                            div()
                                                .id("composer-foreground-signal-dot")
                                                .w(px(6.5))
                                                .h(px(6.5))
                                                .rounded_full()
                                                .bg(dot_color)
                                                .flex_shrink_0(),
                                        )
                                    },
                                )
                                .child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .truncate()
                                        .child(props.status_left),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .flex_shrink_0()
                                .when(props.is_remote, |el| {
                                    el.child(
                                        div()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .rounded_full()
                                            .bg(theme.signal_idle),
                                    )
                                })
                                .when(!props.is_remote, |el| {
                                    el.child(
                                        svg()
                                            .path(IconName::Laptop.path())
                                            .size(px(11.))
                                            .text_color(theme.text_faint),
                                    )
                                })
                                .child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(if props.is_remote {
                                            theme.text_muted
                                        } else {
                                            theme.text_faint
                                        })
                                        .child(props.status_right),
                                ),
                        ),
                )
        })
}

fn render_queued_messages_tray(
    theme: &GpuiTheme,
    state: &ComposerQueuedMessagesState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let is_running = state.is_running;
    let press_bg = theme.press_bg();
    let press_danger_bg = theme.press_danger_bg();

    div()
        .id("composer-queued-tray")
        .mx(px(14.))
        .rounded_tl(theme.r_shell)
        .rounded_tr(theme.r_shell)
        .bg(theme.inset)
        .border_t_1()
        .border_l_1()
        .border_r_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .id("composer-queued-tray-list")
                .w_full()
                .max_h(px(184.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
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
                        .min_h(px(38.))
                        .px(px(12.))
                        .py(px(6.))
                        .when(idx > 0, |row| row.border_t_1().border_color(theme.line))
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
                                    svg()
                                        .path(IconName::MessageSquare.path())
                                        .size(px(14.))
                                        .text_color(theme.text_faint)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .text_color(theme.text_muted)
                                        .truncate()
                                        .child(summary),
                                )
                                .when(image_count > 0, |row| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .font_features(theme.tabular_nums())
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text_faint)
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
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .font_features(theme.tabular_nums())
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text_faint)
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
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .font_features(theme.tabular_nums())
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text_faint)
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
                                // 3. Immediate Steer / Send
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-queued-steer-{idx}")))
                                        .w(px(28.))
                                        .h(px(28.))
                                        .rounded(theme.r_control)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.line_strong)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.active))
                                        .active(move |s| s.bg(press_bg))
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(steer_tooltip).build(window, cx)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.steer_queued_message(msg_id, window, cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::ArrowUp.path())
                                                .size(px(14.))
                                                .text_color(theme.text),
                                        ),
                                ),
                        )
                })),
        )
}

fn render_annotation_cards_slot(
    theme: &GpuiTheme,
    annotations: &[DraftAnnotation],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id("composer-annotations-slot")
        .w_full()
        .when(!annotations.is_empty(), |slot| {
            slot.flex()
                .flex_col()
                .gap(px(5.))
                .children(annotations.iter().enumerate().map(|(idx, ann)| {
                    let num = idx + 1;
                    let edit_id = ann.id.clone();
                    let remove_id = ann.id.clone();
                    let quote_preview = ann.compact_quote(52);
                    let note_preview = ann.compact_note(88);

                    div()
                        .id(SharedString::from(format!("composer-ann-card-{idx}")))
                        .w_full()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.signal_pending.opacity(0.45))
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
                                                .bg(theme.signal_pending.opacity(0.16))
                                                .border_1()
                                                .border_color(theme.signal_pending.opacity(0.45))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.signal_pending.opacity(0.25)))
                                                .active(|s| s.bg(theme.signal_pending.opacity(0.34)))
                                                .flex()
                                                .items_center()
                                                .flex_shrink_0()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.jump_to_draft_annotation(idx, cx);
                                                }))
                                                .child(
                                                    div()
                                                        .font_features(theme.tabular_nums())
                                                        .text_size(px(theme.typo.caption_size))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.signal_pending_ink)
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
                    "远端会话仅支持文字与会话引用"
                } else {
                    "提示：支持 Ctrl+V 直接粘贴截图附件"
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
    let modes = if state.available_modes.is_empty() {
        AgyModeOption::default_catalog()
    } else {
        AgyModeOption::ensure_dangerously_skip_permissions(state.available_modes.clone())
    };
    let current_is_skip_perms =
        AgyModeOption::is_dangerously_skip_permissions_mode_id(&state.current_mode_id);
    let status_badge = if state.pending_mode_id.is_some() {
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
                        .child("agy 执行模式"),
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
                    let is_selected = opt.id.eq_ignore_ascii_case(&state.current_mode_id)
                        || (AgyModeOption::is_dangerously_skip_permissions_mode_id(&opt.id)
                            && current_is_skip_perms);
                    let is_auto = AgyModeOption::is_auto_mode_id(&opt.id);
                    let is_skip_perms =
                        AgyModeOption::is_dangerously_skip_permissions_mode_id(&opt.id);
                    let disabled = is_auto && !state.allow_auto;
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
    fn status_strip_omits_unmeasured_metrics_and_formats_real_values() {
        let empty = TurnMetrics::empty();
        let (left_empty, right_empty) =
            format_composer_status_strip(&empty, None, None, true);
        assert_eq!(left_empty, "新会话草稿");
        assert!(!left_empty.contains("0s"));
        assert!(!left_empty.contains("上下文"));
        assert_eq!(right_empty, "本机");

        let real = TurnMetrics {
            elapsed_secs: Some(14),
            context_used_tokens: Some(38_400),
            context_window_tokens: Some(200_000),
        };
        let (left_real, right_remote) = format_composer_status_strip(
            &real,
            Some("运行中"),
            Some("办公室主机"),
            false,
        );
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
        assert_eq!(p1.references[0].canonical_uri(), "thread://wb-office-01/rthr-42");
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
        use workbench_core::model::{ThreadRunState, TranscriptPage, WorkbenchStore};
        use workbench_core::peer::RemoteThreadSummary;

        let mut store = WorkbenchStore::with_demo_data();

        // 1. Codex thread: agy mode capsule MUST NOT be shown (no fabricated 4 modes).
        store.start_new_thread_with_harness(None, HarnessKind::Codex);
        let codex_state = ComposerAgyModeState::from_view(store.active_agy_mode_view(), None);
        assert!(!codex_state.visible);

        // 2. Pi thread: agy mode capsule MUST NOT be shown.
        store.start_new_thread_with_harness(None, HarnessKind::Pi);
        let pi_state = ComposerAgyModeState::from_view(store.active_agy_mode_view(), None);
        assert!(!pi_state.visible);

        // 3. Local Agy unconfirmed new thread: visible, safe default, auto disallowed,
        //    but `--dangerously-skip-permissions` MUST be visible and selectable (`WO-002`).
        store.start_new_thread_with_harness(None, HarnessKind::Agy);
        let agy_draft_state = ComposerAgyModeState::from_view(store.active_agy_mode_view(), None);
        assert!(agy_draft_state.visible);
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
        let skip_draft_state = ComposerAgyModeState::from_view(store.active_agy_mode_view(), None);
        assert_eq!(
            skip_draft_state.current_mode_id,
            "dangerously-skip-permissions"
        );
        assert_eq!(skip_draft_state.current_label(), "跳过权限确认");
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
        let (skip_bg, _, skip_fg) =
            theme.agy_mode_badge_colors(&skip_draft_state.current_mode_id, false);
        let (default_bg, _, default_fg) = theme.agy_mode_badge_colors("default", false);
        assert_ne!(skip_bg, default_bg);
        assert_ne!(skip_fg, default_fg);
        assert_eq!(skip_fg, theme.signal_error_ink);

        // 4. Remote Agy thread: MUST hide/disable local agy mode switch to prevent remote escalation.
        let remote_agy = RemoteThreadSummary {
            host_id: "wb-remote-01".into(),
            shared_workspace_id: "sws-alpha".into(),
            thread_id: "rthr-agy-1".into(),
            title: "远端 agy 会话".into(),
            harness: HarnessKind::Agy,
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
                payload_blobs: Vec::new(),
            },
            77,
        );
        assert_eq!(store.active_harness(), HarnessKind::Agy);
        let remote_state = ComposerAgyModeState::from_view(store.active_agy_mode_view(), None);
        assert!(
            !remote_state.visible,
            "remote agy thread must hide local agy mode escalation capsule"
        );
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
                viewport_height: 900.0,
                is_drawer_mode: false,
            },
        );
        assert_eq!(empty_host, 680.0);
    }

    #[test]
    fn wo_016_popovers_enforce_overflow_scroll_truncation_and_icon_only_primary_buttons() {
        let prod_src = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("composer production source before #[cfg(test)]");

        // All 5 composer popovers must have overflow_hidden, min_w(px(0.)), max_h, and overflow_y_scroll.
        let popover_fns = [
            ("fn render_plus_popover(", "fn render_harness_popover(", "composer-plus-popover-list"),
            ("fn render_harness_popover(", "fn render_model_popover(", "composer-harness-popover-list"),
            ("fn render_model_popover(", "fn render_thinking_popover(", "composer-model-popover-list"),
            ("fn render_thinking_popover(", "fn render_agy_mode_popover(", "composer-thinking-popover-list"),
            ("fn render_agy_mode_popover(", "", "composer-agy-mode-popover-list"),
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
            assert!(section.contains(list_id), "{start_marker} missing {list_id}");
            assert!(section.contains(".overflow_hidden()"), "{start_marker} missing .overflow_hidden()");
            assert!(section.contains(".min_w(px(0.))"), "{start_marker} missing .min_w(px(0.))");
            assert!(section.contains(".max_h("), "{start_marker} missing .max_h(");
            assert!(section.contains(".overflow_y_scroll()"), "{start_marker} missing .overflow_y_scroll()");
            assert!(section.contains(".flex_shrink_0()"), "{start_marker} missing .flex_shrink_0()");
            assert!(section.contains(".truncate()"), "{start_marker} missing .truncate()");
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
}
