pub mod pages;
pub mod state;

use std::time::Duration;

use gpui::{
    AppContext as _, ClipboardItem, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, PathPromptOptions, Render,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{InputEvent, InputState};
use gpui_kit_assets::IconName;
use workbench_core::command::UiCommand;
use workbench_core::model::{HarnessKind, PeerConnectionStatus, WorkspaceProject, WorktreePolicy};
use workbench_core::peer::{IssuedPairingCode, SharedWorkspaceRecord};
use workbench_core::store::unix_epoch_ms;
use workbench_core::theme::{SignalPriority, ThemeMode};

pub use state::{
    DraftFieldGuard, DualWindowCloseTarget, SettingsEvent, SettingsGroup, SettingsOpenAction,
    SettingsSection, SettingsSnapshot, filter_core_event_for_settings,
    load_project_default_harnesses, persist_project_default_harnesses, plan_dual_window_close,
    plan_settings_open, should_run_pairing_countdown, workspace_harness_prefs_path_for_db,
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
    selected_workspace_id: Option<String>,
    issued_pairing_code: Option<IssuedPairingCode>,
    generate_pairing_expanded: bool,
    consume_pairing_expanded: bool,
    pairing_countdown_task: Option<Task<()>>,
    pending_unpair_confirmation: Option<(String, String)>,
    copied_key: Option<String>,
    copied_reset_task: Option<Task<()>>,
    tailnet_ips: Vec<String>,
    tailnet_probing: bool,
    tailnet_probed_once: bool,
    tailnet_probe_task: Option<Task<()>>,
    folder_picker_task: Option<Task<()>>,
    feedback: Option<(bool, String)>,
    _subscriptions: Vec<Subscription>,
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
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

        let mut me = Self {
            focus_handle,
            active_section: initial_section,
            snapshot,
            workspace_path_input,
            pairing_code_input,
            relay_url_input,
            relay_url_guard: DraftFieldGuard::new(initial_relay),
            selected_workspace_id: initial_selected_ws,
            issued_pairing_code: None,
            generate_pairing_expanded: false,
            consume_pairing_expanded: false,
            pairing_countdown_task: None,
            pending_unpair_confirmation: None,
            copied_key: None,
            copied_reset_task: None,
            tailnet_ips: Vec::new(),
            tailnet_probing: false,
            tailnet_probed_once: false,
            tailnet_probe_task: None,
            folder_picker_task: None,
            feedback: None,
            _subscriptions: subscriptions,
        };
        if initial_section == SettingsSection::Peers {
            me.refresh_peers_section_data(cx);
        }
        me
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
        if section != SettingsSection::Peers {
            self.pending_unpair_confirmation = None;
        }
        crate::remember_last_settings_section(section, cx);
        window.set_window_title(&section.window_title());
        self.sync_pairing_countdown_task(cx);
        if section == SettingsSection::Peers {
            self.refresh_peers_section_data(cx);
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
        let is_snapshot_replace = matches!(event, SettingsEvent::SnapshotReplaced(_));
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
        if let Some(issued) = outcome.issued_pairing_code {
            self.issued_pairing_code = Some(issued);
            self.generate_pairing_expanded = true;
            self.sync_pairing_countdown_task(cx);
        } else if is_snapshot_replace {
            self.sync_pairing_countdown_task(cx);
            if self.active_section == SettingsSection::Peers && !self.tailnet_probed_once {
                self.probe_tailnet_status(cx);
            }
        }
        if let Some(fb) = outcome.feedback {
            self.feedback = Some(fb);
        }
        if outcome.changed {
            cx.notify();
        }
    }

    fn sync_pairing_countdown_task(&mut self, cx: &mut Context<Self>) {
        if !should_run_pairing_countdown(
            self.active_section,
            self.generate_pairing_expanded,
            self.issued_pairing_code.as_ref(),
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
                        let active = should_run_pairing_countdown(
                            this.active_section,
                            this.generate_pairing_expanded,
                            this.issued_pairing_code.as_ref(),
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
        self.probe_tailnet_status(cx);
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

    pub fn copy_text_to_clipboard(
        &mut self,
        key: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_key = Some(key.clone());
        self.copied_reset_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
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
        self.feedback = Some((false, "已通知主窗口在该项目新建会话".to_string()));
        cx.notify();
    }

    pub fn open_workspace_in_explorer(&mut self, path: String, cx: &mut Context<Self>) {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return;
        }
        if !std::path::Path::new(trimmed).exists() {
            self.feedback = Some((true, format!("本地目录不存在：{trimmed}")));
            cx.notify();
            return;
        }
        #[cfg(windows)]
        {
            match std::process::Command::new("explorer.exe")
                .arg(trimmed)
                .spawn()
            {
                Ok(_) => {
                    self.feedback = Some((false, format!("已在资源管理器中打开：{trimmed}")));
                }
                Err(err) => {
                    self.feedback = Some((true, format!("打开资源管理器失败：{err}")));
                }
            }
        }
        #[cfg(not(windows))]
        {
            self.feedback = Some((true, format!("当前平台不支持 explorer.exe：{trimmed}")));
        }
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

    pub fn generate_pairing_code(&mut self, cx: &mut Context<Self>) {
        self.generate_pairing_expanded = true;
        let display_name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Windows-Host".to_string());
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
        self.feedback = Some((
            false,
            if revoked {
                format!("已临时吊销远程主机 {host_id} 的连接信任")
            } else {
                format!("已恢复远程主机 {host_id} 的连接信任")
            },
        ));
        cx.notify();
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
        if !mods.control && !mods.alt && event.keystroke.key.eq_ignore_ascii_case("escape") {
            if self.pending_unpair_confirmation.take().is_some() {
                cx.stop_propagation();
                cx.notify();
                return;
            }
            cx.stop_propagation();
            self.pairing_countdown_task = None;
            window.remove_window();
            return;
        }
        let is_close_shortcut =
            mods.control && !mods.alt && event.keystroke.key.eq_ignore_ascii_case("w");
        if is_close_shortcut {
            cx.stop_propagation();
            self.pairing_countdown_task = None;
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
        let pending_unpair = self.pending_unpair_confirmation.clone();
        let on_key_down = cx.listener(Self::on_key_down);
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
            .when_some(pending_unpair, |root, (host_id, display_name)| {
                let err_sig = theme.signal(SignalPriority::Error);
                let host_confirm = host_id.clone();
                root.child(
                    div()
                        .id("settings-unpair-confirm-backdrop")
                        .absolute()
                        .inset_0()
                        .bg(theme.bg.opacity(0.68))
                        .flex()
                        .items_center()
                        .justify_center()
                        .p(px(24.))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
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
                                                .h(px(30.))
                                                .px(px(12.))
                                                .rounded(theme.r_control)
                                                .bg(theme.panel)
                                                .border_1()
                                                .border_color(theme.line_strong)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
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
                                                .h(px(30.))
                                                .px(px(12.))
                                                .rounded(theme.r_control)
                                                .bg(err_sig.bg)
                                                .border_1()
                                                .border_color(err_sig.border)
                                                .cursor_pointer()
                                                .hover(|s| s.opacity(0.88))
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
    }
}
