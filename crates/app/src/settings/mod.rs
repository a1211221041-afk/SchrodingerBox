pub mod pages;
pub mod qr;
pub mod state;
pub mod updater;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{
    AppContext as _, ClipboardItem, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, PathPromptOptions, Render,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_kit_assets::IconName;
use workbench_core::command::UiCommand;
use workbench_core::lifecycle::{ProcessReclaimReport, ReclaimPhase};
use workbench_core::model::{
    HarnessKind, PeerConnectionStatus, SlashPromptTemplate, ThinkingLevel, WorkspaceProject,
    WorktreePolicy, parse_slash_template_markdown,
};
use workbench_core::peer::grant::PeerCapabilityKind;
use workbench_core::peer::{IssuedPairingCode, SharedWorkspaceRecord};
use workbench_core::process::{
    discover_agy_binary_detailed, discover_codex_binary_detailed, discover_pi_binary_detailed,
    sample_current_process_memory,
};
use workbench_core::store::unix_epoch_ms;
use workbench_core::theme::{SignalPriority, ThemeMode};

pub use state::{
    DraftFieldGuard, DualWindowCloseTarget, SettingsEvent, SettingsGroup, SettingsOpenAction,
    SettingsSection, SettingsSnapshot, filter_core_event_for_settings,
    load_project_default_harnesses, persist_project_default_harnesses, plan_dual_window_close,
    plan_settings_open, settings_nav_indicator_y, should_run_any_pairing_countdown,
    workspace_harness_prefs_path_for_db,
};

use crate::theme::{
    CODE_FONT_SIZE_MAX_PX, CODE_FONT_SIZE_MIN_PX, CodeFontSize, DefaultApprovalMode, GpuiTheme,
    MotionPreference, NewSessionModelPolicy, PROSE_FONT_SIZE_MAX_PX, PROSE_FONT_SIZE_MIN_PX,
    ProseFontSize, SessionNavMode, UiDensity, current_ui_preferences, format_font_size_px,
    parse_font_size_input, set_code_font_size, set_code_font_size_px,
    set_default_approval_mode_preference, set_default_harness_preference,
    set_default_thinking_level_preference, set_harness_binary_override,
    set_manual_default_model_preference, set_motion_preference, set_new_session_model_policy,
    set_prose_font_size, set_prose_font_size_px, set_session_nav_mode_preference, set_ui_density,
};

const SETTINGS_NAV_WIDTH: f32 = 212.0;

/// Cached local discovery state for one Harness binary shown in `SettingsSection::Engines` (`V4-27`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineBinaryProbe {
    pub harness: HarnessKind,
    pub found_path: Option<String>,
    pub source_label: Option<String>,
    pub custom_override: Option<String>,
}

/// Pure gate enforcing the `V4-28` zero-idle-polling invariant:
/// live memory telemetry polling may run ONLY when the secondary Settings window is open,
/// the active section is `SettingsSection::Monitor`, and the user explicitly opted in.
pub const fn effective_monitor_live_enabled(
    window_open: bool,
    active_section: SettingsSection,
    requested_live: bool,
) -> bool {
    window_open && matches!(active_section, SettingsSection::Monitor) && requested_live
}

/// Lifecycle coordinator enforcing `V4-28` zero-idle-polling inside `SettingsWindow`.
///
/// Synchronously updates the shared atomic `monitor_live_gate` (and resets `live_enabled = false`
/// on section switch, window close, entity release, or `Drop`) so background polling can never
/// continue after leaving `SettingsSection::Monitor` or closing the Settings window.
#[derive(Debug)]
pub struct MonitorLiveCoordinator {
    live_enabled: bool,
    gate: Option<Arc<AtomicBool>>,
}

impl MonitorLiveCoordinator {
    pub fn new(gate: Option<Arc<AtomicBool>>) -> Self {
        Self {
            live_enabled: false,
            gate,
        }
    }

    pub fn is_live_enabled(&self) -> bool {
        self.live_enabled
    }

    pub fn toggle(&mut self, active_section: SettingsSection) -> bool {
        let next = effective_monitor_live_enabled(true, active_section, !self.live_enabled);
        self.set_live(next);
        next
    }

    pub fn on_section_changing(
        &mut self,
        from_section: SettingsSection,
        to_section: SettingsSection,
    ) -> bool {
        if from_section == SettingsSection::Monitor
            && to_section != SettingsSection::Monitor
            && self.live_enabled
        {
            self.set_live(false);
            return true;
        }
        false
    }

    pub fn stop(&mut self) {
        self.set_live(false);
    }

    fn set_live(&mut self, enabled: bool) {
        self.live_enabled = enabled;
        if let Some(ref gate) = self.gate {
            gate.store(enabled, Ordering::Release);
        }
    }
}

impl Drop for MonitorLiveCoordinator {
    fn drop(&mut self) {
        self.set_live(false);
    }
}

fn probe_engine_binary(harness: HarnessKind, custom_override: Option<&str>) -> EngineBinaryProbe {
    let override_path = custom_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Path::new);
    let (found_path, source_label) = match harness {
        HarnessKind::Codex => match discover_codex_binary_detailed(override_path) {
            Some(d) => (
                Some(d.path.to_string_lossy().to_string()),
                Some(d.source.as_str().to_string()),
            ),
            None => (None, None),
        },
        HarnessKind::Pi => match discover_pi_binary_detailed(override_path) {
            Some(d) => (
                Some(d.path.to_string_lossy().to_string()),
                Some(d.source.as_str().to_string()),
            ),
            None => (None, None),
        },
        HarnessKind::Agy => match discover_agy_binary_detailed(override_path) {
            Some(d) => (
                Some(d.path.to_string_lossy().to_string()),
                Some(d.source.as_str().to_string()),
            ),
            None => (None, None),
        },
    };
    EngineBinaryProbe {
        harness,
        found_path,
        source_label,
        custom_override: custom_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    }
}

fn collect_engine_probes(cx: &gpui::App) -> BTreeMap<HarnessKind, EngineBinaryProbe> {
    let prefs = current_ui_preferences(cx);
    let mut out = BTreeMap::new();
    for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
        out.insert(
            harness,
            probe_engine_binary(harness, prefs.custom_binary_path(harness)),
        );
    }
    out
}

#[cfg(windows)]
fn format_local_hms_now() -> String {
    #[repr(C)]
    #[derive(Default)]
    struct WinSystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut WinSystemTime);
    }
    let mut st = WinSystemTime::default();
    // SAFETY: `GetLocalTime` writes a valid `SYSTEMTIME` struct in-place.
    unsafe {
        GetLocalTime(&mut st);
    }
    format!("{:02}:{:02}:{:02}", st.hour, st.minute, st.second)
}

#[cfg(unix)]
fn format_local_hms_now() -> String {
    let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: time accepts a null output pointer. localtime_r initializes our private
    // buffer on success, and we only read it after checking the return value.
    let local = unsafe {
        let now = libc::time(std::ptr::null_mut());
        if now == -1 || libc::localtime_r(&now, local.as_mut_ptr()).is_null() {
            return "--:--:--".to_string();
        }
        local.assume_init()
    };
    format!(
        "{:02}:{:02}:{:02}",
        local.tm_hour, local.tm_min, local.tm_sec
    )
}

#[cfg(not(any(windows, unix)))]
fn format_local_hms_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        % 86_400;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02} UTC")
}

/// Independent non-modal secondary Settings window (`V4-22` / `V4-23` / `V4-24`).
///
/// Holds its own `FocusHandle` and `InputState` entities, reads only a lightweight
/// [`SettingsSnapshot`] and targeted [`SettingsEvent`] stream (never subscribing to `CoreEvent`
/// directly and never receiving `StreamTextDelta`).
pub struct SettingsWindow {
    focus_handle: FocusHandle,
    active_section: SettingsSection,
    snapshot: SettingsSnapshot,
    workspace_path_input: Entity<InputState>,
    prose_font_input: Entity<InputState>,
    code_font_input: Entity<InputState>,
    prose_font_error: Option<String>,
    code_font_error: Option<String>,
    pairing_code_input: Entity<InputState>,
    relay_url_input: Entity<InputState>,
    relay_url_guard: DraftFieldGuard<String>,
    codex_path_input: Entity<InputState>,
    pi_path_input: Entity<InputState>,
    agy_path_input: Entity<InputState>,
    default_model_harness: HarnessKind,
    manual_model_input: Entity<InputState>,
    engine_probes: BTreeMap<HarnessKind, EngineBinaryProbe>,
    tpl_editing_original_name: Option<String>,
    tpl_name_input: Entity<InputState>,
    tpl_desc_input: Entity<InputState>,
    tpl_model_input: Entity<InputState>,
    tpl_body_textarea: Entity<TextareaState>,
    tpl_harness: Option<HarnessKind>,
    tpl_thinking: Option<ThinkingLevel>,
    monitor_live: MonitorLiveCoordinator,
    usage: pages::usage::UsageState,
    last_memory_sampled_at: Option<String>,
    selected_workspace_id: Option<String>,
    issued_pairing_code: Option<IssuedPairingCode>,
    generate_pairing_expanded: bool,
    consume_pairing_expanded: bool,
    pairing_grant_draft: pages::peers::PeerGrantDraftState,
    permissioned_invite_invalidated_notice: bool,
    grant_manual_model_inputs: BTreeMap<HarnessKind, Entity<InputState>>,
    editing_grant_peer_id: Option<String>,
    editing_grant_expected_version: i64,
    editing_grant_draft: pages::peers::PeerGrantDraftState,
    editing_grant_error: Option<String>,
    editing_grant_needs_version_resync: bool,
    edit_grant_manual_model_inputs: BTreeMap<HarnessKind, Entity<InputState>>,
    pairing_countdown_task: Option<Task<()>>,
    pending_unpair_confirmation: Option<(String, String)>,
    pending_delete_template_confirmation: Option<String>,
    pending_remove_workspace_confirmation: Option<(String, String)>,
    pending_purge_archived_confirmation: Option<usize>,
    copied_key: Option<String>,
    copied_reset_task: Option<Task<()>>,
    inline_check: crate::theme::InlineCheckState,
    inline_check_task: Option<Task<()>>,
    toast: crate::theme::ToastController,
    toast_timer_task: Option<Task<()>>,
    focus_rings: crate::theme::FocusRingRegistry,
    tailnet_ips: Vec<String>,
    tailnet_probing: bool,
    tailnet_probed_once: bool,
    tailnet_probe_task: Option<Task<()>>,
    folder_picker_task: Option<Task<()>>,
    feedback: Option<(bool, String)>,
    peer_lock_feedback: crate::theme::motion::PeerLockFeedbackState,
    peer_lock_frame_snapshot: BTreeMap<String, f32>,
    _subscriptions: Vec<Subscription>,
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        self.monitor_live.stop();
        self.pairing_countdown_task = None;
        self.copied_reset_task = None;
        self.tailnet_probe_task = None;
        self.folder_picker_task = None;
    }
}

