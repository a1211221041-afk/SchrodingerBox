use std::time::Instant;

use crate::window::{
    CAPTION_WIDTH, TOPBAR_HEIGHT, backdrop, drag_spacer, effective_chrome_mode, mica_enabled,
    render_client_resize_handles, render_window_controls,
};
use gpui::{
    AnyElement, BackdropBlur, Bounds, ClipboardItem, Context, Corners, CursorStyle, DragMoveEvent,
    Focusable as _, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, PathBuilder, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, canvas, div, fill, point,
    prelude::FluentBuilder as _, px, size, svg,
};
use gpui_base::{GlobalState, TextSelection};
use gpui_component::input::Input;
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::command::{UiCommand, WatchdogEntryPhase};
use workbench_core::layout::{
    LayoutMetrics, LayoutState, MAIN_MIN_WIDTH, MainContentResizeSide, SIDEBAR_MAX_WIDTH,
    SIDEBAR_MIN_WIDTH, WindowChromeMode, WindowControlsSlot, effective_main_content_width,
    effective_sidebar_width, main_content_resizable, symmetric_drag_main_content_width,
};
use workbench_core::model::{
    FORK_DISK_DISCLAIMER, HarnessKind, PeerConnectionStatus, WorkbenchStore,
};
use workbench_core::theme::ThemeMode;

use crate::composer::slash::{SlashTemplateModalProps, render_slash_template_modal};
use crate::composer::{
    ComposerAgyModeState, ComposerModelSyncState, ComposerPopoverViewportState, DraggedThreadRef,
};
use crate::right_panel::{
    ChangeSource, InspectorPage, RightPanelRenderProps, RightPanelViewTab, render_right_panel,
};
use crate::settings::SettingsSection;
use crate::settings::updater::{format_update_pill_label, update_status};
use crate::sidebar::{
    SidebarRenderProps, SidebarRowPressTarget, render_add_workspace_menu,
    render_archive_thread_confirm_modal, render_new_thread_harness_menu,
    render_rename_thread_modal, render_sidebar, render_thread_context_menu,
    render_workspace_context_menu,
};
use crate::theme::{
    GpuiTheme, SessionNavMode, TOAST_TOP_OFFSET_BELOW_TABS_PX, TOAST_TOP_OFFSET_DEFAULT_PX,
    ToastTone, render_toast_overlay_with_action_at_top, toggle_theme_mode,
};
use crate::thread::annotations::{
    partition_quotes_and_noted_annotations, render_annotation_popover,
    render_selection_action_pill,
};
use crate::thread::{
    ThreadSheetProps, render_header_more_menu, render_thread_sheet, render_workspace_quick_menu,
};

use super::import_sessions::render_import_sessions_modal;
use super::palette::render_command_palette_modal;
use super::{
    MemoryHistoryRing, RuntimeMonitorProcessTone, WorkbenchShell, WorkspaceQuickMenuTarget,
    build_runtime_monitor_process_rows, format_primary_memory_subtitle,
};

pub(super) const DRAWER_WIDTH: f32 = 440.;
const TREE_WIDTH: f32 = 248.;
const RAIL_WIDTH: f32 = 56.;
const MIN_CANVAS: f32 = 720. + 2. * 32.;
const DOCK_MIN_WIDTH: f32 = RAIL_WIDTH + MIN_CANVAS + DRAWER_WIDTH;

pub(super) const fn main_shell_toast_top_offset_px(session_nav_mode: SessionNavMode) -> f32 {
    match session_nav_mode {
        SessionNavMode::Tabs => TOAST_TOP_OFFSET_BELOW_TABS_PX,
        SessionNavMode::Sidebar => TOAST_TOP_OFFSET_DEFAULT_PX,
    }
}

pub(super) fn shell_sidebar_max_width(vw: f32, docked_right_width: f32) -> f32 {
    let min_main = if docked_right_width > 0. {
        MIN_CANVAS
    } else {
        MAIN_MIN_WIDTH
    };
    (vw - docked_right_width - min_main)
        .max(SIDEBAR_MIN_WIDTH)
        .min(SIDEBAR_MAX_WIDTH)
        .floor()
}

pub(super) fn shell_metrics(layout: &LayoutState, vw: f32, vh: f32) -> LayoutMetrics {
    let mut frame = layout.metrics(vw, vh);
    // Only the shell owns caption hit targets, never the two embedded headers.
    frame.controls_slot = WindowControlsSlot::SystemTitlebar;
    frame.outer_gap = 0.;
    frame.right_panel_is_drawer = frame.right_panel_visible && vw < DOCK_MIN_WIDTH;
    frame.show_right_panel_close_x = frame.right_panel_visible;
    frame.right_panel_resizable = frame.right_panel_visible && !frame.right_panel_is_drawer;
    frame.right_panel_width = if !frame.right_panel_visible {
        0.
    } else if frame.right_panel_is_drawer {
        DRAWER_WIDTH.min(vw - 48.)
    } else {
        layout
            .right_panel_desired_width
            .clamp(360., vw - RAIL_WIDTH - MIN_CANVAS)
    };
    let docked = if frame.right_panel_is_drawer {
        0.
    } else {
        frame.right_panel_width
    };
    frame.sidebar_auto_collapsed =
        docked > 0. && vw < TREE_WIDTH + MIN_CANVAS + docked.max(DRAWER_WIDTH);
    frame.sidebar_visible = true;
    let sidebar_expanded =
        !frame.is_drawer_mode && layout.sidebar_user_open && !frame.sidebar_auto_collapsed;
    let max_sidebar = shell_sidebar_max_width(vw, docked);
    frame.sidebar_resizable = sidebar_expanded && max_sidebar > SIDEBAR_MIN_WIDTH;
    frame.sidebar_width = if sidebar_expanded {
        effective_sidebar_width(layout.sidebar_desired_width, TREE_WIDTH, max_sidebar)
    } else {
        RAIL_WIDTH
    };
    frame.main_width = vw - docked - frame.sidebar_width;
    frame.main_content_width =
        effective_main_content_width(layout.main_content_desired_width, frame.main_width);
    frame.main_content_resizable = main_content_resizable(frame.main_width);
    frame
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SignalTab {
    Pending,
    Changes,
}

const UPDATE_PILL_MAX_WIDTH: f32 = 152.0;

/// Pure topbar layout & density budget projection (`005` / A2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeaderPlan {
    pub compact: bool,
    pub show_workspace_label: bool,
    pub show_search_label: bool,
    pub show_memory: bool,
    pub hide_zero_signals: bool,
    pub collapse_non_pending_signals: bool,
    pub context_height: f32,
}

/// Computes the exact topbar layout budget for viewport width `vw`, accounting for window chrome
/// caption controls, non-zero signals, and optional 34 DIP second context row (`005` / A2).
pub fn compute_header_plan(
    vw: f32,
    chrome: WindowChromeMode,
    pending_count: usize,
    changes_count: usize,
    has_context_strip: bool,
) -> HeaderPlan {
    let chrome_right = match chrome {
        WindowChromeMode::Custom => 3.0 * CAPTION_WIDTH + 16.0,
        WindowChromeMode::Native => 16.0,
    };
    let available = (vw - chrome_right - 12.0).max(200.0);
    // Minimum reserved budget for sidebar toggle (28) + title (>=96) + more (26) + margins (40).
    let base_fixed = 190.0_f32;
    let mut plan = HeaderPlan {
        compact: vw < 900.0,
        show_workspace_label: true,
        show_search_label: true,
        show_memory: true,
        hide_zero_signals: false,
        collapse_non_pending_signals: false,
        context_height: if has_context_strip { 34.0 } else { 0.0 },
    };

    let estimate = |p: &HeaderPlan| -> f32 {
        let ws_w = if p.show_workspace_label { 140.0 } else { 32.0 };
        let mem_w = if p.show_memory { 88.0 } else { 0.0 };
        let search_w = if p.show_search_label { 156.0 } else { 36.0 };
        let pending_visible = pending_count > 0 || !p.hide_zero_signals;
        let changes_visible =
            !p.collapse_non_pending_signals && (changes_count > 0 || !p.hide_zero_signals);
        let sig_count = usize::from(pending_visible) + usize::from(changes_visible);
        let sig_w = if sig_count == 0 {
            0.0
        } else {
            sig_count as f32 * if p.compact { 70.0 } else { 82.0 } + 10.0
        };
        base_fixed + ws_w + mem_w + search_w + sig_w
    };

    if estimate(&plan) > available {
        plan.show_memory = false;
    }
    if estimate(&plan) > available {
        plan.show_search_label = false;
    }
    if estimate(&plan) > available {
        plan.hide_zero_signals = true;
    }
    if estimate(&plan) > available {
        plan.show_workspace_label = false;
    }
    if estimate(&plan) > available {
        plan.collapse_non_pending_signals = true;
    }
    plan
}

/// Guard state controlling global main-window shortcuts (`R-073 N1`, extended in `005` / F1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShellShortcutGuard {
    pub is_composing: bool,
    pub slash_template_modal_open: bool,
    pub peer_manager_open: bool,
    pub dangerous_confirm_open: bool,
    pub palette_open: bool,
    pub annotation_popover_open: bool,
    pub rename_modal_open: bool,
    pub archive_confirm_open: bool,
    pub runtime_monitor_open: bool,
    pub import_sessions_open: bool,
    pub editing_user_message: bool,
    pub diff_editor_open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalShellShortcut {
    OpenSettings,
    ToggleCommandPalette,
    NewThread,
    OpenNewThreadMenu,
    OpenLocalWorkspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalShortcutDecision {
    Trigger(GlobalShellShortcut),
    Blocked,
    Ignore,
}

/// Single authoritative global shortcut resolver used exclusively in capture phase (`R-073 N1`).
pub fn decide_global_shell_shortcut(
    key: &str,
    mods: &gpui::Modifiers,
    guard: ShellShortcutGuard,
) -> GlobalShortcutDecision {
    if guard.is_composing {
        return GlobalShortcutDecision::Ignore;
    }
    let ctrl_only = (mods.control || mods.platform) && !mods.alt;
    if !ctrl_only {
        return GlobalShortcutDecision::Ignore;
    }

    let candidate = if !mods.shift && (key == "," || key.eq_ignore_ascii_case("comma")) {
        Some(GlobalShellShortcut::OpenSettings)
    } else if !mods.shift && key.eq_ignore_ascii_case("k") {
        Some(GlobalShellShortcut::ToggleCommandPalette)
    } else if !mods.shift && key.eq_ignore_ascii_case("n") {
        Some(GlobalShellShortcut::NewThread)
    } else if mods.shift && key.eq_ignore_ascii_case("n") {
        Some(GlobalShellShortcut::OpenNewThreadMenu)
    } else if !mods.shift && key.eq_ignore_ascii_case("o") {
        Some(GlobalShellShortcut::OpenLocalWorkspace)
    } else {
        None
    };

    let Some(shortcut) = candidate else {
        return GlobalShortcutDecision::Ignore;
    };

    let modal_or_overlay_blocked = guard.slash_template_modal_open
        || guard.peer_manager_open
        || guard.dangerous_confirm_open
        || guard.annotation_popover_open
        || guard.rename_modal_open
        || guard.archive_confirm_open
        || guard.runtime_monitor_open
        || guard.import_sessions_open
        || guard.editing_user_message
        || guard.diff_editor_open;

    if modal_or_overlay_blocked {
        return GlobalShortcutDecision::Blocked;
    }

    if guard.palette_open
        && !matches!(
            shortcut,
            GlobalShellShortcut::ToggleCommandPalette | GlobalShellShortcut::OpenSettings
        )
    {
        return GlobalShortcutDecision::Blocked;
    }

    GlobalShortcutDecision::Trigger(shortcut)
}

/// Strict Apple HIG `Esc` priority layers in the main window (`V4-07`):
/// 1. IME composing (`PassThroughIme`)
/// 2. `/` & `@` autocomplete, dropdown/context menus, or `Ctrl+K` palette
/// 3. Dangerous confirmation dialog
/// 4. Modals / annotation popover / responsive drawer / Toast / text selection
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainWindowEscAction {
    PassThroughIme,
    CloseCommandPalette,
    DismissMentionMenu,
    DismissSlashMenu,
    DismissHeaderMoreMenu,
    DismissWorkspaceQuickMenu,
    DismissNewThreadMenu,
    DismissAddWorkspaceMenu,
    DismissWorkspaceContextMenu,
    DismissThreadContextMenu,
    DismissComposerMenu,
    CancelDangerousConfirm,
    CloseSlashTemplateModal,
    ClosePeerManagerModal,
    DismissAnnotationPopover,
    CloseResponsiveDrawer,
    DismissToast,
    ClearTextSelection,
    None,
}

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
pub fn decide_main_window_esc_action(
    is_composing: bool,
    palette_open: bool,
    mention_menu_open: bool,
    slash_menu_open: bool,
    header_more_menu_open: bool,
    workspace_quick_menu_open: bool,
    new_thread_menu_open: bool,
    add_workspace_menu_open: bool,
    workspace_context_menu_open: bool,
    thread_context_menu_open: bool,
    composer_menu_open: bool,
    dangerous_confirm_open: bool,
    slash_template_modal_open: bool,
    peer_manager_open: bool,
    annotation_popover_open: bool,
    drawer_open: bool,
    toast_visible: bool,
    has_clearable_selection: bool,
) -> MainWindowEscAction {
    if is_composing {
        return MainWindowEscAction::PassThroughIme;
    }
    if palette_open {
        return MainWindowEscAction::CloseCommandPalette;
    }
    if mention_menu_open {
        return MainWindowEscAction::DismissMentionMenu;
    }
    if slash_menu_open {
        return MainWindowEscAction::DismissSlashMenu;
    }
    if header_more_menu_open {
        return MainWindowEscAction::DismissHeaderMoreMenu;
    }
    if workspace_quick_menu_open {
        return MainWindowEscAction::DismissWorkspaceQuickMenu;
    }
    if new_thread_menu_open {
        return MainWindowEscAction::DismissNewThreadMenu;
    }
    if add_workspace_menu_open {
        return MainWindowEscAction::DismissAddWorkspaceMenu;
    }
    if workspace_context_menu_open {
        return MainWindowEscAction::DismissWorkspaceContextMenu;
    }
    if thread_context_menu_open {
        return MainWindowEscAction::DismissThreadContextMenu;
    }
    if composer_menu_open {
        return MainWindowEscAction::DismissComposerMenu;
    }
    if dangerous_confirm_open {
        return MainWindowEscAction::CancelDangerousConfirm;
    }
    if slash_template_modal_open {
        return MainWindowEscAction::CloseSlashTemplateModal;
    }
    if peer_manager_open {
        return MainWindowEscAction::ClosePeerManagerModal;
    }
    if annotation_popover_open {
        return MainWindowEscAction::DismissAnnotationPopover;
    }
    if drawer_open {
        return MainWindowEscAction::CloseResponsiveDrawer;
    }
    if toast_visible {
        return MainWindowEscAction::DismissToast;
    }
    if has_clearable_selection {
        return MainWindowEscAction::ClearTextSelection;
    }
    MainWindowEscAction::None
}

/// Pure landmark selection for `F6` / `Shift+F6` shell region cycling (`005` / F1):
/// excludes `Transcript` when viewing the empty-state draft because `thread/mod.rs`
/// does not mount or bind `transcript.focus_handle` in empty state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShellFocusRegion {
    Topbar,
    Sidebar,
    Transcript,
    Composer,
    RightPanel,
}

pub(super) fn collect_visible_f6_regions(
    sidebar_visible: bool,
    has_active_thread: bool,
    right_panel_visible: bool,
) -> Vec<ShellFocusRegion> {
    let mut regions = Vec::with_capacity(5);
    regions.push(ShellFocusRegion::Topbar);
    if sidebar_visible {
        regions.push(ShellFocusRegion::Sidebar);
    }
    if has_active_thread {
        regions.push(ShellFocusRegion::Transcript);
    }
    regions.push(ShellFocusRegion::Composer);
    if right_panel_visible {
        regions.push(ShellFocusRegion::RightPanel);
    }
    regions
}

impl WorkbenchShell {
    /// Toggles the Scheme A embedded queue drawer inside the Unified Dock (`WO-104`).
    pub fn toggle_composer_queue_drawer(&mut self, thread_id: String, cx: &mut Context<Self>) {
        let mut state = cx
            .try_global::<crate::composer::ComposerQueueDrawerState>()
            .cloned()
            .unwrap_or_default();
        state.toggle(&thread_id);
        cx.set_global(state);
        cx.notify();
    }

    pub(super) fn build_composer_agy_mode_state(&self) -> ComposerAgyModeState {
        let harness = self.store.active_harness();
        let view = match harness {
            HarnessKind::Agy => self.store.active_agy_mode_view(),
            HarnessKind::Codex => self.store.active_codex_permission_view(),
            HarnessKind::Pi => None,
        };
        let pending = view.as_ref().and_then(|v| {
            let tid = v.thread_id.as_deref()?;
            self.pending_agy_mode_switch
                .as_ref()
                .filter(|(pt, _)| pt == tid)
                .map(|(_, mode)| mode.clone())
        });
        ComposerAgyModeState::from_view(harness, view, pending)
    }

