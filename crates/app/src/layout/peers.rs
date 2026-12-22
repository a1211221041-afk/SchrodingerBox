use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use gpui::{Context, Window};
use workbench_core::command::UiCommand;
use workbench_core::model::{DEFAULT_TRANSCRIPT_PAGE_SIZE, PeerConnectionStatus};
use workbench_core::peer::PairedPeerRecord;
use workbench_core::store::unix_epoch_ms;

use crate::sidebar::{PeerModalFeedback, SidebarHostFilter, resolve_sidebar_host_filter};

use super::WorkbenchShell;

pub(super) const REMOTE_SYNC_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(15);

/// Window-activation gated, single-flight remote host sync coordinator (`WO-033`).
#[derive(Debug, Clone, Default)]
pub(super) struct RemoteHostSyncTracker {
    window_is_active: bool,
    in_flight: BTreeMap<String, Instant>,
}

impl RemoteHostSyncTracker {
    pub(super) fn new(window_is_active: bool) -> Self {
        Self {
            window_is_active,
            in_flight: BTreeMap::new(),
        }
    }

    /// Updates window activation state. Returns `true` iff the window transitioned from inactive to
    /// active (`!prev && now_active`).
    pub(super) fn on_window_activation_changed(&mut self, now_active: bool) -> bool {
        let became_active = !self.window_is_active && now_active;
        self.window_is_active = now_active;
        became_active
    }

    fn prune_expired(&mut self, now: Instant, timeout: Duration) {
        self.in_flight
            .retain(|_, started_at| now.saturating_duration_since(*started_at) < timeout);
    }

    pub(super) fn mark_started(&mut self, host_id: &str, now: Instant) {
        self.in_flight.insert(host_id.to_string(), now);
    }

    pub(super) fn mark_finished(&mut self, host_id: &str) {
        self.in_flight.remove(host_id);
    }

    /// Collects expanded, non-revoked paired remote hosts that are eligible for a silent refresh
    /// right now. Strictly returns empty when the window is inactive (zero background polling) and
    /// deduplicates per host with timeout-bounded single-flight tracking.
    pub(super) fn collect_due_hosts(
        &mut self,
        expanded_hosts: &[String],
        paired_peers: &[PairedPeerRecord],
        now: Instant,
        timeout: Duration,
    ) -> Vec<String> {
        if !self.window_is_active {
            return Vec::new();
        }
        self.prune_expired(now, timeout);
        let mut due = Vec::new();
        for host_id in expanded_hosts {
            let is_eligible = paired_peers
                .iter()
                .find(|p| p.host_id == *host_id)
                .is_some_and(|p| !p.revoked);
            if !is_eligible || self.in_flight.contains_key(host_id) {
                continue;
            }
            self.in_flight.insert(host_id.clone(), now);
            due.push(host_id.clone());
        }
        due
    }
}

impl WorkbenchShell {
    pub(super) fn on_window_activation_changed(&mut self, now_active: bool, cx: &mut Context<Self>) {
        let became_active = self.remote_sync.on_window_activation_changed(now_active);
        if now_active {
            // T6 (WO-029): clear unread mark on the displayed thread when returning to foreground
            // unless held by an explicit manual「标为未读」on that same thread.
            self.mark_active_thread_read_on_focus_regain(cx);
        }
        if !became_active || self.core_handle.is_none() {
            return;
        }
        // Immediately silent-refresh all expanded, non-revoked remote hosts on focus regain.
        self.sync_expanded_remote_hosts_silent();

        // Also ensure an actively opened remote thread view has a live subscription/snapshot if
        // its host went offline or disconnected while unfocused.
        if let Some(remote) = self.store.active_remote_thread.clone() {
            let is_revoked = self
                .store
                .paired_peers
                .iter()
                .find(|p| p.host_id == remote.host_id)
                .is_none_or(|p| p.revoked);
            let host_not_online = self
                .store
                .remote_host_states
                .get(&remote.host_id)
                .is_none_or(|st| st.status != PeerConnectionStatus::Online);
            if !is_revoked && (host_not_online || remote.subscription_id == 0) {
                self.dispatch_core_command(UiCommand::OpenRemoteThread {
                    host_id: remote.host_id,
                    thread_id: remote.summary.thread_id,
                    shared_workspace_id: Some(remote.shared_workspace_id),
                    tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                    stream_queue_capacity: None,
                });
            }
        }
        cx.notify();
    }

