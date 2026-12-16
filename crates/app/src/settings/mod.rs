pub mod pages;
pub mod state;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled, Subscription, Window,
    div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use workbench_core::command::UiCommand;
use workbench_core::lifecycle::{ProcessReclaimReport, ReclaimPhase};
use workbench_core::model::{
    HarnessKind, SlashPromptTemplate, ThinkingLevel, parse_slash_template_markdown,
};
use workbench_core::process::{
    discover_agy_binary_detailed, discover_codex_binary_detailed, discover_pi_binary_detailed,
    sample_current_process_memory,
};
use workbench_core::theme::ThemeMode;

pub use state::{
    DraftFieldGuard, DualWindowCloseTarget, SettingsEvent, SettingsGroup, SettingsOpenAction,
    SettingsSection, SettingsSnapshot, filter_core_event_for_settings, plan_dual_window_close,
    plan_settings_open,
};

use crate::theme::{
    CodeFontSize, GpuiTheme, MotionPreference, ProseFontSize, UiDensity, current_ui_preferences,
    set_code_font_size, set_default_harness_preference, set_harness_binary_override,
    set_motion_preference, set_prose_font_size, set_ui_density,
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

#[cfg(not(windows))]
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
    pairing_code_input: Entity<InputState>,
    relay_url_input: Entity<InputState>,
    relay_url_guard: DraftFieldGuard<String>,
    codex_path_input: Entity<InputState>,
    pi_path_input: Entity<InputState>,
    agy_path_input: Entity<InputState>,
    engine_probes: BTreeMap<HarnessKind, EngineBinaryProbe>,
    tpl_editing_original_name: Option<String>,
    tpl_name_input: Entity<InputState>,
    tpl_desc_input: Entity<InputState>,
    tpl_model_input: Entity<InputState>,
    tpl_body_textarea: Entity<TextareaState>,
    tpl_harness: Option<HarnessKind>,
    tpl_thinking: Option<ThinkingLevel>,
    monitor_live: MonitorLiveCoordinator,
    last_memory_sampled_at: Option<String>,
    feedback: Option<(bool, String)>,
    _subscriptions: Vec<Subscription>,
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

        let workspace_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(r"输入本地路径，如 D:\Projects\demo")
                .clean_on_escape()
        });
        let pairing_code_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("粘贴对端 wbpair1:... 配对码")
                .clean_on_escape()
        });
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
                .placeholder(r"留空自动探测（如 C:\...\codex.exe）")
                .clean_on_escape();
            if let Some(ref p) = prefs.codex_path {
                state.set_value(p.clone(), window, cx);
            }
            state
        });
        let pi_path_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder(r"留空自动探测（如 C:\...\pi.cmd）")
                .clean_on_escape();
            if let Some(ref p) = prefs.pi_path {
                state.set_value(p.clone(), window, cx);
            }
            state
        });
        let agy_path_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder(r"留空自动探测（如 C:\...\agy.EXE）")
                .clean_on_escape();
            if let Some(ref p) = prefs.agy_path {
                state.set_value(p.clone(), window, cx);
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

        let subscriptions = vec![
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
            cx.on_release(|this, cx| {
                this.force_stop_monitor_live_on_release(cx);
            }),
        ];

        window.on_window_should_close(cx, |_window, cx| {
            crate::layout::set_monitor_live_gate(false, cx);
            cx.defer(|cx| {
                crate::layout::apply_main_shell_monitor_live(false, cx);
            });
            true
        });

        let monitor_live_gate = crate::layout::monitor_live_gate_arc(cx);

        Self {
            focus_handle,
            active_section: initial_section,
            snapshot,
            workspace_path_input,
            pairing_code_input,
            relay_url_input,
            relay_url_guard: DraftFieldGuard::new(initial_relay),
            codex_path_input,
            pi_path_input,
            agy_path_input,
            engine_probes,
            tpl_editing_original_name: None,
            tpl_name_input,
            tpl_desc_input,
            tpl_model_input,
            tpl_body_textarea,
            tpl_harness: None,
            tpl_thinking: None,
            monitor_live: MonitorLiveCoordinator::new(monitor_live_gate),
            last_memory_sampled_at: initial_sampled_at,
            feedback: None,
            _subscriptions: subscriptions,
        }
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

    pub fn pairing_code_input(&self) -> &Entity<InputState> {
        &self.pairing_code_input
    }

    pub fn relay_url_input(&self) -> &Entity<InputState> {
        &self.relay_url_input
    }

    pub fn relay_url_guard(&self) -> &DraftFieldGuard<String> {
        &self.relay_url_guard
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
        self.active_section = section;
        if section == SettingsSection::Engines {
            self.engine_probes = collect_engine_probes(cx);
        }
        crate::remember_last_settings_section(section, cx);
        window.set_window_title(&section.window_title());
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
        let outcome = self.snapshot.apply_event(event);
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
        if let Some(fb) = outcome.feedback {
            self.feedback = Some(fb);
        }
        if outcome.changed || should_stamp_memory_time {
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
        window.refresh();
        cx.notify();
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

    pub fn select_default_harness(
        &mut self,
        harness: HarnessKind,
        cx: &mut Context<Self>,
    ) {
        set_default_harness_preference(harness, cx);
        cx.defer(move |cx| {
            crate::layout::apply_main_shell_default_harness(harness, cx);
        });
        self.feedback = Some((
            false,
            format!(
                "已将新任务默认引擎设为 {}（仅对后续新建任务生效，不影响当前运行中任务）",
                harness.label()
            ),
        ));
        cx.notify();
    }

    pub fn refresh_engine_probes(&mut self, cx: &mut Context<Self>) {
        self.engine_probes = collect_engine_probes(cx);
        self.feedback = Some((false, "已重新探测本机 Codex / Pi / agy 可执行路径".to_string()));
        cx.notify();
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
                self.feedback = Some((false, msg));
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
        self.feedback = Some((
            false,
            format!(
                "已恢复 {} 自动探测（仅对后续新建任务生效，不影响当前运行中任务）",
                harness.label()
            ),
        ));
        cx.notify();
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
        self.feedback = Some((
            false,
            format!("已保存模板 /{saved_name}，主窗 `/` 补全已同步"),
        ));
        cx.notify();
    }

    pub fn delete_slash_template(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        self.feedback = Some((false, format!("已删除模板 /{name}，主窗 `/` 补全已同步")));
        cx.notify();
    }

    pub fn set_background_host_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.snapshot.background_host_mode == enabled {
            return;
        }
        crate::set_background_host_mode_from_settings(enabled, cx);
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
        if crate::dispatch_settings_command(UiCommand::OpenWorkspace { path }, cx) {
            self.workspace_path_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        } else {
            self.feedback = Some((
                true,
                "回放模式未连接 CoreRuntime，无法持久化工作区".to_string(),
            ));
        }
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
        if crate::dispatch_settings_command(UiCommand::ConsumePairingCode { code }, cx) {
            self.pairing_code_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        } else {
            self.feedback = Some((
                true,
                "回放模式未连接 CoreRuntime，无法消费配对码".to_string(),
            ));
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
        if !crate::dispatch_settings_command(
            UiCommand::RemovePairedPeer {
                host_id: host_id.clone(),
            },
            cx,
        ) {
            self.snapshot
                .paired_peers
                .retain(|peer| peer.host_id != host_id);
        }
        crate::notify_main_window_peer_unpaired(host_id.clone(), cx);
        self.feedback = Some((false, format!("已请求解除与主机 {host_id} 的配对")));
        cx.notify();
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

    fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mods = &event.keystroke.modifiers;
        let is_close_shortcut = (mods.control && !mods.alt && event.keystroke.key.eq_ignore_ascii_case("w"))
            || (!mods.control && !mods.alt && event.keystroke.key.eq_ignore_ascii_case("escape"));
        if is_close_shortcut {
            cx.stop_propagation();
            self.stop_monitor_live_polling(cx);
            window.remove_window();
        }
    }
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        self.monitor_live.stop();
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

        let mut nav_col = div()
            .id("settings-nav-rail")
            .w(px(SETTINGS_NAV_WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(theme.inset)
            .border_r_1()
            .border_color(theme.line)
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .overflow_y_scroll();

        for group in SettingsGroup::ALL {
            let mut group_box = div().flex().flex_col().gap(px(4.)).child(
                div()
                    .px(px(8.))
                    .pb(px(2.))
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text_faint)
                    .child(group.label()),
            );

            for &section in group.sections() {
                let selected = section == active_section;
                group_box = group_box.child(
                    div()
                        .id(section.nav_element_id())
                        .h(px(32.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(if selected {
                            theme.active
                        } else {
                            gpui::Hsla::transparent_black()
                        })
                        .border_1()
                        .border_color(if selected {
                            theme.line_strong
                        } else {
                            gpui::Hsla::transparent_black()
                        })
                        .hover(|s| s.bg(theme.hover))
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
                                    theme.text
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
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
                        ),
                );
            }
            nav_col = nav_col.child(group_box);
        }

        let feedback = self.feedback.clone();
        let on_key_down = cx.listener(Self::on_key_down);
        let page_content = pages::render_active_page(active_section, &theme, self, window, cx);

        div()
            .id("settings-window-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.bg)
            .text_color(theme.text)
            .font(theme.fonts.ui_font.clone())
            .flex()
            .flex_row()
            .overflow_hidden()
            .on_key_down(on_key_down)
            .child(nav_col)
            .child(
                div()
                    .id("settings-page-scroll")
                    .flex_1()
                    .h_full()
                    .min_w(px(0.))
                    .p(px(20.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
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
            "wishing-machine-wo069-headless-{}-{}",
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
}