    pub(super) fn build_composer_usage_metrics_state(
        &self,
    ) -> crate::composer::ComposerUsageMetricsState {
        let is_remote = self.store.active_remote_thread.is_some();
        let harness = self.store.active_harness();
        let model_id = self
            .store
            .selected_model()
            .map(|m| m.id.clone())
            .or_else(|| {
                self.store
                    .active_thread()
                    .and_then(|t| t.model_id.clone())
            });
        let usage = if is_remote {
            None
        } else {
            self.store.active_thread_usage().cloned()
        };
        let bili_config = self.store.bili_config();
        let bili_runtime = &self.store.bili_runtime;
        let active_tid = if is_remote {
            None
        } else {
            self.store.active_thread_id.as_deref()
        };
        let bili_session = self.store.active_thread_bili_offload().cloned();
        let bili_refreshing =
            active_tid.is_some_and(|tid| self.store.is_bili_session_refreshing(tid));
        let bili_last_error = active_tid
            .and_then(|tid| self.store.bili_session_error_for(tid))
            .map(str::to_string)
            .or_else(|| bili_runtime.last_error.clone());
        let offload = Some(crate::composer::ContextOffloadView {
            enabled: bili_config.enabled,
            service: bili_runtime.service_status.clone(),
            strategy: workbench_core::model::BiliHarnessStrategy::for_harness(harness),
            harness_enabled: bili_config.is_harness_enabled(harness),
            needs_engine_restart: !is_remote && self.store.bili_harness_needs_restart(harness),
            session: bili_session,
            dashboard_url: bili_runtime.dashboard_url.clone(),
            refreshing: bili_refreshing,
            last_error: bili_last_error,
        });
        crate::composer::ComposerUsageMetricsState {
            harness,
            model_id,
            is_remote,
            turn_metrics: self.store.active_turn_metrics(),
            usage,
            agy_quota: self.store.agy_quota.clone(),
            agy_quota_refreshing: self.store.agy_quota_refreshing,
            agy_quota_error: self.store.agy_quota_error.clone(),
            offload,
        }
    }

    pub(super) fn is_lightbox_open(&self, cx: &gpui::App) -> bool {
        self.right_files.lightbox.read(cx).is_open() || self.table_lightbox.read(cx).is_open()
    }

    pub(super) fn is_table_lightbox_open(&self, cx: &gpui::App) -> bool {
        self.table_lightbox.read(cx).is_open()
    }

    pub fn open_table_lightbox(
        &mut self,
        table: super::ParsedTableBlock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.right_files.lightbox.read(cx).is_open() {
            self.right_files.lightbox.update(cx, |lb, cx| lb.close(cx));
        }
        self.table_lightbox
            .update(cx, |lb, cx| lb.open_table(table, window, cx));
        cx.notify();
    }

    pub(super) fn close_lightbox_with_focus_restore(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut restored = false;
        if self.table_lightbox.read(cx).is_open() {
            restored |= self
                .table_lightbox
                .update(cx, |lb, cx| lb.close_and_restore_focus(window, cx));
        }
        if self.right_files.lightbox.read(cx).is_open() {
            restored |= self
                .right_files
                .lightbox
                .update(cx, |lb, cx| lb.close_and_restore_focus(window, cx));
        }
        if !restored {
            self.restore_overlay_focus_or_preferred(window, cx);
        }
        cx.notify();
    }

    pub(super) fn has_blocking_modal_overlay(&self, cx: &gpui::App) -> bool {
        self.palette.open
            || self.runtime_monitor_open
            || self.import_sessions.open
            || self.peer_manager_open
            || self.slash_template_modal_open
            || self.rename_thread_modal.is_some()
            || self.archive_thread_confirm.is_some()
            || self.pending_slash_template_delete_confirm.is_some()
            || self.annotation_popover.is_some()
            || self.is_lightbox_open(cx)
    }

    #[allow(dead_code)]
    pub(super) fn is_viewing_changes_tab(&self, viewport_width: Option<f32>, cx: &gpui::App) -> bool {
        let right_visible = match viewport_width {
            Some(vw) => self.layout.metrics(vw, 900.0).right_panel_visible,
            None => self.last_right_panel_visible,
        };
        right_visible
            && self.inspector_page == InspectorPage::Changes
            && self.right_files.panel.change_source == ChangeSource::Confirmed
            && !self.has_blocking_modal_overlay(cx)
    }

    #[allow(dead_code)]
    pub(super) fn clear_active_unread_changes_if_viewing(&mut self, viewport_width: Option<f32>, cx: &gpui::App) {
        if self.store.active_remote_thread.is_some()
            || !self.window_is_active
            || !self.is_viewing_changes_tab(viewport_width, cx)
        {
            return;
        }
        let Some(tid) = self.store.active_thread_id.clone() else {
            return;
        };
        if self.store.mark_thread_changes_read(&tid) {
            self.dispatch_core_command(UiCommand::MarkChangesRead { thread_id: tid });
        }
    }

    #[allow(dead_code)]
    pub(super) fn clear_active_unread_changes_if_viewing_in_window(&mut self, window: &Window, cx: &gpui::App) {
        if self.store.active_remote_thread.is_some() || !window.is_window_active() {
            return;
        }
        self.window_is_active = true;
        let vw = f32::from(window.viewport_size().width);
        self.clear_active_unread_changes_if_viewing(Some(vw), cx);
    }

