use std::time::Instant;

use crate::window::{
    CAPTION_WIDTH, TOPBAR_HEIGHT, backdrop, drag_spacer, mica_enabled, render_window_controls,
};
use gpui::{
    AnyElement, ClipboardItem, Context, CursorStyle, DragMoveEvent, Focusable as _,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Render, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_base::TextSelection;
use gpui_component::input::Input;
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::command::UiCommand;
use workbench_core::layout::{LayoutMetrics, LayoutState, WindowChromeMode, WindowControlsSlot};
use workbench_core::model::{FORK_DISK_DISCLAIMER, HarnessKind, WorkbenchStore};
use workbench_core::theme::ThemeMode;

use crate::composer::slash::{SlashTemplateModalProps, render_slash_template_modal};
use crate::composer::{
    ComposerAgyModeState, ComposerModelSyncState, ComposerPopoverViewportState, DraggedThreadRef,
};
use crate::right_panel::{RightPanelRenderProps, RightPanelViewTab, render_right_panel};
use crate::sidebar::{
    SidebarRenderProps, SidebarRowPressTarget, render_archive_thread_confirm_modal,
    render_new_thread_harness_menu, render_rename_thread_modal, render_sidebar,
    render_thread_context_menu, render_workspace_context_menu,
};
use crate::theme::{GpuiTheme, ToastTone, render_toast_overlay, toggle_theme_mode};
use crate::thread::annotations::{render_annotation_popover, render_floating_annotate_button};
use crate::thread::{
    ThreadSheetProps, render_header_more_menu, render_thread_sheet, render_workspace_quick_menu,
};

use super::palette::render_command_palette_modal;
use super::{WorkbenchShell, WorkspaceQuickMenuTarget};

pub(super) const DRAWER_WIDTH: f32 = 440.;
const TREE_WIDTH: f32 = 248.;
const RAIL_WIDTH: f32 = 56.;
const MIN_CANVAS: f32 = 720. + 2. * 32.;
const DOCK_MIN_WIDTH: f32 = RAIL_WIDTH + MIN_CANVAS + DRAWER_WIDTH;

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
    frame.sidebar_width =
        if !frame.is_drawer_mode && layout.sidebar_user_open && !frame.sidebar_auto_collapsed {
            TREE_WIDTH
        } else {
            RAIL_WIDTH
        };
    frame.main_width = vw - docked - frame.sidebar_width;
    frame
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SignalTab {
    Pending,
    Children,
    Changes,
}

/// Guard state controlling global main-window shortcuts (`R-073 N1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShellShortcutGuard {
    pub is_composing: bool,
    pub slash_template_modal_open: bool,
    pub peer_manager_open: bool,
    pub dangerous_confirm_open: bool,
    pub palette_open: bool,
    pub annotation_popover_open: bool,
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
        || guard.annotation_popover_open;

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

impl WorkbenchShell {
    pub(super) fn build_composer_agy_mode_state(&self) -> ComposerAgyModeState {
        let view = self.store.active_agy_mode_view();
        let pending = view.as_ref().and_then(|v| {
            let tid = v.thread_id.as_deref()?;
            self.pending_agy_mode_switch
                .as_ref()
                .filter(|(pt, _)| pt == tid)
                .map(|(_, mode)| mode.clone())
        });
        ComposerAgyModeState::from_view(view, pending)
    }

    pub(super) fn is_viewing_changes_tab(&self, viewport_width: Option<f32>) -> bool {
        let right_visible = match viewport_width {
            Some(vw) => self.layout.metrics(vw, 900.0).right_panel_visible,
            None => self.last_right_panel_visible,
        };
        right_visible && self.right_panel_tab == RightPanelViewTab::Changes
    }

    pub(super) fn clear_active_unread_changes_if_viewing(&mut self, viewport_width: Option<f32>) {
        if self.store.active_remote_thread.is_some()
            || !self.window_is_active
            || !self.is_viewing_changes_tab(viewport_width)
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

    pub(super) fn clear_active_unread_changes_if_viewing_in_window(&mut self, window: &Window) {
        if self.store.active_remote_thread.is_some() || !window.is_window_active() {
            return;
        }
        self.window_is_active = true;
        let vw = f32::from(window.viewport_size().width);
        self.clear_active_unread_changes_if_viewing(Some(vw));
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
        self.clear_active_unread_changes_if_viewing_in_window(window);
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
        let vw = f32::from(window.viewport_size().width);
        self.layout.ensure_right_panel_visible(vw);
        self.select_right_tab(RightPanelViewTab::Session, window, cx);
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
        let target_path = self
            .store
            .workspace_by_id(&workspace_id)
            .map(|w| w.path.clone());
        self.start_new_thread(Some(workspace_id), window, cx);
        self.sync_right_files_workspace_state(cx);
        if self.core_handle.is_some()
            && let Some(path) = target_path
        {
            self.dispatch_core_command(UiCommand::OpenWorkspace { path });
        }
    }

    pub fn close_right_panel(&mut self, window: &Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.initial_panel_pending = false;
        self.tree_overlay = false;
        self.layout.close_right_panel(vw);
        self.last_right_panel_visible = false;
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

    pub fn reset_right_panel_width(&mut self, window: &Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout
            .set_right_panel_width(DRAWER_WIDTH, vw);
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
    }

    pub fn select_right_tab(
        &mut self,
        tab: RightPanelViewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_panel = false;
        self.initial_panel_pending = false;
        self.right_panel_tab = tab;
        if let Some(core_tab) = tab.to_core_tab() {
            self.layout.set_right_panel_tab(core_tab);
        }
        self.clear_active_unread_changes_if_viewing_in_window(window);
        if tab == RightPanelViewTab::Files {
            self.ensure_right_files_root_loaded(cx);
        }
        cx.notify();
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

        // Ctrl+C copies active window-level TextView selection ONLY when no text input has focus.
        if mods.control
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

        if event.keystroke.key.eq_ignore_ascii_case("escape") {
            if self.editing_user_message.is_some() {
                self.cancel_edit_user_message(cx);
                cx.stop_propagation();
                return;
            }
            if self.archive_thread_confirm.take().is_some() {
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
        if !self.resizing_right {
            return;
        }
        let vw = f32::from(window.viewport_size().width);
        let pointer_x = f32::from(event.position.x);
        self.layout.right_panel_desired_width = (vw - pointer_x)
            .clamp(360., (vw - RAIL_WIDTH - MIN_CANVAS).max(360.)).round();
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
        self.initial_panel_pending = false;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.tree_overlay = false;
        let vw = f32::from(window.viewport_size().width);
        self.layout.ensure_right_panel_visible(vw);
        let target = match tab {
            SignalTab::Pending | SignalTab::Children => RightPanelViewTab::Session,
            SignalTab::Changes => RightPanelViewTab::Changes,
        };
        self.select_right_tab(target, window, cx);
        self.pending_panel = tab == SignalTab::Pending;
        if tab == SignalTab::Changes {
            self.refresh_git(self.right_files.panel.row.clone(), cx);
        }
    }

    fn render_topbar(
        &self,
        theme: &GpuiTheme,
        metrics: &LayoutMetrics,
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
        let compact = self.last_viewport_width < 900.;
        let can_rename =
            active.is_some() && remote.is_none() && !store.is_viewing_archived_thread();
        let collapsed =
            metrics.sidebar_width == RAIL_WIDTH && !self.tree_overlay && !metrics.sidebar_is_drawer;
        let children = active.filter(|_| remote.is_none()).map_or(0, |parent| {
            store
                .threads
                .iter()
                .filter(|t| t.parent_thread_id.as_deref() == Some(parent.id.as_str()))
                .count()
        });
        let changes = active.map_or(0, confirmed_count);
        let selected = if !metrics.right_panel_visible {
            None
        } else if self.pending_panel {
            Some(SignalTab::Pending)
        } else {
            match self.right_panel_tab {
                RightPanelViewTab::Session => Some(SignalTab::Children),
                RightPanelViewTab::Changes => Some(SignalTab::Changes),
                RightPanelViewTab::Files => None,
            }
        };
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
        for (tab, id, label, count) in [
            (
                SignalTab::Pending,
                "shell-pending",
                "待处理",
                store.pending_interaction_count(),
            ),
            (SignalTab::Children, "shell-children", "子会话", children),
            (SignalTab::Changes, "shell-changes", "改动", changes),
        ] {
            let on = selected == Some(tab);
            let beacon = tab == SignalTab::Pending && count > 0;
            let mark = if beacon { theme.caution } else { theme.brand };
            if tab != SignalTab::Pending {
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
                .min_w(px(0.))
                .px(px(6.))
                .py(px(2.))
                .rounded(theme.r_control)
                .truncate()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_size(px(15.))
                .line_height(px(22.))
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
        let chrome = self.layout.chrome_mode;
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
            .child(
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
            )
            .child(
                div()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .gap(px(6.))
                    .mx(px(12.))
                    .text_size(theme.fonts.caption())
                    .line_height(px(20.))
                    .when(!compact, |group| {
                        group
                            .child(
                                div()
                                    .id("btn-thread-header-workspace")
                                    .max_w(px(180.))
                                    .min_w(px(0.))
                                    .flex_shrink(3.)
                                    .truncate()
                                    .text_color(theme.text_faint)
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(theme.text))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_workspace_quick_menu(
                                            WorkspaceQuickMenuTarget::Header,
                                            cx,
                                        )
                                    }))
                                    .child(workspace.to_owned()),
                            )
                            .child(div().text_color(theme.text_faint.opacity(0.7)).child("/"))
                    })
                    .child(title_element)
                    .when_some(remote, |group, remote| {
                        group.child(
                            div()
                                .max_w(px(140.))
                                .truncate()
                                .text_color(theme.text_muted)
                                .child(remote.host_display_name.clone()),
                        )
                    })
                    .child(
                        div()
                            .id("btn-thread-header-more")
                            .w(px(26.))
                            .h(px(26.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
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
                            ),
                    ),
            )
            .child(drag_spacer(chrome))
            .child(signals)
            .child(
                div()
                    .id("shell-search")
                    .ml(px(8.))
                    .pl(px(10.))
                    .pr(px(8.))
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
                    .on_click(
                        cx.listener(|this, _, window, cx| this.toggle_command_palette(window, cx)),
                    )
                    .child(
                        svg()
                            .path(IconName::Search.path())
                            .size(px(14.))
                            .text_color(theme.text_muted),
                    )
                    .when(!compact, |el| {
                        el.text_size(theme.fonts.caption())
                            .line_height(px(18.))
                            .child("搜索或命令")
                            .child(div().flex().items_center().gap(px(3.)).children(
                                ["Ctrl", "K"].map(|key| {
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

fn context_strip(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let thread = store
        .active_thread()
        .filter(|_| store.active_remote_thread().is_none());
    let worktree = thread.and_then(|t| store.thread_worktree_for(&t.id));
    let fork = thread.and_then(|t| store.thread_fork_for(&t.id));
    let plan = thread
        .filter(|t| t.harness == HarnessKind::Agy)
        .and_then(|t| store.agy_plan_for(&t.id).map(|plan| (t.id.clone(), plan)));
    if worktree.is_none() && fork.is_none() && plan.is_none() {
        return div().into_any_element();
    }
    div()
        .id("shell-context")
        .h(px(28.))
        .flex_shrink_0()
        .px(px(16.))
        .flex()
        .justify_center()
        .text_size(px(workbench_core::theme::METADATA_DIP))
        .line_height(px(16.))
        .text_color(theme.text_faint)
        .border_b_1()
        .border_color(theme.line_subtle)
        .child(
            div()
                .w_full()
                .max_w(theme.reading_width)
                .flex()
                .items_center()
                .gap(px(14.))
                .overflow_hidden()
                .when_some(worktree, |row, wt| {
                    let path = wt.path.clone();
                    row.child(
                        div()
                            .id("shell-branch")
                            .min_w(px(0.))
                            .truncate()
                            .font(theme.fonts.mono_font.clone())
                            .text_color(theme.text_muted)
                            .tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx))
                            .child(wt.branch.clone()),
                    )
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
        .into_any_element()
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
        if self.right_panel_tab != RightPanelViewTab::Session {
            self.pending_panel = false;
        }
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
        let active_harness = self.store.active_harness();
        cx.set_global(ComposerModelSyncState {
            syncing_harness: self
                .model_sync
                .is_syncing(active_harness, now)
                .then_some(active_harness),
        });
        cx.set_global(ComposerPopoverViewportState {
            main_width: metrics.main_width,
            viewport_height: vh,
            is_drawer_mode: metrics.is_drawer_mode,
        });
        let chrome_mode = self.layout.chrome_mode;
        let resizing = self.resizing_right;
        // Isolate modal dialogs from background transcript TextView selection via `TextSelectionScopeId`.
        let active_scope = if self.peer_manager_open
            || self.slash_template_modal_open
            || self.palette.open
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
        cx.set_global(self.build_composer_queued_messages_state());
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
                && self.right_panel_tab == RightPanelViewTab::Files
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
        let composer_snapshot = self.composer_textarea.read(cx);
        let has_confirmed_slash = self.active_confirmed_slash_command().is_some();
        let can_send = !composer_snapshot.value().trim().is_empty()
            || has_draft_annotations
            || has_draft_images
            || has_confirmed_slash;
        let is_submitting = self.submit_guard.is_submitting();
        let is_composing = composer_snapshot.is_composing();
        let open_composer_menu = self.composer_menu;
        let show_jump_to_bottom = self.transcript.show_jump_to_bottom();
        if let Some(display_thread) = self.store.active_display_thread() {
            self.transcript.sync_with_thread(display_thread);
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
        let pending_slash_delete_confirm = self.pending_slash_template_delete_confirm.clone();
        let slash_saved_inline = self.inline_check.is_active("slash-template-save");
        let copied_feedback_key = self.copied_feedback_key().map(str::to_string);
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
        let workspace_quick_menu = self.workspace_quick_menu;
        let header_more_menu_open = self.header_more_menu_open;
        let inline_workspace_path_open = self.inline_workspace_path_open;
        let stashed_empty_draft_workspaces = self.empty_drafts.stashed_workspace_ids();
        let store = &self.store;
        let draft_image_thumbnails = &self.draft_thumb_cache;
        let collapsed_diff_files = &self.collapsed_diff_files;
        let collapsed_workspaces = &self.collapsed_workspaces;
        let collapsed_parent_threads = &self.collapsed_parent_threads;
        let peer_host_groups = &self.peer_host_groups;
        let sidebar_scroll = &self.sidebar_scroll;
        let focus_rings = &self.focus_rings;
        let workspace_path_input = &self.workspace_path_input;
        let composer_textarea = &self.composer_textarea;
        let annotation_input = &self.annotation_input;
        let annotation_popover = self.annotation_popover.as_ref();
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
        let right_panel_tab = self.right_panel_tab;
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

        let topbar = self.render_topbar(&theme, &metrics, window, cx);
        let context = context_strip(&theme, store, cx);
        let sidebar = |width| SidebarRenderProps {
            width,
            store,
            local_connected: self
                .core_handle
                .as_ref()
                .is_some_and(|core| core.is_running()),
            inline_workspace_path_open,
            collapsed_workspaces,
            stashed_empty_draft_workspaces: &stashed_empty_draft_workspaces,
            collapsed_parent_threads,
            peer_host_groups,
            workspace_path_input,
            sidebar_scroll,
            focus_rings,
        };
        let right_panel = metrics.right_panel_visible.then(|| {
            let panel = render_right_panel(
                &theme,
                RightPanelRenderProps {
                    metrics: &metrics,
                    pending: self.pending_panel,
                    active_tab: right_panel_tab,
                    store,
                    collapsed_diff_files,
                    agy_background_expanded,
                    files: right_files,
                    copied_key: copied_feedback_key.as_deref(),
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
                    root.child(crate::sidebar::render_rail(&theme, store, focus_rings, cx))
                } else {
                    root.child(render_sidebar(&theme, sidebar(TREE_WIDTH), window, cx))
                }
            })
            // Center conversation paper sheet (empty state or virtualized active thread)
            .child(render_thread_sheet(
                &theme,
                ThreadSheetProps {
                    shell_context: Some(context),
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
                            .top(px(TOPBAR_HEIGHT + 28.))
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
                                    if f32::from(event.position.y) >= TOPBAR_HEIGHT + 28. {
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
                root.child(
                    div()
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
                        .child(
                            div()
                                .w(px(2.))
                                .h(px(48.))
                                .rounded_full()
                                .when(resizing, |el| el.bg(theme.brand))
                                .group_hover("resizer", |s| s.bg(theme.brand.opacity(0.75))),
                        ),
                )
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
                        .w(px(TREE_WIDTH))
                        .bg(theme.bg)
                        .shadow(theme.sh_overlay.clone())
                        .child(render_sidebar(&theme, sidebar(TREE_WIDTH), window, cx)),
                )
            })
            // Root-level floating sidebar thread context menu (unclipped by sidebar overflow)
            .when_some(thread_context_menu, |root, menu| {
                root.child(render_thread_context_menu(&theme, menu, vw, vh, cx))
            })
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
                let menu_y = TOPBAR_HEIGHT + 42.0;
                let menu_w = TREE_WIDTH - 20.;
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
            // Floating "添加批注" capsule near active finalized-message selection (`V3-11`)
            .when_some(floating_annotation_selection, |root, sel| {
                root.child(render_floating_annotate_button(&theme, &sel, vw, vh, cx))
            })
            // Floating inline annotation input popover (`V3-11`)
            .when_some(annotation_popover, |root, popover| {
                root.child(render_annotation_popover(
                    &theme,
                    popover,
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
            // Unified non-blocking Toast notification (at most 1, auto-dismiss + Esc, `V4-08`)
            .when_some(toast_item, |root, item| {
                root.child(render_toast_overlay(
                    &theme,
                    &item,
                    "main-shell",
                    cx.listener(|this, _, _, cx| {
                        this.dismiss_toast(cx);
                    }),
                ))
            })
    }
}