    pub(super) fn poll_expanded_remote_hosts_if_active(&mut self) {
        if self.core_handle.is_none() {
            return;
        }
        self.sync_expanded_remote_hosts_silent();
    }

    fn sync_expanded_remote_hosts_silent(&mut self) {
        let mut target_hosts = self.peer_host_groups.expanded_remote_host_ids();
        match &self.sidebar_host_filter {
            SidebarHostFilter::Local => {}
            SidebarHostFilter::Remote(host_id) => {
                if !target_hosts.iter().any(|h| h == host_id) {
                    target_hosts.push(host_id.clone());
                }
            }
            SidebarHostFilter::All => {
                for peer in &self.store.paired_peers {
                    if !peer.revoked && !target_hosts.iter().any(|h| h == &peer.host_id) {
                        target_hosts.push(peer.host_id.clone());
                    }
                }
            }
        }
        if self.store.filter.inbox_only {
            for peer in &self.store.paired_peers {
                if !peer.revoked && !target_hosts.iter().any(|h| h == &peer.host_id) {
                    target_hosts.push(peer.host_id.clone());
                }
            }
        }
        if target_hosts.is_empty() {
            return;
        }
        let due_hosts = self.remote_sync.collect_due_hosts(
            &target_hosts,
            &self.store.paired_peers,
            Instant::now(),
            REMOTE_SYNC_IN_FLIGHT_TIMEOUT,
        );
        if due_hosts.is_empty() {
            return;
        }
        let query = self.store.filter.search_query.trim().to_string();
        let search = (!query.is_empty()).then_some(query);
        for host_id in due_hosts {
            // Silent refresh: intentionally NEVER calls `mark_remote_host_loading` to prevent
            // sidebar loading flicker during focus-regain or periodic polling.
            if self
                .try_dispatch_core_command(UiCommand::LoadRemoteHostThreads {
                    host_id: host_id.clone(),
                    shared_workspace_id: None,
                    search: search.clone(),
                    cursor: None,
                    limit: 20,
                })
                .is_err()
            {
                self.remote_sync.mark_finished(&host_id);
            }
        }
    }

    /// Triggers an on-demand silent refresh of paired remote hosts when opening the Inbox so
    /// remote pending approvals & questions sync into the unified Inbox immediately (`V3-06`).
    pub(super) fn sync_paired_remote_hosts_for_inbox(&mut self) {
        if self.core_handle.is_none() {
            return;
        }
        let hosts: Vec<String> = self
            .store
            .paired_peers
            .iter()
            .filter(|p| !p.revoked)
            .map(|p| p.host_id.clone())
            .collect();
        if hosts.is_empty() {
            return;
        }
        let query = self.store.filter.search_query.trim().to_string();
        let search = (!query.is_empty()).then_some(query);
        for host_id in hosts {
            self.remote_sync.mark_started(&host_id, Instant::now());
            if self
                .try_dispatch_core_command(UiCommand::LoadRemoteHostThreads {
                    host_id: host_id.clone(),
                    shared_workspace_id: None,
                    search: search.clone(),
                    cursor: None,
                    limit: 20,
                })
                .is_err()
            {
                self.remote_sync.mark_finished(&host_id);
            }
        }
    }

    // -------------------------------------------------------------------------
    // M6-06 & WO-015: Multi-host sidebar tab switcher, pairing & remote thread views
    // -------------------------------------------------------------------------

    pub(super) fn reconcile_sidebar_host_filter(&mut self) {
        self.sidebar_host_filter =
            resolve_sidebar_host_filter(&self.sidebar_host_filter, &self.store.paired_peers);
    }