    pub fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = toggle_theme_mode(cx);
        self.theme_mode = next;
        crate::push_settings_event(crate::settings::SettingsEvent::ThemeModeChanged(next), cx);
        window.refresh();
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        let vw = f32::from(window.viewport_size().width);
        let frame = shell_metrics(&self.layout, vw, 900.);
        if frame.sidebar_auto_collapsed {
            self.tree_overlay = !self.tree_overlay;
        } else if frame.is_drawer_mode {
            self.layout.toggle_sidebar(vw);
        } else {
            self.layout.sidebar_user_open = !self.layout.sidebar_user_open;
        }
        cx.notify();
    }

    pub fn toggle_right_panel(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        let vw = f32::from(window.viewport_size().width);
        self.initial_panel_pending = false;
        self.layout.toggle_right_panel(vw);
        self.last_right_panel_visible = self.layout.metrics(vw, 900.0).right_panel_visible;
        if !self.last_right_panel_visible {
            self.right_files.panel.presented_changes = None;
        }
        cx.notify();
    }

    pub fn toggle_workspace_quick_menu(
        &mut self,
        target: WorkspaceQuickMenuTarget,
        cx: &mut Context<Self>,
    ) {
        self.cold_start_ignition.interrupt();
        self.header_more_menu_open = false;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.workspace_quick_menu = if self.workspace_quick_menu == Some(target) {
            None
        } else {
            self.workspace_quick_menu_gen = self.workspace_quick_menu_gen.saturating_add(1);
            Some(target)
        };
        cx.notify();
    }

    pub fn dismiss_workspace_quick_menu(&mut self, cx: &mut Context<Self>) {
        if self.workspace_quick_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn toggle_header_more_menu(&mut self, cx: &mut Context<Self>) {
        self.cold_start_ignition.interrupt();
        self.workspace_quick_menu = None;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.header_more_menu_open = !self.header_more_menu_open;
        if self.header_more_menu_open {
            self.header_more_menu_gen = self.header_more_menu_gen.saturating_add(1);
        }
        cx.notify();
    }

    pub fn dismiss_header_more_menu(&mut self, cx: &mut Context<Self>) {
        if self.header_more_menu_open {
            self.header_more_menu_open = false;
            cx.notify();
        }
    }

    pub fn open_right_panel_session_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_inspector(InspectorPage::Context, true, Some(window), cx);
    }

    pub fn switch_workspace_from_quick_menu(
        &mut self,
        workspace_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace_quick_menu = None;
        let is_empty_state =
            self.store.active_thread_id.is_none() && self.store.active_remote_thread.is_none();
        if is_empty_state {
            self.select_workspace_with_window(workspace_id, window, cx);
            return;
        }
        // Historical thread safety: if user picks the same workspace as the active local thread,
        // keep the thread view undisturbed; switching to another workspace flushes the thread's
        // own draft and opens the target workspace's empty-state draft via `WorkspaceEmptyDraftCache`.
        if self.store.active_remote_thread.is_none()
            && self
                .store
                .active_thread_workspace()
                .is_some_and(|w| w.id == workspace_id)
        {
            cx.notify();
            return;
        }
        let is_uncategorized =
            workbench_core::model::is_uncategorized_workspace_id(&workspace_id);
        let target_path = self
            .store
            .workspace_by_id(&workspace_id)
            .map(|w| w.path.clone());
        self.start_new_thread(Some(workspace_id), window, cx);
        self.sync_right_files_workspace_state(cx);
        if self.core_handle.is_some() {
            if is_uncategorized {
                self.dispatch_core_command(UiCommand::OpenUncategorizedWorkspace);
            } else if let Some(path) = target_path {
                self.dispatch_core_command(UiCommand::OpenWorkspace { path });
            }
        }
    }

    pub fn close_right_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.initial_panel_pending = false;
        self.tree_overlay = false;
        self.layout.close_right_panel(vw);
        self.last_right_panel_visible = false;
        self.restore_overlay_focus_or_preferred(window, cx);
        cx.notify();
    }

    pub fn close_responsive_drawer(&mut self, cx: &mut Context<Self>) {
        if self.tree_overlay {
            self.tree_overlay = false;
        } else if !self.layout.close_drawer() {
            self.layout.close_right_panel(self.last_viewport_width);
        }
        cx.notify();
    }

    fn sidebar_region_focus_handle(
        &mut self,
        is_rail: bool,
        cx: &mut Context<Self>,
    ) -> gpui::FocusHandle {
        if !is_rail
            && (self.sidebar_filter_open || !self.store.filter.search_query.trim().is_empty())
        {
            self.search_input.read(cx).focus_handle(cx)
        } else if is_rail {
            self.focus_rings.handle("rail-new", cx)
        } else {
            self.focus_rings.handle("btn-new-thread", cx)
        }
    }

    fn right_panel_region_focus_handle(&mut self, cx: &mut Context<Self>) -> gpui::FocusHandle {
        if self.inspector_page.is_permanent() {
            self.focus_rings.handle("btn-right-v7-tab-0", cx)
        } else {
            self.focus_rings.handle("btn-inspector-subpage-back", cx)
        }
    }

    /// Cycles keyboard focus across visible shell landmarks (`005` / F1: `F6` / `Shift+F6`).
    /// Topbar -> Visible Sidebar -> Transcript -> Composer -> Visible Right Inspector.
    pub(super) fn cycle_shell_region_focus(
        &mut self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_lightbox_open(cx) {
            return;
        }
        let vw = f32::from(window.viewport_size().width);
        let vh = f32::from(window.viewport_size().height);
        let frame = shell_metrics(&self.layout, vw, vh);

        // If a drawer overlay is open, keep region focus inside that drawer on an actually rendered control.
        if self.tree_overlay || frame.sidebar_is_drawer {
            let fh = self.sidebar_region_focus_handle(false, cx);
            fh.focus(window, cx);
            return;
        }
        if frame.right_panel_is_drawer {
            let fh = self.right_panel_region_focus_handle(cx);
            fh.focus(window, cx);
            return;
        }

        let has_active_thread = self.store.active_display_thread().is_some();
        let is_rail = (frame.sidebar_width - RAIL_WIDTH).abs() < 1.0;
        let regions = collect_visible_f6_regions(
            frame.sidebar_visible,
            has_active_thread,
            frame.right_panel_visible,
        );
        let mut handles: Vec<gpui::FocusHandle> = Vec::with_capacity(regions.len());
        for region in regions {
            match region {
                ShellFocusRegion::Topbar => {
                    handles.push(self.focus_rings.handle("btn-collapse-sidebar", cx));
                }
                ShellFocusRegion::Sidebar => {
                    handles.push(self.sidebar_region_focus_handle(is_rail, cx));
                }
                ShellFocusRegion::Transcript => {
                    handles.push(self.transcript.focus_handle.clone());
                }
                ShellFocusRegion::Composer => {
                    handles.push(self.composer_textarea.read(cx).focus_handle(cx));
                }
                ShellFocusRegion::RightPanel => {
                    handles.push(self.right_panel_region_focus_handle(cx));
                }
            }
        }
        if handles.is_empty() {
            return;
        }
        let current_ix = handles
            .iter()
            .position(|h| h.is_focused(window) || h.contains_focused(window, cx));
        let next_ix = match current_ix {
            Some(ix) if reverse => (ix + handles.len() - 1) % handles.len(),
            Some(ix) => (ix + 1) % handles.len(),
            None if reverse => handles.len() - 1,
            None => 0,
        };
        handles[next_ix].focus(window, cx);
        cx.notify();
    }

    pub fn reset_right_panel_width(&mut self, window: &Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout
            .set_right_panel_width(DRAWER_WIDTH, vw);
        cx.notify();
    }

    pub fn reset_sidebar_width(&mut self, _window: &Window, cx: &mut Context<Self>) {
        let anchor_before = self
            .store
            .active_display_thread()
            .and_then(|t| self.transcript.top_anchor_snapshot(t));
        self.resizing_sidebar = false;
        self.layout.reset_sidebar_width();
        crate::theme::set_sidebar_width_preference(None, cx);
        if let Some(t) = self.store.active_display_thread() {
            self.transcript.restore_top_anchor_snapshot(t, anchor_before);
        }
        cx.notify();
    }

    fn on_sidebar_resizer_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if event.click_count >= 2 {
            self.reset_sidebar_width(window, cx);
            return;
        }
        let vw = f32::from(window.viewport_size().width);
        let vh = f32::from(window.viewport_size().height);
        let metrics = shell_metrics(&self.layout, vw, vh);
        if !metrics.sidebar_resizable {
            return;
        }
        self.sidebar_resize_grab_offset = f32::from(event.position.x) - metrics.sidebar_width;
        self.sidebar_resize_start_desired = self.layout.sidebar_desired_width;
        self.resizing_sidebar = true;
        cx.notify();
    }

    pub(crate) fn reset_main_content_width(&mut self, _window: &Window, cx: &mut Context<Self>) {
        let anchor_before = self
            .store
            .active_display_thread()
            .and_then(|t| self.transcript.top_anchor_snapshot(t));
        self.resizing_main_content = None;
        self.layout.reset_main_content_width();
        crate::theme::set_main_content_width_preference(None, cx);
        if let Some(t) = self.store.active_display_thread() {
            self.transcript.restore_top_anchor_snapshot(t, anchor_before);
        }
        cx.notify();
    }

    pub(crate) fn nudge_main_content_width(
        &mut self,
        delta: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let vw = f32::from(window.viewport_size().width);
        let vh = f32::from(window.viewport_size().height);
        let metrics = shell_metrics(&self.layout, vw, vh);
        if !metrics.main_content_resizable {
            return;
        }
        let anchor_before = self
            .store
            .active_display_thread()
            .and_then(|t| self.transcript.top_anchor_snapshot(t));
        let next = symmetric_drag_main_content_width(
            metrics.main_content_width,
            delta * 0.5,
            MainContentResizeSide::Right,
            metrics.main_width,
        );
        self.layout.set_main_content_width(Some(next));
        crate::theme::set_main_content_width_preference(self.layout.main_content_desired_width, cx);
        if let Some(t) = self.store.active_display_thread() {
            self.transcript.restore_top_anchor_snapshot(t, anchor_before);
        }
        cx.notify();
    }

    pub(crate) fn on_main_content_resizer_mouse_down(
        &mut self,
        side: MainContentResizeSide,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        GlobalState::suppress_text_selection(cx);
        cx.stop_propagation();
        if event.click_count >= 2 {
            self.reset_main_content_width(window, cx);
            return;
        }
        let vw = f32::from(window.viewport_size().width);
        let vh = f32::from(window.viewport_size().height);
        let metrics = shell_metrics(&self.layout, vw, vh);
        if !metrics.main_content_resizable {
            return;
        }
        self.main_content_resize_start_x = f32::from(event.position.x);
        self.main_content_resize_start_width = metrics.main_content_width;
        self.main_content_resize_start_desired = self.layout.main_content_desired_width;
        self.resizing_main_content = Some(side);
        cx.notify();
    }

    pub fn toggle_right_panel_diff_file(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.collapsed_diff_files.remove(&path) {
            self.collapsed_diff_files.insert(path);
        }
        cx.notify();
    }

    fn is_any_text_input_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.search_input.read(cx).focus_handle(cx).is_focused(window)
            || self
                .library_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .workspace_path_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .rename_thread_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .all_tabs_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .pairing_code_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .composer_textarea
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .annotation_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .slash_template_name_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .slash_template_desc_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .slash_template_model_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .slash_template_body_textarea
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .user_message_edit_textarea
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .question_inputs
                .values()
                .any(|inp| inp.read(cx).focus_handle(cx).is_focused(window))
            || self
                .question_textareas
                .values()
                .any(|ta| ta.read(cx).focus_handle(cx).is_focused(window))
            || self
                .right_files
                .panel
                .reasons
                .values()
                .any(|ta| ta.read(cx).focus_handle(cx).is_focused(window))
            || self
                .right_files
                .panel
                .editors
                .values()
                .any(|(_, ta)| ta.read(cx).focus_handle(cx).is_focused(window))
    }

    pub fn select_right_tab(
        &mut self,
        tab: RightPanelViewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = InspectorPage::from_core_tab(tab);
        self.open_inspector(page, true, Some(window), cx);
    }

    fn on_shell_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_any_input_composing(cx) {
            return;
        }
        let mods = &event.keystroke.modifiers;

        // Ctrl+C / Cmd+C copies the window selection only when no text input has focus.
        if (mods.control || mods.platform)
            && !mods.alt
            && !mods.shift
            && event.keystroke.key.eq_ignore_ascii_case("c")
            && !self.is_any_text_input_focused(window, cx)
            && TextSelection::has_selection(window, cx)
        {
            let selected = TextSelection::selected_text(window, cx);
            if !selected.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(selected));
                self.show_toast(ToastTone::Success, "已复制所选文本", cx);
                cx.stop_propagation();
                return;
            }
        }

        // WO-120A: Single-key shortcuts (Q / A / B) for the floating Selection Action Pill
        // when no text input is focused and no blocking overlay is open.
        if !mods.control
            && !mods.platform
            && !mods.alt
            && !mods.shift
            && !self.is_any_text_input_focused(window, cx)
            && self.annotation_popover.is_none()
            && !self.palette.open
            && !self.runtime_monitor_open
            && !self.peer_manager_open
            && !self.slash_template_modal_open
            && self.rename_thread_modal.is_none()
            && self.archive_thread_confirm.is_none()
            && self.thread_context_menu.is_none()
            && self.workspace_quick_menu.is_none()
            && !self.header_more_menu_open
            && TextSelection::has_selection(window, cx)
        {
            let key = event.keystroke.key.as_str();
            if key.eq_ignore_ascii_case("q")
                || key.eq_ignore_ascii_case("a")
                || key.eq_ignore_ascii_case("b")
            {
                let selection = self
                    .store
                    .active_display_thread()
                    .and_then(|thread| {
                        self.transcript
                            .text_views
                            .inspect_annotatable_selection(thread, window, cx)
                    })
                    .or_else(|| {
                        if self.inspector_page == InspectorPage::Library {
                            self.right_files
                                .preview
                                .as_ref()
                                .and_then(|p| p.inspect_annotatable_selection(window, cx))
                        } else {
                            None
                        }
                    });
                if let Some(sel) = selection {
                    if key.eq_ignore_ascii_case("q") {
                        self.add_selection_quote_to_composer(sel, window, cx);
                    } else if key.eq_ignore_ascii_case("a") {
                        self.open_annotation_popover_from_selection(sel, window, cx);
                    } else {
                        self.enqueue_selection_for_btw(sel, window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
            }
        }

        if event.keystroke.key.eq_ignore_ascii_case("escape") {
            if self.is_lightbox_open(cx) {
                self.close_lightbox_with_focus_restore(window, cx);
                cx.stop_propagation();
                return;
            }
            if self.import_sessions.open {
                if !self.is_any_input_composing(cx) {
                    if !self.import_sessions.importing {
                        self.close_import_sessions_modal(true, window, cx);
                    }
                    cx.stop_propagation();
                }
                return;
            }
            if self.resizing_right {
                self.resizing_right = false;
                self.layout.right_panel_desired_width = self.resize_start_width;
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.resizing_sidebar {
                let anchor_before = self
                    .store
                    .active_display_thread()
                    .and_then(|t| self.transcript.top_anchor_snapshot(t));
                self.resizing_sidebar = false;
                self.layout.sidebar_desired_width = self.sidebar_resize_start_desired;
                if let Some(t) = self.store.active_display_thread() {
                    self.transcript.restore_top_anchor_snapshot(t, anchor_before);
                }
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.resizing_main_content.take().is_some() {
                let anchor_before = self
                    .store
                    .active_display_thread()
                    .and_then(|t| self.transcript.top_anchor_snapshot(t));
                self.layout.main_content_desired_width = self.main_content_resize_start_desired;
                if let Some(t) = self.store.active_display_thread() {
                    self.transcript.restore_top_anchor_snapshot(t, anchor_before);
                }
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.sidebar_filter_open
                && self
                    .search_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            {
                self.close_sidebar_filter(window, cx);
                cx.stop_propagation();
                return;
            }
            if self.editing_user_message.is_some() {
                self.cancel_edit_user_message(cx);
                cx.stop_propagation();
                return;
            }
            if let Some(tid) = self.store.active_thread_id.as_deref()
                && self.right_files.panel.editors.contains_key(tid)
            {
                self.finish_diff(false, cx);
                cx.stop_propagation();
                return;
            }
            if self.archive_thread_confirm.take().is_some() {
                self.restore_overlay_focus_or_preferred(window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.inline_rename {
                self.finish_inline_rename(false, window, cx);
                cx.stop_propagation();
                return;
            }
            if self.rename_thread_modal.take().is_some() {
                self.restore_overlay_focus_or_preferred(window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.runtime_monitor_open {
                self.close_runtime_monitor(cx);
                self.restore_overlay_focus_or_preferred(window, cx);
                cx.stop_propagation();
                return;
            }
            if self.session_tab_menu.take().is_some() {
                cx.stop_propagation();
                cx.notify();
                return;
            }
            let vw = f32::from(window.viewport_size().width);
            let vh = f32::from(window.viewport_size().height);
            let frame = shell_metrics(&self.layout, vw, vh);
            let drawer_open = self.tree_overlay || frame.sidebar_is_drawer || frame.right_panel_is_drawer;
            let has_clearable_selection = !self.is_any_text_input_focused(window, cx)
                && TextSelection::has_selection(window, cx);

            match decide_main_window_esc_action(
                self.is_any_input_composing(cx),
                self.palette.open,
                self.is_mention_menu_open(cx),
                self.is_slash_menu_open(cx),
                self.header_more_menu_open,
                self.workspace_quick_menu.is_some(),
                self.new_thread_menu_open,
                self.add_workspace_menu_open,
                self.workspace_context_menu.is_some(),
                self.thread_context_menu.is_some(),
                self.composer_menu.is_some(),
                self.pending_slash_template_delete_confirm.is_some(),
                self.slash_template_modal_open,
                self.peer_manager_open,
                self.annotation_popover.is_some(),
                drawer_open,
                self.toast.is_visible(),
                has_clearable_selection,
            ) {
                MainWindowEscAction::PassThroughIme | MainWindowEscAction::None => {}
                MainWindowEscAction::CloseCommandPalette => {
                    self.close_command_palette(true, window, cx);
                    cx.stop_propagation();
                }
                MainWindowEscAction::DismissMentionMenu => {
                    self.dismiss_mention_menu(cx);
                    cx.stop_propagation();
                }
                MainWindowEscAction::DismissSlashMenu => {
                    self.dismiss_slash_menu(cx);
                    cx.stop_propagation();
                }
                MainWindowEscAction::DismissHeaderMoreMenu => {
                    self.header_more_menu_open = false;
                    cx.stop_propagation();
                    cx.notify();
                }
                MainWindowEscAction::DismissWorkspaceQuickMenu => {
                    self.workspace_quick_menu = None;
                    cx.stop_propagation();
                    cx.notify();
                }
                MainWindowEscAction::DismissNewThreadMenu => {
                    self.new_thread_menu_open = false;
                    cx.stop_propagation();
                    cx.notify();
                }
                MainWindowEscAction::DismissAddWorkspaceMenu => {
                    self.add_workspace_menu_open = false;
                    cx.stop_propagation();
                    cx.notify();
                }
                MainWindowEscAction::DismissWorkspaceContextMenu => {
                    self.workspace_context_menu = None;
                    cx.stop_propagation();
                    cx.notify();
                }
                MainWindowEscAction::DismissThreadContextMenu => {
                    self.thread_context_menu = None;
                    cx.stop_propagation();
                    cx.notify();
                }
                MainWindowEscAction::DismissComposerMenu => {
                    self.composer_menu = None;
                    cx.stop_propagation();
                    cx.notify();
                }
                MainWindowEscAction::CancelDangerousConfirm => {
                    self.pending_slash_template_delete_confirm = None;
                    cx.stop_propagation();
                    cx.notify();
                }
                MainWindowEscAction::CloseSlashTemplateModal => {
                    self.close_slash_template_manager(cx);
                    cx.stop_propagation();
                }
                MainWindowEscAction::ClosePeerManagerModal => {
                    self.close_peer_manager_modal(cx);
                    cx.stop_propagation();
                }
                MainWindowEscAction::DismissAnnotationPopover => {
                    self.annotation_popover = None;
                    cx.stop_propagation();
                    cx.notify();
                }
                MainWindowEscAction::CloseResponsiveDrawer => {
                    self.close_responsive_drawer(cx);
                    self.restore_overlay_focus_or_preferred(window, cx);
                    cx.stop_propagation();
                }
                MainWindowEscAction::DismissToast => {
                    self.dismiss_toast(cx);
                    cx.stop_propagation();
                }
                MainWindowEscAction::ClearTextSelection => {
                    TextSelection::clear(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
            }
        }
    }

    fn on_resizer_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.click_count >= 2 {
            self.reset_right_panel_width(window, cx);
            return;
        }
        let vw = f32::from(window.viewport_size().width);
        let vh = f32::from(window.viewport_size().height);
        let current_width = shell_metrics(&self.layout, vw, vh).right_panel_width;
        self.resize_start_width = current_width;
        // A3: Grab offset eliminates initial jump when pressing either edge of the 8 DIP handle.
        self.resize_grab_offset = (vw - f32::from(event.position.x)) - current_width;
        self.resizing_right = true;
        cx.notify();
    }

    fn on_shell_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drag_tracker
            .record_move(f32::from(event.position.x), f32::from(event.position.y));
        if let Some(side) = self.resizing_main_content {
            GlobalState::suppress_text_selection(cx);
            let vw = f32::from(window.viewport_size().width);
            let vh = f32::from(window.viewport_size().height);
            let main_width = shell_metrics(&self.layout, vw, vh).main_width;
            let pointer_x = f32::from(event.position.x);
            let anchor_before = self
                .store
                .active_display_thread()
                .and_then(|t| self.transcript.top_anchor_snapshot(t));
            self.layout.drag_main_content_width(
                self.main_content_resize_start_width,
                pointer_x - self.main_content_resize_start_x,
                side,
                main_width,
            );
            if let Some(t) = self.store.active_display_thread() {
                self.transcript.restore_top_anchor_snapshot(t, anchor_before);
            }
            cx.notify();
            return;
        }
        if self.resizing_sidebar {
            let vw = f32::from(window.viewport_size().width);
            let vh = f32::from(window.viewport_size().height);
            let metrics = shell_metrics(&self.layout, vw, vh);
            let docked_right = if metrics.right_panel_is_drawer {
                0.
            } else {
                metrics.right_panel_width
            };
            let max_w = shell_sidebar_max_width(vw, docked_right);
            let pointer_x = f32::from(event.position.x);
            let anchor_before = self
                .store
                .active_display_thread()
                .and_then(|t| self.transcript.top_anchor_snapshot(t));
            self.layout
                .drag_sidebar_width(pointer_x - self.sidebar_resize_grab_offset, max_w);
            if let Some(t) = self.store.active_display_thread() {
                self.transcript.restore_top_anchor_snapshot(t, anchor_before);
            }
            cx.notify();
            return;
        }
        if !self.resizing_right {
            return;
        }
        let vw = f32::from(window.viewport_size().width);
        let pointer_x = f32::from(event.position.x);
        let anchor_before = self
            .store
            .active_display_thread()
            .and_then(|t| self.transcript.top_anchor_snapshot(t));
        self.layout.right_panel_desired_width = (vw - pointer_x - self.resize_grab_offset)
            .clamp(360., (vw - RAIL_WIDTH - MIN_CANVAS).max(360.))
            .round();
        if let Some(t) = self.store.active_display_thread() {
            self.transcript.restore_top_anchor_snapshot(t, anchor_before);
        }
        cx.notify();
    }

    fn on_shell_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        if let Some(target) = self.drag_tracker.finish_mouse_up_target() {
            match target {
                SidebarRowPressTarget::Local {
                    thread_id,
                    focus_interaction_id,
                } => {
                    let body_hit = if focus_interaction_id.is_none() {
                        self.store
                            .threads
                            .iter()
                            .find(|t| t.id == thread_id)
                            .and_then(|t| self.store.effective_search_result_for(t))
                            .and_then(|res| res.body_hit)
                    } else {
                        None
                    };
                    if let Some(hit) = body_hit {
                        self.select_thread_at_search_hit(thread_id, hit, window, cx);
                    } else {
                        self.select_thread(thread_id, focus_interaction_id, window, cx);
                    }
                }
                SidebarRowPressTarget::Remote {
                    host_id,
                    thread_id,
                    shared_workspace_id,
                } => {
                    self.open_remote_thread(
                        host_id,
                        thread_id,
                        Some(shared_workspace_id),
                        window,
                        cx,
                    );
                }
            }
            return;
        }
        if self.resizing_right {
            self.resizing_right = false;
            changed = true;
        }
        if self.resizing_sidebar {
            self.resizing_sidebar = false;
            crate::theme::set_sidebar_width_preference(self.layout.sidebar_desired_width, cx);
            changed = true;
        }
        if self.resizing_main_content.take().is_some() {
            crate::theme::set_main_content_width_preference(
                self.layout.main_content_desired_width,
                cx,
            );
            changed = true;
        }
        // Trigger one re-render after mouse-up so the floating "添加批注" button appears
        // immediately next to a settled TextView selection (or hides when selection was cleared).
        if TextSelection::has_selection(window, cx) || self.annotation_popover.is_some() {
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }
}

impl WorkbenchShell {
    pub(super) fn finish_inline_rename(
        &mut self,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Enter and Escape can both cause a subsequent Blur. Consume ownership first.
        if !std::mem::take(&mut self.inline_rename) {
            return;
        }
        if self
            .rename_thread_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            window.blur(cx);
        }
        if save && !self.rename_thread_input.read(cx).value().trim().is_empty() {
            self.confirm_rename_thread(cx);
        } else {
            self.dismiss_rename_thread_modal(cx);
        }
    }

    fn show_signal(&mut self, tab: SignalTab, window: &mut Window, cx: &mut Context<Self>) {
        let page = match tab {
            SignalTab::Pending => {
                self.right_files.panel.selected = None;
                InspectorPage::Pending
            }
            SignalTab::Changes => {
                self.right_files.panel.change_source = ChangeSource::Confirmed;
                self.right_files.panel.focus_change_path = None;
                InspectorPage::Changes
            }
        };
        self.open_inspector(page, true, Some(window), cx);
    }

    fn has_secondary_context_strip(&self) -> bool {
        if self.forking_in_progress {
            return true;
        }
        let store = &self.store;
        let remote = store.active_remote_thread();
        if remote.is_some() {
            return true;
        }
        let Some(thread) = store.active_thread() else {
            return false;
        };
        let worktree = store.thread_worktree_for(&thread.id);
        let fork = store.thread_fork_for(&thread.id);
        let plan = (thread.harness == HarnessKind::Agy)
            .then(|| store.agy_plan_for(&thread.id))
            .flatten();
        worktree.is_some() || fork.is_some() || plan.is_some()
    }

    fn render_topbar(
        &self,
        theme: &GpuiTheme,
        metrics: &LayoutMetrics,
        plan: HeaderPlan,
        update_label: Option<String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = &self.store;
        let active = store.active_display_thread();
        let remote = store.active_remote_thread();
        let workspace = remote
            .map(|r| r.shared_workspace_id.as_str())
            .or_else(|| store.active_thread_workspace().map(|ws| ws.name.as_str()))
            .unwrap_or("选择工作区");
        let title = active.map_or("新建会话", |t| t.title.as_str());
        let compact = plan.compact;
        let can_rename =
            active.is_some() && remote.is_none() && !store.is_viewing_archived_thread();
        let collapsed =
            metrics.sidebar_width == RAIL_WIDTH && !self.tree_overlay && !metrics.sidebar_is_drawer;
        let changes = active.map_or(0, confirmed_count);
        let pending_count = store.pending_interaction_count();
        let selected = if !metrics.right_panel_visible {
            None
        } else {
            match self.inspector_page {
                InspectorPage::Pending => Some(SignalTab::Pending),
                InspectorPage::Changes => Some(SignalTab::Changes),
                InspectorPage::Library
                | InspectorPage::Context
                | InspectorPage::Background
                | InspectorPage::Explain => None,
            }
        };
        let mut visible_signals = Vec::new();
        for (tab, id, label, count) in [
            (SignalTab::Pending, "shell-pending", "待处理", pending_count),
            (SignalTab::Changes, "shell-changes", "改动", changes),
        ] {
            let show = match tab {
                SignalTab::Pending => count > 0 || !plan.hide_zero_signals || selected == Some(tab),
                SignalTab::Changes => {
                    !plan.collapse_non_pending_signals
                        && (count > 0 || !plan.hide_zero_signals || selected == Some(tab))
                }
            };
            if show {
                visible_signals.push((tab, id, label, count));
            }
        }
        let mut signals = div()
            .h(px(30.))
            .p(px(2.))
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap(px(2.))
            .rounded(theme.r_md)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line);
        let has_any_signal = !visible_signals.is_empty();
        for (sig_ix, (tab, id, label, count)) in visible_signals.into_iter().enumerate() {
            let on = selected == Some(tab);
            let beacon = tab == SignalTab::Pending && count > 0;
            let mark = if beacon { theme.caution } else { theme.brand };
            if sig_ix > 0 {
                signals = signals.child(div().w(px(1.)).h(px(14.)).bg(theme.line));
            }
            let segment = div()
                .id(id)
                .relative()
                .h(px(24.))
                .px(px(if compact { 5. } else { 9. }))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .rounded(theme.r_control)
                .cursor_pointer()
                .text_size(px(theme.typo.caption_size))
                .whitespace_nowrap()
                .text_color(if on || beacon {
                    theme.text
                } else {
                    theme.text_muted
                })
                .when(on, |el| el.bg(theme.raised).shadow(theme.sh_xs.clone()))
                .when(tab == SignalTab::Pending, |el| {
                    el.border_1()
                        .border_color(mark.opacity(if beacon { 0.28 } else { 0. }))
                })
                .when(beacon, |el| el.bg(theme.beacon))
                .when(!beacon, |el| el.hover(|s| s.bg(theme.hover)))
                .when(tab == SignalTab::Pending, |el| {
                    el.child(
                        div()
                            .w(px(12.))
                            .h(px(12.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(beacon, |ring| {
                                ring.bg(mark.opacity(0.18))
                                    .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(mark))
                            }),
                    )
                })
                .child(label)
                .child(
                    div()
                        .min_w(px(9.))
                        .font_features(theme.tabular_nums())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(if beacon {
                            mark
                        } else if count == 0 {
                            theme.text_faint
                        } else {
                            theme.text_muted
                        })
                        .child(count.to_string()),
                )
                .when(on, |el| {
                    el.child(
                        div()
                            .absolute()
                            .bottom(px(0.))
                            .w(px(16.))
                            .h(px(2.))
                            .rounded_full()
                            .bg(mark),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if on {
                        this.close_right_panel(window, cx);
                    } else {
                        this.show_signal(tab, window, cx);
                    }
                }));
            signals = signals.child(crate::theme::with_neutral_focus(
                segment,
                &self.focus_rings.handle(id, cx),
                theme,
            ));
        }

        let title_tooltip = title.to_owned();
        let title_element = if self.inline_rename {
            div()
                .id("shell-title-editor")
                .w(px(240.))
                .min_w(px(0.))
                .h(px(28.))
                .px(px(8.))
                .rounded(theme.r_control)
                .border_1()
                .border_color(theme.brand)
                .bg(theme.raised)
                .capture_action(cx.listener(
                    |this, _: &gpui_component::input::Escape, window, cx| {
                        if !this.rename_thread_input.read(cx).is_composing() {
                            this.finish_inline_rename(false, window, cx);
                            cx.stop_propagation();
                        }
                    },
                ))
                .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                    if !this.rename_thread_input.read(cx).is_composing() {
                        this.finish_inline_rename(true, window, cx);
                    }
                }))
                .child(
                    Input::new(&self.rename_thread_input)
                        .appearance(false)
                        .bordered(false)
                        .text_size(px(theme.typo.ui_size)),
                )
                .into_any_element()
        } else {
            let button = div()
                .id("shell-title")
                .min_w(px(96.))
                .px(px(6.))
                .py(px(2.))
                .rounded(theme.r_control)
                .truncate()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_size(px(15.))
                .line_height(px(22.))
                .tooltip(move |window, cx| Tooltip::new(title_tooltip.clone()).build(window, cx))
                .child(title.to_owned())
                .when(can_rename, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.store.active_remote_thread().is_none()
                                && !this.store.is_viewing_archived_thread()
                                && let Some(t) = this.store.active_thread()
                            {
                                let (id, title) = (t.id.clone(), t.title.clone());
                                this.inline_rename = true;
                                this.open_rename_thread_modal(id, title, window, cx);
                            }
                        }))
                });
            if can_rename {
                crate::theme::with_neutral_focus(
                    button,
                    &self.focus_rings.handle("shell-title", cx),
                    theme,
                )
                .into_any_element()
            } else {
                button.into_any_element()
            }
        };
        let mem_kib = store.memory_readings.app_private_ws_kib;
        let mem_label = MemoryHistoryRing::format_compact_mb(mem_kib);
        let mem_dot_color = match mem_kib {
            Some(kib) if kib >= 1024 * 1024 => theme.bad,
            Some(kib) if kib >= 512 * 1024 => theme.caution,
            Some(_) => theme.signal_success,
            None => theme.text_faint,
        };
        let mem_pill_fh = self.focus_rings.handle("shell-memory-pill", cx);
        let mem_pill = crate::theme::with_neutral_focus(
            div()
                .id("shell-memory-pill")
                .ml(px(8.))
                .h(px(28.))
                .px(px(10.))
                .rounded_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .bg(if self.runtime_monitor_open {
                    theme.accent_soft
                } else {
                    theme.subtle_fill()
                })
                .border_1()
                .border_color(if self.runtime_monitor_open {
                    theme.brand
                } else {
                    theme.line
                })
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                .active(|s| s.bg(theme.active))
                .tooltip(|window, cx| {
                    Tooltip::new("运行监控 · 查看主进程内存趋势、子进程与渲染管线")
                        .build(window, cx)
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_runtime_monitor(window, cx);
                }))
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded_full()
                        .bg(mem_dot_color)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(theme.fonts.meta())
                        .line_height(px(16.))
                        .whitespace_nowrap()
                        .text_color(if self.runtime_monitor_open {
                            theme.brand
                        } else {
                            theme.text
                        })
                        .child(mem_label),
                ),
            &mem_pill_fh,
            theme,
        );

        let chrome = effective_chrome_mode(self.layout.chrome_mode, window);
        let is_tabs_mode =
            crate::theme::current_ui_preferences(cx).session_nav_mode == SessionNavMode::Tabs;
        div()
            .id("shell-topbar")
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .right(px(0.))
            .h(px(TOPBAR_HEIGHT))
            .pl(px(12.))
            .flex()
            .items_center()
            .text_size(px(theme.typo.caption_size))
            .when(!compact && !collapsed, |bar| {
                bar.child(
                    div()
                        .size(px(28.))
                        .mr(px(8.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .relative()
                                .size(px(15.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(theme.text)
                                .child(
                                    div()
                                        .absolute()
                                        .left(px(4.))
                                        .top_0()
                                        .bottom_0()
                                        .w(px(1.))
                                        .bg(theme.text),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .left(px(7.))
                                        .top(px(4.))
                                        .w(px(4.))
                                        .h(px(1.))
                                        .bg(theme.text),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .left(px(7.))
                                        .top(px(8.))
                                        .w(px(2.))
                                        .h(px(1.))
                                        .bg(theme.text),
                                ),
                        ),
                )
            })
            .child(crate::theme::with_neutral_focus(
                div()
                    .id("btn-collapse-sidebar")
                    .w(px(28.))
                    .h(px(28.))
                    .flex_shrink_0()
                    .rounded(theme.r_control)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar(window, cx)))
                    .child(
                        svg().size(px(16.)).text_color(theme.text_muted).path(
                            if collapsed {
                                IconName::PanelLeftOpen
                            } else {
                                IconName::PanelLeftClose
                            }
                            .path(),
                        ),
                    ),
                &self.focus_rings.handle("btn-collapse-sidebar", cx),
                theme,
            ))
            .child(
                div()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .gap(px(6.))
                    .mx(px(10.))
                    .text_size(theme.fonts.caption())
                    .line_height(px(20.))
                    .child({
                        let ws_tip = workspace.to_owned();
                        let ws_btn = div()
                            .id("btn-thread-header-workspace")
                            .h(px(26.))
                            .px(px(if plan.show_workspace_label { 6. } else { 5. }))
                            .max_w(px(180.))
                            .min_w(px(26.))
                            .flex_shrink(if plan.show_workspace_label { 3. } else { 0. })
                            .rounded(theme.r_control)
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_color(theme.text_muted)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                            .tooltip(move |window, cx| {
                                Tooltip::new(format!("工作区：{ws_tip}（点击切换）"))
                                    .build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_workspace_quick_menu(
                                    WorkspaceQuickMenuTarget::Header,
                                    cx,
                                )
                            }))
                            .when(!plan.show_workspace_label, |el| {
                                el.child(
                                    svg()
                                        .path(IconName::Folder.path())
                                        .size(px(14.))
                                        .text_color(theme.text_muted)
                                        .flex_shrink_0(),
                                )
                            })
                            .when(plan.show_workspace_label, |el| {
                                el.child(div().min_w(px(0.)).truncate().child(workspace.to_owned()))
                                    .child(
                                        svg()
                                            .path(IconName::ChevronDown.path())
                                            .size(px(11.))
                                            .flex_shrink_0()
                                            .text_color(theme.text_faint),
                                    )
                            });
                        crate::theme::with_neutral_focus(
                            ws_btn,
                            &self.focus_rings.handle("btn-thread-header-workspace", cx),
                            theme,
                        )
                    })
                    .when(!is_tabs_mode && plan.show_workspace_label, |group| {
                        group.child(div().text_color(theme.text_faint.opacity(0.7)).child("/"))
                    })
                    .when(!is_tabs_mode, |group| group.child(title_element))
                    .when_some(remote, |group, remote| {
                        let host_full = format!(
                            "远端主机：{} ({})",
                            remote.host_display_name, remote.host_id
                        );
                        group.child(
                            div()
                                .id("shell-remote-host-badge")
                                .max_w(px(130.))
                                .px(px(6.))
                                .h(px(22.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .truncate()
                                .text_color(theme.signal_running_ink)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(host_full.clone()).build(window, cx)
                                })
                                .child(remote.host_display_name.clone()),
                        )
                    })
                    .child({
                        let overflow_count = if plan.collapse_non_pending_signals {
                            changes
                        } else {
                            0
                        };
                        let more_btn = div()
                            .id("btn-thread-header-more")
                            .h(px(26.))
                            .min_w(px(26.))
                            .px(px(if overflow_count > 0 { 6. } else { 0. }))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(4.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.toggle_header_more_menu(cx)),
                            )
                            .child(
                                svg()
                                    .path(IconName::Ellipsis.path())
                                    .size(px(16.))
                                    .text_color(theme.text_muted),
                            )
                            .when(overflow_count > 0, |el| {
                                el.child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_muted)
                                        .child(overflow_count.to_string()),
                                )
                            });
                        crate::theme::with_neutral_focus(
                            more_btn,
                            &self.focus_rings.handle("btn-thread-header-more", cx),
                            theme,
                        )
                    }),
            )
            .child(drag_spacer(chrome))
            .when(has_any_signal, |bar| bar.child(signals))
            .child(
                div()
                    .id("shell-search")
                    .ml(px(8.))
                    .px(px(if plan.show_search_label { 10. } else { 8. }))
                    .bg(theme.subtle_fill())
                    .h(px(30.))
                    .flex_shrink_0()
                    .rounded(theme.r_md)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .gap(px(8.))
                    .items_center()
                    .text_color(theme.text_muted)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .tooltip(|window, cx| {
                        Tooltip::new(crate::shortcut_label("搜索或命令 (Ctrl+K)")).build(window, cx)
                    })
                    .on_click(
                        cx.listener(|this, _, window, cx| this.toggle_command_palette(window, cx)),
                    )
                    .child(
                        svg()
                            .path(IconName::Search.path())
                            .size(px(14.))
                            .text_color(theme.text_muted),
                    )
                    .when(plan.show_search_label, |el| {
                        const MOD_KEY: &str = if cfg!(target_os = "macos") {
                            "⌘"
                        } else {
                            "Ctrl"
                        };
                        el.text_size(theme.fonts.caption())
                            .line_height(px(18.))
                            .child("搜索或命令")
                            .child(div().flex().items_center().gap(px(3.)).children(
                                [MOD_KEY, "K"].map(|key| {
                                    div()
                                        .min_w(px(20.))
                                        .h(px(20.))
                                        .px(px(5.))
                                        .rounded(px(5.))
                                        .border_1()
                                        .border_color(theme.line)
                                        .bg(if theme.mode == ThemeMode::Dark {
                                            theme.ghost_hover()
                                        } else {
                                            theme.raised
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(theme.fonts.micro_label())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(key)
                                }),
                            ))
                    }),
            )
            .when(plan.show_memory, |bar| bar.child(mem_pill))
            .when_some(update_label, |bar, label| {
                let pill = div()
                    .id("shell-update-pill")
                    .ml(px(8.))
                    .h(px(28.))
                    .max_w(px(UPDATE_PILL_MAX_WIDTH))
                    .px(px(10.))
                    .rounded_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .bg(theme.accent_soft)
                    .text_color(theme.brand)
                    .text_size(px(theme.typo.ui_sm_size.max(15.0)))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_settings_section(SettingsSection::Appearance, cx);
                    }))
                    .child(div().min_w(px(0.)).truncate().child(label));
                bar.child(crate::theme::with_neutral_focus(
                    pill,
                    &self.focus_rings.handle("shell-update-pill", cx),
                    theme,
                ))
            })
            .when(chrome == WindowChromeMode::Custom, |bar| {
                bar.pr(px(3. * CAPTION_WIDTH + 16.)).child(
                    div()
                        .absolute()
                        .top(px(0.))
                        .right(px(0.))
                        .child(render_window_controls(theme, window)),
                )
            })
            .when(chrome == WindowChromeMode::Native, |bar| bar.pr(px(16.)))
            .into_any_element()
    }
}

