//! Three-column adaptive workbench shell hosting sidebar, center thread sheet
//! (virtualized transcript + reading anchor + selection/copy), interactive right-panel
//! left-edge resizer, floating composer with IME guard & model/thinking pickers,
//! real Windows process memory telemetry, and M0 60 token/s streaming benchmark runner.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, ClipboardItem, Context, CursorStyle, DragMoveEvent, Entity, Focusable as _,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, PathPromptOptions, Pixels, Point, Render, Styled, Subscription,
    Task, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use workbench_core::command::{
    CoreEvent, CoreHandle, DEFAULT_EVENT_CHANNEL_CAPACITY, EventSeqGuard, UiCommand,
};
use workbench_core::control::SubscriberFrame;
use workbench_core::layout::{
    LayoutState, OUTER_GAP, RIGHT_PANEL_DEFAULT_WIDTH, RightPanelTab,
};
use workbench_core::lifecycle::{DisconnectBannerState, ProcessReclaimReport, ReclaimPhase};
use workbench_core::model::{
    ComposerEnterAction, DEFAULT_MANUAL_EXCERPT_MAX_BYTES, DEFAULT_THREAD_SEARCH_PAGE_SIZE,
    DEFAULT_TRANSCRIPT_PAGE_SIZE, DraftPayload, HarnessKind, InteractionPayload, PayloadBlobKind,
    PayloadSliceRange, SelectionBlockKey, SidebarNavTab, StreamBatchFlush, SubmitOrigin,
    ThinkingLevel, ThreadReference, ThreadReferenceExcerpt, TranscriptItem, TranscriptSelection,
    WorkbenchStore, append_excerpt_to_draft_text, decide_composer_enter_action,
    format_manual_thread_excerpt_block,
};
use workbench_core::peer::IssuedPairingCode;
use workbench_core::store::{truncate_utf8_bytes, unix_epoch_ms};
use workbench_core::process::{ProcessMemorySample, sample_current_process_memory};
use workbench_core::replay::{
    M1StressBenchReport, ReplayBenchStats, ReplayScenario, STRESS_LARGE_DIFF_MIN_BYTES,
    StreamReplayGenerator,
};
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
const DRAFT_SAVE_DEBOUNCE: Duration = Duration::from_millis(250);
const SEARCH_QUERY_DEBOUNCE: Duration = Duration::from_millis(80);
const INITIAL_PAYLOAD_CHUNK_BYTES: usize = 32 * 1024;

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
        if let Some(ref core) = self.core_handle
            && let Err(err) = core.try_send(cmd)
        {
            self.last_core_error = Some(err.to_string());
        }
    }

    fn on_composer_draft_changed(&mut self, text: String, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        if self.store.draft_for(active_key.as_deref()) == text {
            return;
        }
        let payload = self.store.set_draft_text(active_key.as_deref(), text);
        if self.core_handle.is_some() {
            self.schedule_draft_save(payload, cx);
        }
        cx.notify();
    }

    fn schedule_draft_save(&mut self, payload: DraftPayload, cx: &mut Context<Self>) {
        let should_stage = self
            .pending_draft_flush
            .as_ref()
            .is_none_or(|prev| prev.draft_key != payload.draft_key || payload.version >= prev.version);
        if should_stage {
            self.pending_draft_flush = Some(payload);
        }
        self.draft_save_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(DRAFT_SAVE_DEBOUNCE).await;
            let _ = weak.update(cx, |this, _| {
                this.flush_pending_draft_save();
            });
        }));
    }

    fn flush_pending_draft_save(&mut self) {
        self.draft_save_task = None;
        if let Some(payload) = self.pending_draft_flush.take() {
            self.dispatch_core_command(UiCommand::SaveDraft { payload });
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

    /// Attaches `reference` as a deduplicated Thread Reference Chip to the currently active
    /// composer draft (local or remote thread, `M4-07`/`M4-08`/`M6-06`) without changing
    /// active thread, touching `composer_textarea`, or interrupting IME composition.
    pub fn attach_reference_to_active_composer(
        &mut self,
        reference: ThreadReference,
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        let active_key = self.store.active_composer_draft_key();
        if let Some(payload) = self
            .store
            .attach_draft_reference(active_key.as_deref(), reference)
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        cx.notify();
    }

    /// Handles a GPUI `.on_drop::<DraggedThreadRef>` onto the composer dock (`M4-08`/`M6-06`).
    pub fn drop_thread_reference_into_composer(
        &mut self,
        reference: ThreadReference,
        cx: &mut Context<Self>,
    ) {
        self.drag_tracker.mark_dropped();
        self.attach_reference_to_active_composer(reference, cx);
    }

    /// Removes one Thread Reference Chip by URI from the active composer draft (`M4-08`/`M6-06`)
    /// without touching `composer_textarea` or interrupting IME composition.
    pub fn remove_draft_reference(&mut self, uri: String, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        if let Some(payload) = self
            .store
            .remove_draft_reference(active_key.as_deref(), &uri)
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        cx.notify();
    }

    /// Requests a strictly byte-bounded read-only excerpt for `reference` and inserts it into the
    /// active composer draft without disrupting IME composition (`M4-09`/`M6-06`).
    pub fn request_insert_thread_reference_excerpt(
        &mut self,
        reference: ThreadReference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer_textarea.read(cx).is_composing() {
            return;
        }
        let active_key = self.store.active_composer_draft_key();
        let target_draft_key = DraftPayload::draft_key_for(active_key.as_deref());
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ExtractThreadReferenceExcerpt {
                target_draft_key,
                reference,
                max_bytes: DEFAULT_MANUAL_EXCERPT_MAX_BYTES,
            });
            cx.notify();
            return;
        }

        // In-memory / offline remote fallback without CoreRuntime:
        if reference.is_remote() {
            if let Some((snippet, item_seq, truncated)) = self
                .store
                .extract_cached_remote_excerpt(&reference, DEFAULT_MANUAL_EXCERPT_MAX_BYTES)
            {
                let excerpt = ThreadReferenceExcerpt {
                    target_draft_key,
                    thread_id: reference.thread_id.clone(),
                    uri: reference.canonical_uri(),
                    title: reference.title.clone(),
                    harness: reference.harness,
                    byte_len: snippet.len(),
                    excerpt: snippet,
                    item_seq,
                    truncated,
                    available: true,
                    unavailable_reason: Some("对端离线，已从本地缓存视图插入受限摘录".into()),
                };
                self.apply_thread_reference_excerpt_ready(excerpt, window, cx);
            } else {
                self.last_core_error = Some(format!(
                    "远端主机 '{}' 离线或未连通，且本地无该会话缓存摘录",
                    reference.host_id.as_deref().unwrap_or("remote")
                ));
            }
            cx.notify();
            return;
        }

        // In-memory demo fallback without CoreRuntime: read latest finalized assistant or user text.
        if let Some(thread) = self
            .store
            .threads
            .iter()
            .find(|t| t.id == reference.thread_id)
        {
            let latest_text = thread
                .transcript
                .iter()
                .rev()
                .find_map(|item| match item {
                    TranscriptItem::AssistantMessage {
                        content,
                        is_streaming: false,
                        ..
                    } if !content.trim().is_empty() => Some(content.as_str()),
                    _ => None,
                })
                .or_else(|| {
                    thread.transcript.iter().rev().find_map(|item| match item {
                        TranscriptItem::UserMessage { content, .. }
                            if !content.trim().is_empty() =>
                        {
                            Some(content.as_str())
                        }
                        _ => None,
                    })
                });
            if let Some(raw) = latest_text {
                let (snippet, truncated) =
                    truncate_utf8_bytes(raw, DEFAULT_MANUAL_EXCERPT_MAX_BYTES);
                let excerpt = ThreadReferenceExcerpt {
                    target_draft_key,
                    thread_id: reference.thread_id.clone(),
                    uri: reference.canonical_uri(),
                    title: reference.title.clone(),
                    harness: reference.harness,
                    excerpt: snippet.to_string(),
                    item_seq: None,
                    byte_len: snippet.len(),
                    truncated,
                    available: true,
                    unavailable_reason: None,
                };
                self.apply_thread_reference_excerpt_ready(excerpt, window, cx);
                cx.notify();
            }
        }
    }

    fn apply_thread_reference_excerpt_ready(
        &mut self,
        excerpt: ThreadReferenceExcerpt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let active_key_opt = self.store.active_composer_draft_key();
        let active_key = DraftPayload::draft_key_for(active_key_opt.as_deref());
        if excerpt.target_draft_key != active_key {
            return false;
        }
        if !excerpt.available || excerpt.excerpt.trim().is_empty() {
            if let Some(reason) = excerpt.unavailable_reason {
                self.last_core_error = Some(reason);
                return true;
            }
            return false;
        }
        // Protect active IME composition: never call `set_value` while user is composing.
        if self.composer_textarea.read(cx).is_composing() {
            return false;
        }
        if let Some(notice) = excerpt.unavailable_reason {
            self.last_core_error = Some(notice);
        }
        let block = format_manual_thread_excerpt_block(
            &excerpt.title,
            &excerpt.uri,
            &excerpt.excerpt,
            excerpt.truncated,
        );
        let current_text = self.composer_textarea.read(cx).value().to_string();
        let merged = append_excerpt_to_draft_text(&current_text, &block);
        let payload = self
            .store
            .set_draft_text(active_key_opt.as_deref(), merged.clone());
        if self.core_handle.is_some() {
            self.schedule_draft_save(payload, cx);
        }
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.set_value(merged, window, cx));
        true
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
                            this.dispatch_core_command(UiCommand::LoadRemoteHostThreads {
                                host_id,
                                shared_workspace_id: None,
                                search: remote_search.clone(),
                                cursor: None,
                                limit: 20,
                            });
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

    fn ensure_question_inputs_for_active_thread(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.store.active_thread() else {
            return;
        };
        let thread_id = thread.id.clone();
        let pending_questions: Vec<(String, String, String, bool)> = thread
            .transcript
            .iter()
            .filter_map(|item| {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.is_pending()
                    && !self.question_inputs.contains_key(&card.id)
                    && !self.question_textareas.contains_key(&card.id)
                    && let InteractionPayload::Question(detail) = &card.payload
                    && detail.allow_free_text
                {
                    let placeholder = detail
                        .free_text_placeholder
                        .clone()
                        .unwrap_or_else(|| "输入补充说明（可选）…".into());
                    Some((
                        card.id.clone(),
                        placeholder,
                        detail.draft_free_text.clone(),
                        detail.multiline,
                    ))
                } else {
                    None
                }
            })
            .collect();

        for (interaction_id, placeholder, initial_text, multiline) in pending_questions {
            let tid = thread_id.clone();
            let iid = interaction_id.clone();
            if multiline {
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
                self._subscriptions.push(cx.subscribe_in(
                    &textarea_entity,
                    window,
                    move |this, state, event: &InputEvent, _, cx| {
                        if matches!(event, InputEvent::Change) {
                            let text = state.read(cx).value().to_string();
                            this.store.set_question_free_text(&tid, &iid, text);
                            cx.notify();
                        }
                    },
                ));
                self.question_textareas
                    .insert(interaction_id, textarea_entity);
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
                self._subscriptions.push(cx.subscribe_in(
                    &input_entity,
                    window,
                    move |this, state, event: &InputEvent, _, cx| match event {
                        InputEvent::Change => {
                            let text = state.read(cx).value().to_string();
                            this.store.set_question_free_text(&tid, &iid, text);
                            cx.notify();
                        }
                        InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                            this.submit_question(tid.clone(), iid.clone(), cx);
                        }
                        _ => {}
                    },
                ));
                self.question_inputs.insert(interaction_id, input_entity);
            }
        }
    }

    fn apply_sequenced_event_batch(
        &mut self,
        batch: Vec<workbench_core::command::SequencedEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut needs_notify = false;
        for raw_ev in batch {
            let Some(accepted) = self.event_seq_guard.accept(raw_ev) else {
                continue;
            };
            if self.apply_core_event(accepted.event, window, cx) {
                needs_notify = true;
            }
        }
        if needs_notify {
            cx.notify();
        }
    }

    fn apply_core_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match event {
            CoreEvent::InitialStateLoaded(snapshot) => {
                let explicit_override = self
                    .lifecycle_mode_explicit
                    .then_some(self.store.background_host_mode);
                self.store.apply_initial_snapshot(snapshot);
                if let Some(bg_override) = explicit_override {
                    self.store.set_background_host_mode(bg_override);
                }
                let effective_bg = self.store.background_host_mode;
                crate::sync_app_background_host_mode(cx, effective_bg);
                let relay_val = self.store.peer_relay_url.clone().unwrap_or_default();
                self.relay_url_input
                    .update(cx, |input, cx| input.set_value(relay_val, window, cx));
                self.initial_state_loaded = true;
                self.sync_composer_from_store_draft(window, cx);
                true
            }
            CoreEvent::WorkspaceOpened { project, projects } => {
                self.store.apply_workspace_opened(project, projects);
                true
            }
            CoreEvent::ThreadCreated { thread, tail_page } => {
                self.store.apply_thread_tail_page(thread, tail_page, None);
                self.transcript
                    .reset_for_thread(self.store.active_thread(), None);
                self.ensure_question_inputs_for_active_thread(window, cx);
                self.clear_active_unread_changes_if_viewing(Some(f32::from(
                    window.viewport_size().width,
                )));
                self.sync_composer_from_store_draft(window, cx);
                true
            }
            CoreEvent::ThreadSelected {
                thread,
                tail_page,
                draft,
            } => {
                if self.store.active_thread_id.as_deref() != Some(thread.id.as_str()) {
                    return false;
                }
                self.store.apply_thread_tail_page(thread, tail_page, draft);
                self.transcript.reset_for_thread(
                    self.store.active_thread(),
                    self.store.focused_interaction_id.as_deref(),
                );
                self.ensure_question_inputs_for_active_thread(window, cx);
                self.clear_active_unread_changes_if_viewing(Some(f32::from(
                    window.viewport_size().width,
                )));
                self.sync_composer_from_store_draft(window, cx);
                true
            }
            CoreEvent::SearchResults(page) => {
                if page.query != self.store.filter.search_query
                    || page.inbox_only != self.store.filter.inbox_only
                {
                    return false;
                }
                let append = page.page > 0;
                self.store.apply_search_page(page, append);
                true
            }
            CoreEvent::OlderTranscriptPageLoaded(page) => {
                if self.store.active_thread_id.as_deref() != Some(page.thread_id.as_str()) {
                    return false;
                }
                let fallback_top = self
                    .pending_history_anchor
                    .take()
                    .filter(|(tid, _)| tid == &page.thread_id)
                    .and_then(|(_, snap)| snap);
                let prepended = self.store.apply_older_transcript_page(page);
                if prepended > 0
                    && let Some(thread) = self.store.active_thread()
                {
                    self.transcript
                        .apply_history_prepend(thread, prepended, fallback_top);
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                true
            }
            CoreEvent::PayloadChunkLoaded(slice) => {
                let thread_id = slice.thread_id.clone();
                if let Some(row_idx) = self.store.apply_payload_slice(slice)
                    && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
                {
                    self.transcript.remeasure_item(row_idx);
                }
                true
            }
            CoreEvent::DraftSaved { .. } => false,
            CoreEvent::ThreadConfigUpdated {
                thread_id,
                model_id,
                thinking_level,
            } => {
                self.store
                    .apply_thread_config_updated(&thread_id, model_id, thinking_level);
                true
            }
            CoreEvent::NativeSessionUpdated {
                thread_id,
                native_session_id,
            } => {
                self.store
                    .apply_native_session_updated(&thread_id, native_session_id);
                true
            }
            CoreEvent::NativeSessionFileUpdated {
                thread_id,
                native_session_file,
            } => {
                self.store
                    .apply_native_session_file_updated(&thread_id, native_session_file);
                true
            }
            CoreEvent::ThreadTitleUpdated { thread_id, title } => {
                self.store.apply_thread_title_updated(&thread_id, title);
                true
            }
            CoreEvent::SessionModeUpdated { .. } => false,
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                let target_thread_id = thread.id.clone();
                let outcome = self.store.apply_prompt_submitted(
                    thread,
                    user_item,
                    created_new_thread,
                    &origin,
                );
                if origin.is_user() {
                    let is_active_target = outcome.switched_active_thread
                        || self.store.active_thread_id.as_deref()
                            == Some(target_thread_id.as_str());
                    if outcome.switched_active_thread {
                        self.transcript
                            .reset_for_thread(self.store.active_thread(), None);
                    } else if is_active_target && let Some(idx) = outcome.appended_index {
                        self.transcript.on_user_message_appended(idx);
                    }
                    self.layout.set_sidebar_nav(self.store.nav_tab);
                    // Only clear composer when the receipt's draft_version still matches the
                    // latest local edit version (never wipe newer edits or interrupt IME).
                    if outcome.cleared_matching_draft && is_active_target {
                        self.composer_textarea
                            .update(cx, |textarea, cx| textarea.set_value("", window, cx));
                    }
                } else if self.store.active_thread_id.as_deref()
                    == Some(target_thread_id.as_str())
                    && let Some(idx) = outcome.appended_index
                {
                    // Background origin (Delegation / WatchWake): NEVER switch active thread,
                    // NEVER reset transcript, NEVER touch composer_textarea or user drafts.
                    self.transcript.on_user_message_appended(idx);
                }
                true
            }
            CoreEvent::TurnStopped {
                updated_thread,
                notice_item,
                ..
            } => {
                let tid = updated_thread.id.clone();
                if let Some((notice_idx, interrupted)) =
                    self.store.apply_turn_stopped(updated_thread, notice_item)
                    && self.store.active_thread_id.as_deref() == Some(tid.as_str())
                {
                    self.transcript.on_turn_stopped(notice_idx, &interrupted);
                }
                true
            }
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } => {
                let tid = updated_thread.id.clone();
                let is_active = self.store.active_thread_id.as_deref() == Some(tid.as_str());
                if let Some(res) = self.store.apply_interaction_requested(updated_thread, item)
                    && is_active
                {
                    self.transcript.apply_tail_stream_update(res);
                }
                if is_active {
                    // R-005: dynamically provision & subscribe InputState for newly pushed question cards.
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                true
            }
            CoreEvent::InteractionResolved {
                updated_thread,
                interaction_id,
                resolution,
            } => {
                let tid = updated_thread.id.clone();
                self.question_inputs.remove(&interaction_id);
                self.question_textareas.remove(&interaction_id);
                if let Some(row_idx) = self.store.apply_interaction_resolved(
                    updated_thread,
                    &interaction_id,
                    resolution,
                ) && self.store.active_thread_id.as_deref() == Some(tid.as_str())
                {
                    self.transcript.remeasure_item(row_idx);
                }
                true
            }
            CoreEvent::TurnChangesUpdated { thread_id, changes } => {
                let vw = f32::from(window.viewport_size().width);
                let viewing_changes = self.is_viewing_changes_tab(Some(vw));
                let is_active = self.store.active_thread_id.as_deref() == Some(thread_id.as_str());
                self.store
                    .apply_turn_changes_updated(&thread_id, changes, viewing_changes);
                if is_active && viewing_changes {
                    self.dispatch_core_command(UiCommand::MarkChangesRead { thread_id });
                }
                true
            }
            CoreEvent::TranscriptItemAppended { thread_id, item } => {
                let is_interaction = matches!(item.item, TranscriptItem::Interaction { .. });
                let is_active = self.store.active_thread_id.as_deref() == Some(thread_id.as_str());
                if let Some(thread) = self.store.threads.iter_mut().find(|t| t.id == thread_id) {
                    thread.total_transcript_items = thread.total_transcript_items.saturating_add(1);
                    if thread.transcript_loaded {
                        let new_idx = thread.transcript.len();
                        thread.transcript.push(item.item);
                        if is_active {
                            self.transcript.on_user_message_appended(new_idx);
                        }
                    }
                }
                if is_interaction && is_active {
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                true
            }
            CoreEvent::PayloadBlobStored { meta } => {
                if self.store.active_thread_id.as_deref() == Some(meta.thread_id.as_str()) {
                    self.store
                        .payload_blob_metas
                        .insert(meta.item_id.clone(), meta);
                }
                false
            }
            CoreEvent::ModelsLoaded { harness, models } => {
                self.store.apply_models_loaded(harness, models);
                true
            }
            CoreEvent::ThinkingLevelsLoaded { harness, levels } => {
                self.store.apply_thinking_levels_loaded(harness, levels);
                true
            }
            CoreEvent::MemoryTelemetryUpdated(telemetry) => {
                self.store.apply_memory_telemetry(&telemetry);
                self.memory_reports_seen = self.memory_reports_seen.saturating_add(1);
                true
            }
            CoreEvent::ProcessReclaimUpdated(report) => {
                self.store.apply_process_reclaim_updated(report);
                self.reclaim_reports_seen = self.reclaim_reports_seen.saturating_add(1);
                true
            }
            CoreEvent::AgyBackgroundStatusUpdated { thread_id, status } => {
                self.store
                    .apply_agy_background_status_updated(thread_id, status);
                true
            }
            CoreEvent::DisconnectCheckPending {
                thread_id,
                native_session_id,
                prompt_text,
                expected_turn_id,
                reason,
            } => {
                self.store.set_disconnect_banner(
                    thread_id,
                    DisconnectBannerState::PendingCheck {
                        native_session_id,
                        prompt_text,
                        expected_turn_id,
                        reason,
                    },
                );
                true
            }
            CoreEvent::DisconnectRetryPrompt {
                thread_id,
                prompt_text,
                reason,
            } => {
                self.store.set_disconnect_banner(
                    thread_id,
                    DisconnectBannerState::RetryPrompt {
                        prompt_text,
                        reason,
                    },
                );
                true
            }
            CoreEvent::DisconnectRecoveryResolved { thread_id, .. } => {
                self.store.clear_disconnect_banner(&thread_id);
                true
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state,
                turn_metrics,
            } => {
                self.store
                    .apply_thread_state_updated(&thread_id, state, turn_metrics);
                true
            }
            CoreEvent::TurnMetricsUpdated {
                thread_id,
                turn_metrics,
            } => {
                self.store
                    .apply_turn_metrics_updated(&thread_id, turn_metrics);
                true
            }
            CoreEvent::TranscriptItemUpserted { thread_id, item } => {
                let is_interaction = matches!(item.item, TranscriptItem::Interaction { .. });
                let is_active = self.store.active_thread_id.as_deref() == Some(thread_id.as_str());
                if matches!(item.item, TranscriptItem::AssistantMessage { .. }) {
                    self.flush_pending_stream_deltas(true, cx);
                }
                if let Some(res) = self.store.apply_transcript_item_upserted(&thread_id, item)
                    && is_active
                {
                    self.transcript.apply_tail_stream_update(res);
                }
                if is_interaction && is_active {
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                true
            }
            CoreEvent::StreamTextDelta {
                thread_id,
                item_id,
                delta,
            } => {
                self.enqueue_stream_delta(&thread_id, &item_id, &delta, cx);
                false
            }
            CoreEvent::ReasoningDelta {
                thread_id,
                item_id,
                delta,
                is_summary,
            } => {
                if let Some(res) = self
                    .store
                    .apply_reasoning_delta(&thread_id, &item_id, &delta, is_summary)
                    && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
                {
                    self.transcript.apply_tail_stream_update(res);
                }
                true
            }
            CoreEvent::ToolOutputDelta {
                thread_id,
                item_id,
                delta,
            } => {
                if let Some(res) = self
                    .store
                    .apply_tool_output_delta(&thread_id, &item_id, &delta)
                    && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
                {
                    self.transcript.apply_tail_stream_update(res);
                }
                true
            }
            CoreEvent::ThreadReferenceExcerptReady(excerpt) => {
                self.apply_thread_reference_excerpt_ready(excerpt, window, cx)
            }
            CoreEvent::BackgroundHostModeChanged { enabled } => {
                self.lifecycle_mode_explicit = false;
                crate::clear_cli_lifecycle_override(cx);
                self.store.set_background_host_mode(enabled);
                crate::sync_app_background_host_mode(cx, enabled);
                true
            }
            CoreEvent::LocalHostIdentityLoaded(identity) => {
                self.store.set_local_host_identity(identity);
                true
            }
            CoreEvent::PairingCodeGenerated(issued) => {
                self.issued_pairing_code = Some(issued);
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(
                    "已生成一次性配对码（10 分钟有效，单次消费防重放）".into(),
                ));
                self.ensure_peer_countdown_task(cx);
                true
            }
            CoreEvent::PeerPaired { peer, peers } => {
                let name = peer.display_name.clone();
                self.store.set_paired_peers(peers);
                self.pairing_code_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(format!(
                    "已配对远程主机「{name}」并固定 mTLS 证书指纹"
                )));
                true
            }
            CoreEvent::PairedPeersLoaded(peers) => {
                self.store.set_paired_peers(peers);
                true
            }
            CoreEvent::PairedPeerRevocationUpdated {
                host_id,
                revoked,
                peers,
            } => {
                self.store.set_paired_peers(peers);
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(if revoked {
                    format!("已吊销远程主机 {host_id} 的 mTLS 信任")
                } else {
                    format!("已恢复远程主机 {host_id} 的 mTLS 信任")
                }));
                true
            }
            CoreEvent::PairedPeerRemoved { host_id, peers } => {
                let was_viewing = self
                    .store
                    .active_remote_thread
                    .as_ref()
                    .is_some_and(|v| v.host_id == host_id);
                self.peer_host_groups.remove_remote_host(&host_id);
                self.store.apply_paired_peer_removed(&host_id, peers);
                if was_viewing {
                    self.transcript
                        .reset_for_thread(self.store.active_display_thread(), None);
                    self.sync_composer_from_store_draft(window, cx);
                }
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(format!(
                    "已解除与远程主机 {host_id} 的配对并吊销信任"
                )));
                true
            }
            CoreEvent::SharedWorkspaceUpdated {
                workspace,
                workspaces,
            } => {
                self.store.set_shared_workspaces(workspaces);
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(if workspace.enabled {
                    format!("已开放共享工作区白名单 ID：{}", workspace.shared_workspace_id)
                } else {
                    format!("已停用共享工作区白名单 ID：{}", workspace.shared_workspace_id)
                }));
                true
            }
            CoreEvent::SharedWorkspacesLoaded(workspaces) => {
                self.store.set_shared_workspaces(workspaces);
                true
            }
            CoreEvent::PeerServerStarted { listen_addr, .. } => {
                self.store.set_peer_server_listen_addr(Some(listen_addr));
                true
            }
            CoreEvent::PeerRelayConfigUpdated { relay_url } => {
                let text = relay_url.clone().unwrap_or_default();
                self.store.set_peer_relay_url(relay_url.clone());
                self.relay_url_input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(match relay_url {
                    Some(url) => format!("已保存 Relay 地址：{url}"),
                    None => "已关闭云端 Relay 穿透配置".to_string(),
                }));
                true
            }
            CoreEvent::PeerRelayStatusUpdated {
                relay_url,
                connected,
                message,
            } => {
                self.store
                    .set_peer_relay_status(relay_url, connected, Some(message));
                true
            }
            CoreEvent::PeerTransportUpdated { host_id, transport } => {
                self.store.set_peer_active_transport(&host_id, transport);
                true
            }
            CoreEvent::RemoteHostThreadsLoaded(page) => {
                self.store.apply_remote_host_threads_loaded(page);
                true
            }
            CoreEvent::RemoteThreadOpened {
                host_id,
                thread,
                snapshot,
                subscription_id,
            } => {
                self.store
                    .apply_remote_thread_opened(host_id, thread, snapshot, subscription_id);
                self.question_inputs.clear();
                self.question_textareas.clear();
                self.transcript
                    .reset_for_thread(self.store.active_display_thread(), None);
                self.sync_composer_from_store_draft(window, cx);
                true
            }
            CoreEvent::RemoteThreadUpdated {
                host_id,
                thread_id,
                update,
                ..
            } => {
                if let Some(res) =
                    self.store
                        .apply_remote_thread_updated(&host_id, &thread_id, &update)
                {
                    self.transcript.apply_tail_stream_update(res);
                }
                true
            }
            CoreEvent::RemoteThreadResynced {
                host_id,
                thread_id,
                items,
                reason,
                ..
            } => {
                if self
                    .store
                    .apply_remote_thread_resynced(&host_id, &thread_id, items, reason)
                {
                    self.transcript
                        .reset_for_thread(self.store.active_display_thread(), None);
                }
                true
            }
            CoreEvent::RemoteThreadClosed { host_id, thread_id } => {
                if self.store.apply_remote_thread_closed(&host_id, &thread_id) {
                    self.transcript
                        .reset_for_thread(self.store.active_display_thread(), None);
                    self.sync_composer_from_store_draft(window, cx);
                }
                true
            }
            CoreEvent::RemotePromptSubmitted {
                draft_key,
                draft_version,
                ..
            } => {
                let cleared = self
                    .store
                    .clear_draft_if_version_matches(Some(&draft_key), draft_version);
                let active_key = self.store.active_composer_draft_key();
                if cleared
                    && active_key.as_deref() == Some(draft_key.as_str())
                    && !self.composer_textarea.read(cx).is_composing()
                {
                    self.composer_textarea
                        .update(cx, |textarea, cx| textarea.set_value("", window, cx));
                }
                true
            }
            CoreEvent::RemoteDelegationsReconciled { .. } => true,
            CoreEvent::Error { operation, message } => {
                if let Some(host_id) = extract_remote_error_host_id(&operation) {
                    self.store.mark_remote_host_offline(&host_id, message.clone());
                }
                if matches!(
                    operation.as_str(),
                    "GeneratePairingCode"
                        | "ConsumePairingCode"
                        | "SetPairedPeerRevoked"
                        | "RemovePairedPeer"
                        | "SetSharedWorkspaceEnabled"
                ) {
                    self.peer_modal_feedback = Some(PeerModalFeedback::Error(message.clone()));
                }
                self.last_core_error = Some(format!("{operation}: {message}"));
                true
            }
            CoreEvent::ShutdownComplete => false,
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

    fn spawn_automated_m1_stress(
        &mut self,
        db_path: PathBuf,
        stress_generated_inline: bool,
        settle_secs: u64,
        out_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replay_stream_task = Some(cx.spawn_in(window, async move |weak, cx| {
            // 1. Wait for CoreRuntime cold-start InitialStateLoaded snapshot (zero transcripts loaded).
            let load_deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let loaded = weak
                    .update(cx, |this, _| this.initial_state_loaded)
                    .unwrap_or(false);
                if loaded || Instant::now() >= load_deadline {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }

            // Allow initial GPUI Direct3D swapchain + DirectWrite layout to settle.
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;

            let cold_start_memory = sample_current_process_memory()
                .expect("failed to sample cold-start Windows Private Working Set");
            let mut peak_memory = cold_start_memory.clone();

            let Ok((
                thread_count,
                total_transcript_items,
                initial_resident_transcript_threads,
                target_thread_ids,
            )) = weak.update(cx, |this, _| {
                let count = this.store.threads.len();
                let total_items: usize = this
                    .store
                    .threads
                    .iter()
                    .map(|t| t.total_transcript_items)
                    .sum();
                let resident = this
                    .store
                    .threads
                    .iter()
                    .filter(|t| t.transcript_loaded)
                    .count();
                let targets: Vec<String> = this
                    .store
                    .threads
                    .iter()
                    .take(10)
                    .map(|t| t.id.clone())
                    .collect();
                (count, total_items, resident, targets)
            }) else {
                return;
            };

            let mut threads_switched = 0usize;
            let mut diffs_expanded = 0usize;
            let mut diff_blob_bytes_loaded: Vec<usize> = Vec::new();
            let mut max_resident_transcript_threads = initial_resident_transcript_threads;

            // 2. Sequentially switch across 10 different threads (verifying old cache eviction on
            //    every switch) and expand 5 >16 KiB unified Diffs loaded on-demand from payload_blobs.
            for tid in target_thread_ids {
                if weak
                    .update_in(cx, |this, window, cx| {
                        this.select_thread(tid.clone(), None, window, cx);
                    })
                    .is_err()
                {
                    return;
                }

                let select_deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    let ready = weak
                        .update(cx, |this, _| {
                            this.store.active_thread().is_some_and(|t| {
                                t.id == tid && t.transcript_loaded && !t.transcript.is_empty()
                            })
                        })
                        .unwrap_or(false);
                    if ready || Instant::now() >= select_deadline {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                }

                // Allow GPUI to lay out & paint the switched thread's virtualized tail page.
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;

                threads_switched += 1;
                if let Ok(resident_now) = weak.update(cx, |this, _| {
                    this.store
                        .threads
                        .iter()
                        .filter(|t| t.transcript_loaded)
                        .count()
                }) {
                    max_resident_transcript_threads =
                        max_resident_transcript_threads.max(resident_now);
                }
                if let Ok(sample) = sample_current_process_memory()
                    && sample.private_working_set_bytes > peak_memory.private_working_set_bytes
                {
                    peak_memory = sample;
                }

                if diffs_expanded < 5 {
                    let candidate_tool_id = weak
                        .update(cx, |this, _| {
                            let thread = this.store.active_thread()?;
                            thread.transcript.iter().find_map(|item| {
                                if let TranscriptItem::ToolCall(rec) = item
                                    && !rec.expanded
                                    && let Some(meta) = this.store.payload_blob_meta(&rec.id)
                                    && meta.kind == PayloadBlobKind::UnifiedDiff
                                    && meta.byte_len >= STRESS_LARGE_DIFF_MIN_BYTES
                                {
                                    Some(rec.id.clone())
                                } else {
                                    None
                                }
                            })
                        })
                        .ok()
                        .flatten();

                    if let Some(tool_id) = candidate_tool_id {
                        let _ = weak.update(cx, |this, cx| {
                            this.toggle_tool_call(tid.clone(), tool_id.clone(), cx);
                        });

                        let blob_deadline = Instant::now() + Duration::from_secs(10);
                        let loaded_bytes = loop {
                            let bytes = weak
                                .update(cx, |this, _| {
                                    this.store
                                        .payload_slices
                                        .get(&tool_id)
                                        .map(|s| s.total_bytes)
                                })
                                .ok()
                                .flatten();
                            if bytes.is_some() || Instant::now() >= blob_deadline {
                                break bytes;
                            }
                            cx.background_executor()
                                .timer(Duration::from_millis(20))
                                .await;
                        };

                        // Allow GPUI to render the expanded >16 KiB colored Diff hunks.
                        cx.background_executor()
                            .timer(Duration::from_millis(160))
                            .await;

                        if let Some(bytes) = loaded_bytes {
                            diffs_expanded += 1;
                            diff_blob_bytes_loaded.push(bytes);
                        }
                        if let Ok(sample) = sample_current_process_memory()
                            && sample.private_working_set_bytes
                                > peak_memory.private_working_set_bytes
                        {
                            peak_memory = sample;
                        }
                    }
                }
            }

            // 3. Execute idle reclaim check & sample Job Object child process count (= 0).
            let Ok((before_reclaim, before_mem)) = weak.update(cx, |this, cx| {
                let r = this.reclaim_reports_seen;
                let m = this.memory_reports_seen;
                this.reclaim_idle_codex_process(cx);
                this.refresh_memory_sample(cx);
                (r, m)
            }) else {
                return;
            };
            let reclaim_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let done = weak
                    .update(cx, |this, _| {
                        this.reclaim_reports_seen > before_reclaim
                            && this.memory_reports_seen > before_mem
                    })
                    .unwrap_or(false);
                if done || Instant::now() >= reclaim_deadline {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }

            // 4. Post-reclaim idle settle window (`--settle-secs`, 120s full / 15s fast CI).
            cx.background_executor()
                .timer(Duration::from_secs(settle_secs))
                .await;

            // Final Job Object & memory telemetry confirmation after settle window.
            let before_final_mem = weak
                .update(cx, |this, cx| {
                    let m = this.memory_reports_seen;
                    this.refresh_memory_sample(cx);
                    m
                })
                .unwrap_or(0);
            let final_mem_deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let done = weak
                    .update(cx, |this, _| this.memory_reports_seen > before_final_mem)
                    .unwrap_or(false);
                if done || Instant::now() >= final_mem_deadline {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;
            }

            let settled_memory = sample_current_process_memory()
                .expect("failed to sample settled Windows Private Working Set");
            if settled_memory.private_working_set_bytes > peak_memory.private_working_set_bytes {
                peak_memory = settled_memory.clone();
            }

            let _ = weak.update(cx, |this, cx| {
                let final_resident = this
                    .store
                    .threads
                    .iter()
                    .filter(|t| t.transcript_loaded)
                    .count();
                let final_slices = this.store.payload_slices.len();
                let job_alive_child_processes = this
                    .store
                    .memory_readings
                    .active_harness_processes
                    .max(this.store.process_reclaim.alive_child_processes);
                let cold_mib = cold_start_memory.private_working_set_mib();
                let peak_mib = peak_memory.private_working_set_mib();
                let settled_mib = settled_memory.private_working_set_mib();
                let target_mib = 100.0;

                let report = M1StressBenchReport {
                    db_path: db_path.to_string_lossy().replace('\\', "/"),
                    stress_generated_inline,
                    thread_count,
                    total_transcript_items,
                    initial_resident_transcript_threads,
                    threads_switched,
                    diffs_expanded,
                    diff_blob_bytes_loaded,
                    max_resident_transcript_threads,
                    final_resident_transcript_threads: final_resident,
                    final_cached_payload_slices: final_slices,
                    reclaim_phase: this.store.process_reclaim.phase.label().to_string(),
                    reclaim_message: this.store.process_reclaim.message.clone(),
                    job_alive_child_processes,
                    settle_secs,
                    target_idle_private_ws_mib: target_mib,
                    cold_start_memory,
                    peak_memory,
                    settled_memory,
                    cold_start_private_ws_mib: (cold_mib * 100.0).round() / 100.0,
                    peak_private_ws_mib: (peak_mib * 100.0).round() / 100.0,
                    settled_private_ws_mib: (settled_mib * 100.0).round() / 100.0,
                    within_100_mib_target: settled_mib <= target_mib,
                    job_zero_children_verified: job_alive_child_processes == 0,
                };
                write_json_report(&out_path, &report.to_json_pretty());
                cx.quit();
            });
        }));
    }

    fn spawn_automated_memory_sample(
        &mut self,
        scenario: ReplayScenario,
        settle_ms: u64,
        out_path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.replay_stream_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(settle_ms))
                .await;
            let _ = weak.update(cx, |this, cx| {
                let sample = sample_current_process_memory()
                    .expect("failed to sample Windows private working set");
                this.store
                    .memory_readings
                    .update_app_private_ws_kib(sample.private_working_set_kib());
                let json = format!(
                    concat!(
                        "{{\n",
                        "  \"scenario\": \"{}\",\n",
                        "  \"settle_ms\": {},\n",
                        "  \"active_harness_processes\": {},\n",
                        "  \"thread_count\": {},\n",
                        "  \"is_empty_state\": {},\n",
                        "  \"memory\": {}\n",
                        "}}\n"
                    ),
                    scenario.as_str(),
                    settle_ms,
                    this.store.memory_readings.active_harness_processes,
                    this.store.threads.len(),
                    this.store.is_empty_state(),
                    indent_json_block(&sample.to_json_object(), 2),
                );
                write_json_report(&out_path, &json);
                cx.quit();
            });
        }));
    }

    fn spawn_automated_replay_bench(
        &mut self,
        scenario: ReplayScenario,
        total_tokens: usize,
        tokens_per_sec: u32,
        settle_ms: u64,
        out_path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let chunks = StreamReplayGenerator::new(tokens_per_sec, total_tokens).generate();
        let item_id = format!("{thread_id}-bench-60tps");
        self.bench_state = Some(ActiveReplayBench::new(tokens_per_sec));

        self.replay_stream_task = Some(cx.spawn(async move |weak, cx| {
            // Allow initial GPUI swapchain + DirectWrite layout to warm up.
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;

            let memory_before = sample_current_process_memory().ok();
            let started_at = Instant::now();
            let started_ok = weak.update(cx, |this, cx| {
                if let Some(bench) = this.bench_state.as_mut() {
                    bench.recording = true;
                    bench.last_render_at = Some(Instant::now());
                    if let Some(ref sample) = memory_before {
                        bench.update_peak_memory(sample);
                    }
                }
                cx.notify();
            });
            if started_ok.is_err() {
                return;
            }

            for chunk in chunks {
                let target_elapsed = Duration::from_millis(chunk.due_ms);
                let elapsed = started_at.elapsed();
                if target_elapsed > elapsed {
                    cx.background_executor()
                        .timer(target_elapsed - elapsed)
                        .await;
                }
                let seq = chunk.seq;
                let updated = weak.update(cx, |this, cx| {
                    if let Some(bench) = this.bench_state.as_mut() {
                        bench.stats.record_token(chunk.delta.len());
                        if bench.pending_delta_enqueued_at.is_none() {
                            bench.pending_delta_enqueued_at = Some(Instant::now());
                        }
                        if seq.is_multiple_of(30)
                            && let Ok(sample) = sample_current_process_memory()
                        {
                            bench.update_peak_memory(&sample);
                            this.store
                                .memory_readings
                                .update_app_private_ws_kib(sample.private_working_set_kib());
                        }
                    }
                    this.enqueue_stream_delta(&thread_id, &item_id, &chunk.delta, cx);
                });
                if updated.is_err() {
                    return;
                }
            }

            let stream_duration_ms = started_at.elapsed().as_secs_f64() * 1000.0;
            let _ = weak.update(cx, |this, cx| {
                this.finish_stream_item(&thread_id, &item_id, cx);
                if let Some(bench) = this.bench_state.as_mut() {
                    bench.stats.finish(stream_duration_ms);
                    if let Ok(sample) = sample_current_process_memory() {
                        bench.update_peak_memory(&sample);
                    }
                }
            });

            // Wait for final painted frame + post-stream settle before sampling after-memory.
            cx.background_executor()
                .timer(Duration::from_millis(settle_ms.max(250)))
                .await;

            let _ = weak.update(cx, |this, cx| {
                let memory_after = sample_current_process_memory().ok();
                if let Some(ref sample) = memory_after {
                    this.store
                        .memory_readings
                        .update_app_private_ws_kib(sample.private_working_set_kib());
                }
                if let Some(mut bench) = this.bench_state.take() {
                    bench.recording = false;
                    if let Some(ref sample) = memory_after {
                        bench.update_peak_memory(sample);
                    }
                    let json = bench.stats.to_json_report(
                        scenario,
                        memory_before.as_ref(),
                        bench.peak_private_ws_bytes,
                        memory_after.as_ref(),
                    );
                    write_json_report(&out_path, &json);
                }
                cx.quit();
            });
        }));
    }

    fn spawn_interactive_replay_stream(
        &mut self,
        tokens_per_sec: u32,
        total_tokens: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let chunks = StreamReplayGenerator::new(tokens_per_sec, total_tokens).generate();
        let item_id = format!("{thread_id}-replay-stream");
        let started_at = Instant::now();
        self.replay_stream_task = Some(cx.spawn(async move |weak, cx| {
            let mut last_tick_sec = 0u64;
            for chunk in chunks {
                let target_elapsed = Duration::from_millis(chunk.due_ms);
                let elapsed = started_at.elapsed();
                if target_elapsed > elapsed {
                    cx.background_executor()
                        .timer(target_elapsed - elapsed)
                        .await;
                }
                let now_sec = started_at.elapsed().as_secs();
                let delta_sec = now_sec.saturating_sub(last_tick_sec);
                last_tick_sec = now_sec;
                let updated = weak.update(cx, |this, cx| {
                    if delta_sec > 0 {
                        this.store.tick_active_turn_elapsed(delta_sec);
                    }
                    this.enqueue_stream_delta(&thread_id, &item_id, &chunk.delta, cx);
                });
                if updated.is_err() {
                    return;
                }
            }
            let _ = weak.update(cx, |this, cx| {
                this.finish_stream_item(&thread_id, &item_id, cx);
                this.replay_stream_task = None;
            });
        }));
    }

    /// Feeds a high-frequency token delta into `StreamDeltaBatcher` and commits coalesced
    /// batches to the tail assistant message without rebuilding earlier rows or selection state.
    pub fn enqueue_stream_delta(
        &mut self,
        thread_id: &str,
        item_id: &str,
        delta: &str,
        cx: &mut Context<Self>,
    ) {
        let now_ms = self.transcript.now_ms();
        let emitted = self
            .transcript
            .stream_batcher
            .push_delta(thread_id, item_id, delta, now_ms);
        for batch in emitted {
            self.commit_stream_batch(&batch);
        }

        if self.transcript.stream_batcher.has_pending() && !self.transcript.has_stream_flush_task()
        {
            let delay_ms = self
                .transcript
                .stream_batcher
                .remaining_flush_ms(now_ms)
                .unwrap_or(self.transcript.stream_batcher.flush_interval_ms)
                .max(1);
            self.schedule_stream_flush(delay_ms, cx);
        }

        cx.notify();
    }

    fn schedule_stream_flush(&mut self, delay_ms: u64, cx: &mut Context<Self>) {
        let wait = Duration::from_millis(delay_ms);
        let task = cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(wait).await;
            let _ = weak.update(cx, |this, cx| {
                this.flush_pending_stream_deltas(false, cx);
            });
        });
        self.transcript.set_stream_flush_task(Some(task));
    }

    pub fn flush_pending_stream_deltas(&mut self, force: bool, cx: &mut Context<Self>) {
        self.transcript.set_stream_flush_task(None);
        let now_ms = self.transcript.now_ms();
        let flushed = if force {
            self.transcript.stream_batcher.flush_now()
        } else {
            self.transcript.stream_batcher.poll_flush(now_ms)
        };
        if let Some(batch) = flushed {
            self.commit_stream_batch(&batch);
            cx.notify();
        } else if !force
            && let Some(remaining_ms) = self.transcript.stream_batcher.remaining_flush_ms(now_ms)
        {
            // R-004: OS timer woke slightly before `flush_interval_ms` elapsed; re-arm for remainder.
            self.schedule_stream_flush(remaining_ms.max(1), cx);
        }
    }

    pub fn finish_stream_item(&mut self, thread_id: &str, item_id: &str, cx: &mut Context<Self>) {
        self.flush_pending_stream_deltas(true, cx);
        if let Some(thread) = self.store.threads.iter_mut().find(|t| t.id == thread_id)
            && let Some(item) = thread.transcript.iter_mut().rev().find(|it| it.id() == item_id)
        {
            item.finish_streaming();
            cx.notify();
        }
    }

    fn commit_stream_batch(&mut self, batch: &StreamBatchFlush) {
        if let Some(result) = self.store.apply_stream_batch(batch)
            && self.store.active_thread_id.as_deref() == Some(batch.thread_id.as_str())
        {
            self.transcript.apply_tail_stream_update(result);
            if let Some(bench) = self.bench_state.as_mut()
                && bench.recording
            {
                bench.stats.record_batch_commit();
                if let Some(enqueued_at) = bench.pending_delta_enqueued_at.take()
                    && bench.awaiting_paint_for_commit.is_none()
                {
                    bench.awaiting_paint_for_commit = Some(enqueued_at);
                }
            }
        }
    }

    pub fn toggle_composer_menu(&mut self, menu: ComposerPopupMenu, cx: &mut Context<Self>) {
        self.composer_menu = if self.composer_menu == Some(menu) {
            None
        } else {
            Some(menu)
        };
        cx.notify();
    }

    pub fn select_model(&mut self, model_id: String, cx: &mut Context<Self>) {
        if self.store.select_model(&model_id)
            && let Some(thread_id) = self.store.active_thread_id.clone()
        {
            self.dispatch_core_command(UiCommand::UpdateThreadConfig {
                thread_id,
                model_id: Some(model_id),
                thinking_level: Some(self.store.thinking_level),
            });
        }
        self.composer_menu = None;
        cx.notify();
    }

    pub fn set_thinking_level(&mut self, level: ThinkingLevel, cx: &mut Context<Self>) {
        self.store.set_thinking_level(level);
        if let Some(thread_id) = self.store.active_thread_id.clone() {
            self.dispatch_core_command(UiCommand::UpdateThreadConfig {
                thread_id,
                model_id: Some(self.store.selected_model_id.clone()),
                thinking_level: Some(level),
            });
        }
        self.composer_menu = None;
        cx.notify();
    }

    pub fn stop_active_turn(&mut self, cx: &mut Context<Self>) {
        self.composer_menu = None;
        // Cancel any active local replay stream before settling the turn in the store.
        self.replay_stream_task = None;
        self.flush_pending_stream_deltas(true, cx);
        if self.core_handle.is_some() {
            if let Some(thread_id) = self.store.active_thread_id.clone() {
                self.dispatch_core_command(UiCommand::StopTurn { thread_id });
            }
            return;
        }
        if let Some(outcome) = self.store.stop_active_turn() {
            self.transcript
                .on_turn_stopped(outcome.notice_index, &outcome.interrupted_tool_indices);
            cx.notify();
        }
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
                    self.dispatch_core_command(UiCommand::SelectThread {
                        thread_id,
                        tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                    });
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
            self.dispatch_core_command(UiCommand::LoadRemoteHostThreads {
                host_id,
                shared_workspace_id: None,
                search,
                cursor: None,
                limit: 20,
            });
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
            self.dispatch_core_command(UiCommand::LoadRemoteHostThreads {
                host_id,
                shared_workspace_id: None,
                search,
                cursor,
                limit: 20,
            });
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

    pub fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // State-layer IME protection: never submit while an active IME marked range is composing.
        let snapshot = self.composer_textarea.read(cx);
        if snapshot.is_composing() {
            return;
        }
        let raw = snapshot.value().to_string();
        if raw.trim().is_empty() {
            return;
        }
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.draft_save_task = None;
        self.pending_draft_flush = None;

        if let Some(remote) = self.store.active_remote_thread.clone() {
            let draft_key = remote.draft_key();
            let draft_payload = self.store.draft_payload_for(Some(&draft_key));
            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::SendRemoteThreadPrompt {
                    host_id: remote.host_id,
                    thread_id: remote.summary.thread_id,
                    shared_workspace_id: Some(remote.shared_workspace_id),
                    content: raw,
                    references: draft_payload.references,
                    draft_key,
                    draft_version: draft_payload.version,
                });
            }
            cx.notify();
            return;
        }

        if self.core_handle.is_some() {
            let workspace_id = self.store.active_workspace_id.clone();
            if self.store.active_thread_id.is_none() && workspace_id.is_empty() {
                self.open_projects_panel(window, cx);
                return;
            }
            let thread_id = self.store.active_thread_id.clone();
            let draft_payload = self.store.draft_payload_for(thread_id.as_deref());
            let harness = self.store.active_harness();
            let model_id = Some(self.store.selected_model_id.clone());
            let thinking_level = Some(self.store.thinking_level);
            let origin = SubmitOrigin::user(thread_id.as_deref(), draft_payload.version);
            self.dispatch_core_command(UiCommand::SubmitPrompt {
                workspace_id,
                thread_id,
                content: raw,
                harness,
                model_id,
                thinking_level,
                origin,
                references: draft_payload.references,
            });
            cx.notify();
            return;
        }

        let prev_thread_id = self.store.active_thread_id.clone();
        if self.store.submit_message(&raw).is_some() {
            let created_or_switched = prev_thread_id != self.store.active_thread_id;
            if created_or_switched {
                self.transcript
                    .reset_for_thread(self.store.active_thread(), None);
            } else if let Some(thread) = self.store.active_thread()
                && let Some(last_idx) = thread.transcript.len().checked_sub(1)
            {
                self.transcript.on_user_message_appended(last_idx);
            }
            self.layout.set_sidebar_nav(self.store.nav_tab);
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.set_value("", window, cx));
            cx.notify();
        }
    }

    pub fn on_transcript_scrolled(&mut self, cx: &mut Context<Self>) {
        self.transcript
            .sync_scroll_anchor(self.store.active_display_thread());
        cx.notify();
    }

    pub fn jump_transcript_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.transcript.jump_to_bottom();
        cx.notify();
    }

    pub fn load_earlier_history(&mut self, cx: &mut Context<Self>) {
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let fallback_top = self
            .store
            .active_thread()
            .and_then(|thread| self.transcript.top_anchor_snapshot(thread));

        if self.core_handle.is_some() {
            let Some(before_seq) = self
                .store
                .active_thread()
                .and_then(|thread| thread.earliest_loaded_seq)
            else {
                return;
            };
            self.pending_history_anchor = Some((thread_id.clone(), fallback_top));
            self.dispatch_core_command(UiCommand::LoadOlderTranscriptPage {
                thread_id,
                before_seq,
                limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
            });
            cx.notify();
            return;
        }

        let prepended = self.store.load_earlier_history(&thread_id);
        if prepended > 0
            && let Some(thread) = self.store.active_thread()
        {
            self.transcript
                .apply_history_prepend(thread, prepended, fallback_top);
            cx.notify();
        }
    }

    pub fn begin_transcript_selection(
        &mut self,
        block_key: SelectionBlockKey,
        byte_ix: usize,
        click_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread) = self.store.active_display_thread() {
            window.focus(&self.transcript.focus_handle, cx);
            self.transcript
                .begin_selection(thread, block_key, byte_ix, click_count);
            cx.notify();
        }
    }

    pub fn is_dragging_selection_block(&self, block_key: &SelectionBlockKey) -> bool {
        self.transcript.is_dragging_block(block_key)
    }

    pub fn update_transcript_selection(
        &mut self,
        block_key: &SelectionBlockKey,
        byte_ix: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread) = self.store.active_display_thread()
            && self
                .transcript
                .update_selection(thread, block_key, byte_ix)
        {
            cx.notify();
        }
    }

    pub fn end_transcript_selection(&mut self, cx: &mut Context<Self>) {
        if self.transcript.end_selection() {
            cx.notify();
        }
    }

    pub fn copy_text_to_clipboard(
        &mut self,
        feedback_key: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.transcript.mark_copied(feedback_key, cx);
        cx.notify();
    }

    pub fn clear_copied_feedback(&mut self, cx: &mut Context<Self>) {
        self.transcript.clear_copied_feedback();
        cx.notify();
    }

    pub fn toggle_tool_call(&mut self, thread_id: String, tool_id: String, cx: &mut Context<Self>) {
        if let Some(row_idx) = self.store.toggle_tool_call(&thread_id, &tool_id) {
            let expanded = self
                .store
                .threads
                .iter()
                .find(|t| t.id == thread_id)
                .and_then(|t| t.transcript.get(row_idx))
                .is_some_and(|item| matches!(item, TranscriptItem::ToolCall(rec) if rec.expanded));
            if expanded
                && self.core_handle.is_some()
                && self.store.has_unloaded_payload_blob(&tool_id)
            {
                self.dispatch_core_command(UiCommand::LoadPayloadChunk {
                    item_id: tool_id,
                    range: PayloadSliceRange::Bytes {
                        offset: 0,
                        limit: INITIAL_PAYLOAD_CHUNK_BYTES,
                    },
                });
            }
            if self.store.active_thread_id.as_deref() == Some(thread_id.as_str()) {
                self.transcript.remeasure_item(row_idx);
            }
            cx.notify();
        }
    }

    pub fn toggle_question_option(
        &mut self,
        thread_id: String,
        interaction_id: String,
        option_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(row_idx) =
            self.store
                .toggle_question_option(&thread_id, &interaction_id, &option_id)
        {
            if self.store.active_thread_id.as_deref() == Some(thread_id.as_str()) {
                self.transcript.remeasure_item(row_idx);
            }
            cx.notify();
        }
    }

    pub fn resolve_approval(
        &mut self,
        thread_id: String,
        interaction_id: String,
        approved: bool,
        note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ResolveApproval {
                thread_id,
                interaction_id,
                approved,
                note,
            });
            cx.notify();
            return;
        }
        let row_idx = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .and_then(|t| t.find_interaction_index(&interaction_id));
        if self
            .store
            .resolve_approval(&thread_id, &interaction_id, approved, note)
        {
            if let Some(idx) = row_idx
                && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
            {
                self.transcript.remeasure_item(idx);
            }
            cx.notify();
        }
    }

    pub fn submit_question(
        &mut self,
        thread_id: String,
        interaction_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some((row_idx, selected_options, draft_text)) = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .and_then(|t| {
                t.transcript.iter().enumerate().find_map(|(idx, item)| {
                    if let TranscriptItem::Interaction { card, .. } = item
                        && card.id == interaction_id
                        && let InteractionPayload::Question(detail) = &card.payload
                    {
                        Some((
                            idx,
                            detail.draft_selected.clone(),
                            detail.draft_free_text.clone(),
                        ))
                    } else {
                        None
                    }
                })
            })
        else {
            return;
        };

        let free_text = self
            .question_textareas
            .get(&interaction_id)
            .map(|ta| ta.read(cx).value().to_string())
            .or_else(|| {
                self.question_inputs
                    .get(&interaction_id)
                    .map(|input| input.read(cx).value().to_string())
            })
            .unwrap_or(draft_text);

        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ResolveQuestion {
                thread_id,
                interaction_id,
                selected_options,
                free_text: Some(free_text),
            });
            cx.notify();
            return;
        }

        if self
            .store
            .resolve_question(&thread_id, &interaction_id, selected_options, Some(free_text))
        {
            self.question_inputs.remove(&interaction_id);
            self.question_textareas.remove(&interaction_id);
            if self.store.active_thread_id.as_deref() == Some(thread_id.as_str()) {
                self.transcript.remeasure_item(row_idx);
            }
            cx.notify();
        }
    }

    pub fn cancel_question(
        &mut self,
        thread_id: String,
        interaction_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CancelQuestion {
                thread_id,
                interaction_id,
            });
            cx.notify();
            return;
        }
        let row_idx = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .and_then(|t| t.find_interaction_index(&interaction_id));
        if self.store.cancel_question(&thread_id, &interaction_id) {
            self.question_inputs.remove(&interaction_id);
            self.question_textareas.remove(&interaction_id);
            if let Some(idx) = row_idx
                && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
            {
                self.transcript.remeasure_item(idx);
            }
            cx.notify();
        }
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

    fn sync_composer_from_store_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        let draft = self.store.draft_for(active_key.as_deref()).to_string();
        if self.composer_textarea.read(cx).value().as_ref() != draft.as_str() {
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.set_value(draft, window, cx));
        }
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