    pub fn select_sidebar_host_filter(
        &mut self,
        filter: SidebarHostFilter,
        cx: &mut Context<Self>,
    ) {
        let resolved = resolve_sidebar_host_filter(&filter, &self.store.paired_peers);
        self.sidebar_host_filter = resolved.clone();

        match resolved {
            SidebarHostFilter::Local => {
                cx.notify();
            }
            SidebarHostFilter::Remote(host_id) => {
                self.peer_host_groups.mark_remote_expanded(&host_id);
                let peer_opt = self
                    .store
                    .paired_peers
                    .iter()
                    .find(|p| p.host_id == host_id)
                    .cloned();
                if let Some(peer) = peer_opt
                    && !peer.revoked
                {
                    let status = self.store.peer_connection_status(&peer);
                    let host_state = self.store.remote_host_states.get(&host_id);
                    let loading = host_state.is_some_and(|s| s.loading);
                    let needs_initial_or_retry = host_state.is_none()
                        || host_state.is_some_and(|s| s.last_error.is_some())
                        || status != PeerConnectionStatus::Online;
                    if !loading && needs_initial_or_retry {
                        self.refresh_remote_host_threads(host_id, cx);
                        return;
                    }
                    if !loading {
                        self.sync_expanded_remote_hosts_silent();
                    }
                }
                cx.notify();
            }
            SidebarHostFilter::All => {
                let mut hosts_to_fetch: Vec<String> = Vec::new();
                for peer in &self.store.paired_peers {
                    if peer.revoked {
                        continue;
                    }
                    self.peer_host_groups.mark_remote_expanded(&peer.host_id);
                    let status = self.store.peer_connection_status(peer);
                    let host_state = self.store.remote_host_states.get(&peer.host_id);
                    let loading = host_state.is_some_and(|s| s.loading);
                    let needs_fetch = host_state.is_none()
                        || (status == PeerConnectionStatus::Idle
                            && host_state.is_some_and(|s| s.threads.is_empty()));
                    if !loading && needs_fetch {
                        hosts_to_fetch.push(peer.host_id.clone());
                    }
                }
                for host_id in hosts_to_fetch {
                    self.refresh_remote_host_threads(host_id, cx);
                }
                self.sync_expanded_remote_hosts_silent();
                cx.notify();
            }
        }
    }

    pub fn toggle_local_host_group(&mut self, cx: &mut Context<Self>) {
        self.peer_host_groups.toggle_local();
        cx.notify();
    }

    pub fn toggle_remote_host_group(&mut self, host_id: String, cx: &mut Context<Self>) {
        let now_expanded = self.peer_host_groups.toggle_remote_host(&host_id);
        let is_revoked = self
            .store
            .paired_peers
            .iter()
            .find(|p| p.host_id == host_id)
            .is_some_and(|p| p.revoked);
        if now_expanded && !is_revoked {
            self.refresh_remote_host_threads(host_id, cx);
            return;
        }
        cx.notify();
    }

    pub fn refresh_remote_host_threads(&mut self, host_id: String, cx: &mut Context<Self>) {
        let query = self.store.filter.search_query.trim().to_string();
        let search = (!query.is_empty()).then_some(query);
        self.store.mark_remote_host_loading(&host_id);
        if self.core_handle.is_some() {
            self.remote_sync.mark_started(&host_id, Instant::now());
            if self
                .try_dispatch_core_command(UiCommand::LoadRemoteHostThreads {
                    host_id: host_id.clone(),
                    shared_workspace_id: None,
                    search,
                    cursor: None,
                    limit: 20,
                })
                .is_err()
            {
                self.remote_sync.mark_finished(&host_id);
            }
        }
        cx.notify();
    }

    pub fn load_more_remote_host_threads(
        &mut self,
        host_id: String,
        cursor: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let query = self.store.filter.search_query.trim().to_string();
        let search = (!query.is_empty()).then_some(query);
        self.store.mark_remote_host_loading(&host_id);
        if self.core_handle.is_some() {
            self.remote_sync.mark_started(&host_id, Instant::now());
            if self
                .try_dispatch_core_command(UiCommand::LoadRemoteHostThreads {
                    host_id: host_id.clone(),
                    shared_workspace_id: None,
                    search,
                    cursor,
                    limit: 20,
                })
                .is_err()
            {
                self.remote_sync.mark_finished(&host_id);
            }
        }
        cx.notify();
    }