/// Match ThreadSummary::confirmed_file_changes without cloning diff hunks on every render.
pub(super) fn confirmed_count(thread: &workbench_core::model::ThreadSummary) -> usize {
    use workbench_core::model::{ToolPayload, TranscriptItem};
    if !thread.turn_changes.is_empty() {
        return thread
            .turn_changes
            .iter()
            .filter(|file| file.confirmed)
            .count();
    }
    let mut paths = std::collections::BTreeSet::<&str>::new();
    for item in &thread.transcript {
        if let TranscriptItem::ToolCall(tool) = item
            && tool.status.is_succeeded()
            && let ToolPayload::Diff { files } = &tool.payload
        {
            paths.extend(
                files
                    .iter()
                    .filter(|f| f.confirmed)
                    .map(|f| f.path.as_str()),
            );
        }
    }
    paths.len()
}

impl WorkbenchShell {
    fn watchdog_banner(&self, theme: &GpuiTheme, cx: &Context<Self>) -> Option<gpui::Div> {
        let visible: Vec<_> = self
            .watchdog_alerts
            .iter()
            .filter(|alert| {
                !self.ignored_watchdog_alerts.contains(&(
                    alert.thread_id.clone(),
                    std::mem::discriminant(&alert.phase),
                ))
            })
            .collect();
        let count = visible.len();
        if count == 0 {
            return None;
        }
        let index = self.watchdog_alert_index % count;
        let alert = visible[index];
        let status = match alert.phase {
            WatchdogEntryPhase::Observing { remaining_secs } => {
                format!("防误杀观察中，剩余 {remaining_secs} 秒")
            }
            WatchdogEntryPhase::Judging => "后台模型复核中".to_owned(),
            WatchdogEntryPhase::Terminated => "已确认卡死并自动终止".to_owned(),
            WatchdogEntryPhase::ParentWakeAttempted => "主会话已尝试唤醒".to_owned(),
        };
        let terminated = matches!(alert.phase, WatchdogEntryPhase::Terminated);
        let signal = theme.signal(workbench_core::theme::SignalPriority::Pending);
        let view_id = alert.thread_id.clone();
        let stop_id = view_id.clone();
        let ignore_key = (view_id.clone(), std::mem::discriminant(&alert.phase));
        let title = if alert.title.trim().is_empty() {
            &alert.thread_id
        } else {
            &alert.title
        };
        let tooltip = format!(
            "{title} · 已静默 {} 秒 · {}",
            alert.stalled_secs, alert.detail
        );
        let button = |id: &'static str| {
            div()
                .id(SharedString::from(format!("{id}-{}", alert.thread_id)))
                .flex_shrink_0()
                .flex()
                .items_center()
                .h(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                .px(px(7.))
                .rounded(theme.r_control)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
        };
        Some(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.))
                .px(px(12.))
                .py(px(3.))
                .bg(signal.bg)
                .text_color(signal.ink)
                .text_size(px(theme.typo.ui_size))
                .whitespace_nowrap()
                .when(count > 1, |row| {
                    row.child(
                        button("watchdog-next")
                            .child(format!("{}/{} ›", index + 1, count))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.watchdog_alert_index = (index + 1) % count;
                                cx.notify();
                            })),
                    )
                })
                .child(
                    div()
                        .id("watchdog-status")
                        .min_w(px(0.))
                        .flex_1()
                        .truncate()
                        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                        .child(format!("{status} · {title}")),
                )
                .child(button("watchdog-view").child("查看").on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.select_thread(view_id.clone(), None, window, cx);
                    },
                )))
                .when(!terminated, |row| {
                    row.child(
                        button("watchdog-stop")
                            .text_color(theme.signal_error_ink)
                            .child("终止")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dispatch_core_command(UiCommand::StopTurn {
                                    thread_id: stop_id.clone(),
                                });
                                cx.notify();
                            })),
                    )
                })
                .child(
                    button("watchdog-ignore")
                        .child("忽略")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ignored_watchdog_alerts.insert(ignore_key.clone());
                            // Core retains terminated entries until explicitly dismissed.
                            if terminated {
                                this.dispatch_core_command(UiCommand::DismissWatchdogAlert {
                                    thread_id: ignore_key.0.clone(),
                                });
                            }
                            cx.notify();
                        })),
                ),
        )
    }
}