impl Focusable for SettingsWindow {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsWindow {
    pub fn new(
        initial_section: SettingsSection,
        snapshot: SettingsSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let initial_relay = snapshot.peer_relay_url.clone().unwrap_or_default();
        let prefs = current_ui_preferences(cx);
        let engine_probes = collect_engine_probes(cx);
        let initial_sampled_at = snapshot
            .memory_readings
            .app_private_ws_kib
            .map(|_| format_local_hms_now());
        let initial_selected_ws = snapshot
            .active_workspace_id
            .clone()
            .filter(|id| snapshot.workspaces.iter().any(|w| w.id == *id))
            .or_else(|| snapshot.workspaces.first().map(|w| w.id.clone()));

        let workspace_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(r"输入本地路径，如 D:\Projects\demo")
                .clean_on_escape()
        });
        let initial_prose_str = format_font_size_px(prefs.effective_prose_size_px());
        let prose_font_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("15–24");
            state.set_value(initial_prose_str, window, cx);
            state
        });
        let initial_code_str = format_font_size_px(prefs.effective_code_size_px());
        let code_font_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("13–22");
            state.set_value(initial_code_str, window, cx);
            state
        });
        let pairing_code_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("粘贴 sbpair1: 建立桌面配对，或粘贴 sbpair2: 预览权限")
                .clean_on_escape()
        });
        let mut grant_manual_model_inputs = BTreeMap::new();
        let mut edit_grant_manual_model_inputs = BTreeMap::new();
        for harness in pages::peers::GRANT_HARNESS_ORDER {
            let gen_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(format!("手动录入 {} 模型 ID（回车添加）", harness.label()))
                    .clean_on_escape()
            });
            let edit_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(format!("手动录入 {} 模型 ID（回车添加）", harness.label()))
                    .clean_on_escape()
            });
            grant_manual_model_inputs.insert(harness, gen_input);
            edit_grant_manual_model_inputs.insert(harness, edit_input);
        }
        let relay_url_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder("wss://relay.example.com（出站 443，留空关闭）")
                .clean_on_escape();
            if !initial_relay.is_empty() {
                state.set_value(initial_relay.clone(), window, cx);
            }
            state
        });
        let codex_path_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder(if cfg!(windows) {
                    r"留空自动探测（如 C:\...\codex.exe）"
                } else {
                    "留空自动探测（如 /usr/local/bin/codex）"
                })
                .clean_on_escape();
            if let Some(ref p) = prefs.codex_path {
                state.set_value(p.clone(), window, cx);
            }
            state
        });
        let pi_path_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder(if cfg!(windows) {
                    r"留空自动探测（如 C:\...\pi.cmd）"
                } else {
                    "留空自动探测（如 /usr/local/bin/pi）"
                })
                .clean_on_escape();
            if let Some(ref p) = prefs.pi_path {
                state.set_value(p.clone(), window, cx);
            }
            state
        });
        let agy_path_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder(if cfg!(windows) {
                    r"留空自动探测（如 C:\...\agy.EXE）"
                } else {
                    "留空自动探测（如 /usr/local/bin/agy）"
                })
                .clean_on_escape();
            if let Some(ref p) = prefs.agy_path {
                state.set_value(p.clone(), window, cx);
            }
            state
        });
        let default_model_harness = prefs.default_harness;
        let initial_manual_model = prefs
            .manual_default_model(default_model_harness)
            .unwrap_or("")
            .to_string();
        let manual_model_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder("输入或点击下方模型 ID（留空则自动回退）")
                .clean_on_escape();
            if !initial_manual_model.is_empty() {
                state.set_value(initial_manual_model, window, cx);
            }
            state
        });
        let tpl_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("如 review / fix-test")
                .clean_on_escape()
        });
        let tpl_desc_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("模板一句话说明")
                .clean_on_escape()
        });
        let tpl_model_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("留空不指定，如 gpt-5.3-codex")
                .clean_on_escape()
        });
        let tpl_body_textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("输入提示词正文（或粘贴含 --- 3 字段头的 Markdown）…")
                .auto_grow(4, 9)
                .submit_on_enter(false)
        });

        let mut subscriptions = vec![
            cx.subscribe_in(
                &workspace_path_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.submit_workspace_path(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &prose_font_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let raw = state.read(cx).value().to_string();
                        this.on_prose_font_input_changed(&raw, window, cx);
                    }
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.commit_or_revert_prose_font_input(window, cx);
                    }
                    InputEvent::Blur => {
                        this.commit_or_revert_prose_font_input(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &code_font_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let raw = state.read(cx).value().to_string();
                        this.on_code_font_input_changed(&raw, window, cx);
                    }
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.commit_or_revert_code_font_input(window, cx);
                    }
                    InputEvent::Blur => {
                        this.commit_or_revert_code_font_input(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &pairing_code_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.submit_pairing_code(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &relay_url_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let value = state.read(cx).value().to_string();
                        if this.relay_url_guard.draft() != &value {
                            this.relay_url_guard.on_user_edit(value);
                            cx.notify();
                        }
                    }
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.save_relay_url(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &codex_path_input,
                window,
                |this, state, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event
                        && !state.read(cx).is_composing()
                    {
                        this.save_harness_binary_path(HarnessKind::Codex, window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &pi_path_input,
                window,
                |this, state, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event
                        && !state.read(cx).is_composing()
                    {
                        this.save_harness_binary_path(HarnessKind::Pi, window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &agy_path_input,
                window,
                |this, state, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event
                        && !state.read(cx).is_composing()
                    {
                        this.save_harness_binary_path(HarnessKind::Agy, window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &manual_model_input,
                window,
                |this, state, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event
                        && !state.read(cx).is_composing()
                    {
                        this.save_manual_default_model_input(window, cx);
                    }
                },
            ),
            cx.observe_window_activation(window, |_this, window, cx| {
                if window.is_window_active() {
                    cx.defer(|cx| {
                        let _ = crate::theme::sync_system_reduce_motion(cx);
                    });
                }
                cx.notify();
            }),
            cx.on_release(|this, cx| {
                this.force_stop_monitor_live_on_release(cx);
            }),
        ];
        for harness in pages::peers::GRANT_HARNESS_ORDER {
            if let Some(input) = grant_manual_model_inputs.get(&harness) {
                subscriptions.push(cx.subscribe_in(
                    input,
                    window,
                    move |this, state, event: &InputEvent, window, cx| {
                        if let InputEvent::PressEnter { .. } = event
                            && !state.read(cx).is_composing()
                        {
                            this.add_manual_model_to_pairing_draft(harness, window, cx);
                        }
                    },
                ));
            }
            if let Some(input) = edit_grant_manual_model_inputs.get(&harness) {
                subscriptions.push(cx.subscribe_in(
                    input,
                    window,
                    move |this, state, event: &InputEvent, window, cx| {
                        if let InputEvent::PressEnter { .. } = event
                            && !state.read(cx).is_composing()
                        {
                            this.add_manual_model_to_editing_grant(harness, window, cx);
                        }
                    },
                ));
            }
        }

        window.on_window_should_close(cx, |_window, cx| {
            crate::layout::set_monitor_live_gate(false, cx);
            cx.defer(|cx| {
                crate::layout::apply_main_shell_monitor_live(false, cx);
            });
            true
        });

        let monitor_live_gate = crate::layout::monitor_live_gate_arc(cx);

        let mut me = Self {
            focus_handle,
            active_section: initial_section,
            snapshot,
            workspace_path_input,
            prose_font_input,
            code_font_input,
            prose_font_error: None,
            code_font_error: None,
            pairing_code_input,
            relay_url_input,
            relay_url_guard: DraftFieldGuard::new(initial_relay),
            codex_path_input,
            pi_path_input,
            agy_path_input,
            default_model_harness,
            manual_model_input,
            engine_probes,
            tpl_editing_original_name: None,
            tpl_name_input,
            tpl_desc_input,
            tpl_model_input,
            tpl_body_textarea,
            tpl_harness: None,
            tpl_thinking: None,
            monitor_live: MonitorLiveCoordinator::new(monitor_live_gate),
            usage: pages::usage::UsageState::default(),
            last_memory_sampled_at: initial_sampled_at,
            selected_workspace_id: initial_selected_ws,
            issued_pairing_code: None,
            generate_pairing_expanded: false,
            consume_pairing_expanded: true,
            pairing_grant_draft: pages::peers::PeerGrantDraftState::default(),
            permissioned_invite_invalidated_notice: false,
            grant_manual_model_inputs,
            editing_grant_peer_id: None,
            editing_grant_expected_version: 0,
            editing_grant_draft: pages::peers::PeerGrantDraftState::default(),
            editing_grant_error: None,
            editing_grant_needs_version_resync: false,
            edit_grant_manual_model_inputs,
            pairing_countdown_task: None,
            pending_unpair_confirmation: None,
            pending_delete_template_confirmation: None,
            pending_remove_workspace_confirmation: None,
            pending_purge_archived_confirmation: None,
            copied_key: None,
            copied_reset_task: None,
            inline_check: crate::theme::InlineCheckState::default(),
            inline_check_task: None,
            toast: crate::theme::ToastController::default(),
            toast_timer_task: None,
            focus_rings: crate::theme::FocusRingRegistry::default(),
            tailnet_ips: Vec::new(),
            tailnet_probing: false,
            tailnet_probed_once: false,
            tailnet_probe_task: None,
            folder_picker_task: None,
            feedback: None,
            peer_lock_feedback: crate::theme::motion::PeerLockFeedbackState::default(),
            peer_lock_frame_snapshot: BTreeMap::new(),
            _subscriptions: subscriptions,
        };
        if initial_section == SettingsSection::Usage {
            let agy = me.snapshot.agy_quota.clone();
            let codex = me.snapshot.codex_rate_limits.clone();
            me.usage.refresh(agy, codex, cx);
            let _ = crate::dispatch_settings_command(UiCommand::ListPeerGrants, cx);
        } else if initial_section == SettingsSection::Peers {
            me.refresh_peers_section_data(cx);
        } else if initial_section == SettingsSection::Archived {
            me.refresh_archived_threads(cx);
            let _ = crate::dispatch_settings_command(UiCommand::ListPeerGrants, cx);
        } else {
            let _ = crate::dispatch_settings_command(UiCommand::ListPeerGrants, cx);
        }
        me
    }

    #[allow(dead_code)]
    pub fn active_section(&self) -> SettingsSection {
        self.active_section
    }

    pub fn snapshot(&self) -> &SettingsSnapshot {
        &self.snapshot
    }

    pub fn monitor_live_enabled(&self) -> bool {
        self.monitor_live.is_live_enabled()
    }

    pub fn last_memory_sampled_at(&self) -> Option<&str> {
        self.last_memory_sampled_at.as_deref()
    }

    pub fn engine_probe(&self, harness: HarnessKind) -> Option<&EngineBinaryProbe> {
        self.engine_probes.get(&harness)
    }

    pub fn harness_path_input(&self, harness: HarnessKind) -> &Entity<InputState> {
        match harness {
            HarnessKind::Codex => &self.codex_path_input,
            HarnessKind::Pi => &self.pi_path_input,
            HarnessKind::Agy => &self.agy_path_input,
        }
    }

    pub fn default_model_harness(&self) -> HarnessKind {
        self.default_model_harness
    }

    pub fn manual_model_input(&self) -> &Entity<InputState> {
        &self.manual_model_input
    }

    pub fn tpl_editing_original_name(&self) -> Option<&str> {
        self.tpl_editing_original_name.as_deref()
    }

    pub fn tpl_name_input(&self) -> &Entity<InputState> {
        &self.tpl_name_input
    }

    pub fn tpl_desc_input(&self) -> &Entity<InputState> {
        &self.tpl_desc_input
    }

    pub fn tpl_model_input(&self) -> &Entity<InputState> {
        &self.tpl_model_input
    }

    pub fn tpl_body_textarea(&self) -> &Entity<TextareaState> {
        &self.tpl_body_textarea
    }

    pub fn tpl_harness(&self) -> Option<HarnessKind> {
        self.tpl_harness
    }

    pub fn tpl_thinking(&self) -> Option<ThinkingLevel> {
        self.tpl_thinking
    }

    pub fn workspace_path_input(&self) -> &Entity<InputState> {
        &self.workspace_path_input
    }

    pub fn prose_font_input(&self) -> &Entity<InputState> {
        &self.prose_font_input
    }

    pub fn code_font_input(&self) -> &Entity<InputState> {
        &self.code_font_input
    }

    pub fn prose_font_error(&self) -> Option<&str> {
        self.prose_font_error.as_deref()
    }

    pub fn code_font_error(&self) -> Option<&str> {
        self.code_font_error.as_deref()
    }

    pub fn pairing_code_input(&self) -> &Entity<InputState> {
        &self.pairing_code_input
    }

    pub fn relay_url_input(&self) -> &Entity<InputState> {
        &self.relay_url_input
    }

    pub fn relay_url_guard(&self) -> &DraftFieldGuard<String> {
        &self.relay_url_guard
    }

    #[allow(dead_code)]
    pub fn effective_selected_workspace(&self) -> Option<&WorkspaceProject> {
        if let Some(ref sel) = self.selected_workspace_id
            && let Some(found) = self.snapshot.workspaces.iter().find(|w| w.id == *sel)
        {
            return Some(found);
        }
        if let Some(ref active) = self.snapshot.active_workspace_id
            && let Some(found) = self.snapshot.workspaces.iter().find(|w| w.id == *active)
        {
            return Some(found);
        }
        self.snapshot.workspaces.first()
    }

    pub fn issued_pairing_code(&self) -> Option<&IssuedPairingCode> {
        self.issued_pairing_code.as_ref()
    }

    pub fn is_generate_pairing_expanded(&self) -> bool {
        self.generate_pairing_expanded
    }

    pub fn is_consume_pairing_expanded(&self) -> bool {
        self.consume_pairing_expanded
    }

    pub fn pairing_grant_draft(&self) -> &pages::peers::PeerGrantDraftState {
        &self.pairing_grant_draft
    }

    pub fn permissioned_invite_invalidated_notice(&self) -> bool {
        self.permissioned_invite_invalidated_notice
    }

    pub fn grant_manual_model_input(&self, harness: HarnessKind) -> Option<&Entity<InputState>> {
        self.grant_manual_model_inputs.get(&harness)
    }

    pub fn editing_grant_peer_id(&self) -> Option<&str> {
        self.editing_grant_peer_id.as_deref()
    }

    pub fn editing_grant_expected_version(&self) -> i64 {
        self.editing_grant_expected_version
    }

    pub fn editing_grant_draft(&self) -> &pages::peers::PeerGrantDraftState {
        &self.editing_grant_draft
    }

    pub fn editing_grant_error(&self) -> Option<&str> {
        self.editing_grant_error.as_deref()
    }

    pub fn edit_grant_manual_model_input(
        &self,
        harness: HarnessKind,
    ) -> Option<&Entity<InputState>> {
        self.edit_grant_manual_model_inputs.get(&harness)
    }

    pub fn copied_key(&self) -> Option<&str> {
        self.copied_key.as_deref()
    }

    pub fn tailnet_ips(&self) -> &[String] {
        &self.tailnet_ips
    }

    pub fn is_tailnet_probing(&self) -> bool {
        self.tailnet_probing
    }

    pub fn tailnet_probed_once(&self) -> bool {
        self.tailnet_probed_once
    }

    pub fn peer_lock_progress(&self, key: &str) -> Option<f32> {
        self.peer_lock_frame_snapshot.get(key).copied()
    }

    pub fn select_section(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_section == section {
            return;
        }
        if self
            .monitor_live
            .on_section_changing(self.active_section, section)
        {
            self.stop_monitor_live_polling(cx);
        }
        if self.active_section == SettingsSection::Usage {
            self.usage.stop();
        }
        self.active_section = section;
        if section == SettingsSection::Usage {
            let agy = self.snapshot.agy_quota.clone();
            let codex = self.snapshot.codex_rate_limits.clone();
            self.usage.refresh(agy, codex, cx);
        }
        if section == SettingsSection::Engines {
            self.engine_probes = collect_engine_probes(cx);
        }
        if section != SettingsSection::Peers {
            self.pending_unpair_confirmation = None;
            self.editing_grant_peer_id = None;
            self.editing_grant_error = None;
            self.editing_grant_needs_version_resync = false;
        }
        if section != SettingsSection::Engines {
            self.pending_delete_template_confirmation = None;
        }
        if section != SettingsSection::Workspaces {
            self.pending_remove_workspace_confirmation = None;
        }
        if section != SettingsSection::Archived {
            self.pending_purge_archived_confirmation = None;
        }
        crate::remember_last_settings_section(section, cx);
        window.set_window_title(&section.window_title());
        self.sync_pairing_countdown_task(cx);
        if section == SettingsSection::Peers {
            self.refresh_peers_section_data(cx);
        } else if section == SettingsSection::Archived {
            self.refresh_archived_threads(cx);
        }
        cx.notify();
    }

    pub fn replace_snapshot(
        &mut self,
        snapshot: SettingsSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_settings_event(SettingsEvent::SnapshotReplaced(Box::new(snapshot)), window, cx);
    }

    pub fn apply_settings_event(
        &mut self,
        event: SettingsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_stamp_memory_time = match &event {
            SettingsEvent::MemoryTelemetryUpdated(r) => r.app_private_ws_kib.is_some(),
            SettingsEvent::SnapshotReplaced(s) => s.memory_readings.app_private_ws_kib.is_some(),
            _ => false,
        };
        let is_snapshot_replace = matches!(event, SettingsEvent::SnapshotReplaced(_));
        let is_quota_update = matches!(
            event,
            SettingsEvent::AgyQuotaUpdated(_)
                | SettingsEvent::CodexRateLimitsUpdated(_)
                | SettingsEvent::SnapshotReplaced(_)
        );
        let outcome = self.snapshot.apply_event(event);
        if is_quota_update && self.active_section == SettingsSection::Usage {
            let agy = self.snapshot.agy_quota.clone();
            let codex = self.snapshot.codex_rate_limits.clone();
            self.usage.requery_with_quota(agy, codex, cx);
        }
        if should_stamp_memory_time {
            self.last_memory_sampled_at = Some(format_local_hms_now());
        }
        if outcome.failed_relay_submit {
            self.relay_url_guard.on_submit_failed();
        }
        if let Some(next_relay) = outcome.relay_url_update
            && let Some(synced) = self.relay_url_guard.on_external_update(next_relay).cloned()
        {
            self.relay_url_input
                .update(cx, |input, cx| input.set_value(synced, window, cx));
        }
        if let Some(issued) = outcome.issued_pairing_code {
            self.issued_pairing_code = Some(issued);
            self.generate_pairing_expanded = true;
            self.sync_pairing_countdown_task(cx);
        } else if outcome.generated_permissioned_invite.is_some() {
            self.permissioned_invite_invalidated_notice = false;
            self.sync_pairing_countdown_task(cx);
        } else if outcome.cancelled_invite_id.is_some() {
            self.sync_pairing_countdown_task(cx);
        } else if is_snapshot_replace {
            self.sync_pairing_countdown_task(cx);
            if self.active_section == SettingsSection::Peers && !self.tailnet_probed_once {
                self.probe_tailnet_status(cx);
            }
        }
        if let Some(updated_grant) = outcome.updated_peer_grant
            && self.editing_grant_peer_id.as_deref() == Some(updated_grant.peer_id.as_str())
        {
            self.editing_grant_peer_id = None;
            self.editing_grant_error = None;
            self.editing_grant_needs_version_resync = false;
        }
        if let Some(revoked_id) = outcome.revoked_peer_grant_id
            && self.editing_grant_peer_id.as_deref() == Some(revoked_id.as_str())
        {
            self.editing_grant_peer_id = None;
            self.editing_grant_error = None;
            self.editing_grant_needs_version_resync = false;
        }
        if outcome.peer_grant_version_conflict {
            self.editing_grant_error = outcome.failed_update_peer_grant_error;
            self.editing_grant_needs_version_resync = true;
            let _ = crate::dispatch_settings_command(UiCommand::ListPeerGrants, cx);
        } else if let Some(err) = outcome.failed_update_peer_grant_error {
            self.editing_grant_error = Some(err);
        }
        if outcome.peer_grants_loaded && self.editing_grant_needs_version_resync {
            self.editing_grant_needs_version_resync = false;
            if let Some(ref peer_id) = self.editing_grant_peer_id {
                if let Some(fresh) = self.snapshot.peer_grant_for(peer_id).cloned() {
                    self.editing_grant_expected_version = fresh.version;
                    self.editing_grant_draft = pages::peers::PeerGrantDraftState::from_grant(&fresh);
                } else {
                    self.editing_grant_expected_version = 0;
                }
            }
        }
        if let Some((is_error, msg)) = outcome.feedback {
            if is_error {
                self.feedback = Some((true, msg.clone()));
                self.show_toast(crate::theme::ToastTone::Error, msg, cx);
            } else {
                self.feedback = None;
                self.show_toast(crate::theme::ToastTone::Success, msg, cx);
            }
        }
        if !outcome.lock_feedback_keys.is_empty() {
            let now = std::time::Instant::now();
            let reduce_motion = cx.reduce_motion();
            for key in outcome.lock_feedback_keys {
                self.peer_lock_feedback.trigger(key, now, reduce_motion);
            }
        }
        if outcome.changed || should_stamp_memory_time {
            cx.notify();
        }
    }

    fn sync_pairing_countdown_task(&mut self, cx: &mut Context<Self>) {
        if !should_run_any_pairing_countdown(
            self.active_section,
            self.generate_pairing_expanded,
            self.issued_pairing_code.as_ref(),
            self.snapshot.generated_permissioned_invite.as_ref(),
            unix_epoch_ms(),
        ) {
            self.pairing_countdown_task = None;
            return;
        }
        if self.pairing_countdown_task.is_some() {
            return;
        }
        self.pairing_countdown_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        let active = should_run_any_pairing_countdown(
                            this.active_section,
                            this.generate_pairing_expanded,
                            this.issued_pairing_code.as_ref(),
                            this.snapshot.generated_permissioned_invite.as_ref(),
                            unix_epoch_ms(),
                        );
                        cx.notify();
                        if !active {
                            this.pairing_countdown_task = None;
                        }
                        active
                    })
                    .unwrap_or(false);
                if !keep_going {
                    return;
                }
            }
        }));
    }

    fn refresh_peers_section_data(&mut self, cx: &mut Context<Self>) {
        if self.snapshot.local_host_identity.is_none() {
            let _ = crate::dispatch_settings_command(UiCommand::GetLocalHostIdentity, cx);
        }
        let _ = crate::dispatch_settings_command(
            UiCommand::ListPairedPeers {
                include_revoked: true,
            },
            cx,
        );
        let _ = crate::dispatch_settings_command(
            UiCommand::ListSharedWorkspaces {
                only_enabled: false,
            },
            cx,
        );
        let _ = crate::dispatch_settings_command(UiCommand::ListPeerGrants, cx);
        self.probe_tailnet_status(cx);
    }

    pub fn refresh_archived_threads(&mut self, cx: &mut Context<Self>) {
        let _ = crate::dispatch_settings_command(UiCommand::ListArchivedThreads, cx);
    }

    pub fn request_purge_all_archived(&mut self, cx: &mut Context<Self>) {
        let count = self.snapshot.archived_threads.len();
        if count > 0 {
            self.pending_purge_archived_confirmation = Some(count);
            cx.notify();
        }
    }

    pub fn cancel_purge_archived_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.pending_purge_archived_confirmation.take().is_some() {
            cx.notify();
        }
    }

    pub fn confirm_purge_all_archived(&mut self, cx: &mut Context<Self>) {
        let count = self.pending_purge_archived_confirmation.take().unwrap_or(0);
        if !crate::dispatch_settings_command(UiCommand::PurgeAllArchivedThreads, cx) {
            self.snapshot.archived_threads.clear();
        }
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("已请求彻底删除全部 {count} 条已归档会话"),
            cx,
        );
    }

    pub fn request_remove_workspace(
        &mut self,
        project_id: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        if workbench_core::model::is_uncategorized_workspace_id(&project_id) {
            self.show_toast(
                crate::theme::ToastTone::Warning,
                "内置「未分类」工作区不可移除",
                cx,
            );
            return;
        }
        self.pending_remove_workspace_confirmation = Some((project_id, name));
        cx.notify();
    }

    pub fn cancel_remove_workspace_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.pending_remove_workspace_confirmation.take().is_some() {
            cx.notify();
        }
    }

    pub fn confirm_remove_workspace(
        &mut self,
        project_id: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.pending_remove_workspace_confirmation = None;
        if workbench_core::model::is_uncategorized_workspace_id(&project_id) {
            return;
        }
        if !crate::dispatch_settings_command(
            UiCommand::RemoveWorkspaceMigrateToUncategorized {
                project_id: project_id.clone(),
            },
            cx,
        ) {
            self.snapshot.workspaces.retain(|w| w.id != project_id);
        }
        if self.selected_workspace_id.as_deref() == Some(project_id.as_str()) {
            self.selected_workspace_id = self.snapshot.workspaces.first().map(|w| w.id.clone());
        }
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("已移除工作区「{name}」，历史会话已迁移至「未分类」"),
            cx,
        );
    }

    pub fn refresh_agy_quota_from_settings(&mut self, cx: &mut Context<Self>) {
        if crate::dispatch_settings_command(UiCommand::RefreshAgyQuota { force: true }, cx) {
            self.show_toast(crate::theme::ToastTone::Info, "正在刷新 agy 账号额度…", cx);
        } else {
            self.show_toast(
                crate::theme::ToastTone::Warning,
                "回放模式未连接 CoreRuntime，无法实时拉取 agy 额度",
                cx,
            );
        }
    }

    pub fn unarchive_thread(
        &mut self,
        thread_id: String,
        title: String,
        include_descendants: bool,
        descendant_count: usize,
        cx: &mut Context<Self>,
    ) {
        if !crate::dispatch_settings_command(
            UiCommand::UnarchiveThread {
                thread_id: thread_id.clone(),
                include_descendants,
            },
            cx,
        ) {
            let tid_for_local = thread_id.clone();
            cx.defer(move |cx| {
                crate::layout::unarchive_thread_in_main_window(
                    tid_for_local,
                    include_descendants,
                    cx,
                );
            });
        }
        let msg = if include_descendants && descendant_count > 0 {
            format!("已恢复「{title}」（含 {descendant_count} 个子会话）到主列表")
        } else {
            format!("已恢复「{title}」到主列表")
        };
        self.show_toast(crate::theme::ToastTone::Success, msg, cx);
    }

    pub fn view_archived_thread(&mut self, thread_id: String, cx: &mut Context<Self>) {
        cx.defer(move |cx| {
            crate::layout::open_archived_thread_in_main_window(thread_id, cx);
        });
    }

    pub fn probe_tailnet_status(&mut self, cx: &mut Context<Self>) {
        if self.tailnet_probing {
            return;
        }
        self.tailnet_probing = true;
        self.tailnet_probe_task = Some(cx.spawn(async move |weak, cx| {
            let ips: Vec<String> = cx
                .background_executor()
                .spawn(async move {
                    workbench_core::peer::discover_tailnet_ips()
                        .into_iter()
                        .map(|ip| ip.to_string())
                        .collect()
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.tailnet_ips = ips;
                this.tailnet_probing = false;
                this.tailnet_probed_once = true;
                this.tailnet_probe_task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn focus_rings(&self) -> &crate::theme::FocusRingRegistry {
        &self.focus_rings
    }

    pub fn is_inline_checked(&self, key: &str) -> bool {
        self.inline_check.is_active(key)
    }

    pub fn show_toast(
        &mut self,
        tone: crate::theme::ToastTone,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let seq = self.toast.show(tone, message);
        self.toast_timer_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(crate::theme::TOAST_DEFAULT_DURATION)
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.toast.dismiss_if_id(seq) {
                    this.toast_timer_task = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        self.toast_timer_task = None;
        if self.toast.dismiss() {
            cx.notify();
        }
    }

    pub fn mark_inline_check(&mut self, key: impl Into<String>, cx: &mut Context<Self>) {
        let seq = self.inline_check.trigger(key);
        self.inline_check_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(crate::theme::INLINE_CHECK_DURATION)
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.inline_check.clear_if_seq(seq) {
                    this.inline_check_task = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub fn copy_text_to_clipboard(
        &mut self,
        key: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_key = Some(key.clone());
        self.copied_reset_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(crate::theme::INLINE_CHECK_DURATION)
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.copied_key.as_deref() == Some(key.as_str()) {
                    this.copied_key = None;
                    cx.notify();
                }
                this.copied_reset_task = None;
            });
        }));
        cx.notify();
    }

    #[allow(dead_code)]
    pub fn select_workspace_item(&mut self, workspace_id: String, cx: &mut Context<Self>) {
        if self.selected_workspace_id.as_deref() != Some(workspace_id.as_str()) {
            self.selected_workspace_id = Some(workspace_id);
            cx.notify();
        }
    }

    pub fn prompt_add_local_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择本地工作区目录".into()),
        });
        self.folder_picker_task = Some(cx.spawn_in(window, async move |weak, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(dir) = paths.into_iter().next() else {
                return;
            };
            let path_str = dir.to_string_lossy().into_owned();
            let _ = weak.update_in(cx, |this, _window, cx| {
                this.open_workspace_by_path(path_str, cx);
                this.folder_picker_task = None;
            });
        }));
    }

    fn open_workspace_by_path(&mut self, raw_path: String, cx: &mut Context<Self>) {
        let trimmed = raw_path.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        if crate::dispatch_settings_command(UiCommand::OpenWorkspace { path: trimmed.clone() }, cx)
        {
            self.feedback = Some((false, format!("已添加本地工作区：{trimmed}")));
        } else {
            let next_id = format!("ws-local-{}", self.snapshot.workspaces.len() + 1);
            let project = WorkspaceProject::from_local_path(next_id, &trimmed);
            let project_id = project.id.clone();
            if let Some(existing) = self
                .snapshot
                .workspaces
                .iter()
                .find(|w| w.path.eq_ignore_ascii_case(&project.path))
                .map(|w| w.id.clone())
            {
                self.selected_workspace_id = Some(existing);
            } else {
                self.snapshot.workspaces.insert(0, project);
                self.selected_workspace_id = Some(project_id);
            }
            self.feedback = Some((false, format!("回放模式已预览工作区：{trimmed}")));
        }
        cx.notify();
    }

    pub fn set_project_default_harness(
        &mut self,
        project_id: String,
        harness: Option<HarnessKind>,
        cx: &mut Context<Self>,
    ) {
        match harness {
            Some(kind) => {
                self.snapshot
                    .project_default_harnesses
                    .insert(project_id.clone(), kind);
            }
            None => {
                self.snapshot.project_default_harnesses.remove(&project_id);
            }
        }
        crate::set_project_default_harness_from_settings(project_id, harness, cx);
        self.feedback = Some((
            false,
            match harness {
                Some(kind) => format!("已将该项目的默认引擎设为 {}", kind.label()),
                None => "已将该项目的默认引擎恢复为跟随全局".to_string(),
            },
        ));
        cx.notify();
    }

    pub fn set_project_worktree_policy(
        &mut self,
        project_id: String,
        policy: WorktreePolicy,
        cx: &mut Context<Self>,
    ) {
        if let Some(ws) = self
            .snapshot
            .workspaces
            .iter_mut()
            .find(|w| w.id == project_id)
        {
            ws.worktree_policy = policy;
        }
        if !crate::dispatch_settings_command(
            UiCommand::SetProjectWorktreePolicy {
                project_id: project_id.clone(),
                policy,
            },
            cx,
        ) {
            crate::sync_workspace_worktree_policy_local(project_id, policy, cx);
        }
        self.feedback = Some((
            false,
            format!("已更新 Worktree 隔离策略为「{}」", policy.label()),
        ));
        cx.notify();
    }

    pub fn set_shared_workspace_enabled(
        &mut self,
        project_id: String,
        shared_workspace_id: Option<String>,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if !crate::dispatch_settings_command(
            UiCommand::SetSharedWorkspaceEnabled {
                project_id: project_id.clone(),
                shared_workspace_id: shared_workspace_id.clone(),
                enabled,
            },
            cx,
        ) {
            let now = unix_epoch_ms();
            let sw_id = shared_workspace_id
                .clone()
                .unwrap_or_else(|| format!("sws-{project_id}"));
            if let Some(existing) = self
                .snapshot
                .shared_workspaces
                .iter_mut()
                .find(|w| w.project_id == project_id)
            {
                existing.enabled = enabled;
                existing.updated_at_ms = now;
            } else {
                self.snapshot
                    .shared_workspaces
                    .push(SharedWorkspaceRecord {
                        shared_workspace_id: sw_id.clone(),
                        project_id: project_id.clone(),
                        enabled,
                        updated_at_ms: now,
                    });
            }
            crate::sync_shared_workspace_local(project_id, shared_workspace_id, enabled, cx);
            self.feedback = Some((
                false,
                if enabled {
                    format!("已开放共享工作区白名单 ID：{sw_id}")
                } else {
                    format!("已停用共享工作区白名单 ID：{sw_id}")
                },
            ));
        }
        cx.notify();
    }

    pub fn open_new_thread_in_main_window(
        &mut self,
        workspace_id: String,
        cx: &mut Context<Self>,
    ) {
        crate::create_new_thread_in_main_window(workspace_id, cx);
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Success,
            "已通知主窗口在该项目新建会话",
            cx,
        );
    }

    pub fn open_workspace_location(&mut self, path: &str, terminal: bool, cx: &mut Context<Self>) {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return;
        }
        if !std::path::Path::new(trimmed).exists() {
            self.feedback = Some((true, format!("本地目录不存在：{trimmed}")));
            cx.notify();
            return;
        }
        let target = if terminal {
            "终端"
        } else {
            "资源管理器"
        };
        self.feedback = Some(match crate::open_workspace(trimmed, terminal) {
            Ok(()) => (false, format!("已在{target}中打开：{trimmed}")),
            Err(err) => (true, format!("打开{target}失败：{err}")),
        });
        cx.notify();
    }

    pub fn toggle_generate_pairing_expanded(&mut self, cx: &mut Context<Self>) {
        self.generate_pairing_expanded = !self.generate_pairing_expanded;
        self.sync_pairing_countdown_task(cx);
        cx.notify();
    }

    pub fn toggle_consume_pairing_expanded(&mut self, cx: &mut Context<Self>) {
        self.consume_pairing_expanded = !self.consume_pairing_expanded;
        cx.notify();
    }

    fn invalidate_active_permissioned_invite_if_any(&mut self, cx: &mut Context<Self>) {
        if let Some(inv) = self.snapshot.generated_permissioned_invite.take() {
            let _ = crate::dispatch_settings_command(
                UiCommand::CancelPeerInvite {
                    invite_id: inv.invite_id,
                },
                cx,
            );
            self.permissioned_invite_invalidated_notice = true;
            self.sync_pairing_countdown_task(cx);
        }
    }

    pub fn toggle_pairing_grant_workspace(
        &mut self,
        shared_workspace_id: String,
        cx: &mut Context<Self>,
    ) {
        self.pairing_grant_draft
            .toggle_workspace(&shared_workspace_id);
        self.invalidate_active_permissioned_invite_if_any(cx);
        cx.notify();
    }

    pub fn toggle_pairing_grant_harness(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        let catalog = self.snapshot.models_for_harness(harness);
        self.pairing_grant_draft.toggle_harness(harness, &catalog);
        self.invalidate_active_permissioned_invite_if_any(cx);
        cx.notify();
    }

    pub fn toggle_pairing_grant_model(
        &mut self,
        harness: HarnessKind,
        model_id: String,
        cx: &mut Context<Self>,
    ) {
        self.pairing_grant_draft.toggle_model(harness, &model_id);
        self.invalidate_active_permissioned_invite_if_any(cx);
        cx.notify();
    }

    pub fn add_manual_model_to_pairing_draft(
        &mut self,
        harness: HarnessKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input) = self.grant_manual_model_inputs.get(&harness).cloned() else {
            return;
        };
        let raw = input.read(cx).value().to_string();
        match self.pairing_grant_draft.add_manual_model(harness, &raw) {
            Ok(()) => {
                input.update(cx, |st, cx| st.set_value("", window, cx));
                self.invalidate_active_permissioned_invite_if_any(cx);
                cx.notify();
            }
            Err(err) => {
                self.show_toast(crate::theme::ToastTone::Warning, err, cx);
            }
        }
    }

    pub fn apply_pairing_grant_preset(
        &mut self,
        preset: pages::peers::PeerGrantPreset,
        cx: &mut Context<Self>,
    ) {
        self.pairing_grant_draft.apply_preset(preset);
        self.invalidate_active_permissioned_invite_if_any(cx);
        cx.notify();
    }

    pub fn toggle_pairing_grant_capability(
        &mut self,
        cap: PeerCapabilityKind,
        cx: &mut Context<Self>,
    ) {
        self.pairing_grant_draft.toggle_capability(cap);
        self.invalidate_active_permissioned_invite_if_any(cx);
        cx.notify();
    }

    pub fn toggle_pairing_grant_custom_caps_expanded(&mut self, cx: &mut Context<Self>) {
        self.pairing_grant_draft.custom_caps_expanded =
            !self.pairing_grant_draft.custom_caps_expanded;
        cx.notify();
    }

    pub fn generate_permissioned_pairing_code(&mut self, cx: &mut Context<Self>) {
        match self.pairing_grant_draft.validate() {
            Ok(draft) => {
                self.permissioned_invite_invalidated_notice = false;
                if !crate::dispatch_settings_command(
                    UiCommand::GeneratePermissionedPairingCode {
                        draft,
                        ttl_ms: None,
                    },
                    cx,
                ) {
                    self.feedback = Some((
                        true,
                        "回放模式未连接 CoreRuntime，无法生成分权限配对码".to_string(),
                    ));
                }
                self.sync_pairing_countdown_task(cx);
                cx.notify();
            }
            Err(errs) => {
                self.feedback = Some((true, errs.join("；")));
                cx.notify();
            }
        }
    }

    pub fn cancel_permissioned_pairing_invite(
        &mut self,
        invite_id: String,
        cx: &mut Context<Self>,
    ) {
        if !crate::dispatch_settings_command(
            UiCommand::CancelPeerInvite {
                invite_id: invite_id.clone(),
            },
            cx,
        ) {
            if self
                .snapshot
                .generated_permissioned_invite
                .as_ref()
                .is_some_and(|inv| inv.invite_id == invite_id)
            {
                self.snapshot.generated_permissioned_invite = None;
            }
            self.show_toast(crate::theme::ToastTone::Info, "已取消该分权限配对码", cx);
        }
        self.sync_pairing_countdown_task(cx);
        cx.notify();
    }

    pub fn toggle_edit_peer_grant(
        &mut self,
        peer_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing_grant_peer_id.as_deref() == Some(peer_id.as_str()) {
            self.editing_grant_peer_id = None;
            self.editing_grant_error = None;
            self.editing_grant_needs_version_resync = false;
            cx.notify();
            return;
        }
        if let Some(grant) = self.snapshot.peer_grant_for(&peer_id).cloned() {
            self.editing_grant_expected_version = grant.version;
            self.editing_grant_draft = pages::peers::PeerGrantDraftState::from_grant(&grant);
        } else {
            self.editing_grant_expected_version = 0;
            self.editing_grant_draft = pages::peers::PeerGrantDraftState::default();
        }
        self.editing_grant_peer_id = Some(peer_id);
        self.editing_grant_error = None;
        self.editing_grant_needs_version_resync = false;
        for input in self.edit_grant_manual_model_inputs.values() {
            input.update(cx, |st, cx| st.set_value("", window, cx));
        }
        cx.notify();
    }

    pub fn close_edit_peer_grant(&mut self, cx: &mut Context<Self>) {
        self.editing_grant_peer_id = None;
        self.editing_grant_error = None;
        self.editing_grant_needs_version_resync = false;
        cx.notify();
    }

    pub fn toggle_editing_grant_workspace(
        &mut self,
        shared_workspace_id: String,
        cx: &mut Context<Self>,
    ) {
        self.editing_grant_draft
            .toggle_workspace(&shared_workspace_id);
        self.editing_grant_error = None;
        cx.notify();
    }

    pub fn toggle_editing_grant_harness(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        let catalog = self.snapshot.models_for_harness(harness);
        self.editing_grant_draft.toggle_harness(harness, &catalog);
        self.editing_grant_error = None;
        cx.notify();
    }

    pub fn toggle_editing_grant_model(
        &mut self,
        harness: HarnessKind,
        model_id: String,
        cx: &mut Context<Self>,
    ) {
        self.editing_grant_draft.toggle_model(harness, &model_id);
        self.editing_grant_error = None;
        cx.notify();
    }

    pub fn add_manual_model_to_editing_grant(
        &mut self,
        harness: HarnessKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input) = self.edit_grant_manual_model_inputs.get(&harness).cloned() else {
            return;
        };
        let raw = input.read(cx).value().to_string();
        match self.editing_grant_draft.add_manual_model(harness, &raw) {
            Ok(()) => {
                input.update(cx, |st, cx| st.set_value("", window, cx));
                self.editing_grant_error = None;
                cx.notify();
            }
            Err(err) => {
                self.editing_grant_error = Some(err);
                cx.notify();
            }
        }
    }

    pub fn apply_editing_grant_preset(
        &mut self,
        preset: pages::peers::PeerGrantPreset,
        cx: &mut Context<Self>,
    ) {
        self.editing_grant_draft.apply_preset(preset);
        self.editing_grant_error = None;
        cx.notify();
    }

    pub fn toggle_editing_grant_capability(
        &mut self,
        cap: PeerCapabilityKind,
        cx: &mut Context<Self>,
    ) {
        self.editing_grant_draft.toggle_capability(cap);
        self.editing_grant_error = None;
        cx.notify();
    }

    pub fn toggle_editing_grant_custom_caps_expanded(&mut self, cx: &mut Context<Self>) {
        self.editing_grant_draft.custom_caps_expanded =
            !self.editing_grant_draft.custom_caps_expanded;
        cx.notify();
    }

    pub fn save_editing_peer_grant(&mut self, cx: &mut Context<Self>) {
        let Some(peer_id) = self.editing_grant_peer_id.clone() else {
            return;
        };
        match self.editing_grant_draft.validate() {
            Ok(draft) => {
                self.editing_grant_error = None;
                if !crate::dispatch_settings_command(
                    UiCommand::UpdatePeerGrant {
                        peer_id,
                        expected_version: self.editing_grant_expected_version,
                        draft,
                    },
                    cx,
                ) {
                    self.editing_grant_error =
                        Some("回放模式未连接 CoreRuntime，无法保存节点授权".to_string());
                }
                cx.notify();
            }
            Err(errs) => {
                self.editing_grant_error = Some(errs.join("；"));
                cx.notify();
            }
        }
    }

    pub fn revoke_peer_grant(&mut self, peer_id: String, cx: &mut Context<Self>) {
        if !crate::dispatch_settings_command(
            UiCommand::RevokePeerGrant {
                peer_id: peer_id.clone(),
            },
            cx,
        ) {
            if let Some(existing) = self
                .snapshot
                .peer_grants
                .iter_mut()
                .find(|g| g.peer_id == peer_id)
            {
                existing.revoked_at_ms = Some(unix_epoch_ms());
            }
            self.show_toast(
                crate::theme::ToastTone::Info,
                format!("已撤销节点 {peer_id} 的入站授权（已保留 mTLS 信任）"),
                cx,
            );
        }
        cx.notify();
    }

    pub fn generate_pairing_code(&mut self, cx: &mut Context<Self>) {
        self.generate_pairing_expanded = true;
        let display_name = crate::local_host_label();
        if !crate::dispatch_settings_command(
            UiCommand::GeneratePairingCode {
                display_name,
                endpoints: Vec::new(),
                relay_url: self.snapshot.peer_relay_url.clone(),
                ttl_ms: None,
            },
            cx,
        ) {
            self.feedback = Some((
                true,
                "回放模式未连接 CoreRuntime，无法签发一次性配对码".to_string(),
            ));
        }
        self.sync_pairing_countdown_task(cx);
        cx.notify();
    }

    pub fn refresh_peer_host(&mut self, host_id: String, cx: &mut Context<Self>) {
        if self
            .snapshot
            .paired_peers
            .iter()
            .find(|p| p.host_id == host_id)
            .is_some_and(|p| p.revoked)
        {
            self.feedback = Some((true, "该远程主机已被吊销，请先恢复信任后再连接".to_string()));
            cx.notify();
            return;
        }
        let entry = self
            .snapshot
            .peer_statuses
            .entry(host_id.clone())
            .or_default();
        entry.status = PeerConnectionStatus::Reconnecting;
        entry.last_error = None;
        if !crate::dispatch_settings_command(
            UiCommand::LoadRemoteHostThreads {
                host_id: host_id.clone(),
                shared_workspace_id: None,
                search: None,
                cursor: None,
                limit: 20,
            },
            cx,
        ) {
            self.feedback = Some((
                true,
                format!("回放模式未连接 CoreRuntime，无法探测主机 {host_id}"),
            ));
        }
        cx.notify();
    }

    pub fn set_paired_peer_revoked(
        &mut self,
        host_id: String,
        revoked: bool,
        cx: &mut Context<Self>,
    ) {
        if !crate::dispatch_settings_command(
            UiCommand::SetPairedPeerRevoked {
                host_id: host_id.clone(),
                revoked,
            },
            cx,
        ) {
            if let Some(peer) = self
                .snapshot
                .paired_peers
                .iter_mut()
                .find(|p| p.host_id == host_id)
            {
                peer.revoked = revoked;
            }
            let entry = self
                .snapshot
                .peer_statuses
                .entry(host_id.clone())
                .or_default();
            entry.status = if revoked {
                PeerConnectionStatus::Revoked
            } else {
                PeerConnectionStatus::Idle
            };
        }
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Info,
            if revoked {
                format!("已临时吊销远程主机 {host_id} 的连接信任")
            } else {
                format!("已恢复远程主机 {host_id} 的连接信任")
            },
            cx,
        );
    }

    pub fn request_unpair_peer(
        &mut self,
        host_id: String,
        display_name: String,
        cx: &mut Context<Self>,
    ) {
        self.pending_unpair_confirmation = Some((host_id, display_name));
        cx.notify();
    }

    pub fn cancel_unpair_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.pending_unpair_confirmation.take().is_some() {
            cx.notify();
        }
    }

    pub fn select_theme_mode(
        &mut self,
        mode: ThemeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.snapshot.theme_mode = mode;
        crate::set_theme_and_sync_windows(mode, cx);
        window.refresh();
        cx.notify();
    }

    pub fn select_prose_font_size(
        &mut self,
        size: ProseFontSize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        set_prose_font_size(size, cx);
        self.prose_font_error = None;
        let text = format_font_size_px(size.px_size());
        self.prose_font_input
            .update(cx, |inp, cx| inp.set_value(text, window, cx));
        window.refresh();
        cx.notify();
    }

    pub fn select_code_font_size(
        &mut self,
        size: CodeFontSize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        set_code_font_size(size, cx);
        self.code_font_error = None;
        let text = format_font_size_px(size.px_size());
        self.code_font_input
            .update(cx, |inp, cx| inp.set_value(text, window, cx));
        window.refresh();
        cx.notify();
    }

    pub fn step_prose_font_size(
        &mut self,
        delta: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cur = current_ui_preferences(cx).effective_prose_size_px();
        let next = (cur + delta).clamp(PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX);
        set_prose_font_size_px(next, cx);
        self.prose_font_error = None;
        let text = format_font_size_px(next);
        self.prose_font_input
            .update(cx, |inp, cx| inp.set_value(text, window, cx));
        window.refresh();
        cx.notify();
    }

    pub fn step_code_font_size(
        &mut self,
        delta: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cur = current_ui_preferences(cx).effective_code_size_px();
        let next = (cur + delta).clamp(CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX);
        set_code_font_size_px(next, cx);
        self.code_font_error = None;
        let text = format_font_size_px(next);
        self.code_font_input
            .update(cx, |inp, cx| inp.set_value(text, window, cx));
        window.refresh();
        cx.notify();
    }

    fn on_prose_font_input_changed(
        &mut self,
        raw: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match parse_font_size_input(raw, PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX) {
            Ok(px_val) => {
                self.prose_font_error = None;
                let cur = current_ui_preferences(cx).effective_prose_size_px();
                if (cur - px_val).abs() >= 0.05 {
                    set_prose_font_size_px(px_val, cx);
                    window.refresh();
                }
            }
            Err(err) => {
                self.prose_font_error = Some(err);
            }
        }
        cx.notify();
    }

    fn on_code_font_input_changed(
        &mut self,
        raw: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match parse_font_size_input(raw, CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX) {
            Ok(px_val) => {
                self.code_font_error = None;
                let cur = current_ui_preferences(cx).effective_code_size_px();
                if (cur - px_val).abs() >= 0.05 {
                    set_code_font_size_px(px_val, cx);
                    window.refresh();
                }
            }
            Err(err) => {
                self.code_font_error = Some(err);
            }
        }
        cx.notify();
    }

    fn commit_or_revert_prose_font_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.prose_font_input.read(cx).value().to_string();
        let target = match parse_font_size_input(&raw, PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX) {
            Ok(px_val) => {
                set_prose_font_size_px(px_val, cx);
                px_val
            }
            Err(_) => current_ui_preferences(cx).effective_prose_size_px(),
        };
        self.prose_font_error = None;
        let normalized = format_font_size_px(target);
        if self.prose_font_input.read(cx).value().as_str() != normalized {
            self.prose_font_input
                .update(cx, |inp, cx| inp.set_value(normalized, window, cx));
        }
        window.refresh();
        cx.notify();
    }

    fn commit_or_revert_code_font_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.code_font_input.read(cx).value().to_string();
        let target = match parse_font_size_input(&raw, CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX) {
            Ok(px_val) => {
                set_code_font_size_px(px_val, cx);
                px_val
            }
            Err(_) => current_ui_preferences(cx).effective_code_size_px(),
        };
        self.code_font_error = None;
        let normalized = format_font_size_px(target);
        if self.code_font_input.read(cx).value().as_str() != normalized {
            self.code_font_input
                .update(cx, |inp, cx| inp.set_value(normalized, window, cx));
        }
        window.refresh();
        cx.notify();
    }

    pub fn select_default_approval_mode(
        &mut self,
        mode: DefaultApprovalMode,
        cx: &mut Context<Self>,
    ) {
        let _ = set_default_approval_mode_preference(mode, cx);
        cx.defer(|cx| {
            crate::layout::apply_main_shell_new_session_mode_prefs(cx);
        });
        self.feedback = None;
        let (tone, msg) = if mode.is_dangerous() {
            (
                crate::theme::ToastTone::Warning,
                "已启用「完全自动（危险）」：新建会话将跳过所有权限与沙箱确认".to_string(),
            )
        } else {
            (
                crate::theme::ToastTone::Success,
                format!("默认审批模式已切换为「{}」（下次新建会话生效）", mode.label()),
            )
        };
        self.show_toast(tone, msg, cx);
    }

    pub fn select_ui_density(
        &mut self,
        density: UiDensity,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        set_ui_density(density, cx);
        window.refresh();
        cx.notify();
    }

    pub fn select_motion_preference(
        &mut self,
        motion: MotionPreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        set_motion_preference(motion, cx);
        window.refresh();
        cx.notify();
    }

    pub fn select_session_nav_mode(
        &mut self,
        mode: SessionNavMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        set_session_nav_mode_preference(mode, cx);
        cx.defer(move |cx| {
            crate::layout::apply_main_shell_session_nav_mode(mode, cx);
        });
        window.refresh();
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("活跃会话导航已切换为「{}」", mode.label()),
            cx,
        );
    }

    pub fn select_default_harness(
        &mut self,
        harness: HarnessKind,
        cx: &mut Context<Self>,
    ) {
        set_default_harness_preference(harness, cx);
        cx.defer(move |cx| {
            crate::layout::apply_main_shell_default_harness(harness, cx);
        });
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!(
                "已将新任务默认引擎设为 {}（仅对后续新建任务生效，不影响当前运行中任务）",
                harness.label()
            ),
            cx,
        );
    }

    fn sync_all_harness_defaults_to_core(cx: &mut gpui::App) {
        let defaults = current_ui_preferences(cx).to_core_harness_defaults();
        let _ = crate::dispatch_settings_command(UiCommand::SyncAllHarnessDefaults { defaults }, cx);
    }

    pub fn select_new_session_model_policy(
        &mut self,
        policy: NewSessionModelPolicy,
        cx: &mut Context<Self>,
    ) {
        set_new_session_model_policy(policy, cx);
        Self::sync_all_harness_defaults_to_core(cx);
        cx.defer(|cx| {
            crate::layout::apply_main_shell_new_session_model_prefs(None, cx);
        });
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("已将新会话默认模型策略设为「{}」", policy.label()),
            cx,
        );
    }

    pub fn select_default_model_harness(
        &mut self,
        harness: HarnessKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.default_model_harness == harness {
            return;
        }
        self.default_model_harness = harness;
        let saved = current_ui_preferences(cx)
            .manual_default_model(harness)
            .unwrap_or("")
            .to_string();
        self.manual_model_input
            .update(cx, |inp, cx| inp.set_value(saved, window, cx));
        cx.notify();
    }

    pub fn select_manual_default_model(
        &mut self,
        harness: HarnessKind,
        model_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = set_manual_default_model_preference(harness, model_id, cx);
        let text = saved.clone().unwrap_or_default();
        if self.default_model_harness == harness {
            self.manual_model_input
                .update(cx, |inp, cx| inp.set_value(text, window, cx));
        }
        Self::sync_all_harness_defaults_to_core(cx);
        cx.defer(move |cx| {
            crate::layout::apply_main_shell_new_session_model_prefs(Some(harness), cx);
        });
        self.feedback = None;
        let msg = match saved {
            Some(id) => format!("已将 {} 默认模型设为 {id}（同步作用于新会话与子会话派发）", harness.label()),
            None => format!("已清空 {} 的手动默认模型（将自动回退）", harness.label()),
        };
        self.mark_inline_check("settings-save-manual-model", cx);
        self.show_toast(crate::theme::ToastTone::Success, msg, cx);
    }

    pub fn select_default_thinking_level(
        &mut self,
        harness: HarnessKind,
        level: Option<ThinkingLevel>,
        cx: &mut Context<Self>,
    ) {
        let saved = set_default_thinking_level_preference(harness, level, cx);
        let effective_model = current_ui_preferences(cx)
            .desired_new_session_model(harness)
            .map(str::to_string);
        let _ = crate::dispatch_settings_command(
            UiCommand::SetHarnessDefaults {
                harness,
                model_id: effective_model,
                thinking_level: saved,
            },
            cx,
        );
        cx.defer(move |cx| {
            crate::layout::apply_main_shell_new_session_thinking_pref(Some(harness), cx);
        });
        self.feedback = None;
        let msg = match saved {
            Some(lvl) => format!(
                "已将 {} 默认思考档位设为「{}」（同步作用于新会话与子会话派发）",
                harness.label(),
                lvl.label()
            ),
            None => format!(
                "已清除 {} 的默认思考档位（将回退默认档位）",
                harness.label()
            ),
        };
        self.show_toast(crate::theme::ToastTone::Success, msg, cx);
    }

    pub fn save_manual_default_model_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let harness = self.default_model_harness;
        let raw = self.manual_model_input.read(cx).value().to_string();
        self.select_manual_default_model(harness, Some(raw), window, cx);
    }

    pub fn refresh_harness_models_from_settings(
        &mut self,
        harness: HarnessKind,
        cx: &mut Context<Self>,
    ) {
        if crate::dispatch_settings_command(UiCommand::RefreshModels { harness }, cx) {
            self.feedback = None;
            self.show_toast(
                crate::theme::ToastTone::Info,
                format!("正在同步 {} 可用模型列表…", harness.label()),
                cx,
            );
        } else {
            self.feedback = Some((
                true,
                format!("回放模式未连接 CoreRuntime，无法同步 {} 模型列表", harness.label()),
            ));
            cx.notify();
        }
    }

    pub fn refresh_engine_probes(&mut self, cx: &mut Context<Self>) {
        self.engine_probes = collect_engine_probes(cx);
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Info,
            "已重新探测本机 Codex / Pi / agy 可执行路径",
            cx,
        );
    }

    pub fn save_harness_binary_path(
        &mut self,
        harness: HarnessKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self.harness_path_input(harness).read(cx).value().to_string();
        match set_harness_binary_override(harness, Some(raw), cx) {
            Ok(saved) => {
                let text = saved.clone().unwrap_or_default();
                self.harness_path_input(harness)
                    .update(cx, |inp, cx| inp.set_value(text, window, cx));
                self.engine_probes = collect_engine_probes(cx);
                let msg = if saved.is_some() {
                    format!(
                        "已保存 {} 自定义路径（仅对后续新建任务生效，不影响当前运行中任务）",
                        harness.label()
                    )
                } else {
                    format!(
                        "已清除 {} 自定义路径并恢复自动探测（仅对后续新建任务生效）",
                        harness.label()
                    )
                };
                self.feedback = None;
                self.mark_inline_check(format!("settings-save-path-{}", harness.code()), cx);
                self.show_toast(crate::theme::ToastTone::Success, msg, cx);
            }
            Err(err) => {
                self.feedback = Some((true, err));
            }
        }
        cx.notify();
    }

    pub fn reset_harness_binary_path(
        &mut self,
        harness: HarnessKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = set_harness_binary_override(harness, None, cx);
        self.harness_path_input(harness)
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.engine_probes = collect_engine_probes(cx);
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Info,
            format!(
                "已恢复 {} 自动探测（仅对后续新建任务生效，不影响当前运行中任务）",
                harness.label()
            ),
            cx,
        );
    }

    pub fn begin_new_slash_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tpl_editing_original_name = None;
        self.tpl_harness = None;
        self.tpl_thinking = None;
        self.tpl_name_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.tpl_desc_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.tpl_model_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.tpl_body_textarea
            .update(cx, |ta, cx| ta.set_value("", window, cx));
        cx.notify();
    }

    pub fn edit_slash_template(
        &mut self,
        tpl: SlashPromptTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tpl_editing_original_name = Some(tpl.name.clone());
        self.tpl_harness = tpl.harness;
        self.tpl_thinking = tpl.thinking;
        self.tpl_name_input
            .update(cx, |inp, cx| inp.set_value(tpl.name, window, cx));
        self.tpl_desc_input
            .update(cx, |inp, cx| inp.set_value(tpl.description, window, cx));
        self.tpl_model_input
            .update(cx, |inp, cx| inp.set_value(tpl.model.unwrap_or_default(), window, cx));
        self.tpl_body_textarea
            .update(cx, |ta, cx| ta.set_value(tpl.body, window, cx));
        cx.notify();
    }

    pub fn set_slash_template_harness(
        &mut self,
        harness: Option<HarnessKind>,
        cx: &mut Context<Self>,
    ) {
        self.tpl_harness = harness;
        cx.notify();
    }

    pub fn set_slash_template_thinking(
        &mut self,
        thinking: Option<ThinkingLevel>,
        cx: &mut Context<Self>,
    ) {
        self.tpl_thinking = thinking;
        cx.notify();
    }

    pub fn save_slash_template_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_name = self.tpl_name_input.read(cx).value().to_string();
        let raw_desc = self.tpl_desc_input.read(cx).value().to_string();
        let raw_model = self.tpl_model_input.read(cx).value().to_string();
        let raw_body = self.tpl_body_textarea.read(cx).value().to_string();

        let form_model = (!raw_model.trim().is_empty()).then(|| raw_model.trim().to_string());
        let parsed_res = if raw_body.trim_start().starts_with("---\n")
            || raw_body.trim_start().starts_with("---\r\n")
        {
            parse_slash_template_markdown(&raw_name, &raw_desc, &raw_body).map(|mut tpl| {
                if tpl.harness.is_none() {
                    tpl.harness = self.tpl_harness;
                }
                if tpl.model.is_none() {
                    tpl.model = form_model;
                }
                if tpl.thinking.is_none() {
                    tpl.thinking = self.tpl_thinking;
                }
                tpl
            })
        } else {
            SlashPromptTemplate {
                name: raw_name,
                description: raw_desc,
                body: raw_body,
                harness: self.tpl_harness,
                model: form_model,
                thinking: self.tpl_thinking,
            }
            .validated()
        };

        let template = match parsed_res {
            Ok(tpl) => tpl,
            Err(err) => {
                self.feedback = Some((true, err));
                cx.notify();
                return;
            }
        };

        let renamed_from = self
            .tpl_editing_original_name
            .as_deref()
            .filter(|orig| !orig.eq_ignore_ascii_case(&template.name))
            .map(str::to_string);

        if let Some(ref old_name) = renamed_from {
            self.snapshot
                .slash_templates
                .retain(|t| !t.name.eq_ignore_ascii_case(old_name));
            let _ = crate::dispatch_settings_command(
                UiCommand::DeleteSlashTemplate {
                    name: old_name.clone(),
                },
                cx,
            );
        }

        let saved_name = template.name.clone();
        upsert_local_slash_template(&mut self.snapshot.slash_templates, template.clone());
        if !crate::dispatch_settings_command(
            UiCommand::UpsertSlashTemplate {
                template: template.clone(),
            },
            cx,
        ) {
            let next = self.snapshot.slash_templates.clone();
            cx.defer(move |cx| {
                crate::layout::sync_main_shell_slash_templates(next, cx);
            });
        }

        self.edit_slash_template(template, window, cx);
        self.feedback = None;
        self.mark_inline_check("settings-btn-save-slash-template", cx);
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("已保存模板 /{saved_name}，主窗 `/` 补全已同步"),
            cx,
        );
    }

    pub fn request_delete_slash_template(&mut self, name: String, cx: &mut Context<Self>) {
        if !name.trim().is_empty() {
            self.pending_delete_template_confirmation = Some(name);
            cx.notify();
        }
    }

    pub fn cancel_delete_template_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.pending_delete_template_confirmation.take().is_some() {
            cx.notify();
        }
    }

    pub fn delete_slash_template(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_delete_template_confirmation = None;
        self.snapshot
            .slash_templates
            .retain(|t| !t.name.eq_ignore_ascii_case(&name));
        if !crate::dispatch_settings_command(
            UiCommand::DeleteSlashTemplate { name: name.clone() },
            cx,
        ) {
            let next = self.snapshot.slash_templates.clone();
            cx.defer(move |cx| {
                crate::layout::sync_main_shell_slash_templates(next, cx);
            });
        }
        self.begin_new_slash_template(window, cx);
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("已删除模板 /{name}，主窗 `/` 补全已同步"),
            cx,
        );
    }

    pub fn set_background_host_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.snapshot.background_host_mode == enabled {
            return;
        }
        crate::set_background_host_mode_from_settings(enabled, cx);
        cx.notify();
    }

    pub fn update_long_session_policy(
        &mut self,
        policy: workbench_core::model::LongSessionPolicyConfig,
        cx: &mut Context<Self>,
    ) {
        let normalized = policy.normalized();
        if self.snapshot.long_session_policy == normalized {
            return;
        }
        self.snapshot.long_session_policy = normalized.clone();
        if !crate::dispatch_settings_command(UiCommand::UpdateLongSessionPolicy(normalized), cx) {
            self.show_toast(
                crate::theme::ToastTone::Warning,
                "超长会话自动保养策略未能发送到 Core（当前可能处于离线预览模式）。",
                cx,
            );
        }
        cx.notify();
    }

    pub fn request_explicit_quit(&mut self, cx: &mut Context<Self>) {
        self.stop_monitor_live_polling(cx);
        cx.defer(|cx| {
            crate::request_explicit_app_exit(cx);
        });
    }

    pub fn submit_workspace_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self
            .workspace_path_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if path.is_empty() {
            return;
        }
        self.open_workspace_by_path(path, cx);
        self.workspace_path_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    pub fn submit_pairing_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let code = self
            .pairing_code_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if code.is_empty() {
            return;
        }
        match pages::peers::parse_pairing_code_preview(&code, unix_epoch_ms()) {
            pages::peers::PairingCodePreview::Empty => return,
            pages::peers::PairingCodePreview::Invalid { message } => {
                self.feedback = Some((true, message));
                cx.notify();
                return;
            }
            pages::peers::PairingCodePreview::ValidV1 { expired: true, .. }
            | pages::peers::PairingCodePreview::ValidV2 { expired: true, .. } => {
                self.feedback = Some((true, "该配对码已过期，请向对端主机重新获取".to_string()));
                cx.notify();
                return;
            }
            pages::peers::PairingCodePreview::ValidV1 { .. } => {
                if crate::dispatch_settings_command(UiCommand::ConsumePairingCode { code }, cx) {
                    self.pairing_code_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                } else {
                    self.feedback = Some((
                        true,
                        "回放模式未连接 CoreRuntime，无法消费配对码".to_string(),
                    ));
                }
            }
            pages::peers::PairingCodePreview::ValidV2 {
                display_name,
                host_id,
                fingerprint_prefix_12,
                workspace_count,
                harness_count,
                model_count,
                capability_summary,
                ..
            } => {
                self.feedback = None;
                self.show_toast(
                    crate::theme::ToastTone::Info,
                    format!(
                        "已本地核验「{display_name}」（{host_id} · 指纹 {fingerprint_prefix_12}…）分权限凭证：{workspace_count} 个工作区 · {harness_count} 个引擎 · {model_count} 个模型 · {capability_summary}。桌面消费框当前仅用于 sbpair1 本地写库，移动端请扫码或走 sbpair2 远端握手完成首次配对。"
                    ),
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub fn save_relay_url(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.relay_url_input.read(cx).value().trim().to_string();
        self.relay_url_guard.on_user_edit(raw);
        let submitted = self.relay_url_guard.begin_submit();
        let relay_url = (!submitted.is_empty()).then_some(submitted);
        if !crate::dispatch_settings_command(UiCommand::SetPeerRelayUrl { relay_url: relay_url.clone() }, cx) {
            let ack = relay_url.clone().unwrap_or_default();
            self.snapshot.peer_relay_url = relay_url;
            let _ = self.relay_url_guard.on_async_confirmed(&ack);
            self.feedback = Some((false, "回放模式已更新 Relay 预览值".to_string()));
        }
        cx.notify();
    }

    pub fn unpair_peer(
        &mut self,
        host_id: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_unpair_confirmation = None;
        if !crate::dispatch_settings_command(
            UiCommand::RemovePairedPeer {
                host_id: host_id.clone(),
            },
            cx,
        ) {
            self.snapshot
                .paired_peers
                .retain(|peer| peer.host_id != host_id);
            self.snapshot.peer_statuses.remove(&host_id);
        }
        crate::notify_main_window_peer_unpaired(host_id.clone(), cx);
        self.feedback = None;
        self.show_toast(
            crate::theme::ToastTone::Info,
            format!("已请求解除与主机 {host_id} 的配对"),
            cx,
        );
    }

    pub fn refresh_memory_telemetry(&mut self, cx: &mut Context<Self>) {
        if !crate::dispatch_settings_command(UiCommand::SampleMemoryTelemetry, cx) {
            if let Ok(sample) = sample_current_process_memory() {
                self.snapshot
                    .memory_readings
                    .update_app_private_ws_kib(sample.private_working_set_kib());
            }
            self.last_memory_sampled_at = Some(format_local_hms_now());
            cx.defer(|cx| {
                crate::layout::request_main_shell_memory_sample(cx);
            });
        }
        cx.notify();
    }

    pub fn toggle_monitor_live(&mut self, cx: &mut Context<Self>) {
        let next = self.monitor_live.toggle(self.active_section);
        crate::layout::set_monitor_live_gate(next, cx);
        cx.defer(move |cx| {
            crate::layout::apply_main_shell_monitor_live(next, cx);
        });
        if next {
            self.refresh_memory_telemetry(cx);
        } else {
            cx.notify();
        }
    }

    pub fn stop_monitor_live_polling(&mut self, cx: &mut Context<Self>) {
        self.monitor_live.stop();
        crate::layout::set_monitor_live_gate(false, cx);
        cx.defer(|cx| {
            crate::layout::apply_main_shell_monitor_live(false, cx);
        });
        cx.notify();
    }

    fn force_stop_monitor_live_on_release(&mut self, cx: &mut gpui::App) {
        self.monitor_live.stop();
        crate::layout::set_monitor_live_gate(false, cx);
        cx.defer(|cx| {
            crate::layout::apply_main_shell_monitor_live(false, cx);
        });
    }

    pub fn reclaim_idle_process(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        if !crate::dispatch_settings_command(UiCommand::ReclaimIdleProcess { harness }, cx) {
            let prev = self
                .snapshot
                .process_reclaim
                .get(&harness)
                .cloned()
                .unwrap_or_else(|| ProcessReclaimReport::default_for_harness(harness));
            self.snapshot.process_reclaim.insert(
                harness,
                ProcessReclaimReport {
                    harness,
                    thread_id: None,
                    phase: ReclaimPhase::Idle,
                    process_running: false,
                    alive_child_processes: 0,
                    blockers: Vec::new(),
                    message: format!("当前回放模式未托管真实 {} 进程", harness.label()),
                    last_resume_latency_ms: prev.last_resume_latency_ms,
                    last_resumed_session_id: prev.last_resumed_session_id,
                    queued_prompts: 0,
                    auto_triggered: false,
                },
            );
            cx.defer(move |cx| {
                crate::layout::request_main_shell_reclaim_idle(harness, cx);
            });
        }
        cx.notify();
    }

    fn is_any_input_composing(&self, cx: &gpui::App) -> bool {
        self.workspace_path_input.read(cx).is_composing()
            || self.prose_font_input.read(cx).is_composing()
            || self.code_font_input.read(cx).is_composing()
            || self.pairing_code_input.read(cx).is_composing()
            || self.relay_url_input.read(cx).is_composing()
            || self.codex_path_input.read(cx).is_composing()
            || self.pi_path_input.read(cx).is_composing()
            || self.agy_path_input.read(cx).is_composing()
            || self.manual_model_input.read(cx).is_composing()
            || self.tpl_name_input.read(cx).is_composing()
            || self.tpl_desc_input.read(cx).is_composing()
            || self.tpl_model_input.read(cx).is_composing()
            || self.tpl_body_textarea.read(cx).is_composing()
            || self
                .grant_manual_model_inputs
                .values()
                .any(|inp| inp.read(cx).is_composing())
            || self
                .edit_grant_manual_model_inputs
                .values()
                .any(|inp| inp.read(cx).is_composing())
    }

    fn slash_template_form_baseline(&self) -> (String, String, Option<HarnessKind>, String, Option<ThinkingLevel>, String) {
        if let Some(orig) = self.tpl_editing_original_name.as_deref()
            && let Some(tpl) = self
                .snapshot
                .slash_templates
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(orig))
        {
            return (
                tpl.name.clone(),
                tpl.description.clone(),
                tpl.harness,
                tpl.model.clone().unwrap_or_default(),
                tpl.thinking,
                tpl.body.clone(),
            );
        }
        (String::new(), String::new(), None, String::new(), None, String::new())
    }

    fn has_unsaved_edits(&self, cx: &gpui::App) -> bool {
        if self.relay_url_guard.is_dirty() {
            return true;
        }
        let prefs = current_ui_preferences(cx);
        for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
            let current = self.harness_path_input(harness).read(cx).value().to_string();
            let saved = prefs.custom_binary_path(harness).unwrap_or("");
            if current.trim() != saved.trim() {
                return true;
            }
        }
        let saved_manual_model = prefs
            .manual_default_model(self.default_model_harness)
            .unwrap_or("");
        if self.manual_model_input.read(cx).value().trim() != saved_manual_model.trim() {
            return true;
        }
        let (base_name, base_desc, base_harness, base_model, base_thinking, base_body) =
            self.slash_template_form_baseline();
        if self.tpl_name_input.read(cx).value().as_str() != base_name
            || self.tpl_desc_input.read(cx).value().as_str() != base_desc
            || self.tpl_harness != base_harness
            || self.tpl_model_input.read(cx).value().as_str() != base_model
            || self.tpl_thinking != base_thinking
            || self.tpl_body_textarea.read(cx).value().as_str() != base_body
        {
            return true;
        }
        !self.workspace_path_input.read(cx).value().trim().is_empty()
            || !self.pairing_code_input.read(cx).value().trim().is_empty()
    }

    fn revert_unsaved_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.relay_url_guard.is_dirty() {
            let saved_relay = self.snapshot.peer_relay_url.clone().unwrap_or_default();
            self.relay_url_guard = DraftFieldGuard::new(saved_relay.clone());
            self.relay_url_input
                .update(cx, |inp, cx| inp.set_value(saved_relay, window, cx));
        }
        let prefs = current_ui_preferences(cx);
        for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
            let saved = prefs
                .custom_binary_path(harness)
                .unwrap_or("")
                .to_string();
            let inp = self.harness_path_input(harness).clone();
            if inp.read(cx).value().trim() != saved.trim() {
                inp.update(cx, |state, cx| state.set_value(saved, window, cx));
            }
        }
        let saved_manual_model = prefs
            .manual_default_model(self.default_model_harness)
            .unwrap_or("")
            .to_string();
        if self.manual_model_input.read(cx).value().trim() != saved_manual_model.trim() {
            self.manual_model_input
                .update(cx, |inp, cx| inp.set_value(saved_manual_model, window, cx));
        }
        let (base_name, base_desc, base_harness, base_model, base_thinking, base_body) =
            self.slash_template_form_baseline();
        self.tpl_harness = base_harness;
        self.tpl_thinking = base_thinking;
        self.tpl_name_input
            .update(cx, |inp, cx| inp.set_value(base_name, window, cx));
        self.tpl_desc_input
            .update(cx, |inp, cx| inp.set_value(base_desc, window, cx));
        self.tpl_model_input
            .update(cx, |inp, cx| inp.set_value(base_model, window, cx));
        self.tpl_body_textarea
            .update(cx, |ta, cx| ta.set_value(base_body, window, cx));
        if !self.workspace_path_input.read(cx).value().is_empty() {
            self.workspace_path_input
                .update(cx, |inp, cx| inp.set_value("", window, cx));
        }
        if !self.pairing_code_input.read(cx).value().is_empty() {
            self.pairing_code_input
                .update(cx, |inp, cx| inp.set_value("", window, cx));
        }
        self.focus_handle.focus(window, cx);
        self.show_toast(crate::theme::ToastTone::Info, "已还原未保存的修改", cx);
    }

    fn handle_settings_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let action = decide_settings_esc_action(
            self.is_any_input_composing(cx),
            self.pending_unpair_confirmation.is_some()
                || self.pending_delete_template_confirmation.is_some()
                || self.pending_remove_workspace_confirmation.is_some()
                || self.pending_purge_archived_confirmation.is_some(),
            self.has_unsaved_edits(cx),
            self.toast.is_visible(),
        );
        match action {
            SettingsEscAction::PassThroughIme => false,
            SettingsEscAction::CancelDangerousConfirm => {
                self.pending_unpair_confirmation = None;
                self.pending_delete_template_confirmation = None;
                self.pending_remove_workspace_confirmation = None;
                self.pending_purge_archived_confirmation = None;
                cx.notify();
                true
            }
            SettingsEscAction::RevertUnsavedEdits => {
                self.revert_unsaved_edits(window, cx);
                true
            }
            SettingsEscAction::DismissToast => {
                self.dismiss_toast(cx);
                true
            }
            SettingsEscAction::CloseWindow => {
                self.stop_monitor_live_polling(cx);
                self.pairing_countdown_task = None;
                window.remove_window();
                true
            }
        }
    }

    fn on_capture_escape(
        &mut self,
        _: &gpui_component::input::Escape,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.handle_settings_escape(window, cx) {
            cx.stop_propagation();
        }
    }

    fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mods = &event.keystroke.modifiers;
        if !mods.control && !mods.alt && event.keystroke.key.eq_ignore_ascii_case("escape") {
            if self.handle_settings_escape(window, cx) {
                cx.stop_propagation();
            }
            return;
        }
        let is_close_shortcut = (mods.control || mods.platform)
            && !mods.alt
            && event.keystroke.key.eq_ignore_ascii_case("w");
        if is_close_shortcut {
            cx.stop_propagation();
            self.stop_monitor_live_polling(cx);
            self.pairing_countdown_task = None;
            window.remove_window();
        }
    }
}