    pub fn open_remote_thread(
        &mut self,
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_remote_thread_at_interaction(
            host_id,
            thread_id,
            shared_workspace_id,
            None,
            window,
            cx,
        );
    }

    /// Opens a remote thread and optionally focuses/scrolls directly to `focus_interaction_id`
    /// when jumped from the unified sidebar Inbox (`V3-06`).
    pub fn open_remote_thread_at_interaction(
        &mut self,
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        focus_interaction_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .store
            .active_remote_thread
            .as_ref()
            .is_some_and(|v| v.host_id == host_id && v.summary.thread_id == thread_id)
        {
            let opened_key = crate::theme::remote_thread_pref_key(&host_id, &thread_id);
            self.mark_thread_viewed_on_switch(&opened_key, cx);
            self.on_session_tab_opened_key(&opened_key, cx);
            if let Some(target_id) = focus_interaction_id {
                self.store.focused_interaction_id = Some(target_id.clone());
                if let Some(view) = self.store.active_remote_thread() {
                    self.transcript
                        .focus_interaction_in_active_thread(&view.thread, &target_id);
                }
                cx.notify();
            }
            return;
        }
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.layout
            .close_drawer_if_narrow(f32::from(window.viewport_size().width));
        self.flush_pending_draft_save();
        self.pending_history_anchor = None;
        self.pending_newer_history_thread = None;
        let pending_jump_matches = self
            .pending_library_asset_jump
            .as_ref()
            .is_some_and(|p| p.matches_remote(&host_id, &thread_id));
        if !pending_jump_matches {
            self.pending_library_asset_jump = None;
            self.store.set_active_search_jump(None);
        }
        self.pending_remote_focus_interaction = focus_interaction_id
            .clone()
            .map(|iid| (host_id.clone(), thread_id.clone(), iid));
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::OpenRemoteThread {
                host_id,
                thread_id,
                shared_workspace_id,
                tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                stream_queue_capacity: None,
            });
        } else if let Some(summary) = self
            .store
            .remote_host_states
            .get(&host_id)
            .and_then(|s| s.threads.iter().find(|t| t.thread_id == thread_id))
            .cloned()
        {
            let empty_page = workbench_core::model::TranscriptPage {
                thread_id: thread_id.clone(),
                items: Vec::new(),
                earliest_seq: None,
                latest_seq: None,
                total_items: summary.total_transcript_items,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            };
            let matched_pending_jump = self
                .pending_library_asset_jump
                .take()
                .filter(|p| p.matches_remote(&host_id, &thread_id));
            let should_reveal_jump = matched_pending_jump.as_ref().is_some_and(|p| {
                p.item_id.as_deref().is_some_and(|expected_iid| {
                    self.store.active_search_jump.as_ref().is_some_and(|j| {
                        j.thread_id == thread_id && j.item_id == expected_iid
                    })
                })
            });
            let opened_key = crate::theme::remote_thread_pref_key(&host_id, &thread_id);
            self.store
                .apply_remote_thread_opened(host_id, summary, empty_page, 1);
            self.mark_thread_viewed_on_switch(&opened_key, cx);
            self.on_session_tab_opened_key(&opened_key, cx);
            self.store.focused_interaction_id = focus_interaction_id.clone();
            if !should_reveal_jump {
                self.store.set_active_search_jump(None);
            }
            self.reset_transcript_for_thread_switch(focus_interaction_id.as_deref(), window, cx);
            if should_reveal_jump {
                let _ = self.reveal_active_search_jump_target(cx);
            }
            self.ensure_question_inputs_for_active_thread(window, cx);
            self.sync_composer_from_store_draft(window, cx);
        }
        cx.notify();
    }

    pub fn close_remote_thread_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_remote_stream_batch();
        self.flush_pending_draft_save();
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        let closed_remote = self.store.close_active_remote_thread();
        let closed_draft = self.store.clear_remote_new_thread_draft();
        if closed_remote || closed_draft {
            self.reset_transcript_for_thread_switch(None, window, cx);
            self.sync_composer_from_store_draft(window, cx);
        }
        cx.notify();
    }

    /// Enters remote new-thread draft mode for `(host_id, shared_workspace_id)` without touching
    /// local workspace selection or local default preferences (`WO-119C-1`).
    pub fn start_remote_new_thread(
        &mut self,
        host_id: String,
        shared_workspace_id: String,
        workspace_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cold_start_ignition.interrupt();
        self.composer_menu = None;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_quick_menu = None;
        self.workspace_context_menu = None;
        self.thread_context_menu = None;
        self.clear_remote_stream_batch();
        self.flush_pending_draft_save();
        self.pending_history_anchor = None;
        self.pending_newer_history_thread = None;
        self.pending_remote_focus_interaction = None;
        if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        self.store.start_remote_new_thread_draft(
            host_id.clone(),
            shared_workspace_id.clone(),
            workspace_name,
        );
        self.question_inputs.clear();
        self.question_textareas.clear();
        self.reset_transcript_for_thread_switch(None, window, cx);
        self.layout
            .close_drawer_if_narrow(f32::from(window.viewport_size().width));
        self.sync_composer_from_store_draft(window, cx);
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::LoadRemoteCapabilities {
                host_id,
                shared_workspace_id: Some(shared_workspace_id),
            });
        }
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.focus(window, cx));
        cx.notify();
    }

    pub fn open_peer_manager_modal(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.peer_manager_open = false;
        self.peer_countdown_task = None;
        let _ = self.peer_modal_feedback.take();
        self.open_settings(Some(crate::settings::SettingsSection::Peers), cx);
    }

    pub fn close_peer_manager_modal(&mut self, cx: &mut Context<Self>) {
        let _ = self.peer_modal_feedback.take();
        if self.peer_manager_open {
            self.peer_manager_open = false;
            self.peer_countdown_task = None;
            cx.notify();
        }
    }

    pub(super) fn ensure_peer_countdown_task(&mut self, cx: &mut Context<Self>) {
        if !self.peer_manager_open || self.issued_pairing_code.is_none() {
            self.peer_countdown_task = None;
            return;
        }
        if self.peer_countdown_task.is_some() {
            return;
        }
        self.peer_countdown_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        if !this.peer_manager_open {
                            this.peer_countdown_task = None;
                            return false;
                        }
                        let active = this
                            .issued_pairing_code
                            .as_ref()
                            .is_some_and(|c| unix_epoch_ms() < c.payload.expires_at_ms);
                        cx.notify();
                        if !active {
                            this.peer_countdown_task = None;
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

    pub fn generate_pairing_code(&mut self, cx: &mut Context<Self>) {
        let display_name = crate::local_host_label();
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::GeneratePairingCode {
                display_name,
                endpoints: Vec::new(),
                relay_url: self.store.peer_relay_url.clone(),
                ttl_ms: None,
            });
        } else {
            self.peer_modal_feedback = Some(PeerModalFeedback::Error(
                "回放模式未连接本地核心运行时，无法签发配对码".into(),
            ));
        }
        cx.notify();
    }

    pub fn save_peer_relay_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.relay_url_input.read(cx).value().trim().to_string();
        let relay_url = (!raw.is_empty()).then_some(raw);
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SetPeerRelayUrl { relay_url });
        } else {
            self.store.set_peer_relay_url(relay_url.clone());
            self.peer_modal_feedback = Some(PeerModalFeedback::Success(match relay_url {
                Some(url) => format!("回放模式已更新 Relay 地址：{url}"),
                None => "回放模式已清空 Relay 地址".to_string(),
            }));
            let _ = window;
        }
        cx.notify();
    }

    pub fn submit_pairing_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let code = self.pairing_code_input.read(cx).value().trim().to_string();
        if code.is_empty() {
            return;
        }
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ConsumePairingCode { code });
        } else {
            self.peer_modal_feedback = Some(PeerModalFeedback::Error(
                "回放模式未连接本地核心运行时，无法写入配对记录".into(),
            ));
            let _ = window;
        }
        cx.notify();
    }

    pub fn set_paired_peer_revoked(
        &mut self,
        host_id: String,
        revoked: bool,
        cx: &mut Context<Self>,
    ) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SetPairedPeerRevoked { host_id, revoked });
        } else if let Some(peer) = self
            .store
            .paired_peers
            .iter_mut()
            .find(|p| p.host_id == host_id)
        {
            peer.revoked = revoked;
            let updated = self.store.paired_peers.clone();
            self.store.set_paired_peers(updated);
        }
        cx.notify();
    }

    pub fn remove_paired_peer(&mut self, host_id: String, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::RemovePairedPeer { host_id });
        } else {
            self.peer_host_groups.remove_remote_host(&host_id);
            let collapse_prefix =
                format!("{}{host_id}:", crate::sidebar::REMOTE_COLLAPSE_KEY_PREFIX);
            self.collapsed_parent_threads
                .retain(|k| !k.starts_with(&collapse_prefix));
            let remaining = self
                .store
                .paired_peers
                .iter()
                .filter(|p| p.host_id != host_id)
                .cloned()
                .collect();
            self.store.apply_paired_peer_removed(&host_id, remaining);
            self.reconcile_sidebar_host_filter();
        }
        cx.notify();
    }

    /// Safely exits any active remote thread view and evicts cached remote state on the main
    /// window when the secondary Settings window unpairs `peer_id` (`V4-24`).
    pub fn on_peer_unpaired_cleanup(
        &mut self,
        peer_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_viewing = self
            .store
            .active_remote_thread
            .as_ref()
            .is_some_and(|v| v.host_id == peer_id)
            || self
                .store
                .remote_new_thread_draft
                .as_ref()
                .is_some_and(|d| d.host_id == peer_id);
        self.remote_sync.mark_finished(peer_id);
        self.right_files.clear_remote_for_host(peer_id);
        self.peer_host_groups.remove_remote_host(peer_id);
        let collapse_prefix =
            format!("{}{peer_id}:", crate::sidebar::REMOTE_COLLAPSE_KEY_PREFIX);
        self.collapsed_parent_threads
            .retain(|k| !k.starts_with(&collapse_prefix));
        let remaining = self
            .store
            .paired_peers
            .iter()
            .filter(|p| p.host_id != peer_id)
            .cloned()
            .collect();
        self.store.apply_paired_peer_removed(peer_id, remaining);
        self.reconcile_sidebar_host_filter();
        if was_viewing {
            self.reset_transcript_for_thread_switch(None, window, cx);
            self.sync_composer_from_store_draft(window, cx);
        }
        cx.notify();
    }

    pub fn set_shared_workspace_enabled(
        &mut self,
        project_id: String,
        shared_workspace_id: Option<String>,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SetSharedWorkspaceEnabled {
                project_id,
                shared_workspace_id,
                enabled,
            });
        } else {
            let now = unix_epoch_ms();
            let sw_id = shared_workspace_id.unwrap_or_else(|| format!("sws-{project_id}"));
            if let Some(existing) = self
                .store
                .shared_workspaces
                .iter_mut()
                .find(|w| w.project_id == project_id)
            {
                existing.enabled = enabled;
                existing.updated_at_ms = now;
            } else {
                self.store
                    .shared_workspaces
                    .push(workbench_core::peer::SharedWorkspaceRecord {
                        shared_workspace_id: sw_id,
                        project_id,
                        enabled,
                        updated_at_ms: now,
                    });
            }
        }
        cx.notify();
    }
}

#[allow(dead_code)]
fn _legacy_peer_modal_reexport_anchor(
    theme: &crate::theme::GpuiTheme,
    props: crate::sidebar::PeerManagerModalProps<'_>,
    window: &gpui::Window,
    cx: &mut Context<WorkbenchShell>,
) {
    let _ = crate::sidebar::render_peer_manager_modal(theme, props, window, cx);
}

pub(super) fn extract_remote_error_host_id(operation: &str) -> Option<String> {
    crate::settings::state::extract_remote_error_host_id(operation)
}