fn indent_json_block(json: &str, spaces: usize) -> String {
    let prefix = " ".repeat(spaces);
    let mut lines = json.lines();
    let Some(first) = lines.next() else {
        return String::new();
    };
    let mut out = String::from(first);
    for line in lines {
        out.push('\n');
        out.push_str(&prefix);
        out.push_str(line);
    }
    out
}

fn write_json_report(path: &PathBuf, json: &str) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, json).expect("failed to write JSON telemetry report");
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::delegation::DelegationPhase;
    use workbench_core::model::SequencedTranscriptItem;

    #[test]
    fn shell_store_background_prompt_submitted_keeps_active_thread_and_composer_draft() {
        let mut store = WorkbenchStore::with_demo_data();
        let active_id = store.active_thread_id.clone().expect("active thread");
        let draft = store.set_draft_text(Some(&active_id), "微软拼音输入中未发送正文".into());
        assert_eq!(draft.version, 1);

        let attached_ref = store.threads[1].to_reference();
        let draft_with_chip = store
            .attach_draft_reference(Some(&active_id), attached_ref.clone())
            .expect("attach chip");
        assert_eq!(draft_with_chip.version, 2);

        // Simulate background Delegation PromptSubmitted arriving while user is composing.
        let mut child = store.threads[0].clone();
        child.id = "thr-bg-ui-check".into();
        child.parent_thread_id = Some(active_id.clone());
        child.delegation_phase = Some(DelegationPhase::Accepted);
        let bg_origin = SubmitOrigin::Delegation {
            request_id: "req-ui-bg".into(),
            parent_thread_id: active_id.clone(),
        };
        let outcome = store.apply_prompt_submitted(
            child,
            SequencedTranscriptItem {
                item_seq: 1,
                item: TranscriptItem::user("bg-msg-1", "子会话后台启动", "刚刚"),
            },
            true,
            &bg_origin,
        );

        assert!(!outcome.switched_active_thread);
        assert!(!outcome.cleared_matching_draft);
        assert_eq!(store.active_thread_id.as_deref(), Some(active_id.as_str()));
        assert_eq!(store.draft_for(Some(&active_id)), "微软拼音输入中未发送正文");
        assert_eq!(store.draft_references_for(Some(&active_id)), &[attached_ref]);
    }

    #[test]
    fn shell_store_hydrates_background_host_mode_and_isolates_close_policy() {
        use workbench_core::model::{InitialStoreSnapshot, ThreadSearchPage};
        use workbench_core::process::{CloseDecision, CloseRequest, LifecycleMode, WindowClosePolicy};

        let mut store = WorkbenchStore::empty_for_persistence();
        assert!(!store.background_host_mode);
        assert_eq!(store.lifecycle_mode(), LifecycleMode::DesktopCoupled);

        let snap = InitialStoreSnapshot {
            projects: Vec::new(),
            threads_page: ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 50,
                total_matches: 0,
                has_more: false,
                threads: Vec::new(),
            },
            drafts: BTreeMap::new(),
            draft_payloads: BTreeMap::new(),
            native_session_files: BTreeMap::new(),
            background_host_mode: true,
            local_host_identity: None,
            paired_peers: Vec::new(),
            shared_workspaces: Vec::new(),
            peer_relay_url: None,
        };
        store.apply_initial_snapshot(snap);
        assert!(store.background_host_mode);
        assert_eq!(store.lifecycle_mode(), LifecycleMode::BackgroundHost);

        let mut policy = WindowClosePolicy::from_background_host_mode(store.background_host_mode);
        assert_eq!(
            policy.decide(CloseRequest::WindowClose),
            CloseDecision::HideToTray
        );

        store.set_background_host_mode(false);
        policy.set_background_host_mode(store.background_host_mode);
        assert_eq!(store.lifecycle_mode(), LifecycleMode::DesktopCoupled);
        assert_eq!(
            policy.decide(CloseRequest::WindowClose),
            CloseDecision::ShutdownAndExit
        );
    }

    #[test]
    fn shell_store_pairing_revocation_removal_shared_workspace_and_bidirectional_cross_host_drafts()
    {
        use workbench_core::model::{PeerConnectionStatus, ThreadRunState, TranscriptPage};
        use workbench_core::peer::{PairedPeerRecord, RemoteThreadSummary, SharedWorkspaceRecord};

        let mut store = WorkbenchStore::with_demo_data();
        let local_tid = store.active_thread_id.clone().expect("active local thread");
        let project_id = store.workspaces[0].id.clone();

        // 1. Toggle shared workspace whitelist on local project.
        assert!(store.shared_workspace_for_project(&project_id).is_none());
        store.set_shared_workspaces(vec![SharedWorkspaceRecord {
            shared_workspace_id: "sws-local-main".into(),
            project_id: project_id.clone(),
            enabled: true,
            updated_at_ms: 1000,
        }]);
        let sw = store
            .shared_workspace_for_project(&project_id)
            .expect("shared workspace record");
        assert!(sw.enabled);
        assert_eq!(sw.shared_workspace_id, "sws-local-main");

        // 2. Paired peer lifecycle: paired -> revoked -> restored -> removed.
        let mut peer = PairedPeerRecord {
            host_id: "wb-home-01".into(),
            display_name: "Home Desktop".into(),
            cert_sha256: "f".repeat(64),
            endpoints: vec!["100.64.8.8:41234".into()],
            relay_url: None,
            paired_at_ms: 1000,
            revoked: false,
            updated_at_ms: 1000,
        };
        store.set_paired_peers(vec![peer.clone()]);
        assert_eq!(store.peer_connection_status(&peer), PeerConnectionStatus::Idle);

        peer.revoked = true;
        store.set_paired_peers(vec![peer.clone()]);
        assert_eq!(
            store.peer_connection_status(&peer),
            PeerConnectionStatus::Revoked
        );

        peer.revoked = false;
        store.set_paired_peers(vec![peer.clone()]);

        // 3. Bidirectional cross-host drag drafts:
        //    (a) Remote thread dropped into local thread composer.
        let remote_summary = RemoteThreadSummary {
            host_id: "wb-home-01".into(),
            shared_workspace_id: "sws-home".into(),
            thread_id: "rthr-home-1".into(),
            title: "家用机编译日志".into(),
            harness: HarnessKind::Codex,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 2000,
            total_transcript_items: 1,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let remote_ref = remote_summary.to_reference();
        let local_draft = store
            .attach_draft_reference(Some(&local_tid), remote_ref.clone())
            .expect("attach remote ref into local composer");
        assert_eq!(local_draft.version, 1);
        assert_eq!(
            local_draft.references[0].canonical_uri(),
            "thread://wb-home-01/rthr-home-1"
        );

        //    (b) Open remote thread & drop local thread into remote composer (independent draft key!).
        store.apply_remote_thread_opened(
            "wb-home-01".into(),
            remote_summary,
            TranscriptPage {
                thread_id: "rthr-home-1".into(),
                items: Vec::new(),
                earliest_seq: None,
                latest_seq: None,
                total_items: 0,
                has_more: false,
                payload_blobs: Vec::new(),
            },
            15,
        );
        let remote_draft_key = store
            .active_composer_draft_key()
            .expect("remote composer draft key");
        assert_eq!(remote_draft_key, "remote::wb-home-01::rthr-home-1");

        let local_ref = store.threads[0].to_reference();
        let remote_draft = store
            .attach_draft_reference(Some(&remote_draft_key), local_ref.clone())
            .expect("attach local ref into remote composer");
        assert_eq!(remote_draft.version, 1);
        assert_eq!(remote_draft.references, vec![local_ref]);
        // Local composer draft remains untouched.
        assert_eq!(store.draft_references_for(Some(&local_tid)), &[remote_ref]);

        // 4. Removing paired peer clears active remote view & host sidebar state.
        store.apply_paired_peer_removed("wb-home-01", Vec::new());
        assert!(store.paired_peers.is_empty());
        assert!(store.active_remote_thread.is_none());
        assert!(!store.remote_host_states.contains_key("wb-home-01"));

        // 5. Error operation parser extracts remote host ID cleanly.
        assert_eq!(
            extract_remote_error_host_id("LoadRemoteHostThreads(wb-home-01)"),
            Some("wb-home-01".to_string())
        );
        assert_eq!(
            extract_remote_error_host_id("OpenRemoteThread(wb-home-01/rthr-1)"),
            Some("wb-home-01".to_string())
        );
        assert_eq!(extract_remote_error_host_id("SaveDraft"), None);
    }

    #[test]
    fn wo_032_user_message_references_survive_optimistic_submit_and_core_receipt() {
        use workbench_core::model::{
            HarnessKind, SequencedTranscriptItem, SubmitOrigin, ThreadReference, TranscriptItem,
            WorkbenchStore,
        };

        // 1. In-memory / optimistic `submit_message` preserves attached references on both
        //    existing-thread follow-up and empty-state new thread creation, then clears draft chips.
        let mut store = WorkbenchStore::with_demo_data();
        let active_tid = store.active_thread_id.clone().expect("demo active thread");
        let ref_pi = ThreadReference::local("thr-physics", "出一道高二物理题", HarnessKind::Pi);
        let ref_remote =
            ThreadReference::remote("wb-office-01", "rthr-9", "远端压测报告", HarnessKind::Codex);
        store.attach_draft_reference(Some(&active_tid), ref_pi.clone());
        store.attach_draft_reference(Some(&active_tid), ref_remote.clone());
        assert_eq!(store.draft_references_for(Some(&active_tid)).len(), 2);

        let submitted_tid = store
            .submit_message("总结会话")
            .expect("submit follow-up message");
        assert_eq!(submitted_tid, active_tid);
        assert!(
            store.draft_references_for(Some(&active_tid)).is_empty(),
            "submitted draft references must be cleared"
        );
        let last_item = store
            .active_thread()
            .and_then(|t| t.transcript.last())
            .expect("appended user item");
        match last_item {
            TranscriptItem::UserMessage {
                content,
                references,
                ..
            } => {
                assert_eq!(content, "总结会话");
                assert_eq!(references, &vec![ref_pi.clone(), ref_remote.clone()]);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }

        // Empty-state new thread creation via `submit_message`.
        store.active_thread_id = None;
        store.attach_draft_reference(None, ref_pi.clone());
        let new_tid = store
            .submit_message("基于引用开新会话")
            .expect("submit new thread from empty state");
        assert!(store.draft_references_for(None).is_empty());
        let new_first = store
            .threads
            .iter()
            .find(|t| t.id == new_tid)
            .and_then(|t| t.transcript.first())
            .expect("new thread first message");
        match new_first {
            TranscriptItem::UserMessage {
                content,
                references,
                ..
            } => {
                assert_eq!(content, "基于引用开新会话");
                assert_eq!(references, &vec![ref_pi.clone()]);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }

        // 2. CoreRuntime `apply_prompt_submitted` receipt preserves references on the rendered
        //    bubble and clears matching draft version cleanly.
        let active_meta = store
            .threads
            .iter()
            .find(|t| t.id == new_tid)
            .cloned()
            .expect("active thread metadata");
        let p = store
            .attach_draft_reference(Some(&new_tid), ref_remote.clone())
            .expect("attach ref for core receipt");
        let user_item = SequencedTranscriptItem {
            item_seq: 2,
            item: TranscriptItem::user_with_references(
                "msg-core-2",
                "核对远端差异",
                "刚刚",
                vec![ref_remote.clone()],
            ),
        };
        let outcome = store.apply_prompt_submitted(
            active_meta,
            user_item,
            false,
            &SubmitOrigin::user(Some(&new_tid), p.version),
        );
        assert!(outcome.cleared_matching_draft);
        assert!(store.draft_references_for(Some(&new_tid)).is_empty());
        let idx = outcome.appended_index.expect("appended user index");
        match &store.active_thread().expect("active thread").transcript[idx] {
            TranscriptItem::UserMessage {
                content,
                references,
                ..
            } => {
                assert_eq!(content, "核对远端差异");
                assert_eq!(references, &vec![ref_remote]);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }
}