/// Ordered `Esc` handling stack inside the Settings window (`V4-07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsEscAction {
    PassThroughIme,
    CancelDangerousConfirm,
    RevertUnsavedEdits,
    DismissToast,
    CloseWindow,
}

/// Resolves the highest-priority `Esc` action in the Settings window cleanly.
pub fn decide_settings_esc_action(
    is_composing: bool,
    has_dangerous_confirm: bool,
    has_unsaved_edits: bool,
    toast_visible: bool,
) -> SettingsEscAction {
    if is_composing {
        SettingsEscAction::PassThroughIme
    } else if has_dangerous_confirm {
        SettingsEscAction::CancelDangerousConfirm
    } else if has_unsaved_edits {
        SettingsEscAction::RevertUnsavedEdits
    } else if toast_visible {
        SettingsEscAction::DismissToast
    } else {
        SettingsEscAction::CloseWindow
    }
}

fn upsert_local_slash_template(
    templates: &mut Vec<SlashPromptTemplate>,
    template: SlashPromptTemplate,
) {
    let key = template.name.to_ascii_lowercase();
    if let Some(existing) = templates
        .iter_mut()
        .find(|t| t.name.to_ascii_lowercase() == key)
    {
        *existing = template;
    } else {
        templates.push(template);
        templates.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<GpuiTheme>().clone();
        let active_section = self.active_section;

        let now = std::time::Instant::now();
        let reduce_motion = cx.reduce_motion();
        self.peer_lock_frame_snapshot.clear();
        if self.peer_lock_feedback.prune_and_is_active(now, reduce_motion) {
            if let Some(p) = self.peer_lock_feedback.sample(
                crate::theme::motion::PeerLockFeedbackState::RELAY_KEY,
                now,
                reduce_motion,
            ) {
                self.peer_lock_frame_snapshot.insert(
                    crate::theme::motion::PeerLockFeedbackState::RELAY_KEY.to_string(),
                    p,
                );
            }
            for peer in &self.snapshot.paired_peers {
                if let Some(p) = self
                    .peer_lock_feedback
                    .sample(&peer.host_id, now, reduce_motion)
                {
                    self.peer_lock_frame_snapshot
                        .insert(peer.host_id.clone(), p);
                }
            }
            if self.peer_lock_feedback.prune_and_is_active(now, reduce_motion) {
                window.request_animation_frame();
            }
        }

        // V4-12: Critically-damped Spring (`response = 200ms`, `damping = 1.0`, zero overshoot)
        // driving the 8-page left navigation indicator across all 3 groups.
        let indicator_y = gpui_base::motion::spring(
            ("settings-nav-ruler", "top_px"),
            settings_nav_indicator_y(active_section),
            crate::theme::motion::critically_damped_spring(0.1),
            window,
            cx,
        );

        let nav_col = div()
            .id("settings-nav-rail")
            .w(px(SETTINGS_NAV_WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(theme.inset)
            .border_r_1()
            .border_color(theme.line)
            .p(px(12.))
            .overflow_y_scroll();

        let mut nav_inner = div()
            .relative()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(state::SETTINGS_NAV_GROUP_OUTER_GAP))
            .child(
                div()
                    .id("settings-nav-sliding-ruler")
                    .absolute()
                    .top(px(indicator_y))
                    .left_0()
                    .right_0()
                    .h(px(state::SETTINGS_NAV_ITEM_HEIGHT))
                    .rounded(theme.r_control)
                    .bg(theme.active)
                    .border_1()
                    .border_color(theme.line_strong)
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(7.))
                            .w(px(2.5))
                            .h(px(18.))
                            .rounded_r(px(2.))
                            .bg(theme.brand),
                    ),
            );

        for group in SettingsGroup::ALL {
            let mut group_box = div()
                .flex()
                .flex_col()
                .gap(px(state::SETTINGS_NAV_GROUP_INNER_GAP))
                .child(
                    div()
                        .h(px(state::SETTINGS_NAV_GROUP_HEADER_HEIGHT))
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.micro_label())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .child(group.label()),
                );

            for &section in group.sections() {
                let selected = section == active_section;
                let fh_nav = self.focus_rings.handle(section.nav_element_id(), cx);
                let press_bg = theme.press_bg();
                let count_badge: Option<String> = match section {
                    SettingsSection::Workspaces if !self.snapshot.workspaces.is_empty() => {
                        Some(self.snapshot.workspaces.len().to_string())
                    }
                    SettingsSection::Archived if !self.snapshot.archived_threads.is_empty() => {
                        Some(self.snapshot.archived_threads.len().to_string())
                    }
                    SettingsSection::Peers if !self.snapshot.paired_peers.is_empty() => {
                        Some(self.snapshot.paired_peers.len().to_string())
                    }
                    _ => None,
                };
                group_box = group_box.child(
                    crate::theme::with_neutral_focus(
                        div()
                            .id(section.nav_element_id())
                            .relative()
                            .h(px(state::SETTINGS_NAV_ITEM_HEIGHT))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .when(!selected, |row| row.hover(|s| s.bg(theme.hover)))
                            .active(move |s| s.bg(press_bg))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_section(section, window, cx);
                            }))
                            .child(
                                svg()
                                    .path(section.icon().path())
                                    .size(px(14.))
                                    .text_color(if selected {
                                        theme.brand
                                    } else {
                                        theme.text_muted
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(px(if section == SettingsSection::Usage {
                                        theme.typo.ui_size.max(15.)
                                    } else {
                                        theme.typo.ui_sm_size
                                    }))
                                    .font_weight(if selected {
                                        gpui::FontWeight::SEMIBOLD
                                    } else {
                                        gpui::FontWeight::MEDIUM
                                    })
                                    .text_color(if selected {
                                        theme.text
                                    } else {
                                        theme.text_muted
                                    })
                                    .child(section.label()),
                            )
                            .when_some(count_badge, |row, count| {
                                row.child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .font_features(theme.tabular_nums())
                                        .text_size(theme.fonts.micro_label())
                                        .text_color(theme.text_faint)
                                        .flex_shrink_0()
                                        .child(count),
                                )
                            })
                            .when(
                                (section == SettingsSection::Peers
                                    && self.relay_url_guard.is_dirty())
                                    || (section == SettingsSection::Engines
                                        && self.has_unsaved_edits(cx)
                                        && active_section == SettingsSection::Engines),
                                |row| {
                                    row.child(
                                        div()
                                            .size(px(6.))
                                            .rounded_full()
                                            .flex_shrink_0()
                                            .bg(theme.caution),
                                    )
                                },
                            ),
                        &fh_nav,
                        &theme,
                    ),
                );
            }
            nav_inner = nav_inner.child(group_box);
        }
        let nav_col = nav_col.child(nav_inner);

        let feedback = self.feedback.clone();
        let pending_unpair = self.pending_unpair_confirmation.clone();
        let pending_delete_tpl = self.pending_delete_template_confirmation.clone();
        let pending_remove_ws = self.pending_remove_workspace_confirmation.clone();
        let pending_purge_archived = self.pending_purge_archived_confirmation;
        let active_toast = self.toast.current().cloned();
        let on_capture_escape = cx.listener(Self::on_capture_escape);
        let on_key_down = cx.listener(Self::on_key_down);
        let on_dismiss_toast = cx.listener(|this, _, _, cx| {
            this.dismiss_toast(cx);
        });
        let on_retry_persist = cx.listener(|this, _, _, cx| {
            match crate::theme::retry_all_preferences_persistence(cx) {
                Ok(()) => {
                    this.show_toast(
                        crate::theme::ToastTone::Success,
                        "偏好与主题已保存到磁盘",
                        cx,
                    );
                }
                Err(e) => {
                    this.show_toast(crate::theme::ToastTone::Error, e, cx);
                }
            }
        });
        let custom_titlebar = crate::window::render_secondary_window_titlebar(
            "settings-window-titlebar",
            active_section.window_title(),
            &theme,
            window,
        );
        let (has_pref_persist, pref_persist_error) =
            crate::theme::combined_preferences_persist_status(cx);
        let pinned_usage = active_section == SettingsSection::Usage && pages::usage::pinned(window);
        let page_content = pages::render_active_page(active_section, &theme, self, window, cx);

        div()
            .id("settings-window-root")
            .relative()
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.bg)
            .text_color(theme.text)
            .font(theme.fonts.ui_font.clone())
            .flex()
            .flex_col()
            .overflow_hidden()
            .capture_action(on_capture_escape)
            .on_key_down(on_key_down)
            .when_some(custom_titlebar, |root, bar| root.child(bar))
            .child(
                div()
                    .id("settings-window-body")
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(nav_col)
                    .child(
                        div()
                            .id("settings-page-scroll")
                            .flex_1()
                            .h_full()
                            .min_w(px(0.))
                            .p(px(20.))
                            .when(!pinned_usage, |page| page.overflow_y_scroll())
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            // E6: Truthful per-page scope subtitle & disk persistence status inside page scroll
                            // (strictly preserves 003 CSD titlebar & settings-window-body overlays).
                            .child(
                                div()
                                    .id("settings-section-scope-note")
                                    .px(px(10.))
                                    .py(px(6.))
                                    .rounded(theme.r_control)
                                    .bg(theme.inset)
                                    .border_1()
                                    .border_color(theme.line)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .text_size(if active_section == SettingsSection::Usage {
                                                px(theme.typo.ui_size.max(15.))
                                            } else {
                                                theme.fonts.meta()
                                            })
                                            .text_color(theme.text_muted)
                                            .child(active_section.scope_note()),
                                    )
                                    .when(!has_pref_persist, |row| {
                                        row.child(
                                            div()
                                                .px(px(6.))
                                                .h(px(20.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.raised)
                                                .border_1()
                                                .border_color(theme.line)
                                                .flex()
                                                .items_center()
                                                .flex_shrink_0()
                                                .text_size(theme.fonts.meta())
                                                .text_color(theme.text_muted)
                                                .child("仅本次生效"),
                                        )
                                    }),
                            )
                            .when_some(pref_persist_error, |col, err| {
                                let sig = theme.signal(workbench_core::theme::SignalPriority::Error);
                                col.child(
                                    div()
                                        .id("settings-persist-error-banner")
                                        .px(px(10.))
                                        .py(px(8.))
                                        .rounded(theme.r_control)
                                        .bg(sig.bg)
                                        .border_1()
                                        .border_color(sig.border)
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(sig.ink)
                                                .child(err),
                                        )
                                        .child(
                                            div()
                                                .id("btn-settings-retry-persist")
                                                .px(px(8.))
                                                .h(px(24.))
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
                                                .on_click(on_retry_persist)
                                                .child("重试保存"),
                                        ),
                                )
                            })
                            .when_some(feedback, |col, (is_error, msg)| {
                                let sig = theme.signal(if is_error {
                                    workbench_core::theme::SignalPriority::Error
                                } else {
                                    workbench_core::theme::SignalPriority::Success
                                });
                                col.child(
                                    div()
                                        .px(px(10.))
                                        .py(px(8.))
                                        .rounded(theme.r_control)
                                        .bg(sig.bg)
                                        .border_1()
                                        .border_color(sig.border)
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(sig.ink)
                                        .child(msg),
                                )
                            })
                            .child(page_content),
                    )
                    .when_some(pending_unpair, |body, (host_id, display_name)| {
                        let err_sig = theme.signal(SignalPriority::Error);
                        let host_confirm = host_id.clone();
                        body.child(
                            div()
                                .id("settings-unpair-confirm-backdrop")
                                .absolute()
                                .inset_0()
                                .occlude()
                                .bg(theme.bg.opacity(0.68))
                                .flex()
                                .items_center()
                                .justify_center()
                                .p(px(24.))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_unpair_confirmation(cx);
                                    }),
                                )
                                .child(
                                    div()
                                        .id("settings-unpair-confirm-dialog")
                                        .w(px(420.))
                                        .max_w_full()
                                        .p(px(16.))
                                        .rounded(theme.r_dock)
                                        .bg(theme.floating)
                                        .border_1()
                                        .border_color(err_sig.border)
                                        .shadow(theme.sh_dock.clone())
                                        .flex()
                                        .flex_col()
                                        .gap(px(12.))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(8.))
                                                .child(
                                                    svg()
                                                        .path(IconName::ShieldAlert.path())
                                                        .size(px(16.))
                                                        .text_color(err_sig.ink),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.ui_size))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.text)
                                                        .child("确认解除远程主机配对？"),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .text_color(theme.text_muted)
                                                .child(format!(
                                                    "将永久解除与「{display_name}」（{host_id}）的双向 mTLS 信任并清理本地缓存。若主窗口当前正在查看该主机的远端会话，将立即安全退出并返回本地视图。"
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .justify_end()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .id("btn-cancel-unpair-confirm")
                                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                        .h(px(30.))
                                                        .px(px(12.))
                                                        .rounded(theme.r_control)
                                                        .bg(theme.panel)
                                                        .border_1()
                                                        .border_color(theme.line_strong)
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.hover))
                                                        .active(|s| s.bg(theme.active))
                                                        .flex()
                                                        .items_center()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.cancel_unpair_confirmation(cx);
                                                        }))
                                                        .child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .text_color(theme.text)
                                                                .child("取消"),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .id("btn-confirm-unpair-peer")
                                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                        .h(px(30.))
                                                        .px(px(12.))
                                                        .rounded(theme.r_control)
                                                        .bg(err_sig.bg)
                                                        .border_1()
                                                        .border_color(err_sig.border)
                                                        .cursor_pointer()
                                                        .hover(|s| s.opacity(0.88))
                                                        .active(|s| s.bg(theme.press_danger_bg()))
                                                        .flex()
                                                        .items_center()
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.unpair_peer(
                                                                    host_confirm.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                                .text_color(err_sig.ink)
                                                                .child("确认解除配对"),
                                                        ),
                                                ),
                                        ),
                                ),
                        )
                    })
                    .when_some(pending_delete_tpl, |body, tpl_name| {
                        let err_sig = theme.signal(SignalPriority::Error);
                        let confirm_name = tpl_name.clone();
                        body.child(
                            div()
                                .id("settings-delete-template-confirm-backdrop")
                                .absolute()
                                .inset_0()
                                .occlude()
                                .bg(theme.bg.opacity(0.68))
                                .flex()
                                .items_center()
                                .justify_center()
                                .p(px(24.))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_delete_template_confirmation(cx);
                                    }),
                                )
                                .child(
                                    div()
                                        .id("settings-delete-template-confirm-dialog")
                                        .w(px(400.))
                                        .max_w_full()
                                        .p(px(16.))
                                        .rounded(theme.r_dock)
                                        .bg(theme.floating)
                                        .border_1()
                                        .border_color(err_sig.border)
                                        .shadow(theme.sh_dock.clone())
                                        .flex()
                                        .flex_col()
                                        .gap(px(12.))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(8.))
                                                .child(
                                                    svg()
                                                        .path(IconName::ShieldAlert.path())
                                                        .size(px(16.))
                                                        .text_color(err_sig.ink),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.ui_size))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.text)
                                                        .child(format!("确认删除自定义 `/` 模板 /{tpl_name}？")),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .text_color(theme.text_muted)
                                                .child("将从本地配置移除该自定义模板，并立即同步主窗口的 `/` 补全列表，删除后无法撤销。"),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .justify_end()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .id("btn-cancel-delete-tpl-confirm")
                                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                        .h(px(30.))
                                                        .px(px(12.))
                                                        .rounded(theme.r_control)
                                                        .bg(theme.panel)
                                                        .border_1()
                                                        .border_color(theme.line_strong)
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.hover))
                                                        .active(|s| s.bg(theme.active))
                                                        .flex()
                                                        .items_center()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.cancel_delete_template_confirmation(cx);
                                                        }))
                                                        .child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .text_color(theme.text)
                                                                .child("取消"),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .id("btn-confirm-delete-tpl")
                                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                        .h(px(30.))
                                                        .px(px(12.))
                                                        .rounded(theme.r_control)
                                                        .bg(err_sig.bg)
                                                        .border_1()
                                                        .border_color(err_sig.border)
                                                        .cursor_pointer()
                                                        .hover(|s| s.opacity(0.88))
                                                        .active(|s| s.bg(theme.press_danger_bg()))
                                                        .flex()
                                                        .items_center()
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.delete_slash_template(
                                                                    confirm_name.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                                .text_color(err_sig.ink)
                                                                .child("确认删除"),
                                                        ),
                                                ),
                                        ),
                                ),
                        )
                    })
                    .when_some(pending_remove_ws, |body, (ws_id, ws_name)| {
                        let err_sig = theme.signal(SignalPriority::Error);
                        let confirm_id = ws_id.clone();
                        let confirm_name = ws_name.clone();
                        body.child(
                            div()
                                .id("settings-remove-workspace-confirm-backdrop")
                                .absolute()
                                .inset_0()
                                .occlude()
                                .bg(theme.bg.opacity(0.68))
                                .flex()
                                .items_center()
                                .justify_center()
                                .p(px(24.))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_remove_workspace_confirmation(cx);
                                    }),
                                )
                                .child(
                                    div()
                                        .id("settings-remove-workspace-confirm-dialog")
                                        .w(px(420.))
                                        .max_w_full()
                                        .p(px(16.))
                                        .rounded(theme.r_dock)
                                        .bg(theme.floating)
                                        .border_1()
                                        .border_color(err_sig.border)
                                        .shadow(theme.sh_dock.clone())
                                        .flex()
                                        .flex_col()
                                        .gap(px(12.))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(8.))
                                                .child(
                                                    svg()
                                                        .path(IconName::ShieldAlert.path())
                                                        .size(px(16.))
                                                        .text_color(err_sig.ink),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.ui_size))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.text)
                                                        .child("确认移除工作区"),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .text_color(theme.text_muted)
                                                .child(format!(
                                                    "确定移除工作区「{ws_name}」吗？其内部的所有历史会话将自动移动到「未分类」，不会删除聊天记录。"
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .justify_end()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .id("btn-cancel-remove-ws-confirm")
                                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                        .h(px(30.))
                                                        .px(px(12.))
                                                        .rounded(theme.r_control)
                                                        .bg(theme.panel)
                                                        .border_1()
                                                        .border_color(theme.line_strong)
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.hover))
                                                        .active(|s| s.bg(theme.active))
                                                        .flex()
                                                        .items_center()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.cancel_remove_workspace_confirmation(cx);
                                                        }))
                                                        .child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .text_color(theme.text)
                                                                .child("取消"),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .id("btn-confirm-remove-ws")
                                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                        .h(px(30.))
                                                        .px(px(12.))
                                                        .rounded(theme.r_control)
                                                        .bg(err_sig.bg)
                                                        .border_1()
                                                        .border_color(err_sig.border)
                                                        .cursor_pointer()
                                                        .hover(|s| s.opacity(0.88))
                                                        .active(|s| s.bg(theme.press_danger_bg()))
                                                        .flex()
                                                        .items_center()
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.confirm_remove_workspace(
                                                                    confirm_id.clone(),
                                                                    confirm_name.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                                .text_color(err_sig.ink)
                                                                .child("确认移除"),
                                                        ),
                                                ),
                                        ),
                                ),
                        )
                    })
                    .when_some(pending_purge_archived, |body, count| {
                        let err_sig = theme.signal(SignalPriority::Error);
                        body.child(
                            div()
                                .id("settings-purge-archived-confirm-backdrop")
                                .absolute()
                                .inset_0()
                                .occlude()
                                .bg(theme.bg.opacity(0.68))
                                .flex()
                                .items_center()
                                .justify_center()
                                .p(px(24.))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_purge_archived_confirmation(cx);
                                    }),
                                )
                                .child(
                                    div()
                                        .id("settings-purge-archived-confirm-dialog")
                                        .w(px(420.))
                                        .max_w_full()
                                        .p(px(16.))
                                        .rounded(theme.r_dock)
                                        .bg(theme.floating)
                                        .border_1()
                                        .border_color(err_sig.border)
                                        .shadow(theme.sh_dock.clone())
                                        .flex()
                                        .flex_col()
                                        .gap(px(12.))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(8.))
                                                .child(
                                                    svg()
                                                        .path(IconName::ShieldAlert.path())
                                                        .size(px(16.))
                                                        .text_color(err_sig.ink),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.ui_size))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.text)
                                                        .child("确认一键彻底删除？"),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .text_color(theme.text_muted)
                                                .child(format!(
                                                    "确定彻底删除全部 {count} 条已归档会话？此操作不可恢复"
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .justify_end()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .id("btn-cancel-purge-archived-confirm")
                                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                        .h(px(30.))
                                                        .px(px(12.))
                                                        .rounded(theme.r_control)
                                                        .bg(theme.panel)
                                                        .border_1()
                                                        .border_color(theme.line_strong)
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.hover))
                                                        .active(|s| s.bg(theme.active))
                                                        .flex()
                                                        .items_center()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.cancel_purge_archived_confirmation(cx);
                                                        }))
                                                        .child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .text_color(theme.text)
                                                                .child("取消"),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .id("btn-confirm-purge-archived")
                                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                        .h(px(30.))
                                                        .px(px(12.))
                                                        .rounded(theme.r_control)
                                                        .bg(err_sig.bg)
                                                        .border_1()
                                                        .border_color(err_sig.border)
                                                        .cursor_pointer()
                                                        .hover(|s| s.opacity(0.88))
                                                        .active(|s| s.bg(theme.press_danger_bg()))
                                                        .flex()
                                                        .items_center()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_purge_all_archived(cx);
                                                        }))
                                                        .child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                                .text_color(err_sig.ink)
                                                                .child("确认彻底删除"),
                                                        ),
                                                ),
                                        ),
                                ),
                        )
                    }),
            )
            .when_some(active_toast, |root, toast_item| {
                root.child(crate::theme::render_toast_overlay(
                    &theme,
                    &toast_item,
                    "settings",
                    on_dismiss_toast,
                ))
            })
            .children(crate::window::render_client_resize_handles(window))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{
        FontConfig, THEME_PREFERENCE_FILE, apply_theme_mode, init_theme_preference,
    };
    use std::sync::Mutex;
    use workbench_core::model::MemoryReadings;

    #[cfg(unix)]
    #[test]
    fn wo_072_local_sample_time_is_hh_mm_ss() {
        let time = format_local_hms_now();
        let parts: Vec<_> = time.split(':').collect();
        assert_eq!(parts.len(), 3);
        for (part, max) in parts.iter().zip([23, 59, 60]) {
            assert_eq!(part.len(), 2);
            assert!(part.parse::<u8>().unwrap() <= max);
        }
    }

    #[test]
    fn v4_28_effective_monitor_live_gate_enforces_window_and_section_bounds() {
        for section in SettingsSection::ALL {
            for window_open in [false, true] {
                for requested in [false, true] {
                    let expected = window_open
                        && section == SettingsSection::Monitor
                        && requested;
                    assert_eq!(
                        effective_monitor_live_enabled(window_open, section, requested),
                        expected,
                        "mismatch for window_open={window_open}, section={section:?}, requested={requested}"
                    );
                }
            }
        }
    }

    #[test]
    fn v4_28_monitor_live_coordinator_stops_polling_on_section_switch_and_drop() {
        let gate = Arc::new(AtomicBool::new(false));
        let mut coord = MonitorLiveCoordinator::new(Some(Arc::clone(&gate)));

        // 1. Default is manual mode (`false`).
        assert!(!coord.is_live_enabled());
        assert!(!gate.load(Ordering::Acquire));

        // 2. Toggling while NOT on Monitor never enables polling.
        assert!(!coord.toggle(SettingsSection::Appearance));
        assert!(!coord.is_live_enabled());
        assert!(!gate.load(Ordering::Acquire));

        // 3. Toggling ON while on Monitor enables polling & gate.
        assert!(coord.toggle(SettingsSection::Monitor));
        assert!(coord.is_live_enabled());
        assert!(gate.load(Ordering::Acquire));

        // 4. Switching away from Monitor stops polling & clears gate immediately.
        assert!(coord.on_section_changing(SettingsSection::Monitor, SettingsSection::Workspaces));
        assert!(!coord.is_live_enabled());
        assert!(!gate.load(Ordering::Acquire));

        // 5. Returning to Monitor remains manual (`false`) until user re-enables.
        assert!(!coord.on_section_changing(SettingsSection::Workspaces, SettingsSection::Monitor));
        assert!(!coord.is_live_enabled());
        assert!(!gate.load(Ordering::Acquire));

        // 6. Re-enable on Monitor, then Drop -> gate MUST be cleared synchronously.
        assert!(coord.toggle(SettingsSection::Monitor));
        assert!(gate.load(Ordering::Acquire));
        drop(coord);
        assert!(
            !gate.load(Ordering::Acquire),
            "Dropping MonitorLiveCoordinator must synchronously disable polling gate"
        );
    }

    struct HeadlessMonitorProbe {
        active_section: SettingsSection,
        coord: MonitorLiveCoordinator,
        _sub: Subscription,
    }

    impl HeadlessMonitorProbe {
        fn new(gate: Arc<AtomicBool>, cx: &mut Context<Self>) -> Self {
            let sub = cx.on_release(|this, cx| {
                this.coord.stop();
                cx.defer(|cx| {
                    crate::layout::apply_main_shell_monitor_live(false, cx);
                });
            });
            Self {
                active_section: SettingsSection::Monitor,
                coord: MonitorLiveCoordinator::new(Some(gate)),
                _sub: sub,
            }
        }

        fn toggle_live(&mut self, cx: &mut Context<Self>) {
            let next = self.coord.toggle(self.active_section);
            cx.defer(move |_| {
                let _ = next;
            });
        }

        fn switch_section(&mut self, next: SettingsSection) {
            let _ = self.coord.on_section_changing(self.active_section, next);
            self.active_section = next;
        }
    }

    #[test]
    fn v4_27_and_v4_28_headless_settings_preferences_engines_and_monitor_release() {
        let unique = format!(
            "sb-wo069-headless-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let theme_path = temp_dir.join(THEME_PREFERENCE_FILE);
        let fake_pi_path = temp_dir.join("custom-pi.cmd");
        std::fs::write(&fake_pi_path, "@echo off\r\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_pi_path, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);
        let theme_path_for_app = theme_path.clone();
        let fake_pi_for_app = fake_pi_path.clone();
        let temp_dir_for_app = temp_dir.clone();

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let fonts = FontConfig::detect(cx);
            cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
            init_theme_preference(ThemeMode::Dark, Some(theme_path_for_app), cx);
            apply_theme_mode(ThemeMode::Dark, cx);

            // 1. Default harness + binary path validation + detailed discovery probe.
            set_default_harness_preference(HarnessKind::Agy, cx);
            assert_eq!(current_ui_preferences(cx).default_harness, HarnessKind::Agy);

            let missing = temp_dir_for_app.join("missing-pi.cmd");
            assert!(
                set_harness_binary_override(
                    HarnessKind::Pi,
                    Some(missing.to_string_lossy().to_string()),
                    cx
                )
                .is_err(),
                "missing file path must fail validation"
            );

            let fake_pi_str = fake_pi_for_app.to_string_lossy().to_string();
            let saved = set_harness_binary_override(HarnessKind::Pi, Some(fake_pi_str.clone()), cx)
                .expect("valid override file");
            assert_eq!(saved.as_deref(), Some(fake_pi_str.as_str()));

            let probe = probe_engine_binary(HarnessKind::Pi, Some(&fake_pi_str));
            assert_eq!(probe.found_path.as_deref(), Some(fake_pi_str.as_str()));
            assert_eq!(probe.source_label.as_deref(), Some("override"));

            let cleared = set_harness_binary_override(HarnessKind::Pi, None, cx).expect("reset");
            assert_eq!(cleared, None);

            // 2. Local slash template upsert/delete helper preserves sorted V3-10 list.
            let mut snap = SettingsSnapshot::from_theme(ThemeMode::Dark);
            let tpl = parse_slash_template_markdown(
                "review-wo069",
                "代码审查",
                "---\nharness: agy\nthinking: high\n---\n审查改动",
            )
            .expect("valid 3-field template");
            upsert_local_slash_template(&mut snap.slash_templates, tpl);
            assert_eq!(snap.slash_templates.len(), 1);
            assert_eq!(snap.slash_templates[0].harness, Some(HarnessKind::Agy));

            // 3. MemoryTelemetryUpdated & ProcessReclaimUpdated update snapshot & timestamp.
            let mut readings = MemoryReadings::unmeasured();
            readings.update_app_private_ws_kib(48 * 1024);
            let res = snap.apply_event(SettingsEvent::MemoryTelemetryUpdated(readings));
            assert!(res.changed);
            assert_eq!(snap.memory_readings.app_private_ws_kib, Some(48 * 1024));

            // 4. Headless GPUI entity lifecycle: toggling Monitor live, section switch, and release/drop.
            let gate = Arc::new(AtomicBool::new(false));
            let gate_for_probe = Arc::clone(&gate);
            let entity = cx.new(|cx| HeadlessMonitorProbe::new(gate_for_probe, cx));
            entity.update(cx, |probe, cx| {
                probe.toggle_live(cx);
            });
            assert!(gate.load(Ordering::Acquire));

            entity.update(cx, |probe, _| {
                probe.switch_section(SettingsSection::Appearance);
            });
            assert!(!gate.load(Ordering::Acquire));

            entity.update(cx, |probe, cx| {
                probe.switch_section(SettingsSection::Monitor);
                probe.toggle_live(cx);
            });
            assert!(gate.load(Ordering::Acquire));

            let gate_after_release = Arc::clone(&gate);
            let verified_inner = Arc::clone(&verified_flag);
            cx.spawn(async move |cx| {
                cx.update(|_| {
                    drop(entity);
                });
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(20))
                    .await;
                assert!(
                    !gate_after_release.load(Ordering::Acquire),
                    "Releasing Settings entity in GPUI must automatically stop Monitor live polling"
                );
                *verified_inner.lock().unwrap() = true;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        let _ = std::fs::remove_dir_all(&temp_dir);
        assert!(
            *verified.lock().unwrap(),
            "headless settings lifecycle verification must execute"
        );
    }

    #[test]
    fn v4_07_settings_window_esc_layering_and_ime_guard() {
        assert_eq!(
            decide_settings_esc_action(true, true, true, true),
            SettingsEscAction::PassThroughIme
        );
        assert_eq!(
            decide_settings_esc_action(false, true, true, true),
            SettingsEscAction::CancelDangerousConfirm
        );
        assert_eq!(
            decide_settings_esc_action(false, false, true, true),
            SettingsEscAction::RevertUnsavedEdits
        );
        assert_eq!(
            decide_settings_esc_action(false, false, false, true),
            SettingsEscAction::DismissToast
        );
        assert_eq!(
            decide_settings_esc_action(false, false, false, false),
            SettingsEscAction::CloseWindow
        );
    }

    #[test]
    fn wo_118_font_size_input_validation_and_custom_preferences() {
        use crate::theme::{UiPreferences, format_font_size_px};

        // Valid prose inputs (15..=24) including optional px suffix and 0.5px snapping.
        assert_eq!(
            parse_font_size_input("15", PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX),
            Ok(15.0)
        );
        assert_eq!(
            parse_font_size_input("18.5px", PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX),
            Ok(18.5)
        );
        assert_eq!(
            parse_font_size_input("24", PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX),
            Ok(24.0)
        );
        // Out-of-range & invalid prose inputs rejected without panic.
        for bad in ["", "   ", "14", "14.5", "24.5", "25", "abc", "NaN", "inf", "-16"] {
            assert!(
                parse_font_size_input(bad, PROSE_FONT_SIZE_MIN_PX, PROSE_FONT_SIZE_MAX_PX).is_err(),
                "expected prose input `{bad}` to be rejected"
            );
        }

        // Valid code inputs (13..=22) & invalid rejection.
        assert_eq!(
            parse_font_size_input("13", CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX),
            Ok(13.0)
        );
        assert_eq!(
            parse_font_size_input("16.5 PX", CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX),
            Ok(16.5)
        );
        assert_eq!(
            parse_font_size_input("22", CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX),
            Ok(22.0)
        );
        for bad in ["", "11", "12", "22.5", "30", "xyz", "NaN"] {
            assert!(
                parse_font_size_input(bad, CODE_FONT_SIZE_MIN_PX, CODE_FONT_SIZE_MAX_PX).is_err(),
                "expected code input `{bad}` to be rejected"
            );
        }

        // UiPreferences custom numeric font size round-trip & typography scaling.
        let mut prefs = UiPreferences::default();
        assert!(prefs.set_prose_size_px(20.5));
        assert!(prefs.set_code_size_px(16.0));
        assert_eq!(format_font_size_px(prefs.effective_prose_size_px()), "20.5");
        assert_eq!(format_font_size_px(prefs.effective_code_size_px()), "16");

        let serialized = prefs.to_conf_string();
        assert!(serialized.contains("prose_size_px=20.5\n"));
        assert!(serialized.contains("code_size_px=16\n"));
        let reparsed = UiPreferences::from_conf_str(&serialized);
        assert_eq!(reparsed.effective_prose_size_px(), 20.5);
        assert_eq!(reparsed.effective_code_size_px(), 16.0);

        let scale = reparsed.density.typography_scale_with_custom(
            reparsed.prose_size,
            reparsed.code_size,
            reparsed.prose_size_px_x10,
            reparsed.code_size_px_x10,
        );
        assert_eq!(scale.prose_size, 20.5);
        assert_eq!(scale.code_size, 16.0);
    }

    #[test]
    fn wo_118_approval_mode_includes_full_auto_dangerous_and_maps_to_engines() {
        use crate::theme::UiPreferences;
        use workbench_core::model::{
            AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, CODEX_MODE_FULL_ACCESS,
        };

        assert!(
            DefaultApprovalMode::ALL
                .iter()
                .any(|m| *m == DefaultApprovalMode::FullAutoDangerous
                    && m.label() == "完全自动（危险）"
                    && m.is_dangerous()),
            "DefaultApprovalMode::ALL must include 完全自动（危险）"
        );
        assert_eq!(
            DefaultApprovalMode::FullAutoDangerous.agy_mode_id(),
            AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
        );
        assert_eq!(
            DefaultApprovalMode::FullAutoDangerous.codex_mode_id(),
            CODEX_MODE_FULL_ACCESS
        );

        let mut prefs = UiPreferences::default();
        assert!(prefs.set_default_approval_mode(DefaultApprovalMode::FullAutoDangerous));
        assert_eq!(
            prefs.desired_new_session_mode(HarnessKind::Agy),
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
        assert_eq!(
            prefs.desired_new_session_mode(HarnessKind::Codex),
            Some(CODEX_MODE_FULL_ACCESS)
        );

        let conf = prefs.to_conf_string();
        assert!(conf.contains("default_approval_mode=dangerously_skip_permissions\n"));
        let reloaded = UiPreferences::from_conf_str(&conf);
        assert_eq!(
            reloaded.default_approval_mode,
            DefaultApprovalMode::FullAutoDangerous
        );
        assert_eq!(
            reloaded.desired_new_session_mode(HarnessKind::Agy),
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
        assert_eq!(
            reloaded.desired_new_session_mode(HarnessKind::Codex),
            Some(CODEX_MODE_FULL_ACCESS)
        );
    }

    #[test]
    fn wo_118_worktree_policy_options_only_three_tiers_without_ask() {
        let opts = pages::workspaces::WORKSPACE_WORKTREE_POLICY_OPTIONS;
        assert_eq!(opts.len(), 3);
        assert_eq!(
            opts,
            [
                (WorktreePolicy::Allow, "允许"),
                (WorktreePolicy::Prefer, "优先"),
                (WorktreePolicy::Forbid, "禁用"),
            ]
        );
        for &(_, label) in &opts {
            assert!(!label.contains("询问"), "Worktree options must not include 询问");
            assert!(
                !label.eq_ignore_ascii_case("ask"),
                "Worktree options must not include ask"
            );
        }
    }

    #[test]
    fn wo_118_usage_quota_backcalc_five_hour_and_weekly_windows() {
        use crate::composer::usage_bar::{
            QuotaWindowUsageSample, agy_quota_backcalc_key, codex_quota_backcalc_key,
        };
        use pages::usage::{classify_codex_window_period, compute_usage_quota_backcalc_summary};
        use workbench_core::model::{
            AgyQuotaSnapshot, CodexRateLimitWindow, CodexRateLimitsSnapshot, QuotaBucket,
            QuotaPeriodKind,
        };
        use workbench_core::usage_analytics::backcalculate_quota_window;

        // 1. Core pure backcalc formula matches WO-101 expectations.
        let core_est = backcalculate_quota_window(25.0, 75.0, 5.0, 1_000_000).unwrap();
        assert!((core_est.estimated_total_usd - 20.0).abs() < 1e-6);
        assert!((core_est.estimated_remaining_usd - 15.0).abs() < 1e-6);
        assert!(backcalculate_quota_window(0.5, 99.5, 5.0, 1000).is_none());
        assert!(backcalculate_quota_window(20.0, 80.0, 0.005, 1000).is_none());

        // 2. Codex window classification (5h vs 7d).
        assert_eq!(
            classify_codex_window_period(Some(300), false),
            QuotaPeriodKind::FiveHour
        );
        assert_eq!(
            classify_codex_window_period(Some(10_080), true),
            QuotaPeriodKind::Weekly
        );

        // 3. Codex 5h + weekly backcalc projection.
        let codex_snap = CodexRateLimitsSnapshot {
            limit_id: Some("codex".into()),
            plan_type: Some("pro".into()),
            rate_limit_reached_type: None,
            primary: Some(CodexRateLimitWindow {
                used_percent: Some(20),
                resets_at: Some(1_800_000_000),
                window_duration_mins: Some(300),
            }),
            secondary: Some(CodexRateLimitWindow {
                used_percent: Some(40),
                resets_at: Some(1_800_500_000),
                window_duration_mins: Some(10_080),
            }),
        };
        let agy_5h = QuotaBucket {
            id: "gemini-5h".into(),
            group_name: Some("Gemini Models".into()),
            group_order: 0,
            window: "5h".into(),
            period: QuotaPeriodKind::FiveHour,
            remaining_permille: 1000,
            used_percent: 0,
            remaining_percent: 100,
            reset_time: None,
            description: None,
        };
        let agy_weekly = QuotaBucket {
            id: "gemini-weekly".into(),
            group_name: Some("Gemini Models".into()),
            group_order: 0,
            window: "weekly".into(),
            period: QuotaPeriodKind::Weekly,
            remaining_permille: 900,
            used_percent: 10,
            remaining_percent: 90,
            reset_time: None,
            description: None,
        };
        let agy_snap = AgyQuotaSnapshot {
            buckets: vec![agy_5h.clone(), agy_weekly.clone()],
            fetched_at_ms: 1_798_000_000_000,
            description: None,
            source: "agy --print=/usage".into(),
        };

        let mut samples = BTreeMap::new();
        samples.insert(
            codex_quota_backcalc_key("primary"),
            QuotaWindowUsageSample {
                cost_micros: 4_000_000, // $4.00 at 20% -> $20 total, $16 rem
                tokens: 2_000_000,
            },
        );
        samples.insert(
            codex_quota_backcalc_key("secondary"),
            QuotaWindowUsageSample {
                cost_micros: 40_000_000, // $40.00 at 40% -> $100 total, $60 rem
                tokens: 18_000_000,
            },
        );
        samples.insert(
            agy_quota_backcalc_key(&agy_weekly),
            QuotaWindowUsageSample {
                cost_micros: 6_000_000, // $6.00 at 10% -> $60 total, $54 rem
                tokens: 3_000_000,
            },
        );

        let summary =
            compute_usage_quota_backcalc_summary(Some(&agy_snap), Some(&codex_snap), &samples);
        assert!(summary.has_any_account_snapshot);
        assert_eq!(summary.five_hour_rows.len(), 2);
        assert_eq!(summary.weekly_rows.len(), 2);

        let codex_5h = &summary.five_hour_rows[0];
        let codex_5h_est = codex_5h.estimate.as_ref().expect("codex 5h estimate");
        assert!((codex_5h_est.estimated_total_usd - 20.0).abs() < 1e-6);
        assert!((codex_5h_est.estimated_remaining_usd - 16.0).abs() < 1e-6);

        // agy 5h has used_percent == 0 -> honestly None (UI shows "反推待采样").
        assert!(summary.five_hour_rows[1].estimate.is_none());

        let codex_wk = &summary.weekly_rows[0];
        let codex_wk_est = codex_wk.estimate.as_ref().expect("codex weekly estimate");
        assert!((codex_wk_est.estimated_total_usd - 100.0).abs() < 1e-6);
        assert!((codex_wk_est.estimated_remaining_usd - 60.0).abs() < 1e-6);

        let agy_wk = &summary.weekly_rows[1];
        let agy_wk_est = agy_wk.estimate.as_ref().expect("agy weekly estimate");
        assert!((agy_wk_est.estimated_total_usd - 60.0).abs() < 1e-6);
        assert!((agy_wk_est.estimated_remaining_usd - 54.0).abs() < 1e-6);

        // 4. Account with only 5h window and no weekly window cleanly yields empty weekly_rows.
        let five_hour_only = CodexRateLimitsSnapshot {
            primary: codex_snap.primary.clone(),
            secondary: None,
            ..Default::default()
        };
        let only_5h_summary =
            compute_usage_quota_backcalc_summary(None, Some(&five_hour_only), &samples);
        assert!(only_5h_summary.has_any_account_snapshot);
        assert_eq!(only_5h_summary.five_hour_rows.len(), 1);
        assert!(only_5h_summary.weekly_rows.is_empty());
    }
}