fn context_strip(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    local_action_path: Option<&str>,
    compact: bool,
    forking_in_progress: bool,
    focus_rings: &crate::theme::FocusRingRegistry,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let remote = store.active_remote_thread();
    let thread = store.active_thread().filter(|_| remote.is_none());
    let worktree = thread.and_then(|t| store.thread_worktree_for(&t.id));
    let fork = thread.and_then(|t| store.thread_fork_for(&t.id));
    let plan = thread
        .filter(|t| t.harness == HarnessKind::Agy)
        .and_then(|t| store.agy_plan_for(&t.id).map(|plan| (t.id.clone(), plan)));
    let workspace = store.active_thread_workspace().filter(|_| remote.is_none());

    // A2: Ordinary local sessions (no worktree, fork, plan, remote, or in-flight fork) return
    // zero height to save 34 DIP of vertical reading space; terminal/folder live in Workspace Quick Menu.
    if !forking_in_progress
        && worktree.is_none()
        && fork.is_none()
        && plan.is_none()
        && remote.is_none()
    {
        return div().into_any_element();
    }

    let quick_actions = local_action_path.map(|path| {
        let term_tip = format!("在当前工作区打开终端 · {path}");
        let folder_tip = format!("打开工作区文件夹 · {path}");
        let btn_term_fh = focus_rings.handle("btn-session-open-terminal", cx);
        let btn_folder_fh = focus_rings.handle("btn-session-open-folder", cx);
        let btn_terminal = crate::theme::with_neutral_focus(
            div()
                .id("btn-session-open-terminal")
                .h(px(24.))
                .px(px(8.))
                .rounded(theme.r_control)
                .bg(theme.subtle_fill())
                .border_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .gap(px(5.))
                .cursor_pointer()
                .text_color(theme.text_muted)
                .hover(|s| {
                    s.bg(theme.hover)
                        .border_color(theme.line_strong)
                        .text_color(theme.text)
                })
                .active(|s| s.bg(theme.active))
                .tooltip(move |window, cx| Tooltip::new(term_tip.clone()).build(window, cx))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_active_session_terminal(cx);
                }))
                .child(
                    svg()
                        .path(IconName::Terminal.path())
                        .size(px(13.))
                        .text_color(theme.text_muted)
                        .flex_shrink_0(),
                )
                .when(!compact, |el| {
                    el.child(
                        div()
                            .text_size(theme.fonts.meta())
                            .line_height(px(16.))
                            .whitespace_nowrap()
                            .child("终端"),
                    )
                }),
            &btn_term_fh,
            theme,
        );
        let btn_folder = crate::theme::with_neutral_focus(
            div()
                .id("btn-session-open-folder")
                .h(px(24.))
                .px(px(8.))
                .rounded(theme.r_control)
                .bg(theme.subtle_fill())
                .border_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .gap(px(5.))
                .cursor_pointer()
                .text_color(theme.text_muted)
                .hover(|s| {
                    s.bg(theme.hover)
                        .border_color(theme.line_strong)
                        .text_color(theme.text)
                })
                .active(|s| s.bg(theme.active))
                .tooltip(move |window, cx| Tooltip::new(folder_tip.clone()).build(window, cx))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_active_session_folder(cx);
                }))
                .child(
                    svg()
                        .path(IconName::Folder.path())
                        .size(px(13.))
                        .text_color(theme.text_muted)
                        .flex_shrink_0(),
                )
                .when(!compact, |el| {
                    el.child(
                        div()
                            .text_size(theme.fonts.meta())
                            .line_height(px(16.))
                            .whitespace_nowrap()
                            .child("文件夹"),
                    )
                }),
            &btn_folder_fh,
            theme,
        );
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .flex_shrink_0()
            .child(btn_terminal)
            .child(btn_folder)
    });

    div()
        .id("shell-context")
        .h(px(34.))
        .flex_shrink_0()
        .px(px(16.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .text_size(theme.fonts.meta())
        .line_height(px(16.))
        .text_color(theme.text_faint)
        .border_b_1()
        .border_color(theme.line_subtle)
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .items_center()
                .gap(px(12.))
                .overflow_hidden()
                .when_some(worktree, |row, wt| {
                    let path = wt.path.clone();
                    row.child(
                        div()
                            .id("shell-branch")
                            .min_w(px(0.))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .font(theme.fonts.mono_font.clone())
                            .text_color(theme.text_muted)
                            .tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx))
                            .child(
                                svg()
                                    .path(IconName::GitBranch.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(theme.text_faint),
                            )
                            .child(div().min_w(px(0.)).truncate().child(wt.branch.clone())),
                    )
                })
                .when(worktree.is_none(), |row| {
                    row.when_some(remote, |row, r| {
                        row.child(
                            div()
                                .id("shell-remote-meta")
                                .min_w(px(0.))
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .text_color(theme.signal_running_ink)
                                .child(
                                    svg()
                                        .path(IconName::Server.path())
                                        .size(px(13.))
                                        .text_color(theme.signal_running_ink)
                                        .flex_shrink_0(),
                                )
                                .child(div().min_w(px(0.)).truncate().child(format!(
                                    "{} · {}",
                                    r.host_display_name, r.shared_workspace_id
                                ))),
                        )
                    })
                    .when(remote.is_none(), |row| {
                        row.when_some(workspace, |row, ws| {
                            let ws_path = ws.path.clone();
                            row.child(
                                div()
                                    .id("shell-workspace-meta")
                                    .min_w(px(0.))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .text_color(theme.text_muted)
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(ws_path.clone()).build(window, cx)
                                    })
                                    .child(
                                        svg()
                                            .path(IconName::Folder.path())
                                            .size(px(13.))
                                            .flex_shrink_0()
                                            .text_color(theme.text_faint),
                                    )
                                    .child(div().min_w(px(0.)).truncate().child(ws.name.clone())),
                            )
                        })
                    })
                })
                .when_some(plan, |row, (id, plan)| {
                    let done = plan.completed_count();
                    let total = plan.total_count();
                    let summary = plan.header_summary();
                    row.child(
                        div()
                            .id("shell-plan")
                            .flex_shrink_0()
                            .flex()
                            .gap(px(4.))
                            .items_center()
                            .cursor_pointer()
                            .font_features(theme.tabular_nums())
                            .text_color(theme.text_muted)
                            .hover(|s| s.text_color(theme.brand))
                            .tooltip(move |window, cx| {
                                Tooltip::new(summary.clone()).build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_agy_plan_expanded(id.clone(), cx)
                            }))
                            .child(format!("计划 {done}/{total}"))
                            .children((0..3).map(|i| {
                                div().w(px(8.)).h(px(3.)).rounded_full().bg(
                                    if done * 3 >= (i + 1) * total && total > 0 {
                                        theme.brand
                                    } else {
                                        theme.line_strong
                                    },
                                )
                            })),
                    )
                })
                .when(forking_in_progress, |row| {
                    row.child(
                        div()
                            .id("shell-fork-in-progress")
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(8.))
                            .h(px(22.))
                            .rounded(theme.r_chip)
                            .bg(theme.accent_soft)
                            .text_size(theme.fonts.meta())
                            .line_height(px(16.))
                            .text_color(theme.signal_running_ink)
                            .child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(theme.signal_running)
                                    .flex_shrink_0(),
                            )
                            .child(super::FORK_IN_PROGRESS_TOAST),
                    )
                })
                .when_some(fork, |row, fork| {
                    let seq = fork.forked_from_item_seq;
                    let origin = workbench_core::model::format_fork_origin_summary(fork);
                    row.child(
                        div()
                            .id("shell-fork")
                            .truncate()
                            .min_w(px(0.))
                            .text_color(theme.text_muted)
                            .tooltip(move |window, cx| {
                                Tooltip::new(origin.clone()).build(window, cx)
                            })
                            .when_some(fork.forked_from_thread_id.clone(), |el, id| {
                                el.cursor_pointer()
                                    .hover(|s| s.text_color(theme.brand))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.jump_to_fork_origin(id.clone(), seq, window, cx)
                                    }))
                            })
                            .child(format!(
                                "{} · {FORK_DISK_DISCLAIMER}",
                                fork.fork_mode.label()
                            )),
                    )
                })
                .when_some(
                    worktree.and_then(|wt| wt.base_ref.as_deref()),
                    |row, base| {
                        row.child(div().min_w(px(0.)).truncate().child(format!("基准 {base}")))
                    },
                ),
        )
        .children(quick_actions)
        .into_any_element()
}

pub(crate) fn render_pipeline_label() -> &'static str {
    #[cfg(windows)]
    {
        if mica_enabled() {
            "D3D11 / DirectWrite · Acrylic"
        } else {
            "D3D11 / DirectWrite · Opaque"
        }
    }
    #[cfg(target_os = "linux")]
    {
        if mica_enabled() {
            "wgpu / Vulkan · Blurred"
        } else {
            "wgpu / Vulkan · Opaque"
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        "GPUI Native"
    }
}

pub(crate) fn dual_kawase_status_label(enabled: bool) -> &'static str {
    if enabled {
        "已启用 · 3 槽金字塔 (GPUI_FILTERS=1)"
    } else {
        "0 / 3 槽 · 已关闭 (GPUI_FILTERS=0)"
    }
}

pub(crate) fn summarize_remote_peers(store: &WorkbenchStore) -> (bool, String) {
    let active_peers: Vec<_> = store.paired_peers.iter().filter(|p| !p.revoked).collect();
    if active_peers.is_empty() {
        return (false, "本地模式 · 未配对远端节点".to_string());
    }
    let mut online_labels = Vec::new();
    let mut reconnecting = 0usize;
    for peer in &active_peers {
        if let Some(st) = store.remote_host_states.get(&peer.host_id) {
            match st.status {
                PeerConnectionStatus::Online => {
                    let transport = st
                        .active_transport
                        .map(|t| t.label())
                        .unwrap_or("mTLS");
                    online_labels.push(format!("{} ({transport})", peer.display_name));
                }
                PeerConnectionStatus::Reconnecting => {
                    reconnecting += 1;
                }
                PeerConnectionStatus::Idle
                | PeerConnectionStatus::Offline
                | PeerConnectionStatus::Revoked => {}
            }
        }
    }
    if online_labels.len() == 1 && active_peers.len() == 1 {
        return (true, format!("在线 · {}", online_labels[0]));
    }
    if !online_labels.is_empty() {
        let relay = if store.peer_relay_connected {
            " · Relay 已连接"
        } else {
            ""
        };
        return (
            true,
            format!(
                "在线 {}/{}{relay}",
                online_labels.len(),
                active_peers.len()
            ),
        );
    }
    if reconnecting > 0 {
        return (
            false,
            format!("重连中 ({reconnecting}/{})", active_peers.len()),
        );
    }
    let relay_hint = if store.peer_relay_connected {
        " · Relay 已就绪"
    } else {
        ""
    };
    (
        false,
        format!("已配对 {} 节点 · 按需连接{relay_hint}", active_peers.len()),
    )
}

fn render_memory_sparkline(theme: &GpuiTheme, points: Vec<f32>) -> impl IntoElement {
    let grid_color = theme.line_strong;
    let line_color = theme.signal_success;
    let fill_color = theme.signal_success.opacity(0.10);

    canvas(
        |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w <= 8.0 || h <= 8.0 {
                return;
            }
            let pad_x = 4.0_f32;
            let pad_y = 6.0_f32;
            let inner_w = (w - pad_x * 2.0).max(1.0);
            let inner_h = (h - pad_y * 2.0).max(1.0);

            for frac in [0.0_f32, 0.5, 1.0] {
                let gy = y0 + pad_y + inner_h * frac;
                let mut guide = PathBuilder::stroke(px(1.0)).dash_array(&[px(3.0), px(4.0)]);
                guide.move_to(point(px(x0 + pad_x), px(gy)));
                guide.line_to(point(px(x0 + pad_x + inner_w), px(gy)));
                if let Ok(path) = guide.build() {
                    window.paint_path(path, grid_color);
                }
            }

            if points.len() < 2 {
                return;
            }
            let denom = (points.len() - 1) as f32;
            let coords: Vec<(f32, f32)> = points
                .iter()
                .enumerate()
                .map(|(i, &norm)| {
                    let px_x = x0 + pad_x + (i as f32 / denom) * inner_w;
                    let px_y = y0 + pad_y + (1.0 - norm.clamp(0.0, 1.0)) * inner_h;
                    (px_x, px_y)
                })
                .collect();

            let mut area = PathBuilder::fill();
            let base_y = y0 + h - 2.0;
            area.move_to(point(px(coords[0].0), px(base_y)));
            for &(cx_pos, cy_pos) in &coords {
                area.line_to(point(px(cx_pos), px(cy_pos)));
            }
            if let Some(&(last_x, _)) = coords.last() {
                area.line_to(point(px(last_x), px(base_y)));
            }
            area.close();
            if let Ok(path) = area.build() {
                window.paint_path(path, fill_color);
            }

            let mut stroke = PathBuilder::stroke(px(1.8));
            stroke.move_to(point(px(coords[0].0), px(coords[0].1)));
            for &(cx_pos, cy_pos) in &coords[1..] {
                stroke.line_to(point(px(cx_pos), px(cy_pos)));
            }
            if let Ok(path) = stroke.build() {
                window.paint_path(path, line_color);
            }

            if let Some(&(last_x, last_y)) = coords.last() {
                let mut dot = fill(
                    Bounds::new(
                        point(px(last_x - 3.5), px(last_y - 3.5)),
                        size(px(7.0), px(7.0)),
                    ),
                    line_color,
                );
                dot.corner_radii = Corners::all(px(3.5));
                window.paint_quad(dot);
            }
        },
    )
    .w_full()
    .h(px(68.))
}

