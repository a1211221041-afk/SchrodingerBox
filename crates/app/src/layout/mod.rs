//! Three-column adaptive workbench shell hosting sidebar, center thread sheet
//! (virtualized transcript + reading anchor + selection/copy), interactive right-panel
//! left-edge resizer, floating composer with IME guard & model/thinking pickers,
//! real Windows process memory telemetry, and M0 60 token/s streaming benchmark runner.

mod automation;
mod compose;
mod events;
#[cfg(test)]
mod tests;
mod transcript;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use compose::SubmitGuardState;
#[cfg(test)]
use compose::{PendingSubmitKind, SUBMIT_GUARD_TIMEOUT};
use gpui::{
    AppContext as _, ClipboardItem, Context, CursorStyle, DragMoveEvent, Entity, Focusable as _,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, PathPromptOptions, Pixels, Point, Render, Styled, Subscription,
    Task, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use workbench_core::command::{
    CoreHandle, DEFAULT_EVENT_CHANNEL_CAPACITY, EventSeqGuard, UiCommand,
};
use workbench_core::control::SubscriberFrame;
use workbench_core::layout::{
    LayoutState, OUTER_GAP, RIGHT_PANEL_DEFAULT_WIDTH, RightPanelTab,
};
use workbench_core::lifecycle::{ProcessReclaimReport, ReclaimPhase};
#[cfg(test)]
use workbench_core::model::SubmitOrigin;
use workbench_core::model::{
    ComposerEnterAction, DEFAULT_THREAD_SEARCH_PAGE_SIZE, DEFAULT_TRANSCRIPT_PAGE_SIZE,
    DraftPayload, HarnessKind, InteractionPayload, PeerConnectionStatus, SidebarNavTab,
    ThreadReference, TranscriptItem, TranscriptSelection, WorkbenchStore,
    decide_composer_enter_action,
};
use workbench_core::peer::{IssuedPairingCode, PairedPeerRecord};
use workbench_core::process::{ProcessMemorySample, sample_current_process_memory};
use workbench_core::replay::ReplayBenchStats;
use workbench_core::store::unix_epoch_ms;
use workbench_core::theme::ThemeMode;

use crate::AutomationConfig;
use crate::composer::{ComposerPopupMenu, DraggedThreadRef};
use crate::right_panel::{RightPanelRenderProps, render_right_panel};
use crate::sidebar::{
    PeerHostGroupState, PeerManagerModalProps, PeerModalFeedback, SidebarRenderProps,
    SidebarRowPressTarget, ThreadContextMenuState, ThreadDragThresholdTracker,
    render_peer_manager_modal, render_sidebar, render_thread_context_menu,
};
use crate::theme::{GpuiTheme, apply_theme_mode};
use crate::thread::{ThreadSheetProps, TranscriptController, render_thread_sheet};
use crate::window::LaunchConfig;

const TAB_SLIDE_DURATION: Duration = Duration::from_millis(180);
const MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(5);
const REMOTE_SYNC_POLL_INTERVAL: Duration = Duration::from_millis(2500);
const REMOTE_SYNC_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(15);
const SEARCH_QUERY_DEBOUNCE: Duration = Duration::from_millis(80);

/// Window-activation gated, single-flight remote host sync coordinator (`WO-033`).
#[derive(Debug, Clone, Default)]
struct RemoteHostSyncTracker {
    window_is_active: bool,
    in_flight: BTreeMap<String, Instant>,
}

impl RemoteHostSyncTracker {
    fn new(window_is_active: bool) -> Self {
        Self {
            window_is_active,
            in_flight: BTreeMap::new(),
        }
    }

    /// Updates window activation state. Returns `true` iff the window transitioned from inactive to
    /// active (`!prev && now_active`).
    fn on_window_activation_changed(&mut self, now_active: bool) -> bool {
        let became_active = !self.window_is_active && now_active;
        self.window_is_active = now_active;
        became_active
    }

    fn prune_expired(&mut self, now: Instant, timeout: Duration) {
        self.in_flight
            .retain(|_, started_at| now.saturating_duration_since(*started_at) < timeout);
    }

    fn mark_started(&mut self, host_id: &str, now: Instant) {
        self.in_flight.insert(host_id.to_string(), now);
    }

    fn mark_finished(&mut self, host_id: &str) {
        self.in_flight.remove(host_id);
    }

    /// Collects expanded, non-revoked paired remote hosts that are eligible for a silent refresh
    /// right now. Strictly returns empty when the window is inactive (zero background polling) and
    /// deduplicates per host with timeout-bounded single-flight tracking.
    fn collect_due_hosts(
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

struct TabSlideAnim {
    from: f32,
    to: f32,
    started_at: Instant,
}

struct ActiveReplayBench {
    recording: bool,
    stats: ReplayBenchStats,
    last_render_at: Option<Instant>,
    pending_delta_enqueued_at: Option<Instant>,
    awaiting_paint_for_commit: Option<Instant>,
    peak_private_ws_bytes: Option<u64>,
}

impl ActiveReplayBench {
    fn new(target_tps: u32) -> Self {
        Self {
            recording: false,
            stats: ReplayBenchStats::new(target_tps),
            last_render_at: None,
            pending_delta_enqueued_at: None,
            awaiting_paint_for_commit: None,
            peak_private_ws_bytes: None,
        }
    }

    fn update_peak_memory(&mut self, sample: &ProcessMemorySample) {
        self.peak_private_ws_bytes = Some(
            self.peak_private_ws_bytes
                .map_or(sample.private_working_set_bytes, |prev| {
                    prev.max(sample.private_working_set_bytes)
                }),
        );
    }
}

pub struct WorkbenchShell {
    theme_mode: ThemeMode,
    layout: LayoutState,
    store: WorkbenchStore,
    transcript: TranscriptController,
    core_handle: Option<Arc<CoreHandle>>,
    lifecycle_mode_explicit: bool,
    event_seq_guard: EventSeqGuard,
    _core_event_task: Option<Task<()>>,
    draft_save_task: Option<Task<()>>,
    pending_draft_flush: Option<DraftPayload>,
    search_debounce_task: Option<Task<()>>,
    pending_history_anchor: Option<(String, Option<(String, f32)>)>,
    last_core_error: Option<String>,
    initial_state_loaded: bool,
    reclaim_reports_seen: u64,
    memory_reports_seen: u64,
    search_input: Entity<InputState>,
    workspace_path_input: Entity<InputState>,
    pairing_code_input: Entity<InputState>,
    relay_url_input: Entity<InputState>,
    composer_textarea: Entity<TextareaState>,
    composer_menu: Option<ComposerPopupMenu>,
    collapsed_parent_threads: BTreeSet<String>,
    peer_host_groups: PeerHostGroupState,
    remote_sync: RemoteHostSyncTracker,
    _remote_sync_poll_task: Option<Task<()>>,
    submit_guard: SubmitGuardState,
    submit_guard_timeout_task: Option<Task<()>>,
    peer_manager_open: bool,
    issued_pairing_code: Option<IssuedPairingCode>,
    peer_modal_feedback: Option<PeerModalFeedback>,
    peer_countdown_task: Option<Task<()>>,
    thread_context_menu: Option<ThreadContextMenuState>,
    drag_tracker: ThreadDragThresholdTracker,
    question_inputs: BTreeMap<String, Entity<InputState>>,
    question_textareas: BTreeMap<String, Entity<TextareaState>>,
    collapsed_diff_files: BTreeSet<String>,
    last_right_panel_visible: bool,
    resizing_right: bool,
    tab_anim: Option<TabSlideAnim>,
    folder_picker_task: Option<Task<()>>,
    replay_stream_task: Option<Task<()>>,
    _memory_poll_task: Option<Task<()>>,
    bench_state: Option<ActiveReplayBench>,
    _subscriptions: Vec<Subscription>,
}

impl WorkbenchShell {
    pub fn new(
        config: &LaunchConfig,
        automation: &AutomationConfig,
        shared_core_handle: Option<Arc<CoreHandle>>,
        initial_active_thread_id: Option<String>,
        initial_background_host_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut layout = LayoutState::new(config.chrome_mode);
        layout.sidebar_open = !config.sidebar_collapsed;
        layout.right_panel_override = config
            .right_panel_override
            .or_else(|| automation.scenario.default_right_panel_override());
        layout.right_panel_tab = config.initial_tab;

        let resolved_db_path = automation.resolved_db_path();
        let (mut store, core_handle) = if let Some(handle) = shared_core_handle {
            let mut st = WorkbenchStore::empty_for_persistence();
            st.set_background_host_mode(initial_background_host_mode);
            let _ = handle.try_send(UiCommand::LoadInitialState {
                thread_page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
            });
            if let Some(tid) = initial_active_thread_id {
                st.active_thread_id = Some(tid.clone());
                let _ = handle.try_send(UiCommand::SelectThread {
                    thread_id: tid,
                    tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                });
            }
            let _ = handle.try_send(UiCommand::SampleMemoryTelemetry);
            (st, Some(handle))
        } else {
            let mut st = automation.scenario.build_store();
            st.set_background_host_mode(initial_background_host_mode);
            (st, None)
        };
        // Sample real Windows Private Working Set on startup (zero subprocesses).
        if let Ok(sample) = sample_current_process_memory() {
            store
                .memory_readings
                .update_app_private_ws_kib(sample.private_working_set_kib());
        }

        let initial_thread_id = store.active_thread_id.clone();
        let initial_count = store.active_thread().map_or(0, |t| t.transcript.len());
        let mut transcript =
            TranscriptController::new(initial_thread_id, initial_count, cx.weak_entity(), cx);
        if let (Some(thread), Some(target_id)) = (
            store.active_thread(),
            store.focused_interaction_id.as_deref(),
        ) {
            transcript.focus_interaction_in_active_thread(thread, target_id);
        }

        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("按标题搜索会话…")
                .clean_on_escape()
        });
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
            InputState::new(window, cx)
                .placeholder("wss://relay.example.com（出站 443，留空关闭）")
                .clean_on_escape()
        });
        let composer_textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("输入任务或指令…")
                .auto_grow(2, 6)
                .submit_on_enter(true)
        });

        let mut subscriptions = vec![
            cx.observe_window_activation(window, |this, window, cx| {
                this.on_window_activation_changed(window.is_window_active(), cx);
            }),
            cx.subscribe_in(&search_input, window, |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = state.read(cx).value().to_string();
                    this.on_search_query_changed(query, cx);
                }
            }),
            cx.subscribe_in(
                &workspace_path_input,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.submit_local_workspace(window, cx);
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
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.save_peer_relay_url(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &composer_textarea,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let text = state.read(cx).value().to_string();
                        this.on_composer_draft_changed(text, cx);
                    }
                    InputEvent::PressEnter { shift, .. } => {
                        let snapshot = state.read(cx);
                        let action = decide_composer_enter_action(
                            snapshot.is_composing(),
                            *shift,
                            !snapshot.value().trim().is_empty(),
                        );
                        if action == ComposerEnterAction::Submit {
                            this.submit_composer(window, cx);
                        }
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
                },
            ),
        ];

        // Provision real InputState / TextareaState entities for any pending structured question cards.
        let mut question_inputs = BTreeMap::new();
        let mut question_textareas = BTreeMap::new();
        for thread in &store.threads {
            for item in &thread.transcript {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.is_pending()
                    && let InteractionPayload::Question(detail) = &card.payload
                    && detail.allow_free_text
                {
                    let placeholder = detail
                        .free_text_placeholder
                        .clone()
                        .unwrap_or_else(|| "输入补充说明（可选）…".into());
                    let initial_text = detail.draft_free_text.clone();
                    let thread_id = thread.id.clone();
                    let interaction_id = card.id.clone();
                    if detail.multiline {
                        let textarea_entity = cx.new(|cx| {
                            let mut state = TextareaState::new(window, cx)
                                .placeholder(placeholder)
                                .auto_grow(3, 8)
                                .submit_on_enter(false);
                            if !initial_text.is_empty() {
                                state.set_value(initial_text, window, cx);
                            }
                            state
                        });
                        subscriptions.push(cx.subscribe_in(
                            &textarea_entity,
                            window,
                            move |this, state, event: &InputEvent, _, cx| {
                                if matches!(event, InputEvent::Change) {
                                    let text = state.read(cx).value().to_string();
                                    this.store.set_question_free_text(
                                        &thread_id,
                                        &interaction_id,
                                        text,
                                    );
                                    cx.notify();
                                }
                            },
                        ));
                        question_textareas.insert(card.id.clone(), textarea_entity);
                    } else {
                        let input_entity = cx.new(|cx| {
                            let mut state = InputState::new(window, cx)
                                .placeholder(placeholder)
                                .clean_on_escape();
                            if !initial_text.is_empty() {
                                state.set_value(initial_text, window, cx);
                            }
                            state
                        });
                        subscriptions.push(cx.subscribe_in(
                            &input_entity,
                            window,
                            move |this, state, event: &InputEvent, _, cx| match event {
                                InputEvent::Change => {
                                    let text = state.read(cx).value().to_string();
                                    this.store.set_question_free_text(
                                        &thread_id,
                                        &interaction_id,
                                        text,
                                    );
                                    cx.notify();
                                }
                                InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                                    this.submit_question(
                                        thread_id.clone(),
                                        interaction_id.clone(),
                                        cx,
                                    );
                                }
                                _ => {}
                            },
                        ));
                        question_inputs.insert(card.id.clone(), input_entity);
                    }
                }
            }
        }

        let is_one_shot_automation = automation.sample_memory_out.is_some()
            || automation.replay_bench_out.is_some()
            || automation.stress_m1_out.is_some();

        let memory_poll_task = if is_one_shot_automation {
            None
        } else {
            Some(cx.spawn(async move |weak, cx| {
                loop {
                    cx.background_executor().timer(MEMORY_POLL_INTERVAL).await;
                    let alive = weak.update(cx, |this, cx| {
                        this.refresh_memory_sample_if_changed(cx);
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }))
        };

        let remote_sync_poll_task = if core_handle.is_none() || is_one_shot_automation {
            None
        } else {
            Some(cx.spawn(async move |weak, cx| {
                loop {
                    cx.background_executor()
                        .timer(REMOTE_SYNC_POLL_INTERVAL)
                        .await;
                    let alive = weak.update(cx, |this, _| {
                        this.poll_expanded_remote_hosts_if_active();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }))
        };
        let initial_window_active = window.is_window_active();

        // Event-driven async bridge consuming an explicit CoreRuntime subscription with zero
        // idle polling and automatic snapshot resynchronization upon `Lagged` backpressure.
        let core_event_task = core_handle.as_ref().map(|handle| {
            let rx = handle.subscribe_events(DEFAULT_EVENT_CHANNEL_CAPACITY);
            cx.spawn_in(window, async move |weak, cx| {
                while let Some(first) = rx.recv_async().await {
                    let mut frames = Vec::with_capacity(8);
                    frames.push(first);
                    frames.extend(rx.drain_ready());

                    let mut batch = Vec::with_capacity(frames.len());
                    let mut needs_resync = false;
                    for frame in frames {
                        match frame {
                            SubscriberFrame::Event(ev) => batch.push(ev),
                            SubscriberFrame::Lagged { .. } => {
                                needs_resync = true;
                            }
                        }
                    }
                    if needs_resync {
                        rx.ack_resync();
                    }

                    let alive = weak.update_in(cx, |this, window, cx| {
                        if !batch.is_empty() {
                            this.apply_sequenced_event_batch(batch, window, cx);
                        }
                        if needs_resync && let Some(ref handle) = this.core_handle {
                            let _ = handle.try_send(UiCommand::LoadInitialState {
                                thread_page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
                            });
                            // R-018: also resynchronize the currently open thread's transcript stream.
                            if let Some(active_tid) = this.store.active_thread_id.clone() {
                                let _ = handle.try_send(UiCommand::SelectThread {
                                    thread_id: active_tid,
                                    tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                                });
                            }
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            })
        });

        let last_right_panel_visible = layout.right_panel_override.unwrap_or(true);
        let mut shell = Self {
            theme_mode: config.theme,
            layout,
            store,
            transcript,
            core_handle,
            lifecycle_mode_explicit: config.lifecycle_mode_explicit,
            event_seq_guard: EventSeqGuard::new(),
            _core_event_task: core_event_task,
            draft_save_task: None,
            pending_draft_flush: None,
            search_debounce_task: None,
            pending_history_anchor: None,
            last_core_error: None,
            initial_state_loaded: false,
            reclaim_reports_seen: 0,
            memory_reports_seen: 0,
            search_input,
            workspace_path_input,
            pairing_code_input,
            relay_url_input,
            composer_textarea,
            composer_menu: None,
            collapsed_parent_threads: BTreeSet::new(),
            peer_host_groups: PeerHostGroupState::new(),
            remote_sync: RemoteHostSyncTracker::new(initial_window_active),
            _remote_sync_poll_task: remote_sync_poll_task,
            submit_guard: SubmitGuardState::default(),
            submit_guard_timeout_task: None,
            peer_manager_open: false,
            issued_pairing_code: None,
            peer_modal_feedback: None,
            peer_countdown_task: None,
            thread_context_menu: None,
            drag_tracker: ThreadDragThresholdTracker::default(),
            question_inputs,
            question_textareas,
            collapsed_diff_files: BTreeSet::new(),
            last_right_panel_visible,
            resizing_right: false,
            tab_anim: None,
            folder_picker_task: None,
            replay_stream_task: None,
            _memory_poll_task: memory_poll_task,
            bench_state: None,
            _subscriptions: subscriptions,
        };

        if let Some(out_path) = automation.stress_m1_out.clone() {
            let db_path = resolved_db_path.unwrap_or_default();
            shell.spawn_automated_m1_stress(
                db_path,
                automation.stress_generate,
                automation.settle_secs,
                out_path,
                window,
                cx,
            );
        } else if let Some(out_path) = automation.replay_bench_out.clone() {
            shell.spawn_automated_replay_bench(
                automation.scenario,
                automation.bench_tokens,
                automation.bench_tokens_per_sec,
                automation.settle_ms,
                out_path,
                cx,
            );
        } else if let Some(out_path) = automation.sample_memory_out.clone() {
            shell.spawn_automated_memory_sample(
                automation.scenario,
                automation.settle_ms,
                out_path,
                cx,
            );
        } else if automation.replay_stream {
            shell.spawn_interactive_replay_stream(
                automation.bench_tokens_per_sec,
                automation.bench_tokens,
                cx,
            );
        }

        shell
    }

    pub fn store(&self) -> &WorkbenchStore {
        &self.store
    }

    pub fn transcript_selection(&self) -> Option<&TranscriptSelection> {
        self.transcript.selection.as_ref()
    }

    pub fn copied_feedback_key(&self) -> Option<&str> {
        self.transcript.copied_feedback_key()
    }

    pub fn question_input_for(&self, interaction_id: &str) -> Option<Entity<InputState>> {
        self.question_inputs.get(interaction_id).cloned()
    }

    pub fn question_textarea_for(&self, interaction_id: &str) -> Option<Entity<TextareaState>> {
        self.question_textareas.get(interaction_id).cloned()
    }

    fn dispatch_core_command(&mut self, cmd: UiCommand) {
        let _ = self.try_dispatch_core_command(cmd);
    }

    fn try_dispatch_core_command(&mut self, cmd: UiCommand) -> Result<(), String> {
        let Some(ref core) = self.core_handle else {
            return Ok(());
        };
        if let Err(err) = core.try_send(cmd) {
            let msg = err.to_string();
            self.last_core_error = Some(msg.clone());
            Err(msg)
        } else {
            Ok(())
        }
    }

    fn on_window_activation_changed(&mut self, now_active: bool, cx: &mut Context<Self>) {
        let became_active = self.remote_sync.on_window_activation_changed(now_active);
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

    fn poll_expanded_remote_hosts_if_active(&mut self) {
        if self.core_handle.is_none() {
            return;
        }
        self.sync_expanded_remote_hosts_silent();
    }

    fn sync_expanded_remote_hosts_silent(&mut self) {
        let expanded_hosts = self.peer_host_groups.expanded_remote_host_ids();
        if expanded_hosts.is_empty() {
            return;
        }
        let due_hosts = self.remote_sync.collect_due_hosts(
            &expanded_hosts,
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

    /// Expands or collapses delegated child rows beneath `parent_thread_id` (`M4-07`).
    pub fn toggle_parent_thread_collapsed(
        &mut self,
        parent_thread_id: String,
        cx: &mut Context<Self>,
    ) {
        if !self.collapsed_parent_threads.remove(&parent_thread_id) {
            self.collapsed_parent_threads.insert(parent_thread_id);
        }
        cx.notify();
    }

    /// Opens the lightweight sidebar right-click context menu for `reference` (`M4-07`).
    pub fn open_thread_context_menu(
        &mut self,
        reference: ThreadReference,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.thread_context_menu = Some(ThreadContextMenuState {
            reference,
            x: f32::from(position.x),
            y: f32::from(position.y),
        });
        cx.notify();
    }

    pub fn dismiss_thread_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.thread_context_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn begin_sidebar_row_press(
        &mut self,
        thread_id: String,
        focus_interaction_id: Option<String>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self.thread_context_menu.take().is_some() {
            cx.notify();
        }
        self.drag_tracker.begin_press(
            thread_id,
            focus_interaction_id,
            f32::from(position.x),
            f32::from(position.y),
        );
    }

    pub fn begin_remote_sidebar_row_press(
        &mut self,
        host_id: String,
        thread_id: String,
        shared_workspace_id: String,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self.thread_context_menu.take().is_some() {
            cx.notify();
        }
        self.drag_tracker.begin_remote_press(
            host_id,
            thread_id,
            shared_workspace_id,
            f32::from(position.x),
            f32::from(position.y),
        );
    }

    pub fn mark_sidebar_drag_started(&mut self) {
        self.drag_tracker.mark_gpui_drag_started();
    }

    pub fn should_suppress_sidebar_row_click(&self, thread_id: &str) -> bool {
        self.drag_tracker.should_suppress_click(thread_id)
    }

    pub fn should_suppress_remote_sidebar_row_click(&self, host_id: &str, thread_id: &str) -> bool {
        self.drag_tracker
            .should_suppress_remote_click(host_id, thread_id)
    }

    fn on_search_query_changed(&mut self, query: String, cx: &mut Context<Self>) {
        self.store.set_search_query(query.clone());
        if self.core_handle.is_some() {
            let inbox_only = self.store.filter.inbox_only;
            let expanded_hosts = self.peer_host_groups.expanded_remote_host_ids();
            self.search_debounce_task = Some(cx.spawn(async move |weak, cx| {
                cx.background_executor().timer(SEARCH_QUERY_DEBOUNCE).await;
                let _ = weak.update(cx, |this, _| {
                    this.dispatch_core_command(UiCommand::SearchThreads {
                        query: query.clone(),
                        inbox_only,
                        page: 0,
                        page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
                    });
                    // Only re-query remote hosts that the user has explicitly expanded (never collapsed ones).
                    let trimmed = query.trim();
                    let remote_search = (!trimmed.is_empty()).then(|| trimmed.to_string());
                    for host_id in expanded_hosts {
                        let is_revoked = this
                            .store
                            .paired_peers
                            .iter()
                            .find(|p| p.host_id == host_id)
                            .is_none_or(|p| p.revoked);
                        if !is_revoked {
                            this.store.mark_remote_host_loading(&host_id);
                            this.remote_sync.mark_started(&host_id, Instant::now());
                            if this
                                .try_dispatch_core_command(UiCommand::LoadRemoteHostThreads {
                                    host_id: host_id.clone(),
                                    shared_workspace_id: None,
                                    search: remote_search.clone(),
                                    cursor: None,
                                    limit: 20,
                                })
                                .is_err()
                            {
                                this.remote_sync.mark_finished(&host_id);
                            }
                        }
                    }
                });
            }));
        }
        cx.notify();
    }

    fn dispatch_search_now(&mut self, page: usize) {
        self.search_debounce_task = None;
        if self.core_handle.is_some() {
            let query = self.store.filter.search_query.clone();
            let inbox_only = self.store.filter.inbox_only;
            self.dispatch_core_command(UiCommand::SearchThreads {
                query,
                inbox_only,
                page,
                page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
            });
        }
    }

    pub fn load_more_search_results(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() && self.store.search_has_more {
            let next_page = self.store.search_page.saturating_add(1);
            self.dispatch_search_now(next_page);
            cx.notify();
        }
    }

    pub fn open_projects_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.layout.sidebar_open = true;
        self.store.set_nav_tab(SidebarNavTab::Projects);
        self.layout.set_sidebar_nav(SidebarNavTab::Projects);
        self.workspace_path_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn is_viewing_changes_tab(&self, viewport_width: Option<f32>) -> bool {
        let right_visible = match viewport_width {
            Some(vw) => self.layout.metrics(vw, 900.0).right_panel_visible,
            None => self.last_right_panel_visible,
        };
        right_visible && self.layout.right_panel_tab == RightPanelTab::Changes
    }

    fn clear_active_unread_changes_if_viewing(&mut self, viewport_width: Option<f32>) {
        if !self.is_viewing_changes_tab(viewport_width) {
            return;
        }
        let Some(tid) = self.store.active_thread_id.clone() else {
            return;
        };
        if self.store.mark_thread_changes_read(&tid) {
            self.dispatch_core_command(UiCommand::MarkChangesRead { thread_id: tid });
        }
    }

    /// Toggles optional close-to-tray background host mode (`M5-04`/`M5-05`), persisting to SQLite
    /// when backed by `CoreRuntime`.
    pub fn toggle_background_host_mode(&mut self, cx: &mut Context<Self>) {
        self.lifecycle_mode_explicit = false;
        let next = !self.store.background_host_mode;
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SetBackgroundHostMode { enabled: next });
            cx.notify();
        } else {
            self.apply_background_host_mode_local(next, cx);
        }
    }

    /// Applies a local (demo-mode) `background_host_mode` change directly to store + `AppHostState`.
    pub fn apply_background_host_mode_local(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.lifecycle_mode_explicit = false;
        crate::clear_cli_lifecycle_override(cx);
        self.store.set_background_host_mode(enabled);
        crate::sync_app_background_host_mode(cx, enabled);
        cx.notify();
    }

    /// Explicit full exit trigger (withdraws tray icon, shuts down `CoreRuntime`, quits app).
    pub fn request_explicit_quit(&mut self, cx: &mut Context<Self>) {
        crate::request_explicit_app_exit(cx);
    }

    pub fn refresh_memory_sample(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SampleMemoryTelemetry);
            return;
        }
        if let Ok(sample) = sample_current_process_memory() {
            self.store
                .memory_readings
                .update_app_private_ws_kib(sample.private_working_set_kib());
            cx.notify();
        }
    }

    fn refresh_memory_sample_if_changed(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SampleMemoryTelemetry);
            return;
        }
        if let Ok(sample) = sample_current_process_memory() {
            let kib = sample.private_working_set_kib();
            if self.store.memory_readings.app_private_ws_kib != Some(kib) {
                self.store.memory_readings.update_app_private_ws_kib(kib);
                cx.notify();
            }
        }
    }

    pub fn refresh_active_harness_models(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::RefreshModels { harness });
            cx.notify();
        }
    }

    pub fn select_new_thread_harness(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        self.composer_menu = None;
        self.store.set_new_thread_harness(harness);
        cx.notify();
    }

    pub fn reclaim_idle_process(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ReclaimIdleProcess { harness });
            cx.notify();
            return;
        }
        let prev = self.store.process_reclaim_for(harness);
        self.store
            .apply_process_reclaim_updated(ProcessReclaimReport {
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
            });
        cx.notify();
    }

    pub fn reclaim_idle_codex_process(&mut self, cx: &mut Context<Self>) {
        self.reclaim_idle_process(HarnessKind::Codex, cx);
    }

    pub fn check_disconnect_recovery(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CheckDisconnectRecovery { thread_id });
            cx.notify();
        }
    }

    pub fn confirm_disconnect_retry(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ConfirmDisconnectRetry { thread_id });
            cx.notify();
        }
    }

    pub fn dismiss_disconnect_retry(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::DismissDisconnectRetry { thread_id });
        } else {
            self.store.clear_disconnect_banner(&thread_id);
        }
        cx.notify();
    }

    pub fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.theme_mode = self.theme_mode.toggle();
        apply_theme_mode(self.theme_mode, cx);
        window.refresh();
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.layout.toggle_sidebar();
        cx.notify();
    }

    pub fn toggle_right_panel(&mut self, window: &Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout.toggle_right_panel(vw);
        self.last_right_panel_visible = self.layout.metrics(vw, 900.0).right_panel_visible;
        self.clear_active_unread_changes_if_viewing(Some(vw));
        cx.notify();
    }

    pub fn close_right_panel(&mut self, cx: &mut Context<Self>) {
        self.layout.close_right_panel();
        self.last_right_panel_visible = false;
        cx.notify();
    }

    pub fn reset_right_panel_width(&mut self, window: &Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout
            .set_right_panel_width(RIGHT_PANEL_DEFAULT_WIDTH, vw);
        cx.notify();
    }

    pub fn set_sidebar_nav(&mut self, nav: SidebarNavTab, cx: &mut Context<Self>) {
        if self.store.nav_tab != nav {
            self.store.set_nav_tab(nav);
            self.layout.set_sidebar_nav(nav);
            cx.notify();
        }
    }

    pub fn toggle_inbox_filter(&mut self, cx: &mut Context<Self>) {
        self.store.toggle_inbox_filter();
        self.layout.set_sidebar_nav(self.store.nav_tab);
        self.dispatch_search_now(0);
        cx.notify();
    }

    pub fn clear_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.set_search_query("");
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.dispatch_search_now(0);
        cx.notify();
    }

    pub fn clear_sidebar_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.clear_filters();
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.dispatch_search_now(0);
        cx.notify();
    }

    pub fn start_new_thread(
        &mut self,
        workspace_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.flush_pending_draft_save();
        if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        self.store.start_new_thread(workspace_id.as_deref());
        crate::remember_active_thread_id(cx, None);
        self.question_inputs.clear();
        self.question_textareas.clear();
        self.transcript.reset_for_thread(None, None);
        self.layout.set_sidebar_nav(self.store.nav_tab);
        self.sync_composer_from_store_draft(window, cx);
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.focus(window, cx));
        cx.notify();
    }

    pub fn start_new_thread_with_harness(
        &mut self,
        workspace_id: Option<String>,
        harness: HarnessKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.flush_pending_draft_save();
        if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        self.store
            .start_new_thread_with_harness(workspace_id.as_deref(), harness);
        crate::remember_active_thread_id(cx, None);
        self.question_inputs.clear();
        self.question_textareas.clear();
        self.transcript.reset_for_thread(None, None);
        self.layout.set_sidebar_nav(self.store.nav_tab);
        self.sync_composer_from_store_draft(window, cx);
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.focus(window, cx));
        cx.notify();
    }

    pub fn select_thread(
        &mut self,
        thread_id: String,
        focus_interaction_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.flush_pending_draft_save();
        let was_remote = self.store.active_remote_thread.is_some();
        if was_remote && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        let prev_thread_id = self.store.active_thread_id.clone();
        if self
            .store
            .select_thread(&thread_id, focus_interaction_id.as_deref())
        {
            let same_thread = !was_remote && prev_thread_id.as_deref() == Some(thread_id.as_str());
            if same_thread {
                if let (Some(thread), Some(target_id)) = (
                    self.store.active_thread(),
                    self.store.focused_interaction_id.as_deref(),
                ) {
                    self.transcript
                        .focus_interaction_in_active_thread(thread, target_id);
                }
            } else {
                self.pending_history_anchor = None;
                self.question_inputs.clear();
                self.question_textareas.clear();
                self.transcript.reset_for_thread(
                    self.store.active_thread(),
                    self.store.focused_interaction_id.as_deref(),
                );
                if self.core_handle.is_some() {
                    if !WorkbenchStore::is_optimistic_thread_id(&thread_id) {
                        self.dispatch_core_command(UiCommand::SelectThread {
                            thread_id,
                            tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                        });
                    }
                } else {
                    self.ensure_question_inputs_for_active_thread(window, cx);
                    self.clear_active_unread_changes_if_viewing(Some(f32::from(
                        window.viewport_size().width,
                    )));
                }
            }
            self.sync_composer_from_store_draft(window, cx);
            crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
            cx.notify();
        }
    }

    // -------------------------------------------------------------------------
    // M6-06: Multi-host sidebar grouping, pairing modal & remote thread views
    // -------------------------------------------------------------------------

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
        if self
            .store
            .active_remote_thread
            .as_ref()
            .is_some_and(|v| v.host_id == host_id && v.summary.thread_id == thread_id)
        {
            return;
        }
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.flush_pending_draft_save();
        self.pending_history_anchor = None;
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
                payload_blobs: Vec::new(),
            };
            self.store
                .apply_remote_thread_opened(host_id, summary, empty_page, 1);
            self.transcript
                .reset_for_thread(self.store.active_display_thread(), None);
            self.sync_composer_from_store_draft(window, cx);
        }
        cx.notify();
    }

    pub fn close_remote_thread_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_pending_draft_save();
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        if self.store.close_active_remote_thread() {
            self.transcript
                .reset_for_thread(self.store.active_display_thread(), None);
            self.sync_composer_from_store_draft(window, cx);
        }
        cx.notify();
    }

    pub fn open_peer_manager_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.peer_manager_open = true;
        if self.core_handle.is_some() {
            if self.store.local_host_identity.is_none() {
                self.dispatch_core_command(UiCommand::GetLocalHostIdentity);
            }
            self.dispatch_core_command(UiCommand::ListPairedPeers {
                include_revoked: true,
            });
            self.dispatch_core_command(UiCommand::ListSharedWorkspaces {
                only_enabled: false,
            });
        }
        self.ensure_peer_countdown_task(cx);
        let _ = window;
        cx.notify();
    }

    pub fn close_peer_manager_modal(&mut self, cx: &mut Context<Self>) {
        if self.peer_manager_open {
            self.peer_manager_open = false;
            self.peer_countdown_task = None;
            cx.notify();
        }
    }

    fn ensure_peer_countdown_task(&mut self, cx: &mut Context<Self>) {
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
        let display_name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Windows-Host".to_string());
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
            let remaining = self
                .store
                .paired_peers
                .iter()
                .filter(|p| p.host_id != host_id)
                .cloned()
                .collect();
            self.store.apply_paired_peer_removed(&host_id, remaining);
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

    pub fn select_workspace(&mut self, workspace_id: String, cx: &mut Context<Self>) {
        let workspace_path = self
            .store
            .workspace_by_id(&workspace_id)
            .map(|w| w.path.clone());
        if self.store.select_workspace(&workspace_id) {
            if self.core_handle.is_some()
                && let Some(path) = workspace_path
            {
                // Persist `last_active_at_ms` in SQLite so the switched project stays pinned on top.
                self.dispatch_core_command(UiCommand::OpenWorkspace { path });
            }
            cx.notify();
        }
    }

    pub fn prompt_open_local_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            let _ = weak.update_in(cx, |this, window, cx| {
                this.open_workspace_path(path_str, window, cx);
            });
        }));
    }

    fn open_workspace_path(&mut self, raw: String, window: &mut Window, cx: &mut Context<Self>) {
        if raw.trim().is_empty() {
            return;
        }
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::OpenWorkspace { path: raw });
            self.workspace_path_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
            return;
        }
        if self.store.open_local_workspace(&raw).is_some() {
            self.workspace_path_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
        }
    }

    pub fn submit_local_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.workspace_path_input.read(cx).value().to_string();
        self.open_workspace_path(raw, window, cx);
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
        tab: RightPanelTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let vw = f32::from(window.viewport_size().width);
        if self.layout.right_panel_tab == tab {
            self.clear_active_unread_changes_if_viewing(Some(vw));
            return;
        }
        let current_pos = self.current_tab_slider_position();
        self.layout.set_right_panel_tab(tab);
        self.tab_anim = Some(TabSlideAnim {
            from: current_pos,
            to: tab.index() as f32,
            started_at: Instant::now(),
        });
        self.clear_active_unread_changes_if_viewing(Some(vw));
        cx.notify();
    }

    fn current_tab_slider_position(&self) -> f32 {
        match &self.tab_anim {
            Some(anim) => {
                let t = (anim.started_at.elapsed().as_secs_f32()
                    / TAB_SLIDE_DURATION.as_secs_f32())
                .clamp(0.0, 1.0);
                // Smooth cubic ease-out matching Oryn's 180ms pill transition
                let eased = 1.0 - (1.0 - t).powi(3);
                anim.from + (anim.to - anim.from) * eased
            }
            None => self.layout.right_panel_tab.index() as f32,
        }
    }

    fn on_shell_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mods = &event.keystroke.modifiers;

        if mods.control && !mods.alt && event.keystroke.key.eq_ignore_ascii_case("k") {
            if !self.layout.sidebar_open {
                self.layout.sidebar_open = true;
            }
            self.composer_menu = None;
            self.store.set_nav_tab(SidebarNavTab::Threads);
            self.layout.set_sidebar_nav(SidebarNavTab::Threads);
            self.search_input
                .update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
            return;
        }

        // Ctrl+C copies active transcript segment/code-block selection ONLY when no input has focus.
        if mods.control
            && !mods.alt
            && !mods.shift
            && event.keystroke.key.eq_ignore_ascii_case("c")
            && !self.is_any_text_input_focused(window, cx)
            && let Some(selected) = self
                .store
                .active_display_thread()
                .and_then(|thread| self.transcript.selected_text(thread))
                .map(str::to_string)
        {
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
            cx.stop_propagation();
            return;
        }

        if event.keystroke.key.eq_ignore_ascii_case("escape") {
            if self.peer_manager_open {
                self.close_peer_manager_modal(cx);
                return;
            }
            if self.thread_context_menu.take().is_some() {
                cx.notify();
                return;
            }
            if self.composer_menu.take().is_some() {
                cx.notify();
                return;
            }
            if !self.is_any_text_input_focused(window, cx) && self.transcript.clear_selection() {
                cx.notify();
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
        // Right sheet sits `OUTER_GAP` inside the right window edge.
        // Clamp against `compute_layout`'s effective maximum right width to prevent retreat dead zones.
        let desired_width = vw - OUTER_GAP - pointer_x;
        self.layout.drag_right_panel_width(desired_width, vw);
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
                    self.select_thread(thread_id, focus_interaction_id, window, cx);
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
        if self.transcript.end_selection() {
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }
}

impl Render for WorkbenchShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);

        self.layout.sync_viewport_width(vw);
        let metrics = self.layout.metrics(vw, vh);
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

        // Advance sliding pill animation only while active (zero idle frames)
        let slider_pos = self.current_tab_slider_position();
        if let Some(anim) = &self.tab_anim {
            if anim.started_at.elapsed() >= TAB_SLIDE_DURATION {
                self.tab_anim = None;
            } else {
                let entity_id = cx.entity_id();
                window.on_next_frame(move |_, cx| cx.notify(entity_id));
            }
        }

        let theme = cx.global::<GpuiTheme>().clone();
        let chrome_mode = self.layout.chrome_mode;
        let resizing = self.resizing_right;
        let composer_snapshot = self.composer_textarea.read(cx);
        let can_send = !composer_snapshot.value().trim().is_empty();
        let is_submitting = self.submit_guard.is_submitting();
        let is_composing = composer_snapshot.is_composing();
        let open_composer_menu = self.composer_menu;
        let store_snapshot = self.store.clone();
        let search_input = self.search_input.clone();
        let workspace_path_input = self.workspace_path_input.clone();
        let pairing_code_input = self.pairing_code_input.clone();
        let relay_url_input = self.relay_url_input.clone();
        let composer_textarea = self.composer_textarea.clone();
        let list_state = self.transcript.list_state.clone();
        let transcript_focus = self.transcript.focus_handle.clone();
        let show_jump_to_bottom = self.transcript.show_jump_to_bottom();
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
        let right_panel_shell = weak_shell.clone();
        let collapsed_diff_files = self.collapsed_diff_files.clone();
        let collapsed_parent_threads = self.collapsed_parent_threads.clone();
        let peer_host_groups = self.peer_host_groups.clone();
        let peer_manager_open = self.peer_manager_open;
        let issued_pairing_code = self.issued_pairing_code.clone();
        let peer_modal_feedback = self.peer_modal_feedback.clone();
        let copied_key = self.transcript.copied_feedback_key().map(str::to_string);
        let thread_context_menu = self.thread_context_menu.clone();

        div()
            .id("workbench-shell-root")
            .relative()
            .size_full()
            .p(px(metrics.outer_gap))
            .bg(theme.bg)
            .text_color(theme.text)
            .font(theme.fonts.ui_font.clone())
            .flex()
            .flex_row()
            .overflow_hidden()
            .when(resizing, |el| el.cursor(CursorStyle::ResizeLeftRight))
            .on_key_down(cx.listener(Self::on_shell_key_down))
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
            // Left sidebar sheet + 8 DIP gap
            .when(metrics.sidebar_visible, |root| {
                root.child(render_sidebar(
                    &theme,
                    SidebarRenderProps {
                        width: metrics.sidebar_width,
                        chrome_mode,
                        store: &store_snapshot,
                        collapsed_parent_threads: &collapsed_parent_threads,
                        peer_host_groups: &peer_host_groups,
                        search_input: &search_input,
                        workspace_path_input: &workspace_path_input,
                    },
                    window,
                    cx,
                ))
                .child(div().w(px(metrics.outer_gap)).h_full().flex_shrink_0())
            })
            // Center conversation paper sheet (empty state or virtualized active thread)
            .child(render_thread_sheet(
                &theme,
                ThreadSheetProps {
                    metrics: &metrics,
                    chrome_mode,
                    store: &store_snapshot,
                    composer: &composer_textarea,
                    can_send,
                    is_submitting,
                    is_composing,
                    open_composer_menu,
                    list_state,
                    transcript_focus,
                    show_jump_to_bottom,
                    show_load_earlier,
                    archived_pages_remaining,
                    core_error: self.last_core_error.as_deref(),
                    shell: weak_shell,
                },
                window,
                cx,
            ))
            // Interactive 8 DIP left-edge drag resizer + Right paper sheet
            .when(metrics.right_panel_visible, |root| {
                let handle_color = if resizing {
                    theme.brand
                } else {
                    theme.line_strong.opacity(0.0)
                };
                let hover_bar = theme.brand.opacity(0.75);
                root.child(
                    div()
                        .id("right-panel-resizer")
                        .w(px(metrics.outer_gap))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(metrics.right_panel_resizable, |el| {
                            el.cursor(CursorStyle::ResizeLeftRight)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(Self::on_resizer_mouse_down),
                                )
                                .group("resizer")
                        })
                        .child(
                            div()
                                .w(px(3.))
                                .h(px(48.))
                                .rounded_full()
                                .bg(handle_color)
                                .group_hover("resizer", move |s| s.bg(hover_bar)),
                        ),
                )
                .child(render_right_panel(
                    &theme,
                    RightPanelRenderProps {
                        metrics: &metrics,
                        chrome_mode,
                        active_tab: self.layout.right_panel_tab,
                        slider_position: slider_pos,
                        viewport_width: vw,
                        viewport_height: vh,
                        store: &store_snapshot,
                        collapsed_diff_files: &collapsed_diff_files,
                        shell: right_panel_shell,
                    },
                    window,
                    cx,
                ))
            })
            // Root-level floating sidebar thread context menu (unclipped by sidebar overflow)
            .when_some(thread_context_menu, |root, menu| {
                root.child(render_thread_context_menu(&theme, &menu, vw, vh, cx))
            })
            // Root-level multi-host pairing & shared workspace management modal (`M6-06`)
            .when(peer_manager_open, |root| {
                root.child(render_peer_manager_modal(
                    &theme,
                    PeerManagerModalProps {
                        store: &store_snapshot,
                        pairing_code_input: &pairing_code_input,
                        relay_url_input: &relay_url_input,
                        issued_pairing_code: issued_pairing_code.as_ref(),
                        now_ms: unix_epoch_ms(),
                        feedback: peer_modal_feedback.as_ref(),
                        copied_key: copied_key.as_deref(),
                    },
                    window,
                    cx,
                ))
            })
    }
}

fn extract_remote_error_host_id(operation: &str) -> Option<String> {
    for prefix in [
        "LoadRemoteHostThreads(",
        "OpenRemoteThread(",
        "RemoteThreadStream(",
        "SendRemoteThreadPrompt(",
    ] {
        if let Some(rest) = operation.strip_prefix(prefix)
            && let Some(inner) = rest.strip_suffix(')')
        {
            let host = inner.split('/').next().unwrap_or(inner).trim();
            if !host.is_empty() {
                return Some(host.to_string());
            }
        }
    }
    None
}
