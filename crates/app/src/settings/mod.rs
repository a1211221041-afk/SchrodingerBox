pub mod pages;
pub mod state;

use gpui::{
    AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled, Subscription, Window,
    div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{InputEvent, InputState};
use workbench_core::command::UiCommand;
use workbench_core::theme::ThemeMode;

pub use state::{
    DraftFieldGuard, DualWindowCloseTarget, SettingsEvent, SettingsGroup, SettingsOpenAction,
    SettingsSection, SettingsSnapshot, filter_core_event_for_settings, plan_dual_window_close,
    plan_settings_open,
};

use crate::theme::GpuiTheme;

const SETTINGS_NAV_WIDTH: f32 = 212.0;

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
        ];

        Self {
            focus_handle,
            active_section: initial_section,
            snapshot,
            workspace_path_input,
            pairing_code_input,
            relay_url_input,
            relay_url_guard: DraftFieldGuard::new(initial_relay),
            feedback: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn snapshot(&self) -> &SettingsSnapshot {
        &self.snapshot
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
        self.active_section = section;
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
        let outcome = self.snapshot.apply_event(event);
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
        if outcome.changed {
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

    pub fn toggle_background_host_mode(&mut self, cx: &mut Context<Self>) {
        let next = !self.snapshot.background_host_mode;
        crate::set_background_host_mode_from_settings(next, cx);
        cx.notify();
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
        let _ = crate::dispatch_settings_command(UiCommand::SampleMemoryTelemetry, cx);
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
            window.remove_window();
        }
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