impl WorkbenchShell {
    fn render_runtime_monitor_modal(
        &self,
        theme: &GpuiTheme,
        vh: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let readings = &self.store.memory_readings;
        let app_pid = self
            .last_process_tree_telemetry
            .as_ref()
            .map_or(std::process::id(), |t| t.app_pid);
        let mem_value = readings
            .app_private_ws_kib
            .map(|kib| format!("{:.1}", (kib as f64) / 1024.0))
            .unwrap_or_else(|| "—".to_string());
        let avg_kib = self
            .memory_history
            .average_kib()
            .or(readings.app_private_ws_kib);
        let peak_kib = self
            .memory_history
            .peak_kib()
            .or(readings.app_private_ws_kib);
        let primary_subtitle = format_primary_memory_subtitle(app_pid, avg_kib, peak_kib);
        let sparkline_points = self.memory_history.normalized_points();
        let sample_count = self.memory_history.sample_count();

        let kawase_enabled = BackdropBlur::enabled();
        let kawase_label = dual_kawase_status_label(kawase_enabled);
        let pipeline_label = render_pipeline_label();
        let storage_label = self
            .runtime_monitor_storage_summary
            .clone()
            .unwrap_or_else(|| "正在统计本地存储…".to_string());
        let (peer_online, peer_label) = summarize_remote_peers(&self.store);

        let (raw_proc_rows, live_badge_count) = build_runtime_monitor_process_rows(
            [
                self.store.process_reclaim_for(HarnessKind::Codex),
                self.store.process_reclaim_for(HarnessKind::Pi),
                self.store.process_reclaim_for(HarnessKind::Agy),
            ],
            self.last_memory_breakdown.as_ref(),
            self.last_process_tree_telemetry.as_ref(),
            readings,
        );
        let proc_rows: Vec<(String, String, String, gpui::Hsla, String)> = raw_proc_rows
            .into_iter()
            .map(|row| {
                let status_color = match row.tone {
                    RuntimeMonitorProcessTone::Success => theme.signal_success,
                    RuntimeMonitorProcessTone::Pending => theme.signal_pending,
                    RuntimeMonitorProcessTone::Error => theme.signal_error,
                    RuntimeMonitorProcessTone::Running => theme.signal_running,
                    RuntimeMonitorProcessTone::Muted => theme.text_muted,
                };
                (
                    row.name,
                    row.pid_text,
                    row.status_text,
                    status_color,
                    row.mem_text,
                )
            })
            .collect();
        let max_modal_h = (vh * 0.86).clamp(320.0, 680.0);

        let stat_row = |icon: IconName,
                        label: &'static str,
                        value: String,
                        dot_color: Option<gpui::Hsla>| {
            div()
                .py(px(5.))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(icon.path())
                                .size(px(15.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child(label),
                        ),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .when_some(dot_color, |row, color| {
                            row.child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(color)
                                    .flex_shrink_0(),
                            )
                        })
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text)
                                .truncate()
                                .child(value),
                        ),
                )
        };

        div()
            .id("runtime-monitor-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .bg(theme.scrim)
            .track_focus(&self.runtime_monitor_focus)
            .flex()
            .items_start()
            .justify_center()
            .pt(px((vh * 0.10).clamp(48.0, 110.0)))
            .px(px(16.))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key.eq_ignore_ascii_case("escape") {
                    this.close_runtime_monitor(cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_runtime_monitor(cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| this.close_runtime_monitor(cx)),
            )
            .child(
                div()
                    .id("runtime-monitor-card")
                    .relative()
                    .w(px(604.))
                    .max_w_full()
                    .max_h(px(max_modal_h))
                    .rounded(px(14.))
                    .backdrop_blur(px(24.))
                    .bg(theme.glass_overlay_bg())
                    .border_1()
                    .border_color(theme.line_strong)
                    .shadow(theme.sh_overlay.clone())
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    // 1px specular top highlight line
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(px(12.))
                            .right(px(12.))
                            .h(px(1.))
                            .bg(theme.glass_edge),
                    )
                    // Modal header
                    .child(
                        div()
                            .px(px(20.))
                            .py(px(14.))
                            .border_b_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .flex_shrink_0()
                            .child(
                                svg()
                                    .path(IconName::Activity.path())
                                    .size(px(17.))
                                    .text_color(theme.brand)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(px(17.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child("运行监控"),
                            )
                            .child(
                                div()
                                    .px(px(8.))
                                    .h(px(22.))
                                    .rounded(theme.r_chip)
                                    .bg(theme.subtle_fill())
                                    .border_1()
                                    .border_color(theme.line)
                                    .flex()
                                    .items_center()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_muted)
                                    .child(format!("实时采样 · 2s ({sample_count})")),
                            )
                            .child(
                                div()
                                    .id("monitor-btn-refresh")
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded(theme.r_control)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_color(theme.text_muted)
                                    .hover(|s| s.bg(theme.hover).text_color(theme.text))
                                    .active(|s| s.bg(theme.active))
                                    .tooltip(|window, cx| {
                                        Tooltip::new("立即采样").build(window, cx)
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_memory_sample(cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::RotateCcw.path())
                                            .size(px(14.))
                                            .text_color(theme.text_muted),
                                    ),
                            )
                            .child(
                                div()
                                    .id("monitor-btn-close")
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded(theme.r_control)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_color(theme.text_muted)
                                    .hover(|s| s.bg(theme.hover).text_color(theme.text))
                                    .active(|s| s.bg(theme.active))
                                    .tooltip(|window, cx| {
                                        Tooltip::new("关闭 (Esc)").build(window, cx)
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_runtime_monitor(cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::X.path())
                                            .size(px(15.))
                                            .text_color(theme.text_muted),
                                    ),
                            ),
                    )
                    // Scrollable body
                    .child(
                        div()
                            .id("runtime-monitor-body")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .px(px(20.))
                            .py(px(18.))
                            .flex()
                            .flex_col()
                            .gap(px(16.))
                            // 1. Primary process memory readout + live sparkline
                            .child(
                                div()
                                    .p(px(16.))
                                    .rounded(px(10.))
                                    .bg(theme.inset)
                                    .border_1()
                                    .border_color(theme.line)
                                    .flex()
                                    .items_center()
                                    .gap(px(20.))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.))
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.meta())
                                                    .text_color(theme.text_muted)
                                                    .child("主进程私有内存"),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_baseline()
                                                    .gap(px(5.))
                                                    .child(
                                                        div()
                                                            .font(theme.fonts.mono_font.clone())
                                                            .font_features(theme.tabular_nums())
                                                            .text_size(px(28.))
                                                            .line_height(px(34.))
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(theme.text)
                                                            .child(mem_value),
                                                    )
                                                    .child(
                                                        div()
                                                            .font(theme.fonts.mono_font.clone())
                                                            .text_size(px(15.))
                                                            .text_color(theme.text_muted)
                                                            .child("MB"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(6.))
                                                    .child(
                                                        div()
                                                            .w(px(6.))
                                                            .h(px(6.))
                                                            .rounded_full()
                                                            .bg(theme.signal_success)
                                                            .flex_shrink_0(),
                                                    )
                                                    .child(
                                                        div()
                                                            .font(theme.fonts.mono_font.clone())
                                                            .font_features(theme.tabular_nums())
                                                            .text_size(theme.fonts.meta())
                                                            .text_color(theme.text_faint)
                                                            .child(primary_subtitle),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(120.))
                                            .child(render_memory_sparkline(theme, sparkline_points)),
                                    ),
                            )
                            // 2. Managed subprocess table + one-click reclaim idle
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(10.))
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(8.))
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.ui_sm_size))
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(theme.text)
                                                            .child("子进程"),
                                                    )
                                                    .child(
                                                        div()
                                                            .px(px(6.))
                                                            .h(px(20.))
                                                            .rounded(theme.r_chip)
                                                            .bg(theme.subtle_fill())
                                                            .flex()
                                                            .items_center()
                                                            .font(theme.fonts.mono_font.clone())
                                                            .font_features(theme.tabular_nums())
                                                            .text_size(theme.fonts.meta())
                                                            .text_color(theme.text_muted)
                                                            .child(live_badge_count.to_string()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("monitor-btn-reclaim-idle")
                                                    .h(px(28.))
                                                    .px(px(10.))
                                                    .rounded(theme.r_control)
                                                    .bg(theme.raised)
                                                    .border_1()
                                                    .border_color(theme.line_strong)
                                                    .shadow(theme.sh_xs.clone())
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(6.))
                                                    .cursor_pointer()
                                                    .text_color(theme.text)
                                                    .hover(|s| s.bg(theme.hover))
                                                    .active(|s| s.bg(theme.active))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.reclaim_all_idle_processes(cx);
                                                    }))
                                                    .child(
                                                        svg()
                                                            .path(IconName::RotateCcw.path())
                                                            .size(px(13.))
                                                            .text_color(theme.text_muted),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .font_weight(gpui::FontWeight::MEDIUM)
                                                            .child("回收闲置"),
                                                    ),
                                            ),
                                    )
                                    // Table header
                                    .child(
                                        div()
                                            .py(px(6.))
                                            .border_b_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .items_center()
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text_faint)
                                            .child(div().w(px(160.)).child("进程"))
                                            .child(div().w(px(96.)).child("PID"))
                                            .child(div().flex_1().child("状态"))
                                            .child(
                                                div()
                                                    .w(px(96.))
                                                    .flex()
                                                    .justify_end()
                                                    .child("内存占用"),
                                            ),
                                    )
                                    // Subprocess rows
                                    .children(proc_rows.into_iter().enumerate().map(
                                        |(idx, (name, pid, status, dot_color, mem))| {
                                            div()
                                                .id(SharedString::from(format!(
                                                    "monitor-proc-row-{idx}"
                                                )))
                                                .py(px(8.))
                                                .border_b_1()
                                                .border_color(theme.line_subtle)
                                                .flex()
                                                .items_center()
                                                .text_size(px(theme.typo.caption_size))
                                                .child(
                                                    div()
                                                        .w(px(160.))
                                                        .font(theme.fonts.mono_font.clone())
                                                        .text_color(theme.text)
                                                        .truncate()
                                                        .child(name),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(96.))
                                                        .font(theme.fonts.mono_font.clone())
                                                        .font_features(theme.tabular_nums())
                                                        .text_color(theme.text_faint)
                                                        .child(pid),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(6.))
                                                        .child(
                                                            div()
                                                                .w(px(6.))
                                                                .h(px(6.))
                                                                .rounded_full()
                                                                .bg(dot_color)
                                                                .flex_shrink_0(),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_color(theme.text_muted)
                                                                .child(status),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .w(px(96.))
                                                        .flex()
                                                        .justify_end()
                                                        .font(theme.fonts.mono_font.clone())
                                                        .font_features(theme.tabular_nums())
                                                        .text_color(theme.text)
                                                        .child(mem),
                                                )
                                        },
                                    )),
                            )
                            // 3. Renderer pipeline, Dual Kawase, storage & remote peers diagnostics
                            .child(
                                div()
                                    .p(px(12.))
                                    .rounded(px(10.))
                                    .bg(theme.subtle_fill())
                                    .border_1()
                                    .border_color(theme.line)
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(stat_row(
                                        IconName::Cpu,
                                        "GPUI 渲染管线",
                                        pipeline_label.to_string(),
                                        Some(theme.signal_running),
                                    ))
                                    .child(stat_row(
                                        IconName::Layers,
                                        "Dual Kawase",
                                        kawase_label.to_string(),
                                        Some(if kawase_enabled {
                                            theme.signal_success
                                        } else {
                                            theme.text_faint
                                        }),
                                    ))
                                    .child(stat_row(
                                        IconName::MemoryStick,
                                        "本地存储与缓存",
                                        storage_label,
                                        None,
                                    ))
                                    .child(stat_row(
                                        IconName::Server,
                                        "远端 Peer",
                                        peer_label,
                                        Some(if peer_online {
                                            theme.signal_success
                                        } else {
                                            theme.text_faint
                                        }),
                                    )),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for WorkbenchShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);

        self.reconcile_empty_draft_workspace_change(window, cx);
        let is_empty_state = self.store.active_display_thread().is_none();
        self.layout.set_empty_state(is_empty_state);
        self.layout.sync_viewport_width(vw);
        // v4 keeps an open inspector over the canvas below 1280 instead of hiding it.
        self.layout.right_panel_narrow_suppressed = false;
        self.last_viewport_width = vw;
        if self.initial_panel_pending && (self.initial_state_loaded || self.core_handle.is_none()) {
            self.initial_panel_pending = false;
            if vw >= 1560.
                && self.store.pending_interaction_count() > 0
                && self.layout.right_panel_user_open == Some(false)
            {
                self.show_signal(SignalTab::Pending, window, cx);
            }
        }
        let metrics = shell_metrics(&self.layout, vw, vh);
        self.tree_overlay &= metrics.sidebar_auto_collapsed;
        if metrics.sidebar_auto_collapsed
            && self.inline_workspace_path_open
            && self
                .workspace_path_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            self.tree_overlay = true;
        }
        let tree_overlay = metrics.sidebar_is_drawer || self.tree_overlay;
        self.pending_panel = self.inspector_page == InspectorPage::Pending;
        self.last_right_panel_visible = metrics.right_panel_visible;

        // Record real GPUI render cadence and delta-to-paint latency when automated bench is active.
        if let Some(bench) = self.bench_state.as_mut()
            && bench.recording
        {
            let now = Instant::now();
            if let Some(prev) = bench.last_render_at {
                bench
                    .stats
                    .record_frame_ms(now.duration_since(prev).as_secs_f64() * 1000.0);
            }
            bench.last_render_at = Some(now);
            if let Some(enqueued_at) = bench.awaiting_paint_for_commit.take() {
                let weak = cx.weak_entity();
                window.on_next_frame(move |_, cx| {
                    let latency_ms = enqueued_at.elapsed().as_secs_f64() * 1000.0;
                    let _ = weak.update(cx, |this, _| {
                        if let Some(b) = this.bench_state.as_mut() {
                            b.stats.record_delta_to_paint_ms(latency_ms);
                        }
                    });
                });
            }
        }

        self.sync_inspector(metrics.right_panel_visible, cx);

        let now = Instant::now();
        let reduce_motion = cx.reduce_motion();
        if !is_empty_state {
            self.cold_start_ignition.interrupt();
        }
        let ignition_sample = self.cold_start_ignition.sample(now, reduce_motion);
        let send_button_sweep = self.button_sweep.sample(
            crate::theme::motion::BottomEdgeSweepState::COMPOSER_SEND_KEY,
            now,
            reduce_motion,
        );
        let approve_card_sweep = self.button_sweep.sample_active_approval(now, reduce_motion);

        let theme = cx.global::<GpuiTheme>().clone();
        if self.backdrop_mode != theme.mode {
            self.backdrop_mode = theme.mode;
            if mica_enabled() {
                window.set_background_appearance(backdrop(theme.mode, true));
            }
        }
        // Synchronize the local-`agy`-only execution mode snapshot for `render_composer_card` (`V3-09`).
        cx.set_global(self.build_composer_agy_mode_state());
        // Auto-close an invisible `Quota` popover if the active session no longer supports agy quota.
        self.close_unsupported_usage_quota_popover_if_needed();
        // Synchronize the session-bottom usage/quota/perf/cache/cost snapshot (`WO-007`, `WO-091`).
        cx.set_global(self.build_composer_usage_metrics_state());
        cx.set_global(crate::composer::ComposerCodexRateLimitsState {
            snapshot: self.codex_rate_limits.clone(),
        });
        let quota_snap_elapsed = self.sync_quota_popover_effects(now, reduce_motion, cx);
        cx.set_global(crate::composer::usage_bar::ComposerQuotaVisualState {
            snap_elapsed_secs: quota_snap_elapsed,
            backcalc_samples: self.quota_backcalc_cache.clone(),
        });
        let active_harness = self.store.active_harness();
        cx.set_global(ComposerModelSyncState {
            syncing_harness: self
                .model_sync
                .is_syncing(active_harness, now)
                .then_some(active_harness),
        });
        cx.set_global(ComposerPopoverViewportState {
            main_width: metrics.main_width,
            content_width: metrics.main_content_width,
            viewport_height: vh,
            is_drawer_mode: metrics.is_drawer_mode,
        });
        let chrome_mode = effective_chrome_mode(self.layout.chrome_mode, window);
        let resizing_right = self.resizing_right;
        let resizing_sidebar = self.resizing_sidebar;
        let resizing = resizing_right || resizing_sidebar || self.resizing_main_content.is_some();
        let main_content_resizing_side = self.resizing_main_content;
        let overlay_sidebar_width = effective_sidebar_width(
            self.layout.sidebar_desired_width,
            TREE_WIDTH,
            (vw - 48.).max(SIDEBAR_MIN_WIDTH),
        );
        // Isolate modal dialogs from background transcript TextView selection via `TextSelectionScopeId`.
        let active_scope = if self.peer_manager_open
            || self.slash_template_modal_open
            || self.palette.open
            || self.runtime_monitor_open
            || self.rename_thread_modal.is_some()
            || self.archive_thread_confirm.is_some()
        {
            self.peer_modal_selection_scope
        } else {
            self.transcript.selection_scope
        };
        TextSelection::activate_scope(active_scope, window, cx);
        // Sync per-render unified `/` and `@` autocomplete overlay states for `render_composer_card`.
        let mention_overlay_state = self.compute_mention_overlay_state(cx);
        self.mention_menu_scroll_to_selected = false;
        if mention_overlay_state.open && !self.mention_menu_was_open {
            self.mention_menu_gen = self.mention_menu_gen.saturating_add(1);
        }
        self.mention_menu_was_open = mention_overlay_state.open;
        cx.set_global(mention_overlay_state);
        let slash_overlay_state = self.compute_slash_overlay_state(cx);
        self.slash_menu_scroll_to_selected = false;
        if slash_overlay_state.open && !self.slash_menu_was_open {
            self.slash_menu_gen = self.slash_menu_gen.saturating_add(1);
        }
        self.slash_menu_was_open = slash_overlay_state.open;
        cx.set_global(slash_overlay_state);
        cx.set_global(crate::composer::slash::ConfirmedSlashCommandState {
            active: self.active_confirmed_slash_command().cloned(),
        });
        let queue_state = self.build_composer_queued_messages_state();
        let queue_has_plan = queue_state.execution_plan.is_some();
        let queue_item_count = queue_state.items.len();
        let queue_go_pending =
            queue_state.actions.primary == crate::composer::ComposerPrimaryAction::GoPending;
        cx.set_global(queue_state);
        let dock_status_state = self
            .store
            .active_display_thread()
            .map(crate::thread::build_composer_dock_status_state)
            .unwrap_or_default();
        let dock_status_thread_id = dock_status_state.thread_id.clone();
        let dock_cap_visible = !is_empty_state
            && (dock_status_state.active || queue_item_count > 0 || queue_go_pending);
        let queue_drawer_expanded = queue_item_count > 0
            && cx
                .try_global::<crate::composer::ComposerQueueDrawerState>()
                .is_none_or(|st| st.is_expanded(&dock_status_thread_id));
        cx.set_global(dock_status_state);
        self.sync_composer_placeholder(window, cx);
        let active_draft_key = self.store.active_composer_draft_key();
        // Sync persistent annotation & search jump range highlights for the active thread and
        // right-panel file/Artifact preview, and inspect whether a finalized selection should
        // surface the floating "添加批注" action (`V3-11`, `V3-16` & `V3-17`).
        let draft_anns = self
            .store
            .draft_annotations_for(active_draft_key.as_deref());
        let has_draft_annotations = !draft_anns.is_empty();
        let active_display_thread = self.store.active_display_thread();
        let active_remote_for_signal = self.store.active_remote_thread();
        let is_agy_bg_listening_only = active_remote_for_signal.is_none()
            && active_display_thread.is_some_and(|t| {
                t.harness == workbench_core::model::HarnessKind::Agy
                    && !t.has_pending_interactions()
                    && t.state
                        .running_summary()
                        .is_some_and(|s| s.starts_with("后台监听中"))
            });
        let has_disconnect_banner = active_remote_for_signal.is_none()
            && active_display_thread
                .is_some_and(|t| self.store.disconnect_banner_for(&t.id).is_some());
        let has_pending_attention = active_display_thread.is_some_and(|t| {
            t.state == workbench_core::model::ThreadRunState::NeedsAttention
                || t.has_pending_interactions()
        });
        let is_fg_running = active_display_thread
            .is_some_and(|t| t.state.is_running() && !is_agy_bg_listening_only);
        let foreground_signal = if has_disconnect_banner {
            crate::theme::motion::ForegroundSignalState::Error
        } else if has_pending_attention {
            crate::theme::motion::ForegroundSignalState::PendingAttention
        } else if is_fg_running {
            crate::theme::motion::ForegroundSignalState::Running
        } else {
            crate::theme::motion::ForegroundSignalState::Idle
        };
        let turn_start_sweep = active_display_thread.and_then(|t| {
            self.turn_start_sweep
                .sample(&t.id, foreground_signal, now, reduce_motion)
        });
        cx.set_global(crate::theme::motion::ShellMotionSnapshot {
            ignition_active: ignition_sample.active,
            ignition_emblem_expand: ignition_sample.emblem_expand,
            ignition_title_wipe: ignition_sample.title_wipe,
            ignition_dock_trim: ignition_sample.dock_trim,
            send_button_sweep,
            approve_card_sweep,
            turn_start_sweep,
            foreground_signal,
            composer_menu_gen: self.composer_menu_gen,
            slash_menu_gen: self.slash_menu_gen,
            mention_menu_gen: self.mention_menu_gen,
            workspace_quick_menu_gen: self.workspace_quick_menu_gen,
            header_more_menu_gen: self.header_more_menu_gen,
            palette_open_gen: self.palette_open_gen,
        });
        if ignition_sample.active
            || self.button_sweep.is_active_at(now, reduce_motion)
            || self.turn_start_sweep.is_active_at(now, reduce_motion)
            || quota_snap_elapsed.is_some()
        {
            window.request_animation_frame();
        }
        if let Some(preview) = self.right_files.preview.as_mut() {
            preview.sync_range_highlights(
                active_display_thread,
                draft_anns,
                self.transcript.focused_annotation_id.as_deref(),
                &theme,
                cx,
            );
        }
        let can_show_floating_annotate = self.annotation_popover.is_none()
            && !self.palette.open
            && !self.runtime_monitor_open
            && !self.peer_manager_open
            && !self.slash_template_modal_open
            && self.rename_thread_modal.is_none()
            && self.archive_thread_confirm.is_none()
            && self.thread_context_menu.is_none()
            && self.workspace_quick_menu.is_none()
            && !self.header_more_menu_open;
        let transcript_selection = if let Some(thread) = active_display_thread {
            let search_highlight = self
                .store
                .active_search_jump
                .as_ref()
                .filter(|jump| jump.thread_id == thread.id)
                .and_then(|jump| {
                    let item = thread
                        .transcript
                        .iter()
                        .find(|it| it.id() == jump.item_id)?;
                    let content = match item {
                        workbench_core::model::TranscriptItem::UserMessage { content, .. }
                        | workbench_core::model::TranscriptItem::AssistantMessage {
                            content,
                            is_streaming: false,
                            ..
                        } => content.as_str(),
                        _ => return None,
                    };
                    let range = jump
                        .source_highlight
                        .as_ref()
                        .map(|s| s.as_range())
                        .filter(|r| {
                            r.start < r.end
                                && r.end <= content.len()
                                && content.is_char_boundary(r.start)
                                && content.is_char_boundary(r.end)
                        })
                        .or_else(|| {
                            let terms = workbench_core::model::split_search_terms(&jump.query);
                            workbench_core::model::find_highlight_spans(content, &terms)
                                .into_iter()
                                .next()
                                .map(|s| s.as_range())
                        })?;
                    Some((jump.item_id.as_str(), range))
                });
            self.transcript.text_views.retain_thread_items(thread);
            self.transcript.text_views.sync_range_highlights(
                thread,
                draft_anns,
                self.transcript.focused_annotation_id.as_deref(),
                search_highlight,
                &theme,
                cx,
            );
            if can_show_floating_annotate {
                self.transcript
                    .text_views
                    .inspect_annotatable_selection(thread, window, cx)
            } else {
                None
            }
        } else {
            None
        };
        let floating_annotation_selection = transcript_selection.or_else(|| {
            if can_show_floating_annotate
                && metrics.right_panel_visible
                && self.inspector_page == InspectorPage::Library
                && self.right_files.preview.is_some()
            {
                self.right_files
                    .preview
                    .as_ref()
                    .and_then(|p| p.inspect_annotatable_selection(window, cx))
            } else {
                None
            }
        });
        self.sync_active_draft_thumbnails(cx);
        let active_draft_key_for_send = self.store.active_composer_draft_key();
        let has_draft_images = !self
            .store
            .draft_images_for(active_draft_key_for_send.as_deref())
            .is_empty();
        let has_draft_files = !self
            .store
            .draft_files_for(active_draft_key_for_send.as_deref())
            .is_empty();
        let composer_snapshot = self.composer_textarea.read(cx);
        let has_confirmed_slash = self.active_confirmed_slash_command().is_some();
        let can_send = !composer_snapshot.value().trim().is_empty()
            || has_draft_annotations
            || has_draft_images
            || has_draft_files
            || has_confirmed_slash;
        let is_submitting = self.submit_guard.is_submitting();
        let is_composing = composer_snapshot.is_composing();
        let open_composer_menu = self.composer_menu;
        let active_has_newer_history = self
            .store
            .active_display_thread()
            .is_some_and(|t| t.has_newer_history);
        let show_jump_to_bottom =
            self.transcript.show_jump_to_bottom() || active_has_newer_history;
        let jump_to_bottom_label = self
            .transcript
            .jump_to_bottom_label(self.is_active_thread_running_for_queue());
        // D2: Compute a single shared ComposerGeometry incorporating actual dock shelf / tray chip
        // height, publish it for `render_composer_card`, and sync `TextareaState::set_auto_grow`
        // whenever `max_rows` changes (and not IME composing).
        let active_draft_refs_count = self
            .store
            .draft_references_for(active_draft_key_for_send.as_deref())
            .len();
        let active_draft_anns = self
            .store
            .draft_annotations_for(active_draft_key_for_send.as_deref());
        let (active_quote_refs, active_noted_anns) =
            partition_quotes_and_noted_annotations(active_draft_anns);
        let active_draft_anns_count = active_noted_anns.len();
        let has_quote_refs = !active_quote_refs.is_empty();
        let annotation_shelf_collapsed = self.is_annotation_shelf_collapsed();
        cx.set_global(crate::composer::ComposerAnnotationShelfState {
            collapsed: annotation_shelf_collapsed,
        });
        let has_tray_chips = has_draft_images
            || has_draft_files
            || has_quote_refs
            || active_draft_refs_count > 0
            || has_confirmed_slash
            || (is_empty_state && active_draft_anns_count > 0);
        let effective_queue_count = if queue_drawer_expanded {
            queue_item_count
        } else {
            0
        };
        let actual_tray_h = crate::composer::estimate_composer_tray_height(
            queue_has_plan,
            effective_queue_count,
            active_draft_anns_count,
            has_tray_chips,
            is_empty_state,
        ) + if dock_cap_visible {
            crate::composer::COMPOSER_DOCK_CAP_HEIGHT
        } else {
            0.0
        };
        let shared_composer_geom = crate::composer::compute_composer_geometry(
            vh - 96.0,
            (theme.typo.ui_size * 1.5).max(24.0),
            crate::composer::COMPOSER_FIXED_CHROME_HEIGHT,
            actual_tray_h,
            is_empty_state,
        );
        cx.set_global(crate::composer::ComposerGeometryState(shared_composer_geom));
        let desired_composer_max_rows = shared_composer_geom.max_rows;
        if desired_composer_max_rows != self.last_composer_max_rows && !is_composing {
            let anchor_before = self
                .store
                .active_display_thread()
                .and_then(|t| self.transcript.top_anchor_snapshot(t));
            self.last_composer_max_rows = desired_composer_max_rows;
            self.composer_textarea.update(cx, |ta, cx| {
                ta.set_auto_grow(2, desired_composer_max_rows, cx);
            });
            if let Some(t) = self.store.active_display_thread() {
                self.transcript.restore_top_anchor_snapshot(t, anchor_before);
            }
        }
        if let Some(display_thread) = self.store.active_display_thread() {
            self.transcript.sync_with_thread(display_thread);
        }
        if self.inspector_page == InspectorPage::Explain {
            let btw_key = self.active_btw_queue_key();
            self.ensure_btw_session_state(&btw_key, window, cx);
        }
        let (show_load_earlier, archived_pages_remaining) = self
            .store
            .active_thread()
            .map(|thread| {
                (
                    self.transcript.show_load_earlier_banner(thread),
                    thread.archived_history_page_count(),
                )
            })
            .unwrap_or((false, 0));
        let weak_shell = cx.weak_entity();
        let active_agy_plan_expanded = self
            .store
            .active_thread_id
            .as_deref()
            .is_some_and(|tid| self.expanded_agy_plan_threads.contains(tid));
        let agy_background_expanded = self.agy_background_card_expanded;
        let slash_template_modal_open = self.slash_template_modal_open;
        let slash_template_harness = self.slash_template_harness;
        let slash_template_thinking = self.slash_template_thinking;
        let toast_item = self.toast.current().cloned();
        let active_scope_for_err = self.current_contextual_error_scope();
        let contextual_error_banner = self
            .contextual_error
            .as_ref()
            .filter(|e| e.scope == active_scope_for_err)
            .cloned();
        let pending_slash_delete_confirm = self.pending_slash_template_delete_confirm.clone();
        let slash_saved_inline = self.inline_check.is_active("slash-template-save");
        let copied_feedback_key = self.copied_feedback_key().map(str::to_string);
        let import_sessions_modal = if self.import_sessions.open {
            let input = self.import_sessions_input.clone();
            let state = self.import_sessions.clone();
            Some(render_import_sessions_modal(
                &theme, &state, &input, vw, vh, cx,
            ))
        } else {
            None
        };
        let palette_modal = if self.palette.open {
            let palette_input = self.palette_input.clone();
            let mut palette_state = std::mem::take(&mut self.palette);
            let modal = render_command_palette_modal(
                &theme,
                &mut palette_state,
                &palette_input,
                &self.store,
                window,
                cx,
            );
            self.palette = palette_state;
            Some(modal)
        } else {
            None
        };

        // Borrow store & shell caches directly without per-frame cloning (`V4-01`).
        let default_new_thread_harness =
            self.resolved_default_harness_for(&self.store.active_workspace_id, cx);
        let new_thread_menu_open = self.new_thread_menu_open;
        let add_workspace_menu_open = self.add_workspace_menu_open;
        let workspace_quick_menu = self.workspace_quick_menu;
        let header_more_menu_open = self.header_more_menu_open;
        let inline_workspace_path_open = self.inline_workspace_path_open;
        let stashed_empty_draft_workspaces = self.empty_drafts.stashed_workspace_ids();
        let store = &self.store;
        let draft_image_thumbnails = &self.draft_thumb_cache;
        let collapsed_diff_files = &self.collapsed_diff_files;
        let collapsed_workspaces = &self.collapsed_workspaces;
        let expanded_workspace_threads = &self.expanded_workspace_threads;
        let loading_workspace_threads = &self.loading_workspace_threads;
        let workspace_thread_counts = &self.workspace_thread_counts;
        let collapsed_parent_threads = &self.collapsed_parent_threads;
        let peer_host_groups = &self.peer_host_groups;
        let sidebar_host_filter = &self.sidebar_host_filter;
        let sidebar_scroll = &self.sidebar_scroll;
        let focus_rings = &self.focus_rings;
        let workspace_path_input = &self.workspace_path_input;
        let composer_textarea = &self.composer_textarea;
        let annotation_input = &self.annotation_input;
        let annotation_popover = self.annotation_popover.as_ref();
        let annotation_popover_preview_index = annotation_popover
            .map(|p| self.annotation_popover_preview_index(p))
            .unwrap_or(1);
        let active_btw_queue = self.active_btw_queue_items().to_vec();
        let active_btw_session = self.active_btw_session();
        let thread_context_menu = self.thread_context_menu.as_ref();
        let workspace_context_menu = self.workspace_context_menu.as_ref();
        let rename_thread_modal = self
            .rename_thread_modal
            .as_ref()
            .filter(|_| !self.inline_rename);
        let rename_thread_input = &self.rename_thread_input;
        let archive_thread_confirm = self.archive_thread_confirm.as_ref();
        let slash_template_editing_original_name =
            self.slash_template_editing_original_name.as_deref();
        let slash_template_name_input = &self.slash_template_name_input;
        let slash_template_desc_input = &self.slash_template_desc_input;
        let slash_template_model_input = &self.slash_template_model_input;
        let slash_template_body_textarea = &self.slash_template_body_textarea;
        let slash_template_feedback = self.slash_template_feedback.as_ref();
        let right_files = &self.right_files;
        let core_error = self.last_core_error.as_deref();
        let list_state = self.transcript.list_state.clone();
        let transcript_focus = self.transcript.focus_handle.clone();
        let prompt_anchors = self
            .store
            .active_display_thread()
            .map(|thread| self.store.prompt_anchors_for_thread(thread))
            .unwrap_or_default();
        let active_prompt_anchor_id = self.store.active_display_thread().and_then(|thread| {
            let top_ix = self.transcript.top_visible_transcript_index(thread);
            let is_at_bottom = self.transcript.scroll_anchor.is_at_bottom();
            crate::thread::prompt_rail::compute_active_prompt_anchor_id(
                &prompt_anchors,
                &thread.transcript,
                top_ix,
                is_at_bottom,
            )
        });
        let hovered_prompt_anchor_index = self.hovered_prompt_anchor_index;
        let pending_prompt_anchor_jump_item_id = self
            .pending_prompt_anchor_jump
            .as_ref()
            .filter(|(tid, _, _)| self.store.active_thread_id.as_deref() == Some(tid.as_str()))
            .map(|(_, item_id, _)| item_id.as_str());
        let prompt_rail_scroll = &self.prompt_rail_scroll;

        let ui_prefs = crate::theme::current_ui_preferences(cx);
        let is_tabs_mode = ui_prefs.session_nav_mode == SessionNavMode::Tabs;
        let toast_top_offset_px = main_shell_toast_top_offset_px(ui_prefs.session_nav_mode);
        let tab_strip_height = if is_tabs_mode {
            super::session_tabs::TAB_STRIP_HEIGHT
        } else {
            0.0
        };
        let session_tab_models = if is_tabs_mode {
            super::session_tabs::build_session_tab_models(
                store,
                &ui_prefs,
                &self.last_turn_outcomes,
                self.draft_tab_open,
            )
        } else {
            Vec::new()
        };
        let session_tab_menu = self.session_tab_menu.clone();
        let all_tabs_search_input = &self.all_tabs_search_input;
        let toast_undo_tab_pending = self.toast_undo_tab_pending;

        let local_action_path = self.active_session_local_path();
        let update_label = format_update_pill_label(update_status(cx));
        let update_width = if update_label.is_some() {
            UPDATE_PILL_MAX_WIDTH + 8.0
        } else {
            0.0
        };
        let header_plan = compute_header_plan(
            vw - update_width,
            chrome_mode,
            store.pending_interaction_count(),
            store.active_display_thread().map_or(0, confirmed_count),
            self.has_secondary_context_strip(),
        );
        let plan_popover_top = TOPBAR_HEIGHT + tab_strip_height + header_plan.context_height;
        let runtime_monitor_modal = self
            .runtime_monitor_open
            .then(|| self.render_runtime_monitor_modal(&theme, vh, cx));
        let topbar = self.render_topbar(&theme, &metrics, header_plan, update_label, window, cx);
        let context = context_strip(
            &theme,
            store,
            local_action_path.as_deref(),
            vw < 960.,
            self.forking_in_progress,
            focus_rings,
            cx,
        );
        let banner = self.watchdog_banner(&theme, cx);
        let shell_top_context: AnyElement = if is_tabs_mode || banner.is_some() {
            let tab_strip = is_tabs_mode.then(|| {
                super::session_tabs::render_session_tab_strip(
                    &theme,
                    &session_tab_models,
                    session_tab_menu.as_ref(),
                    &self.tabs_scroll,
                    metrics.right_panel_visible,
                    cx,
                )
            });
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .children(tab_strip)
                .child(context)
                .children(banner)
                .into_any_element()
        } else {
            context
        };
        let sidebar = |width| SidebarRenderProps {
            width,
            store,
            local_connected: self
                .core_handle
                .as_ref()
                .is_some_and(|core| core.is_running()),
            default_new_thread_harness,
            filter_open: self.sidebar_filter_open,
            search_input: &self.search_input,
            inline_workspace_path_open,
            collapsed_workspaces,
            expanded_workspace_threads,
            loading_workspace_threads,
            workspace_thread_counts,
            stashed_empty_draft_workspaces: &stashed_empty_draft_workspaces,
            collapsed_parent_threads,
            pinned_threads: &ui_prefs.pinned_threads,
            detached_threads: &ui_prefs.detached_threads,
            hidden_workspaces: &ui_prefs.hidden_workspaces,
            unread_threads: &ui_prefs.unread_threads,
            last_turn_outcomes: &self.last_turn_outcomes,
            peer_host_groups,
            host_filter: sidebar_host_filter,
            workspace_path_input,
            sidebar_scroll,
            focus_rings,
        };
        let inspector_page = self.inspector_page;
        let inspector_return_page = self.inspector_return_page_for_ui();
        let active_confirmed_slash = self.active_confirmed_slash_command();
        let has_blocking_overlay = self.has_blocking_modal_overlay(cx);
        let right_panel = metrics.right_panel_visible.then(|| {
            let panel = render_right_panel(
                &theme,
                RightPanelRenderProps {
                    metrics: &metrics,
                    inspector_page,
                    return_page: inspector_return_page,
                    store,
                    confirmed_slash: active_confirmed_slash,
                    collapsed_diff_files,
                    agy_background_expanded,
                    has_blocking_overlay,
                    files: right_files,
                    library_search_input: &self.library_search_input,
                    bili_panel: &self.bili_panel,
                    bili_endpoint_input: &self.bili_endpoint_input,
                    copied_key: copied_feedback_key.as_deref(),
                    btw_queue: &active_btw_queue,
                    btw_session: active_btw_session,
                    focus_rings,
                    shell: weak_shell.clone(),
                },
                window,
                cx,
            )
            .into_any_element();
            div()
                .w(px(metrics.right_panel_width))
                .h_full()
                .flex_shrink_0()
                .shadow(if metrics.right_panel_is_drawer {
                    theme.sh_overlay.clone()
                } else {
                    theme.sh_drawer.clone()
                })
                .child(panel)
        });

        div()
            .id("workbench-shell-root")
            .relative()
            .size_full()
            .pt(px(TOPBAR_HEIGHT))
            // Mica Alt can be much lighter than the paper. Attenuate its luminance
            // beneath the tint, once for the entire shell, including the canvas corner.
            .when(mica_enabled() && theme.mode == ThemeMode::Dark, |root| {
                root.bg(gpui::black().opacity(0.72))
            })
            .child(div().absolute().inset_0().bg(theme.shell_background()))
            .text_color(theme.text)
            .font(theme.fonts.ui_font.clone())
            .flex()
            .flex_row()
            .overflow_hidden()
            .when(resizing, |el| el.cursor(CursorStyle::ResizeLeftRight))
            .capture_action(cx.listener(Self::on_shell_capture_move_up))
            .capture_action(cx.listener(Self::on_shell_capture_move_down))
            .capture_action(cx.listener(Self::on_shell_capture_indent_inline))
            .capture_action(cx.listener(Self::on_shell_capture_enter))
            .capture_action(cx.listener(Self::on_shell_capture_escape))
            .capture_action(cx.listener(Self::on_shell_capture_backspace))
            .capture_key_down(cx.listener(Self::on_shell_capture_key_down))
            .on_key_down(cx.listener(Self::on_shell_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.cold_start_ignition.interrupt() {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(Self::on_shell_mouse_move))
            .on_drag_move::<DraggedThreadRef>(cx.listener(
                |this, event: &DragMoveEvent<DraggedThreadRef>, _, _| {
                    let pos = event.event.position;
                    this.drag_tracker
                        .record_move(f32::from(pos.x), f32::from(pos.y));
                },
            ))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_shell_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_shell_mouse_up))
            .child(topbar)
            .map(|root| {
                if metrics.sidebar_width == RAIL_WIDTH {
                    root.child(crate::sidebar::render_rail(
                        &theme,
                        store,
                        &ui_prefs.detached_threads,
                        is_tabs_mode,
                        focus_rings,
                        cx,
                    ))
                } else {
                    root.child(render_sidebar(
                        &theme,
                        sidebar(metrics.sidebar_width),
                        window,
                        cx,
                    ))
                }
            })
            // Center conversation paper sheet (empty state or virtualized active thread)
            .child(render_thread_sheet(
                &theme,
                ThreadSheetProps {
                    shell_context: Some(shell_top_context),
                    metrics: &metrics,
                    viewport_width: vw,
                    viewport_height: vh,
                    chrome_mode,
                    store,
                    composer: composer_textarea,
                    can_send,
                    draft_image_thumbnails,
                    is_submitting,
                    is_composing,
                    open_composer_menu,
                    workspace_quick_menu,
                    header_more_menu_open,
                    list_state,
                    transcript_focus,
                    show_jump_to_bottom,
                    jump_to_bottom_label,
                    show_load_earlier,
                    archived_pages_remaining,
                    agy_plan_expanded: active_agy_plan_expanded,
                    core_error,
                    focus_rings,
                    prompt_anchors: &prompt_anchors,
                    active_prompt_anchor_id: active_prompt_anchor_id.as_deref(),
                    hovered_prompt_anchor_index,
                    pending_prompt_anchor_jump_item_id,
                    prompt_rail_scroll,
                    main_content_resizing_side,
                    shell: weak_shell.clone(),
                },
                window,
                cx,
            ))
            .when(
                active_agy_plan_expanded && store.active_remote_thread().is_none(),
                |root| {
                    let Some(t) = store
                        .active_thread()
                        .filter(|t| t.harness == HarnessKind::Agy)
                    else {
                        return root;
                    };
                    let Some(plan) = store.agy_plan_for(&t.id) else {
                        return root;
                    };
                    let tid = t.id.clone();
                    root.child(
                        div()
                            .id("shell-plan-details")
                            .absolute()
                            .occlude()
                            .top(px(plan_popover_top))
                            .left(px(metrics.sidebar_width + 16.))
                            .w(px(420_f32.min(metrics.main_width - 32.)))
                            .max_h(px(vh * 0.45))
                            .overflow_y_scroll()
                            .p(px(12.))
                            .rounded(theme.r_md)
                            .bg(theme.floating)
                            .border_1()
                            .border_color(theme.line)
                            .shadow(theme.sh_floating.clone())
                            .text_size(px(theme.typo.caption_size))
                            .children(plan.entries.iter().map(|entry| {
                                div().py(px(4.)).child(format!(
                                    "{}  {}",
                                    entry.status.label(),
                                    entry.content
                                ))
                            }))
                            .on_mouse_down_out(cx.listener(
                                move |this, event: &MouseDownEvent, _, cx| {
                                    if f32::from(event.position.y) >= plan_popover_top {
                                        this.expanded_agy_plan_threads.remove(&tid);
                                        cx.notify();
                                    }
                                },
                            )),
                    )
                },
            )
            .when(metrics.right_panel_is_drawer || tree_overlay, |root| {
                root.child(
                    div()
                        .id("responsive-drawer-backdrop")
                        .absolute()
                        .occlude()
                        .top(px(TOPBAR_HEIGHT))
                        .bottom(px(0.))
                        .left(px(0.))
                        .right(px(0.))
                        .bg(theme.scrim)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.close_responsive_drawer(cx)),
                        ),
                )
            })
            .when_some(right_panel, |root, panel| {
                if metrics.right_panel_is_drawer {
                    root.child(
                        div()
                            .id("responsive-right-drawer-host")
                            .absolute()
                            .occlude()
                            .top(px(TOPBAR_HEIGHT))
                            .bottom(px(0.))
                            .right(px(0.))
                            .w(px(metrics.right_panel_width))
                            .bg(theme.bg)
                            .child(panel),
                    )
                } else {
                    root.child(panel)
                }
            })
            .when(metrics.right_panel_resizable && !tree_overlay, |root| {
                let resizer_fh = focus_rings.handle("right-panel-resizer", cx);
                let live_width = metrics.right_panel_width.round() as i32;
                let resizer = div()
                    .id("right-panel-resizer")
                    .absolute()
                    .right(px(metrics.right_panel_width - 4.))
                    .w(px(8.))
                    .top(px(TOPBAR_HEIGHT))
                    .bottom(px(0.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::ResizeLeftRight)
                    .group("resizer")
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_resizer_mouse_down))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        let vw = f32::from(window.viewport_size().width);
                        let max_w = (vw - RAIL_WIDTH - MIN_CANVAS).max(360.);
                        match event.keystroke.key.as_str() {
                            "left" => {
                                this.layout.right_panel_desired_width =
                                    (this.layout.right_panel_desired_width + 16.).clamp(360., max_w);
                                cx.stop_propagation();
                                cx.notify();
                            }
                            "right" => {
                                this.layout.right_panel_desired_width =
                                    (this.layout.right_panel_desired_width - 16.).clamp(360., max_w);
                                cx.stop_propagation();
                                cx.notify();
                            }
                            "home" => {
                                this.reset_right_panel_width(window, cx);
                                cx.stop_propagation();
                            }
                            _ => {}
                        }
                    }))
                    .child(
                        div()
                            .w(px(2.))
                            .h(px(48.))
                            .rounded_full()
                            .when(resizing_right, |el| el.bg(theme.brand))
                            .group_hover("resizer", |s| s.bg(theme.brand.opacity(0.75))),
                    )
                    .when(resizing_right, |el| {
                        el.child(
                            div()
                                .id("resizer-width-pill")
                                .absolute()
                                .right(px(14.))
                                .px(px(8.))
                                .h(px(24.))
                                .rounded(theme.r_control)
                                .bg(theme.floating)
                                .border_1()
                                .border_color(theme.brand)
                                .shadow(theme.sh_floating.clone())
                                .flex()
                                .items_center()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text)
                                .whitespace_nowrap()
                                .child(format!("{live_width} DIP")),
                        )
                    });
                root.child(crate::theme::with_neutral_focus(
                    resizer,
                    &resizer_fh,
                    &theme,
                ))
            })
            .when(metrics.sidebar_resizable && !tree_overlay, |root| {
                let resizer_fh = focus_rings.handle("sidebar-resizer", cx);
                let live_width = metrics.sidebar_width.round() as i32;
                let resizer = div()
                    .id("sidebar-resizer")
                    .absolute()
                    .left(px(metrics.sidebar_width - 4.))
                    .w(px(8.))
                    .top(px(TOPBAR_HEIGHT))
                    .bottom(px(0.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(CursorStyle::ResizeLeftRight)
                    .group("sidebar-resizer")
                    .tooltip(|window, cx| {
                        Tooltip::new("拖动调整侧栏宽度（双击恢复默认）").build(window, cx)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(Self::on_sidebar_resizer_mouse_down),
                    )
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        let vw = f32::from(window.viewport_size().width);
                        let vh = f32::from(window.viewport_size().height);
                        let m = shell_metrics(&this.layout, vw, vh);
                        let docked_right = if m.right_panel_is_drawer {
                            0.
                        } else {
                            m.right_panel_width
                        };
                        let max_w = shell_sidebar_max_width(vw, docked_right);
                        match event.keystroke.key.as_str() {
                            "right" => {
                                this.layout.drag_sidebar_width(m.sidebar_width + 16., max_w);
                                crate::theme::set_sidebar_width_preference(
                                    this.layout.sidebar_desired_width,
                                    cx,
                                );
                                cx.stop_propagation();
                                cx.notify();
                            }
                            "left" => {
                                this.layout.drag_sidebar_width(m.sidebar_width - 16., max_w);
                                crate::theme::set_sidebar_width_preference(
                                    this.layout.sidebar_desired_width,
                                    cx,
                                );
                                cx.stop_propagation();
                                cx.notify();
                            }
                            "home" => {
                                this.reset_sidebar_width(window, cx);
                                cx.stop_propagation();
                            }
                            _ => {}
                        }
                    }))
                    .child(
                        div()
                            .w(px(2.))
                            .h(px(48.))
                            .rounded_full()
                            .when(resizing_sidebar, |el| el.bg(theme.brand))
                            .group_hover("sidebar-resizer", |s| s.bg(theme.brand.opacity(0.75))),
                    )
                    .when(resizing_sidebar, |el| {
                        el.child(
                            div()
                                .id("sidebar-resizer-width-pill")
                                .absolute()
                                .left(px(14.))
                                .px(px(8.))
                                .h(px(24.))
                                .rounded(theme.r_control)
                                .bg(theme.floating)
                                .border_1()
                                .border_color(theme.brand)
                                .shadow(theme.sh_floating.clone())
                                .flex()
                                .items_center()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text)
                                .whitespace_nowrap()
                                .child(format!("{live_width} DIP")),
                        )
                    });
                root.child(crate::theme::with_neutral_focus(
                    resizer,
                    &resizer_fh,
                    &theme,
                ))
            })
            .when(tree_overlay, |root| {
                root.child(
                    div()
                        .id("responsive-left-drawer-host")
                        .absolute()
                        .occlude()
                        .top(px(TOPBAR_HEIGHT))
                        .bottom(px(0.))
                        .left(px(0.))
                        .w(px(overlay_sidebar_width))
                        .bg(theme.bg)
                        .shadow(theme.sh_overlay.clone())
                        .child(render_sidebar(
                            &theme,
                            sidebar(overlay_sidebar_width),
                            window,
                            cx,
                        )),
                )
            })
            // Root-level floating sidebar thread context menu (unclipped by sidebar overflow)
            .when_some(thread_context_menu, |root, menu| {
                root.child(render_thread_context_menu(
                    &theme,
                    menu,
                    &ui_prefs.pinned_threads,
                    &ui_prefs.detached_threads,
                    &ui_prefs.unread_threads,
                    vw,
                    vh,
                    cx,
                ))
            })
            // Root-level floating top session tab overlay (child dropdown / all-tabs / context menu, `WO-026`)
            .when_some(
                is_tabs_mode.then_some(session_tab_menu).flatten(),
                |root, menu| {
                    root.child(super::session_tabs::render_session_tab_overlay(
                        &theme,
                        &menu,
                        &session_tab_models,
                        &ui_prefs.pinned_threads,
                        &ui_prefs.unread_threads,
                        all_tabs_search_input,
                        TOPBAR_HEIGHT + tab_strip_height,
                        metrics.sidebar_width,
                        metrics.main_width,
                        vw,
                        vh,
                        cx,
                    ))
                },
            )
            // Root-level floating sidebar workspace context menu (`V4-17`)
            .when_some(workspace_context_menu, |root, menu| {
                root.child(render_workspace_context_menu(&theme, menu, vw, vh, cx))
            })
            // Root-level centered rename-thread modal (`WO-007`)
            .when_some(rename_thread_modal, |root, modal| {
                root.child(render_rename_thread_modal(
                    &theme,
                    modal,
                    rename_thread_input,
                    cx,
                ))
            })
            // Root-level centered archive-thread secondary confirmation dialog (`WO-007`)
            .when_some(archive_thread_confirm, |root, confirm| {
                root.child(render_archive_thread_confirm_modal(&theme, confirm, cx))
            })
            // Ctrl+Shift+N opens the engine picker without a permanent split button.
            .when(new_thread_menu_open && metrics.sidebar_visible, |root| {
                let menu_x = metrics.outer_gap + 10.0;
                let menu_y = TOPBAR_HEIGHT + 46.0;
                let active_sidebar_w = if tree_overlay {
                    overlay_sidebar_width
                } else {
                    metrics.sidebar_width
                };
                let menu_w = (active_sidebar_w - 20.).max(180.);
                root.child(render_new_thread_harness_menu(
                    &theme,
                    menu_x,
                    menu_y,
                    menu_w,
                    default_new_thread_harness,
                    store.active_remote_thread.is_some(),
                    cx,
                ))
            })
            // Root-level floating add-workspace chooser (`WO-113`: pick local folder vs. no workspace)
            .when(add_workspace_menu_open && metrics.sidebar_visible, |root| {
                let menu_x = metrics.outer_gap + 10.0;
                let menu_y = TOPBAR_HEIGHT + 86.0;
                let active_sidebar_w = if tree_overlay {
                    overlay_sidebar_width
                } else {
                    metrics.sidebar_width
                };
                let menu_w = (active_sidebar_w - 20.).max(220.);
                root.child(render_add_workspace_menu(
                    &theme, menu_x, menu_y, menu_w, cx,
                ))
            })
            // Root-level floating recent-workspaces quick switcher (`V4-19`)
            .when_some(workspace_quick_menu, |root, target| {
                root.child(render_workspace_quick_menu(
                    &theme, target, store, &metrics, vw, vh, window, cx,
                ))
            })
            // Root-level floating header `[⋯]` session operations menu (`V4-19`)
            .when(header_more_menu_open, |root| {
                root.child(render_header_more_menu(
                    &theme,
                    store.active_remote_thread(),
                    store.active_display_thread(),
                    &metrics,
                    vw,
                    vh,
                    window,
                    cx,
                ))
            })
            // Floating 3-action Selection Action Pill near active finalized-message selection (`WO-120A`)
            .when_some(floating_annotation_selection, |root, sel| {
                root.child(render_selection_action_pill(&theme, &sel, vw, vh, cx))
            })
            // Floating inline annotation input popover (`WO-120A`)
            .when_some(annotation_popover, |root, popover| {
                root.child(render_annotation_popover(
                    &theme,
                    popover,
                    annotation_popover_preview_index,
                    annotation_input,
                    vw,
                    vh,
                    cx,
                ))
            })
            // Root-level lightweight 3-field `/` prompt template manager modal (`V3-10`)
            .when(slash_template_modal_open, |root| {
                root.child(render_slash_template_modal(
                    &theme,
                    SlashTemplateModalProps {
                        templates: &store.slash_templates,
                        editing_original_name: slash_template_editing_original_name,
                        name_input: slash_template_name_input,
                        desc_input: slash_template_desc_input,
                        model_input: slash_template_model_input,
                        body_textarea: slash_template_body_textarea,
                        selected_harness: slash_template_harness,
                        selected_thinking: slash_template_thinking,
                        feedback: slash_template_feedback,
                        pending_delete_confirm: pending_slash_delete_confirm.as_deref(),
                        saved_inline_check: slash_saved_inline,
                    },
                    window,
                    cx,
                ))
            })
            // Independent centered `Ctrl+K` quick-search & `>` application command palette (`V4-07`)
            .when_some(palette_modal, |root, modal| root.child(modal))
            // Centered local external Harness sessions scan & batch import modal (`WO-006`)
            .when_some(import_sessions_modal, |root, modal| root.child(modal))
            // Root-level full-window darkroom image Lightbox (`005` / D5):
            // Mounted at shell root so composer attachment previews work even when the right panel is closed.
            .child(self.right_files.lightbox.clone())
            // Root-level full-window Markdown Table Lightbox (`WO-013`):
            .child(self.table_lightbox.clone())
            // Frosted-glass Runtime Monitor modal opened from topbar memory pill (`WO-048 AC-2`)
            .when_some(runtime_monitor_modal, |root, modal| root.child(modal))
            // F3: Persistent contextual error banner (never overwritten by ordinary copy Toasts)
            .when_some(contextual_error_banner, |root, err| {
                let sig = theme.signal(workbench_core::theme::SignalPriority::Error);
                let has_retry = err.retry_kind.is_some();
                root.child(
                    div()
                        .id("shell-contextual-error-banner")
                        .absolute()
                        .top(px(TOPBAR_HEIGHT + tab_strip_height + header_plan.context_height + 8.))
                        .left(px(metrics.sidebar_width + 16.))
                        .max_w(px(520.0_f32.min((metrics.main_width - 32.).max(240.))))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(theme.r_md)
                        .bg(sig.bg)
                        .border_1()
                        .border_color(sig.border)
                        .shadow(theme.sh_floating.clone())
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(theme.fonts.caption())
                                .text_color(sig.ink)
                                .truncate()
                                .child(match err.preserved_note {
                                    Some(note) => format!("{} · {note}", err.message),
                                    None => err.message,
                                }),
                        )
                        .when(has_retry, |row| {
                            row.child(
                                div()
                                    .id("btn-contextual-error-retry")
                                    .h(px(24.))
                                    .px(px(8.))
                                    .rounded(theme.r_chip)
                                    .bg(theme.panel)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.retry_contextual_error(cx);
                                    }))
                                    .child("重试"),
                            )
                        })
                        .child(
                            div()
                                .id("btn-contextual-error-dismiss")
                                .size(px(22.))
                                .rounded(theme.r_chip)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dismiss_contextual_error(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(12.))
                                        .text_color(sig.ink),
                                ),
                        ),
                )
            })
            // Unified non-blocking Toast notification (at most 1, auto-dismiss + Esc, `V4-08`)
            .when_some(toast_item, |root, item| {
                let undo_handler = toast_undo_tab_pending.then(|| {
                    cx.listener(|this, _, window, cx| {
                        this.undo_last_closed_session_tab(window, cx);
                    })
                });
                root.child(render_toast_overlay_with_action_at_top(
                    &theme,
                    &item,
                    "main-shell",
                    cx.listener(|this, _, _, cx| {
                        this.dismiss_toast(cx);
                    }),
                    undo_handler,
                    toast_top_offset_px,
                ))
            })
            // Client-side edge/corner resize handles for CSD environments (e.g. GNOME Wayland).
            .children(render_client_resize_handles(window))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::session_tabs::TAB_STRIP_HEIGHT;

    #[test]
    fn wo_110_main_shell_toast_offset_clears_topbar_and_session_tabs() {
        let tabs_offset = main_shell_toast_top_offset_px(SessionNavMode::Tabs);
        let topbar_and_tabs_bottom = TOPBAR_HEIGHT + TAB_STRIP_HEIGHT;
        assert_eq!(tabs_offset, TOAST_TOP_OFFSET_BELOW_TABS_PX);
        assert!(
            tabs_offset > topbar_and_tabs_bottom,
            "tabs-mode toast top offset ({tabs_offset}) must sit strictly below topbar + tab strip ({topbar_and_tabs_bottom})"
        );
        assert!(
            tabs_offset >= 88.0,
            "tabs-mode toast top offset ({tabs_offset}) must be at least 88.0px to leave breathing room below tabs"
        );
        assert_eq!(
            main_shell_toast_top_offset_px(SessionNavMode::Sidebar),
            TOAST_TOP_OFFSET_DEFAULT_PX
        );
    }
}
