//! Bounded GPUI <-> Rust Core command/event channel, monotonic sequence guard, and
//! dedicated background `CoreRuntime` worker thread (M1-01).
//!
//! All SQLite I/O runs strictly on the background `CoreRuntime` thread; GPUI interacts
//! exclusively via non-blocking `try_send` commands (with explicit `Backpressure` errors
//! and coalescing for collapsible draft saves) and async event consumption guarded by
//! [`EventSeqGuard`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use flume::{Receiver, Selector, Sender, TrySendError};

use crate::harness::codex::{
    CodexClient, CodexEvent, CodexLaunchConfig, CodexThreadStatus, CodexTurnStatus,
    ThreadResumeRequest, ThreadStartRequest, TurnStartRequest,
};
use crate::harness::{HarnessError, codex_reasoning_effort};
use crate::model::{
    HarnessKind, InitialStoreSnapshot, InteractionResolution, ModelOption, PayloadBlobKind,
    PayloadBlobMeta, PayloadSlice, PayloadSliceRange, SequencedTranscriptItem, StopTurnOutcome,
    ThinkingLevel, ThreadRunState, ThreadSearchPage, ThreadSummary, TranscriptItem, TranscriptPage,
    TurnMetrics, WorkspaceProject,
};
use crate::process::{ProcessTreeSampler, ProcessTreeTelemetry};
use crate::store::{InteractionResolveAction, WorkbenchDb, unix_epoch_ms};

/// Default bounded capacity for UI -> Core commands.
pub const DEFAULT_COMMAND_CHANNEL_CAPACITY: usize = 256;
/// Default bounded capacity for Core -> UI sequenced events.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 1024;
const ACTIVE_MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Factory used by [`CoreRuntime`] to lazily create a [`CodexClient`] on first demand.
pub type CodexClientFactory = Arc<dyn Fn() -> Result<CodexClient, HarnessError> + Send + Sync>;

/// Controls how [`CoreRuntime`] lazily spawns `codex app-server --stdio`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CoreCodexMode {
    /// Persistence-only mode: never spawns Codex on `SubmitPrompt` (preserves pure SQLite tests).
    #[default]
    Disabled,
    /// Production lazy mode: discovers `codex.exe` (`override_path` -> `WORKBENCH_CODEX_PATH`
    /// -> `PATH` -> WindowsApps -> plugin-appserver) only on the first Codex prompt or `RefreshModels`.
    AutoDiscover { override_path: Option<PathBuf> },
    /// Explicit launch command (for custom binaries or subprocess integration fixtures).
    CustomLaunch(CodexLaunchConfig),
}

/// Configuration for [`CoreRuntime`] bounded channel capacities and lazy Harness launch mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreRuntimeConfig {
    pub command_channel_capacity: usize,
    pub event_channel_capacity: usize,
    pub codex_mode: CoreCodexMode,
}

impl Default for CoreRuntimeConfig {
    fn default() -> Self {
        Self {
            command_channel_capacity: DEFAULT_COMMAND_CHANNEL_CAPACITY,
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
            codex_mode: CoreCodexMode::Disabled,
        }
    }
}

impl CoreRuntimeConfig {
    pub fn with_codex_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.codex_mode = CoreCodexMode::AutoDiscover { override_path };
        self
    }

    pub fn with_codex_launch(mut self, launch: CodexLaunchConfig) -> Self {
        self.codex_mode = CoreCodexMode::CustomLaunch(launch);
        self
    }
}

/// Explicitly typed commands dispatched from GPUI to the Rust core runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    LoadInitialState {
        thread_page_size: usize,
    },
    OpenWorkspace {
        path: String,
    },
    CreateThread {
        workspace_id: String,
        title: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        native_session_id: Option<String>,
    },
    SelectThread {
        thread_id: String,
        tail_limit: usize,
    },
    SearchThreads {
        query: String,
        inbox_only: bool,
        page: usize,
        page_size: usize,
    },
    LoadOlderTranscriptPage {
        thread_id: String,
        before_seq: i64,
        limit: usize,
    },
    LoadPayloadChunk {
        item_id: String,
        range: PayloadSliceRange,
    },
    /// Collapsible command: under channel backpressure, the newest text for the same key
    /// overwrites any older unsaved draft instead of blocking or dropping edits.
    SaveDraft {
        thread_id_or_empty: String,
        text: String,
    },
    UpdateThreadConfig {
        thread_id: String,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    },
    UpdateNativeSessionId {
        thread_id: String,
        native_session_id: Option<String>,
    },
    SubmitPrompt {
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    },
    StopTurn {
        thread_id: String,
    },
    ResolveApproval {
        thread_id: String,
        interaction_id: String,
        approved: bool,
        note: Option<String>,
    },
    ResolveQuestion {
        thread_id: String,
        interaction_id: String,
        selected_options: Vec<String>,
        free_text: Option<String>,
    },
    CancelQuestion {
        thread_id: String,
        interaction_id: String,
    },
    AppendTranscriptItem {
        thread_id: String,
        item: Box<TranscriptItem>,
    },
    PutPayloadBlob {
        thread_id: String,
        item_id: String,
        kind: PayloadBlobKind,
        content: String,
    },
    /// Lazily initializes `harness` (if needed) and fetches its live model catalog (`model/list`).
    RefreshModels {
        harness: HarnessKind,
    },
    /// Samples `app.exe` and any managed Job Object descendant processes without spawning a Harness.
    SampleMemoryTelemetry,
    Shutdown,
}

impl UiCommand {
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::LoadInitialState { .. } => "LoadInitialState",
            Self::OpenWorkspace { .. } => "OpenWorkspace",
            Self::CreateThread { .. } => "CreateThread",
            Self::SelectThread { .. } => "SelectThread",
            Self::SearchThreads { .. } => "SearchThreads",
            Self::LoadOlderTranscriptPage { .. } => "LoadOlderTranscriptPage",
            Self::LoadPayloadChunk { .. } => "LoadPayloadChunk",
            Self::SaveDraft { .. } => "SaveDraft",
            Self::UpdateThreadConfig { .. } => "UpdateThreadConfig",
            Self::UpdateNativeSessionId { .. } => "UpdateNativeSessionId",
            Self::SubmitPrompt { .. } => "SubmitPrompt",
            Self::StopTurn { .. } => "StopTurn",
            Self::ResolveApproval { .. } => "ResolveApproval",
            Self::ResolveQuestion { .. } => "ResolveQuestion",
            Self::CancelQuestion { .. } => "CancelQuestion",
            Self::AppendTranscriptItem { .. } => "AppendTranscriptItem",
            Self::PutPayloadBlob { .. } => "PutPayloadBlob",
            Self::RefreshModels { .. } => "RefreshModels",
            Self::SampleMemoryTelemetry => "SampleMemoryTelemetry",
            Self::Shutdown => "Shutdown",
        }
    }
}

/// Structured events emitted by the Rust core runtime back to GPUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    InitialStateLoaded(InitialStoreSnapshot),
    WorkspaceOpened {
        project: WorkspaceProject,
        projects: Vec<WorkspaceProject>,
    },
    ThreadCreated {
        thread: ThreadSummary,
        tail_page: TranscriptPage,
    },
    ThreadSelected {
        thread: ThreadSummary,
        tail_page: TranscriptPage,
        draft: Option<String>,
    },
    SearchResults(ThreadSearchPage),
    OlderTranscriptPageLoaded(TranscriptPage),
    PayloadChunkLoaded(PayloadSlice),
    DraftSaved {
        thread_id_or_empty: String,
        saved_len: usize,
    },
    ThreadConfigUpdated {
        thread_id: String,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    },
    NativeSessionUpdated {
        thread_id: String,
        native_session_id: Option<String>,
    },
    PromptSubmitted {
        thread: ThreadSummary,
        user_item: SequencedTranscriptItem,
        created_new_thread: bool,
    },
    TurnStopped {
        updated_thread: ThreadSummary,
        outcome: StopTurnOutcome,
        notice_item: SequencedTranscriptItem,
    },
    InteractionResolved {
        updated_thread: ThreadSummary,
        interaction_id: String,
        resolution: InteractionResolution,
    },
    TranscriptItemAppended {
        thread_id: String,
        item: SequencedTranscriptItem,
    },
    PayloadBlobStored {
        meta: PayloadBlobMeta,
    },
    /// Live model list returned by `model/list` on a Harness server.
    ModelsLoaded {
        harness: HarnessKind,
        models: Vec<ModelOption>,
    },
    /// Real Windows private working set breakdown for `app.exe` + managed Job Object process tree.
    MemoryTelemetryUpdated(ProcessTreeTelemetry),
    /// Live run state + turn metrics transition persisted to SQLite.
    ThreadStateUpdated {
        thread_id: String,
        state: ThreadRunState,
        turn_metrics: TurnMetrics,
    },
    /// Incremental elapsed-time or token-usage update for the 11 DIP composer status row.
    TurnMetricsUpdated {
        thread_id: String,
        turn_metrics: TurnMetrics,
    },
    /// Started or completed transcript item persisted/upserted in SQLite.
    TranscriptItemUpserted {
        thread_id: String,
        item: SequencedTranscriptItem,
    },
    /// Streaming assistant prose delta (`item/agentMessage/delta`).
    StreamTextDelta {
        thread_id: String,
        item_id: String,
        delta: String,
    },
    /// Streaming reasoning summary or raw text delta.
    ReasoningDelta {
        thread_id: String,
        item_id: String,
        delta: String,
        is_summary: bool,
    },
    /// Streaming command or file-change tool output delta.
    ToolOutputDelta {
        thread_id: String,
        item_id: String,
        delta: String,
    },
    Error {
        operation: String,
        message: String,
    },
    ShutdownComplete,
}

impl CoreEvent {
    fn is_coalescable_notification(&self) -> bool {
        matches!(
            self,
            Self::DraftSaved { .. } | Self::MemoryTelemetryUpdated(_)
        )
    }
}

/// Core event stamped with a strictly monotonically increasing sequence number (`>= 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequencedEvent {
    pub seq: u64,
    pub event: CoreEvent,
}

/// Thread-safe strictly monotonic sequence number generator (`1, 2, 3, ...`).
#[derive(Debug, Default)]
pub struct SeqGenerator {
    next: AtomicU64,
}

impl SeqGenerator {
    pub const fn new() -> Self {
        Self {
            next: AtomicU64::new(1),
        }
    }

    pub fn next_seq(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    pub fn current(&self) -> u64 {
        self.next.load(Ordering::Relaxed).saturating_sub(1)
    }
}

/// View-side state synchronization guard rejecting duplicate or out-of-order events (`seq <= last_applied_seq`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventSeqGuard {
    last_applied_seq: u64,
    dropped_out_of_order: u64,
}

impl EventSeqGuard {
    pub const fn new() -> Self {
        Self {
            last_applied_seq: 0,
            dropped_out_of_order: 0,
        }
    }

    /// Accepts `event` iff `event.seq > self.last_applied_seq`; otherwise increments
    /// `dropped_out_of_order` and returns `None`.
    pub fn accept(&mut self, event: SequencedEvent) -> Option<SequencedEvent> {
        if self.accept_seq(event.seq) {
            Some(event)
        } else {
            None
        }
    }

    /// Low-level check accepting strictly increasing non-zero `seq` numbers.
    pub fn accept_seq(&mut self, seq: u64) -> bool {
        if seq == 0 || seq <= self.last_applied_seq {
            self.dropped_out_of_order = self.dropped_out_of_order.saturating_add(1);
            false
        } else {
            self.last_applied_seq = seq;
            true
        }
    }

    pub const fn last_applied_seq(&self) -> u64 {
        self.last_applied_seq
    }

    pub const fn dropped_out_of_order(&self) -> u64 {
        self.dropped_out_of_order
    }
}

/// Disposition returned by non-blocking [`CoreCommandSender::try_send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendDisposition {
    /// Command entered the bounded FIFO channel directly.
    Queued,
    /// Bounded channel was full; collapsible command (`SaveDraft`) was merged into the
    /// latest-value slot and will be flushed by the worker without blocking the UI thread.
    Coalesced,
}

/// Error returned when a non-blocking command dispatch cannot be accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandSendError {
    /// Bounded command channel is at capacity for a non-collapsible command.
    Backpressure {
        command: Box<UiCommand>,
        capacity: usize,
    },
    /// Background core runtime has shut down and dropped its receiver.
    Disconnected,
}

impl fmt::Display for CommandSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backpressure { command, capacity } => write!(
                f,
                "core command channel full (capacity={capacity}) while sending {}",
                command.kind_name()
            ),
            Self::Disconnected => write!(f, "core runtime disconnected"),
        }
    }
}

impl std::error::Error for CommandSendError {}

/// Runtime backpressure and coalescing counters exposed for diagnostics and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeChannelMetrics {
    pub backpressure_rejections: u64,
    pub coalesced_drafts: u64,
    pub dropped_events_backpressure: u64,
}

#[derive(Default)]
struct SharedChannelState {
    coalesced_drafts: Mutex<BTreeMap<String, String>>,
    backpressure_rejections: AtomicU64,
    coalesced_draft_count: AtomicU64,
    dropped_events_backpressure: AtomicU64,
    shutdown_requested: AtomicBool,
}

impl SharedChannelState {
    fn metrics(&self) -> RuntimeChannelMetrics {
        RuntimeChannelMetrics {
            backpressure_rejections: self.backpressure_rejections.load(Ordering::Relaxed),
            coalesced_drafts: self.coalesced_draft_count.load(Ordering::Relaxed),
            dropped_events_backpressure: self.dropped_events_backpressure.load(Ordering::Relaxed),
        }
    }

    fn stash_draft(&self, key: String, text: String) {
        if let Ok(mut guard) = self.coalesced_drafts.lock() {
            guard.insert(key, text);
        }
        self.coalesced_draft_count.fetch_add(1, Ordering::Relaxed);
    }

    fn take_coalesced_drafts(&self) -> BTreeMap<String, String> {
        self.coalesced_drafts
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }
}

/// Non-blocking bounded command sender owned by the GPUI UI layer.
#[derive(Clone)]
pub struct CoreCommandSender {
    cmd_tx: Sender<UiCommand>,
    capacity: usize,
    shared: Arc<SharedChannelState>,
}

impl CoreCommandSender {
    fn new(
        cmd_tx: Sender<UiCommand>,
        capacity: usize,
        shared: Arc<SharedChannelState>,
    ) -> Self {
        Self {
            cmd_tx,
            capacity,
            shared,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn metrics(&self) -> RuntimeChannelMetrics {
        self.shared.metrics()
    }

    /// Sends `command` without ever blocking the calling UI thread.
    ///
    /// - When the bounded queue has room, pushes directly and returns `Ok(SendDisposition::Queued)`.
    /// - When full and `command` is [`UiCommand::SaveDraft`], coalesces into the latest-value
    ///   draft map and returns `Ok(SendDisposition::Coalesced)`.
    /// - When full for any non-collapsible command, increments `backpressure_rejections` and
    ///   returns `Err(CommandSendError::Backpressure { .. })`.
    pub fn try_send(&self, command: UiCommand) -> Result<SendDisposition, CommandSendError> {
        match self.cmd_tx.try_send(command) {
            Ok(()) => Ok(SendDisposition::Queued),
            Err(TrySendError::Full(UiCommand::SaveDraft {
                thread_id_or_empty,
                text,
            })) => {
                self.shared.stash_draft(thread_id_or_empty, text);
                Ok(SendDisposition::Coalesced)
            }
            Err(TrySendError::Full(cmd)) => {
                self.shared
                    .backpressure_rejections
                    .fetch_add(1, Ordering::Relaxed);
                Err(CommandSendError::Backpressure {
                    command: Box::new(cmd),
                    capacity: self.capacity,
                })
            }
            Err(TrySendError::Disconnected(_)) => Err(CommandSendError::Disconnected),
        }
    }
}

/// Receiver end of the Core -> UI bounded event channel, supporting both non-blocking
/// polling and zero-polling async consumption inside GPUI `cx.spawn`.
#[derive(Clone)]
pub struct CoreEventReceiver {
    event_rx: Receiver<SequencedEvent>,
}

impl CoreEventReceiver {
    pub fn try_recv(&self) -> Option<SequencedEvent> {
        self.event_rx.try_recv().ok()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<SequencedEvent> {
        self.event_rx.recv_timeout(timeout).ok()
    }

    /// Suspends asynchronously until the next [`SequencedEvent`] arrives or the core disconnects.
    pub async fn recv_async(&self) -> Option<SequencedEvent> {
        self.event_rx.recv_async().await.ok()
    }

    /// Drains all immediately available queued events without blocking.
    pub fn drain_ready(&self) -> Vec<SequencedEvent> {
        let mut batch = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            batch.push(ev);
        }
        batch
    }
}

/// Handle to a running background [`CoreRuntime`] worker thread.
pub struct CoreHandle {
    sender: CoreCommandSender,
    receiver: CoreEventReceiver,
    worker: Option<JoinHandle<()>>,
}

impl CoreHandle {
    pub fn sender(&self) -> &CoreCommandSender {
        &self.sender
    }

    pub fn receiver(&self) -> &CoreEventReceiver {
        &self.receiver
    }

    pub fn clone_receiver(&self) -> CoreEventReceiver {
        self.receiver.clone()
    }

    pub fn try_send(&self, command: UiCommand) -> Result<SendDisposition, CommandSendError> {
        self.sender.try_send(command)
    }

    pub fn try_recv_event(&self) -> Option<SequencedEvent> {
        self.receiver.try_recv()
    }

    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<SequencedEvent> {
        self.receiver.recv_timeout(timeout)
    }

    pub fn metrics(&self) -> RuntimeChannelMetrics {
        self.sender.metrics()
    }

    /// Requests background worker shutdown without blocking the UI thread.
    pub fn request_shutdown(&self) {
        self.sender
            .shared
            .shutdown_requested
            .store(true, Ordering::Release);
        let _ = self.sender.cmd_tx.try_send(UiCommand::Shutdown);
    }

    /// Requests graceful shutdown and joins the background worker thread.
    pub fn shutdown(mut self) {
        self.sender
            .shared
            .shutdown_requested
            .store(true, Ordering::Release);
        let _ = self
            .sender
            .cmd_tx
            .send_timeout(UiCommand::Shutdown, Duration::from_secs(2));
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CoreHandle {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(handle) = self.worker.take() {
            // Best-effort join only if we aren't dropping from inside the worker itself.
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

enum DbSource {
    File(PathBuf),
    InMemory,
}

/// Dedicated background Rust core runtime owning SQLite I/O and monotonic event emission.
pub struct CoreRuntime;

impl CoreRuntime {
    /// Spawns a background core runtime backed by a file SQLite database at `db_path`.
    ///
    /// Opening the database and applying WAL/migrations happens inside the background thread
    /// so GPUI startup never blocks on disk I/O.
    pub fn spawn_file(db_path: PathBuf, config: CoreRuntimeConfig) -> CoreHandle {
        let factory = factory_from_mode(&config.codex_mode);
        Self::spawn_inner(DbSource::File(db_path), config, factory)
    }

    /// Spawns a background core runtime backed by an in-memory SQLite database.
    pub fn spawn_in_memory(config: CoreRuntimeConfig) -> CoreHandle {
        let factory = factory_from_mode(&config.codex_mode);
        Self::spawn_inner(DbSource::InMemory, config, factory)
    }

    /// Spawns a file-backed core runtime with an explicit lazy [`CodexClientFactory`]
    /// (enables deterministic mock stdio tests exercising lazy startup, cold resume, and streaming).
    pub fn spawn_file_with_codex_factory(
        db_path: PathBuf,
        config: CoreRuntimeConfig,
        factory: CodexClientFactory,
    ) -> CoreHandle {
        Self::spawn_inner(DbSource::File(db_path), config, Some(factory))
    }

    fn spawn_inner(
        source: DbSource,
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
    ) -> CoreHandle {
        let cmd_cap = config.command_channel_capacity.max(1);
        let ev_cap = config.event_channel_capacity.max(1);
        let (cmd_tx, cmd_rx) = flume::bounded::<UiCommand>(cmd_cap);
        let (ev_tx, ev_rx) = flume::bounded::<SequencedEvent>(ev_cap);
        let shared = Arc::new(SharedChannelState::default());
        let worker_shared = Arc::clone(&shared);

        let worker = thread::Builder::new()
            .name("workbench-core-runtime".to_string())
            .spawn(move || {
                run_worker_loop(source, cmd_rx, ev_tx, worker_shared, codex_factory);
            })
            .expect("failed to spawn workbench-core-runtime thread");

        CoreHandle {
            sender: CoreCommandSender::new(cmd_tx, cmd_cap, shared),
            receiver: CoreEventReceiver { event_rx: ev_rx },
            worker: Some(worker),
        }
    }
}

fn factory_from_mode(mode: &CoreCodexMode) -> Option<CodexClientFactory> {
    match mode {
        CoreCodexMode::Disabled => None,
        CoreCodexMode::AutoDiscover { override_path } => {
            let override_path = override_path.clone();
            Some(Arc::new(move || {
                let launch = CodexLaunchConfig::discover(override_path.as_deref())?;
                CodexClient::spawn(&launch, None)
            }))
        }
        CoreCodexMode::CustomLaunch(launch) => {
            let launch = launch.clone();
            Some(Arc::new(move || CodexClient::spawn(&launch, None)))
        }
    }
}

fn emit_event(
    seq_gen: &SeqGenerator,
    ev_tx: &Sender<SequencedEvent>,
    shared: &SharedChannelState,
    event: CoreEvent,
) {
    let is_coalescable = event.is_coalescable_notification();
    let sequenced = SequencedEvent {
        seq: seq_gen.next_seq(),
        event,
    };
    match ev_tx.try_send(sequenced) {
        Ok(()) => {}
        Err(TrySendError::Full(sequenced)) => {
            if is_coalescable
                || ev_tx
                    .send_timeout(sequenced, Duration::from_millis(50))
                    .is_err()
            {
                shared
                    .dropped_events_backpressure
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

fn flush_coalesced_drafts(
    db: &mut WorkbenchDb,
    seq_gen: &SeqGenerator,
    ev_tx: &Sender<SequencedEvent>,
    shared: &SharedChannelState,
) {
    let pending = shared.take_coalesced_drafts();
    let now = unix_epoch_ms();
    for (key, text) in pending {
        let opt_tid = if key.is_empty() {
            None
        } else {
            Some(key.as_str())
        };
        match db.save_draft(opt_tid, &text, now) {
            Ok(()) => emit_event(
                seq_gen,
                ev_tx,
                shared,
                CoreEvent::DraftSaved {
                    thread_id_or_empty: key,
                    saved_len: text.len(),
                },
            ),
            Err(err) => emit_event(
                seq_gen,
                ev_tx,
                shared,
                CoreEvent::Error {
                    operation: "SaveDraft(coalesced)".into(),
                    message: err.to_string(),
                },
            ),
        }
    }
}

struct ActiveCodexTurn {
    native_thread_id: String,
    turn_id: String,
    started_at: Instant,
    last_elapsed_secs: u64,
    turn_metrics: TurnMetrics,
    in_flight_text: HashMap<String, String>,
    in_flight_reasoning: HashMap<String, String>,
    in_flight_tool_output: HashMap<String, String>,
}

enum WorkerInput {
    Command(Result<UiCommand, flume::RecvError>),
    Codex(Result<CodexEvent, flume::RecvError>),
}

struct CoreWorker {
    db: WorkbenchDb,
    seq_gen: SeqGenerator,
    ev_tx: Sender<SequencedEvent>,
    shared: Arc<SharedChannelState>,
    codex_factory: Option<CodexClientFactory>,
    codex_client: Option<CodexClient>,
    native_to_local_thread: HashMap<String, String>,
    attached_native_threads: HashSet<String>,
    active_turns: HashMap<String, ActiveCodexTurn>,
    memory_sampler: ProcessTreeSampler,
    last_memory_sample_at: Instant,
    notice_seq: u64,
}

impl CoreWorker {
    fn emit(&self, event: CoreEvent) {
        emit_event(&self.seq_gen, &self.ev_tx, &self.shared, event);
    }

    fn next_notice_id(&mut self, prefix: &str) -> String {
        self.notice_seq = self.notice_seq.saturating_add(1);
        format!("{prefix}-{:x}-{}", unix_epoch_ms(), self.notice_seq)
    }

    fn flush_drafts(&mut self) {
        flush_coalesced_drafts(&mut self.db, &self.seq_gen, &self.ev_tx, &self.shared);
    }

    fn sample_and_emit_memory(&mut self) {
        let (root_pid, pids) = match self.codex_client.as_ref() {
            Some(client) => {
                let root = client.root_pid();
                let alive = client.alive_pids().unwrap_or_default();
                (root, alive)
            }
            None => (None, Vec::new()),
        };
        if let Ok(telemetry) = self.memory_sampler.sample(root_pid, &pids) {
            self.last_memory_sample_at = Instant::now();
            self.emit(CoreEvent::MemoryTelemetryUpdated(telemetry));
        }
    }

    fn ensure_codex_client(&mut self) -> Result<&CodexClient, HarnessError> {
        if self.codex_client.is_none() {
            let Some(ref factory) = self.codex_factory else {
                return Err(HarnessError::new("Codex 适配器未启用"));
            };
            let client = factory()?;
            client.initialize()?;
            self.codex_client = Some(client);
            self.attached_native_threads.clear();
            self.sample_and_emit_memory();
        }
        Ok(self.codex_client.as_ref().expect("codex client present"))
    }

    fn shutdown_codex(&mut self) {
        if let Some(mut client) = self.codex_client.take() {
            let _ = client.shutdown(Duration::from_secs(3));
            self.attached_native_threads.clear();
            self.active_turns.clear();
        }
    }

    fn tick_timers(&mut self) {
        let now = unix_epoch_ms();
        let mut metrics_updates = Vec::new();
        for (local_tid, turn) in &mut self.active_turns {
            let elapsed = turn.started_at.elapsed().as_secs();
            if elapsed > turn.last_elapsed_secs {
                turn.last_elapsed_secs = elapsed;
                turn.turn_metrics.elapsed_secs = Some(elapsed);
                metrics_updates.push((local_tid.clone(), turn.turn_metrics.clone()));
            }
        }
        for (tid, metrics) in metrics_updates {
            let _ = self.db.update_thread_turn_metrics(&tid, &metrics, now);
            self.emit(CoreEvent::TurnMetricsUpdated {
                thread_id: tid,
                turn_metrics: metrics,
            });
        }

        if self.codex_client.is_some()
            && self.last_memory_sample_at.elapsed() >= ACTIVE_MEMORY_POLL_INTERVAL
        {
            self.sample_and_emit_memory();
        }
    }

    fn dispatch_codex_prompt(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    ) {
        if self.codex_factory.is_none() {
            return;
        }
        let now = unix_epoch_ms();
        let cwd = self
            .db
            .get_project_path(&thread.workspace_id)
            .ok()
            .flatten();
        let effective_model = model_id.or_else(|| thread.model_id.clone());
        let effective_thinking = thinking_level.or(thread.thinking_level);
        let effort = codex_reasoning_effort(effective_thinking).map(str::to_string);

        let setup_res: Result<(String, String), HarnessError> = (|| {
            let existing_native = thread.native_session_id.clone();
            let already_attached = existing_native
                .as_ref()
                .is_some_and(|id| self.attached_native_threads.contains(id));

            let client = self.ensure_codex_client()?;
            let native_tid = match existing_native {
                Some(native_id) if already_attached => native_id,
                Some(native_id) => {
                    let resumed = client.thread_resume(&ThreadResumeRequest {
                        thread_id: native_id,
                        cwd: cwd.clone(),
                        model: effective_model.clone(),
                        exclude_turns: true,
                    })?;
                    self.attached_native_threads
                        .insert(resumed.thread_id.clone());
                    resumed.thread_id
                }
                None => {
                    let started = client.thread_start(&ThreadStartRequest {
                        cwd: cwd.clone(),
                        model: effective_model.clone(),
                        ..Default::default()
                    })?;
                    let _ = self.db.update_thread_native_session(
                        &thread.id,
                        Some(&started.thread_id),
                        now,
                    );
                    let _ = self.db.append_journal_event(
                        Some(&thread.id),
                        "codex.thread.started",
                        &serde_json::json!({ "native_session_id": started.thread_id }).to_string(),
                        now,
                    );
                    self.emit(CoreEvent::NativeSessionUpdated {
                        thread_id: thread.id.clone(),
                        native_session_id: Some(started.thread_id.clone()),
                    });
                    self.attached_native_threads
                        .insert(started.thread_id.clone());
                    started.thread_id
                }
            };

            let client = self.codex_client.as_ref().expect("codex client ready");
            let turn = client.turn_start(&TurnStartRequest {
                thread_id: native_tid.clone(),
                input_text: content.to_string(),
                model: effective_model.clone(),
                effort,
                cwd,
            })?;
            Ok((native_tid, turn.turn_id))
        })();

        match setup_res {
            Ok((native_tid, turn_id)) => {
                self.native_to_local_thread
                    .insert(native_tid.clone(), thread.id.clone());
                let metrics = TurnMetrics {
                    elapsed_secs: Some(0),
                    context_used_tokens: thread.turn_metrics.context_used_tokens,
                    context_window_tokens: thread.turn_metrics.context_window_tokens,
                };
                self.active_turns.insert(
                    thread.id.clone(),
                    ActiveCodexTurn {
                        native_thread_id: native_tid,
                        turn_id,
                        started_at: Instant::now(),
                        last_elapsed_secs: 0,
                        turn_metrics: metrics.clone(),
                        in_flight_text: HashMap::new(),
                        in_flight_reasoning: HashMap::new(),
                        in_flight_tool_output: HashMap::new(),
                    },
                );
                let running = ThreadRunState::Running {
                    action_summary: "Codex 正在思考与执行…".to_string(),
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&thread.id, &running, &metrics, now);
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: running,
                    turn_metrics: metrics,
                });
            }
            Err(err) => {
                let idle = ThreadRunState::Idle;
                let _ = self.db.update_thread_state_and_metrics(
                    &thread.id,
                    &idle,
                    &thread.turn_metrics,
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: idle,
                    turn_metrics: thread.turn_metrics.clone(),
                });
                let notice = TranscriptItem::system_notice(
                    self.next_notice_id("codex-err"),
                    format!("Codex 启动/派发失败：{}", err.message),
                    "刚刚",
                );
                if let Ok(item_seq) = self.db.append_transcript_item(&thread.id, &notice, now) {
                    self.emit(CoreEvent::TranscriptItemAppended {
                        thread_id: thread.id.clone(),
                        item: SequencedTranscriptItem {
                            item_seq,
                            item: notice,
                        },
                    });
                }
                self.emit(CoreEvent::Error {
                    operation: "CodexSubmitPrompt".into(),
                    message: err.message,
                });
            }
        }
    }

    fn resolve_local_thread_id(&self, native_thread_id: &str) -> Option<String> {
        self.native_to_local_thread.get(native_thread_id).cloned()
    }

    fn persist_and_emit_notice(&mut self, local_tid: &str, prefix: &str, text: String, now: i64) {
        let notice = TranscriptItem::system_notice(self.next_notice_id(prefix), text, "刚刚");
        if let Ok(item_seq) = self.db.append_transcript_item(local_tid, &notice, now) {
            self.emit(CoreEvent::TranscriptItemAppended {
                thread_id: local_tid.to_string(),
                item: SequencedTranscriptItem {
                    item_seq,
                    item: notice,
                },
            });
        }
    }

    fn handle_codex_event(&mut self, event: CodexEvent) {
        let now = unix_epoch_ms();
        match event {
            CodexEvent::TurnStarted {
                thread_id: native_tid,
                turn_id,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                let metrics = if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.turn_id = turn_id.clone();
                    turn.started_at = Instant::now();
                    turn.last_elapsed_secs = 0;
                    turn.turn_metrics.elapsed_secs = Some(0);
                    turn.turn_metrics.clone()
                } else {
                    TurnMetrics {
                        elapsed_secs: Some(0),
                        ..TurnMetrics::empty()
                    }
                };
                let state = ThreadRunState::Running {
                    action_summary: "Codex 正在执行回合…".to_string(),
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&local_tid, &state, &metrics, now);
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "codex.turn.started",
                    &serde_json::json!({ "turn_id": turn_id }).to_string(),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: local_tid,
                    state,
                    turn_metrics: metrics,
                });
            }
            CodexEvent::ItemStarted {
                thread_id: native_tid,
                item,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if let Some(summary) = item.running_action_summary() {
                    let metrics = self
                        .active_turns
                        .get(&local_tid)
                        .map(|t| t.turn_metrics.clone())
                        .unwrap_or_else(TurnMetrics::empty);
                    let state = ThreadRunState::Running {
                        action_summary: summary,
                    };
                    let _ = self
                        .db
                        .update_thread_state_and_metrics(&local_tid, &state, &metrics, now);
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: local_tid.clone(),
                        state,
                        turn_metrics: metrics,
                    });
                }
                if let Some(t_item) = item.to_transcript_item(false, None)
                    && let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &t_item, now)
                {
                    if let Some(meta) = blob_meta {
                        self.emit(CoreEvent::PayloadBlobStored { meta });
                    }
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid,
                        item: seq_item,
                    });
                }
            }
            CodexEvent::AgentMessageDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.in_flight_text
                        .entry(item_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::StreamTextDelta {
                    thread_id: local_tid,
                    item_id,
                    delta,
                });
            }
            CodexEvent::ReasoningSummaryTextDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.in_flight_reasoning
                        .entry(item_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::ReasoningDelta {
                    thread_id: local_tid,
                    item_id,
                    delta,
                    is_summary: true,
                });
            }
            CodexEvent::ReasoningTextDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.in_flight_reasoning
                        .entry(item_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::ReasoningDelta {
                    thread_id: local_tid,
                    item_id,
                    delta,
                    is_summary: false,
                });
            }
            CodexEvent::CommandOutputDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            }
            | CodexEvent::FileChangeOutputDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.in_flight_tool_output
                        .entry(item_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::ToolOutputDelta {
                    thread_id: local_tid,
                    item_id,
                    delta,
                });
            }
            CodexEvent::ItemCompleted {
                thread_id: native_tid,
                item,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                let item_id = item.id().to_string();
                let accumulated = self.active_turns.get_mut(&local_tid).and_then(|turn| {
                    turn.in_flight_text
                        .remove(&item_id)
                        .or_else(|| turn.in_flight_reasoning.remove(&item_id))
                        .or_else(|| turn.in_flight_tool_output.remove(&item_id))
                });
                if let Some(t_item) = item.to_transcript_item(true, accumulated.as_deref())
                    && let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &t_item, now)
                {
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "codex.item.completed",
                        &serde_json::json!({
                            "item_id": seq_item.item.id(),
                            "item_seq": seq_item.item_seq,
                        })
                        .to_string(),
                        now,
                    );
                    if let Some(meta) = blob_meta {
                        self.emit(CoreEvent::PayloadBlobStored { meta });
                    }
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid,
                        item: seq_item,
                    });
                }
            }
            CodexEvent::TokenUsageUpdated {
                thread_id: native_tid,
                context_used_tokens,
                context_window_tokens,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                let metrics = if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    if let Some(used) = context_used_tokens {
                        turn.turn_metrics.context_used_tokens = Some(used);
                    }
                    if let Some(win) = context_window_tokens {
                        turn.turn_metrics.context_window_tokens = Some(win);
                    }
                    turn.turn_metrics.clone()
                } else {
                    let mut existing = self
                        .db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .map(|t| t.turn_metrics)
                        .unwrap_or_else(TurnMetrics::empty);
                    if let Some(used) = context_used_tokens {
                        existing.context_used_tokens = Some(used);
                    }
                    if let Some(win) = context_window_tokens {
                        existing.context_window_tokens = Some(win);
                    }
                    existing
                };
                let _ = self.db.update_thread_turn_metrics(&local_tid, &metrics, now);
                self.emit(CoreEvent::TurnMetricsUpdated {
                    thread_id: local_tid,
                    turn_metrics: metrics,
                });
            }
            CodexEvent::ThreadStatusChanged {
                thread_id: native_tid,
                status,
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                let next_state = match status {
                    CodexThreadStatus::Active {
                        waiting_on_approval: true,
                        ..
                    }
                    | CodexThreadStatus::Active {
                        waiting_on_user_input: true,
                        ..
                    } => Some(ThreadRunState::NeedsAttention),
                    CodexThreadStatus::Active { .. } => {
                        if self.active_turns.contains_key(&local_tid) {
                            None
                        } else {
                            Some(ThreadRunState::Running {
                                action_summary: "Codex 运行中…".to_string(),
                            })
                        }
                    }
                    CodexThreadStatus::SystemError => Some(ThreadRunState::Idle),
                    CodexThreadStatus::Idle | CodexThreadStatus::NotLoaded => None,
                };
                if let Some(state) = next_state {
                    let metrics = self
                        .active_turns
                        .get(&local_tid)
                        .map(|t| t.turn_metrics.clone())
                        .or_else(|| {
                            self.db
                                .get_thread_metadata(&local_tid, now)
                                .ok()
                                .flatten()
                                .map(|t| t.turn_metrics)
                        })
                        .unwrap_or_else(TurnMetrics::empty);
                    let _ = self
                        .db
                        .update_thread_state_and_metrics(&local_tid, &state, &metrics, now);
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: local_tid,
                        state,
                        turn_metrics: metrics,
                    });
                }
            }
            CodexEvent::TurnCompleted {
                thread_id: native_tid,
                turn_id,
                status,
                duration_ms,
                error_message,
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                let finished_turn = self.active_turns.remove(&local_tid);
                let mut metrics = finished_turn
                    .as_ref()
                    .map(|t| t.turn_metrics.clone())
                    .or_else(|| {
                        self.db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .map(|t| t.turn_metrics)
                    })
                    .unwrap_or_else(TurnMetrics::empty);
                if let Some(ms) = duration_ms {
                    metrics.elapsed_secs = Some(ms.div_ceil(1000));
                } else if let Some(ref turn) = finished_turn {
                    metrics.elapsed_secs = Some(turn.started_at.elapsed().as_secs());
                }

                // Flush any partial streamed assistant messages not yet closed by item/completed.
                if let Some(turn) = finished_turn {
                    for (item_id, partial_text) in turn.in_flight_text {
                        if partial_text.is_empty() {
                            continue;
                        }
                        let finalized =
                            TranscriptItem::assistant(item_id, partial_text, "刚刚", false);
                        if let Ok((seq_item, _)) =
                            self.db.upsert_transcript_item(&local_tid, &finalized, now)
                        {
                            self.emit(CoreEvent::TranscriptItemUpserted {
                                thread_id: local_tid.clone(),
                                item: seq_item,
                            });
                        }
                    }
                }

                let final_state = match status {
                    CodexTurnStatus::Completed => ThreadRunState::Completed,
                    CodexTurnStatus::Interrupted | CodexTurnStatus::Failed => ThreadRunState::Idle,
                    CodexTurnStatus::InProgress => ThreadRunState::Idle,
                };
                let _ = self.db.update_thread_state_and_metrics(
                    &local_tid,
                    &final_state,
                    &metrics,
                    now,
                );
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "codex.turn.completed",
                    &serde_json::json!({
                        "turn_id": turn_id,
                        "status": format!("{status:?}"),
                        "duration_ms": duration_ms,
                    })
                    .to_string(),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: local_tid.clone(),
                    state: final_state,
                    turn_metrics: metrics,
                });

                if status == CodexTurnStatus::Failed {
                    let msg = error_message.unwrap_or_else(|| "回合执行失败".to_string());
                    self.persist_and_emit_notice(
                        &local_tid,
                        "codex-turn-failed",
                        format!("Codex 回合失败：{msg}"),
                        now,
                    );
                }
                self.sample_and_emit_memory();
            }
            CodexEvent::Error {
                thread_id: native_tid,
                message,
                will_retry,
                ..
            } => {
                if let Some(local_tid) = self.resolve_local_thread_id(&native_tid) {
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "codex.error",
                        &serde_json::json!({ "message": message, "will_retry": will_retry })
                            .to_string(),
                        now,
                    );
                    if !will_retry {
                        self.persist_and_emit_notice(
                            &local_tid,
                            "codex-error",
                            format!("Codex 错误：{message}"),
                            now,
                        );
                    }
                }
                if !will_retry {
                    self.emit(CoreEvent::Error {
                        operation: "CodexTurn".into(),
                        message,
                    });
                }
            }
            CodexEvent::Warning {
                thread_id: native_tid,
                message,
            } => {
                if let Some(ref ntid) = native_tid
                    && let Some(local_tid) = self.resolve_local_thread_id(ntid)
                {
                    self.persist_and_emit_notice(
                        &local_tid,
                        "codex-warn",
                        format!("Codex 警告：{message}"),
                        now,
                    );
                }
            }
            CodexEvent::ServerRequestRejected { method, reason, .. } => {
                let target_threads: Vec<String> = self.active_turns.keys().cloned().collect();
                for local_tid in target_threads {
                    self.persist_and_emit_notice(
                        &local_tid,
                        "codex-srvreq-unsupported",
                        format!("暂未支持的服务端请求 `{method}`（已返回 -32601）：{reason}"),
                        now,
                    );
                }
            }
            CodexEvent::TurnDiffUpdated { .. } => {}
            CodexEvent::TransportClosed {
                reason,
                recent_stderr,
            } => {
                let remaining: Vec<(String, ActiveCodexTurn)> =
                    self.active_turns.drain().collect();
                for (local_tid, turn) in remaining {
                    let _ = self.db.update_thread_state_and_metrics(
                        &local_tid,
                        &ThreadRunState::Idle,
                        &turn.turn_metrics,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: local_tid.clone(),
                        state: ThreadRunState::Idle,
                        turn_metrics: turn.turn_metrics,
                    });
                    let suffix = if recent_stderr.is_empty() {
                        String::new()
                    } else {
                        format!("（{}）", recent_stderr.join(" ; "))
                    };
                    self.persist_and_emit_notice(
                        &local_tid,
                        "codex-disconnected",
                        format!("Codex 连接已关闭：{reason}{suffix}"),
                        now,
                    );
                }
                self.shutdown_codex();
                self.sample_and_emit_memory();
            }
        }
    }

    fn handle_command(&mut self, cmd: UiCommand) {
        let op = cmd.kind_name();
        let now = unix_epoch_ms();

        match cmd {
            UiCommand::SubmitPrompt {
                workspace_id,
                thread_id,
                content,
                harness,
                model_id,
                thinking_level,
            } => {
                match self.db.submit_prompt(
                    &workspace_id,
                    thread_id.as_deref(),
                    &content,
                    harness,
                    model_id.as_deref(),
                    thinking_level,
                    now,
                ) {
                    Ok((thread, user_item, created_new_thread)) => {
                        let submitted_thread = thread.clone();
                        self.emit(CoreEvent::PromptSubmitted {
                            thread,
                            user_item,
                            created_new_thread,
                        });
                        if harness == HarnessKind::Codex {
                            self.dispatch_codex_prompt(
                                &submitted_thread,
                                &content,
                                model_id,
                                thinking_level,
                            );
                        }
                    }
                    Err(err) => self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.to_string(),
                    }),
                }
                return;
            }
            UiCommand::StopTurn { thread_id } => {
                if let Some(turn) = self.active_turns.remove(&thread_id)
                    && let Some(ref client) = self.codex_client
                {
                    let _ = client.turn_interrupt(&turn.native_thread_id, &turn.turn_id);
                }
                match self.db.stop_turn(&thread_id, now) {
                    Ok(Some((updated_thread, outcome, notice_item))) => {
                        self.emit(CoreEvent::TurnStopped {
                            updated_thread,
                            outcome,
                            notice_item,
                        });
                    }
                    Ok(None) => {}
                    Err(err) => self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.to_string(),
                    }),
                }
                return;
            }
            UiCommand::RefreshModels { harness } => {
                if harness == HarnessKind::Codex {
                    match self
                        .ensure_codex_client()
                        .and_then(CodexClient::list_all_models)
                    {
                        Ok(raw_models) => {
                            let models: Vec<ModelOption> = raw_models
                                .into_iter()
                                .filter(|m| !m.hidden)
                                .map(|m| m.to_model_option())
                                .collect();
                            self.emit(CoreEvent::ModelsLoaded { harness, models });
                        }
                        Err(err) => self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: err.message,
                        }),
                    }
                }
                return;
            }
            UiCommand::SampleMemoryTelemetry => {
                self.sample_and_emit_memory();
                return;
            }
            _ => {}
        }

        let result: Result<Option<CoreEvent>, String> = match cmd {
            UiCommand::LoadInitialState { thread_page_size } => self
                .db
                .load_initial_snapshot(thread_page_size, now)
                .map(|snap| Some(CoreEvent::InitialStateLoaded(snap)))
                .map_err(|e| e.to_string()),
            UiCommand::OpenWorkspace { path } => self
                .db
                .open_or_create_project(&path, now)
                .and_then(|project| {
                    let projects = self.db.list_projects(now)?;
                    Ok(Some(CoreEvent::WorkspaceOpened { project, projects }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::CreateThread {
                workspace_id,
                title,
                harness,
                model_id,
                thinking_level,
                native_session_id,
            } => self
                .db
                .create_thread(
                    &workspace_id,
                    &title,
                    harness,
                    model_id.as_deref(),
                    thinking_level,
                    native_session_id.as_deref(),
                    now,
                )
                .and_then(|thread| {
                    let tail_page = self.db.load_transcript_tail(&thread.id, 40)?;
                    Ok(Some(CoreEvent::ThreadCreated { thread, tail_page }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::SelectThread {
                thread_id,
                tail_limit,
            } => match self.db.get_thread_metadata(&thread_id, now) {
                Ok(Some(thread)) => self
                    .db
                    .load_transcript_tail(&thread_id, tail_limit)
                    .and_then(|tail_page| {
                        let draft = self.db.load_draft(Some(&thread_id))?;
                        Ok(Some(CoreEvent::ThreadSelected {
                            thread,
                            tail_page,
                            draft,
                        }))
                    })
                    .map_err(|e| e.to_string()),
                Ok(None) => Err(format!("thread '{thread_id}' not found")),
                Err(e) => Err(e.to_string()),
            },
            UiCommand::SearchThreads {
                query,
                inbox_only,
                page,
                page_size,
            } => self
                .db
                .search_threads(&query, inbox_only, page, page_size, now)
                .map(|res| Some(CoreEvent::SearchResults(res)))
                .map_err(|e| e.to_string()),
            UiCommand::LoadOlderTranscriptPage {
                thread_id,
                before_seq,
                limit,
            } => self
                .db
                .load_transcript_before(&thread_id, before_seq, limit)
                .map(|page| Some(CoreEvent::OlderTranscriptPageLoaded(page)))
                .map_err(|e| e.to_string()),
            UiCommand::LoadPayloadChunk { item_id, range } => {
                match self.db.read_payload_slice(&item_id, range) {
                    Ok(Some(slice)) => Ok(Some(CoreEvent::PayloadChunkLoaded(slice))),
                    Ok(None) => Err(format!("payload blob '{item_id}' not found")),
                    Err(e) => Err(e.to_string()),
                }
            }
            UiCommand::SaveDraft {
                thread_id_or_empty,
                text,
            } => {
                let opt_tid = if thread_id_or_empty.is_empty() {
                    None
                } else {
                    Some(thread_id_or_empty.as_str())
                };
                self.db
                    .save_draft(opt_tid, &text, now)
                    .map(|()| {
                        Some(CoreEvent::DraftSaved {
                            thread_id_or_empty,
                            saved_len: text.len(),
                        })
                    })
                    .map_err(|e| e.to_string())
            }
            UiCommand::UpdateThreadConfig {
                thread_id,
                model_id,
                thinking_level,
            } => self
                .db
                .update_thread_config(&thread_id, model_id.as_deref(), thinking_level, now)
                .map(|updated| {
                    if updated {
                        Some(CoreEvent::ThreadConfigUpdated {
                            thread_id,
                            model_id,
                            thinking_level,
                        })
                    } else {
                        None
                    }
                })
                .map_err(|e| e.to_string()),
            UiCommand::UpdateNativeSessionId {
                thread_id,
                native_session_id,
            } => self
                .db
                .update_thread_native_session(&thread_id, native_session_id.as_deref(), now)
                .map(|updated| {
                    if updated {
                        Some(CoreEvent::NativeSessionUpdated {
                            thread_id,
                            native_session_id,
                        })
                    } else {
                        None
                    }
                })
                .map_err(|e| e.to_string()),
            UiCommand::ResolveApproval {
                thread_id,
                interaction_id,
                approved,
                note,
            } => self
                .db
                .resolve_interaction(
                    &thread_id,
                    &interaction_id,
                    InteractionResolveAction::Approval { approved, note },
                    now,
                )
                .map(|opt| {
                    opt.map(
                        |(updated_thread, resolution)| CoreEvent::InteractionResolved {
                            updated_thread,
                            interaction_id,
                            resolution,
                        },
                    )
                })
                .map_err(|e| e.to_string()),
            UiCommand::ResolveQuestion {
                thread_id,
                interaction_id,
                selected_options,
                free_text,
            } => self
                .db
                .resolve_interaction(
                    &thread_id,
                    &interaction_id,
                    InteractionResolveAction::Question {
                        selected_options,
                        free_text,
                    },
                    now,
                )
                .map(|opt| {
                    opt.map(
                        |(updated_thread, resolution)| CoreEvent::InteractionResolved {
                            updated_thread,
                            interaction_id,
                            resolution,
                        },
                    )
                })
                .map_err(|e| e.to_string()),
            UiCommand::CancelQuestion {
                thread_id,
                interaction_id,
            } => self
                .db
                .resolve_interaction(
                    &thread_id,
                    &interaction_id,
                    InteractionResolveAction::CancelQuestion,
                    now,
                )
                .map(|opt| {
                    opt.map(
                        |(updated_thread, resolution)| CoreEvent::InteractionResolved {
                            updated_thread,
                            interaction_id,
                            resolution,
                        },
                    )
                })
                .map_err(|e| e.to_string()),
            UiCommand::AppendTranscriptItem { thread_id, item } => self
                .db
                .append_transcript_item(&thread_id, &item, now)
                .map(|item_seq| {
                    Some(CoreEvent::TranscriptItemAppended {
                        thread_id,
                        item: SequencedTranscriptItem {
                            item_seq,
                            item: *item,
                        },
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::PutPayloadBlob {
                thread_id,
                item_id,
                kind,
                content,
            } => self
                .db
                .put_payload_blob(&item_id, &thread_id, kind, &content, now)
                .map(|meta| Some(CoreEvent::PayloadBlobStored { meta }))
                .map_err(|e| e.to_string()),
            UiCommand::SubmitPrompt { .. }
            | UiCommand::StopTurn { .. }
            | UiCommand::RefreshModels { .. }
            | UiCommand::SampleMemoryTelemetry
            | UiCommand::Shutdown => Ok(None),
        };

        match result {
            Ok(Some(event)) => self.emit(event),
            Ok(None) => {}
            Err(message) => self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message,
            }),
        }
    }
}

fn run_worker_loop(
    source: DbSource,
    cmd_rx: Receiver<UiCommand>,
    ev_tx: Sender<SequencedEvent>,
    shared: Arc<SharedChannelState>,
    codex_factory: Option<CodexClientFactory>,
) {
    let seq_gen = SeqGenerator::new();
    let db_res = match source {
        DbSource::File(ref path) => WorkbenchDb::open(path),
        DbSource::InMemory => WorkbenchDb::open_in_memory(),
    };
    let db = match db_res {
        Ok(db) => db,
        Err(err) => {
            emit_event(
                &seq_gen,
                &ev_tx,
                &shared,
                CoreEvent::Error {
                    operation: "OpenDatabase".into(),
                    message: err.to_string(),
                },
            );
            return;
        }
    };

    let mut worker = CoreWorker {
        db,
        seq_gen,
        ev_tx,
        shared,
        codex_factory,
        codex_client: None,
        native_to_local_thread: HashMap::new(),
        attached_native_threads: HashSet::new(),
        active_turns: HashMap::new(),
        memory_sampler: ProcessTreeSampler::new(),
        last_memory_sample_at: Instant::now(),
        notice_seq: 0,
    };

    loop {
        let input = if let Some(ref client) = worker.codex_client {
            let codex_rx = client.clone_event_receiver();
            Selector::new()
                .recv(&cmd_rx, WorkerInput::Command)
                .recv(&codex_rx, WorkerInput::Codex)
                .wait_timeout(Duration::from_millis(250))
                .ok()
        } else {
            // Zero-polling idle wait when no Harness process has been lazily started.
            match cmd_rx.recv() {
                Ok(cmd) => Some(WorkerInput::Command(Ok(cmd))),
                Err(err) => Some(WorkerInput::Command(Err(err))),
            }
        };

        match input {
            Some(WorkerInput::Command(Ok(UiCommand::Shutdown)))
            | Some(WorkerInput::Command(Err(_))) => {
                worker.flush_drafts();
                worker.shutdown_codex();
                worker.emit(CoreEvent::ShutdownComplete);
                break;
            }
            Some(WorkerInput::Command(Ok(cmd))) => {
                worker.handle_command(cmd);
                worker.flush_drafts();
            }
            Some(WorkerInput::Codex(Ok(ev))) => {
                worker.handle_codex_event(ev);
            }
            Some(WorkerInput::Codex(Err(_))) => {
                worker.shutdown_codex();
            }
            None => {}
        }

        worker.tick_timers();

        if worker.shared.shutdown_requested.load(Ordering::Acquire) && cmd_rx.is_empty() {
            worker.flush_drafts();
            worker.shutdown_codex();
            worker.emit(CoreEvent::ShutdownComplete);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WorkbenchStore;

    fn wait_event(handle: &CoreHandle, guard: &mut EventSeqGuard) -> SequencedEvent {
        let ev = handle
            .recv_event_timeout(Duration::from_secs(3))
            .expect("expected sequenced event before timeout");
        guard
            .accept(ev)
            .expect("core runtime must emit strictly monotonic seq numbers")
    }

    #[test]
    fn event_seq_guard_strictly_rejects_zero_duplicate_and_out_of_order_events() {
        let mut guard = EventSeqGuard::new();
        assert_eq!(guard.last_applied_seq(), 0);
        assert_eq!(guard.dropped_out_of_order(), 0);

        // seq == 0 is invalid and rejected.
        assert!(
            guard
                .accept(SequencedEvent {
                    seq: 0,
                    event: CoreEvent::ShutdownComplete,
                })
                .is_none()
        );
        assert_eq!(guard.dropped_out_of_order(), 1);

        // Strictly increasing sequence numbers are accepted.
        let ev1 = guard
            .accept(SequencedEvent {
                seq: 1,
                event: CoreEvent::DraftSaved {
                    thread_id_or_empty: String::new(),
                    saved_len: 3,
                },
            })
            .expect("seq 1 accepted");
        assert_eq!(ev1.seq, 1);
        assert_eq!(guard.last_applied_seq(), 1);

        let ev5 = guard
            .accept(SequencedEvent {
                seq: 5,
                event: CoreEvent::DraftSaved {
                    thread_id_or_empty: String::new(),
                    saved_len: 8,
                },
            })
            .expect("seq 5 accepted");
        assert_eq!(ev5.seq, 5);
        assert_eq!(guard.last_applied_seq(), 5);

        // Duplicate (5) and out-of-order (3, 4) are strictly rejected and counted.
        for stale in [5, 3, 4, 1] {
            assert!(
                guard
                    .accept(SequencedEvent {
                        seq: stale,
                        event: CoreEvent::ShutdownComplete,
                    })
                    .is_none()
            );
        }
        assert_eq!(guard.last_applied_seq(), 5);
        assert_eq!(guard.dropped_out_of_order(), 5);

        // Subsequent higher seq (6) resumes cleanly.
        assert!(guard.accept_seq(6));
        assert_eq!(guard.last_applied_seq(), 6);
        assert_eq!(guard.dropped_out_of_order(), 5);
    }

    #[test]
    fn bounded_command_channel_returns_backpressure_and_coalesces_draft_saves() {
        let (tx, rx) = flume::bounded::<UiCommand>(2);
        let shared = Arc::new(SharedChannelState::default());
        let sender = CoreCommandSender::new(tx, 2, Arc::clone(&shared));

        // Fill the bounded capacity of 2.
        assert_eq!(
            sender
                .try_send(UiCommand::LoadInitialState {
                    thread_page_size: 20,
                })
                .unwrap(),
            SendDisposition::Queued
        );
        assert_eq!(
            sender
                .try_send(UiCommand::SearchThreads {
                    query: "codex".into(),
                    inbox_only: false,
                    page: 0,
                    page_size: 20,
                })
                .unwrap(),
            SendDisposition::Queued
        );

        // Non-collapsible command when full returns explicit Backpressure (never blocks).
        let err = sender
            .try_send(UiCommand::SelectThread {
                thread_id: "thr-1".into(),
                tail_limit: 40,
            })
            .unwrap_err();
        assert!(matches!(
            err,
            CommandSendError::Backpressure { capacity: 2, .. }
        ));
        assert_eq!(sender.metrics().backpressure_rejections, 1);

        // Collapsible SaveDraft commands coalesce into the latest-value map per key.
        assert_eq!(
            sender
                .try_send(UiCommand::SaveDraft {
                    thread_id_or_empty: "thr-1".into(),
                    text: "draft v1".into(),
                })
                .unwrap(),
            SendDisposition::Coalesced
        );
        assert_eq!(
            sender
                .try_send(UiCommand::SaveDraft {
                    thread_id_or_empty: "thr-1".into(),
                    text: "draft v2 final".into(),
                })
                .unwrap(),
            SendDisposition::Coalesced
        );
        assert_eq!(sender.metrics().coalesced_drafts, 2);

        let coalesced = shared.take_coalesced_drafts();
        assert_eq!(coalesced.len(), 1);
        assert_eq!(
            coalesced.get("thr-1").map(String::as_str),
            Some("draft v2 final")
        );

        // Dropping receiver reports clean Disconnected error.
        drop(rx);
        assert_eq!(
            sender.try_send(UiCommand::Shutdown),
            Err(CommandSendError::Disconnected)
        );
    }

    #[test]
    fn core_runtime_round_trip_persists_across_restart_and_evicts_cached_threads_on_switch() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-runtime-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let (thread_a_id, thread_b_id) = {
            let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: r"D:\Projects\runtime-demo".into(),
                })
                .unwrap();
            let ws_id = match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, .. } => project.id,
                other => panic!("expected WorkspaceOpened, got {other:?}"),
            };

            // Create thread A with native session ID and 45 messages + 1 large blob.
            handle
                .try_send(UiCommand::CreateThread {
                    workspace_id: ws_id.clone(),
                    title: "线程 A：SQLite 分页与大输出".into(),
                    harness: HarnessKind::Codex,
                    model_id: Some("gpt-5.3-codex".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    native_session_id: Some("codex-native-A".into()),
                })
                .unwrap();
            let thr_a = match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadCreated { thread, .. } => thread.id,
                other => panic!("expected ThreadCreated, got {other:?}"),
            };

            for i in 1..=45 {
                handle
                    .try_send(UiCommand::AppendTranscriptItem {
                        thread_id: thr_a.clone(),
                        item: Box::new(TranscriptItem::user(
                            format!("a-msg-{i:02}"),
                            format!("线程 A 第 {i} 条历史消息"),
                            "12:00",
                        )),
                    })
                    .unwrap();
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::TranscriptItemAppended { .. } => {}
                    other => panic!("expected TranscriptItemAppended, got {other:?}"),
                }
            }

            handle
                .try_send(UiCommand::PutPayloadBlob {
                    thread_id: thr_a.clone(),
                    item_id: "blob-diff-a".into(),
                    kind: PayloadBlobKind::UnifiedDiff,
                    content: "line0\nline1\nline2\nline3\nline4".into(),
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PayloadBlobStored { meta } => assert_eq!(meta.line_count, 5),
                other => panic!("expected PayloadBlobStored, got {other:?}"),
            }

            handle
                .try_send(UiCommand::SaveDraft {
                    thread_id_or_empty: thr_a.clone(),
                    text: "线程 A 的持久化草稿".into(),
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::DraftSaved { saved_len, .. } => assert!(saved_len > 0),
                other => panic!("expected DraftSaved, got {other:?}"),
            }

            // Create thread B via SubmitPrompt from empty state.
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id,
                    thread_id: None,
                    content: "线程 B：验证切线程释放缓存".into(),
                    harness: HarnessKind::Codex,
                    model_id: Some("gpt-5.2-codex".into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                })
                .unwrap();
            let thr_b = match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted {
                    thread,
                    created_new_thread,
                    ..
                } => {
                    assert!(created_new_thread);
                    thread.id
                }
                other => panic!("expected PromptSubmitted, got {other:?}"),
            };

            assert!(guard.last_applied_seq() >= 50);
            assert_eq!(guard.dropped_out_of_order(), 0);

            handle.shutdown();
            (thr_a, thr_b)
        };

        // Re-open the exact same DB file in a fresh CoreRuntime and drive a WorkbenchStore.
        {
            let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
            let mut guard = EventSeqGuard::new();
            let mut store = WorkbenchStore::empty_for_persistence();

            handle
                .try_send(UiCommand::LoadInitialState {
                    thread_page_size: 20,
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InitialStateLoaded(snap) => store.apply_initial_snapshot(snap),
                other => panic!("expected InitialStateLoaded, got {other:?}"),
            }

            assert_eq!(store.workspaces.len(), 1);
            assert_eq!(store.threads.len(), 2);
            // Zero transcripts resident immediately after cold start.
            assert!(store.threads.iter().all(|t| t.transcript.is_empty()));
            assert_eq!(
                store.draft_for(Some(&thread_a_id)),
                "线程 A 的持久化草稿"
            );

            // Select thread A -> loads tail 40 of 45 items (seq 6..=45) with has_older_history = true.
            handle
                .try_send(UiCommand::SelectThread {
                    thread_id: thread_a_id.clone(),
                    tail_limit: 40,
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadSelected {
                    thread,
                    tail_page,
                    draft,
                } => {
                    assert_eq!(thread.native_session_id.as_deref(), Some("codex-native-A"));
                    assert_eq!(tail_page.items.len(), 40);
                    assert!(tail_page.has_more);
                    store.apply_thread_tail_page(thread, tail_page, draft);
                }
                other => panic!("expected ThreadSelected, got {other:?}"),
            }
            assert_eq!(store.active_thread().unwrap().transcript.len(), 40);
            let before_seq = store.active_thread().unwrap().earliest_loaded_seq.unwrap();
            assert_eq!(before_seq, 6);

            // Load older page (seq 1..=5).
            handle
                .try_send(UiCommand::LoadOlderTranscriptPage {
                    thread_id: thread_a_id.clone(),
                    before_seq,
                    limit: 40,
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::OlderTranscriptPageLoaded(page) => {
                    assert_eq!(page.items.len(), 5);
                    assert!(!page.has_more);
                    assert_eq!(store.apply_older_transcript_page(page), 5);
                }
                other => panic!("expected OlderTranscriptPageLoaded, got {other:?}"),
            }
            assert_eq!(store.active_thread().unwrap().transcript.len(), 45);

            // Load payload chunk on demand.
            handle
                .try_send(UiCommand::LoadPayloadChunk {
                    item_id: "blob-diff-a".into(),
                    range: PayloadSliceRange::Lines {
                        start_line: 1,
                        line_count: 2,
                    },
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PayloadChunkLoaded(slice) => {
                    assert_eq!(slice.content, "line1\nline2");
                    store.apply_payload_slice(slice);
                }
                other => panic!("expected PayloadChunkLoaded, got {other:?}"),
            }
            assert!(store.payload_slices.contains_key("blob-diff-a"));

            // Switch to thread B -> thread A's 45-item transcript and payload slice cache are evicted!
            handle
                .try_send(UiCommand::SelectThread {
                    thread_id: thread_b_id.clone(),
                    tail_limit: 40,
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadSelected {
                    thread,
                    tail_page,
                    draft,
                } => {
                    let evicted = store.apply_thread_tail_page(thread, tail_page, draft);
                    assert_eq!(evicted.evicted_threads, 1);
                    assert_eq!(evicted.evicted_items, 45);
                    assert_eq!(evicted.evicted_payload_slices, 1);
                }
                other => panic!("expected ThreadSelected for B, got {other:?}"),
            }

            let thread_a = store.threads.iter().find(|t| t.id == thread_a_id).unwrap();
            assert!(thread_a.transcript.is_empty());
            assert!(!thread_a.transcript_loaded);
            assert_eq!(thread_a.total_transcript_items, 45);
            assert!(store.payload_slices.is_empty());

            // Switching back to thread A reloads its tail page cleanly from SQLite.
            handle
                .try_send(UiCommand::SelectThread {
                    thread_id: thread_a_id.clone(),
                    tail_limit: 40,
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadSelected {
                    thread,
                    tail_page,
                    draft,
                } => {
                    store.apply_thread_tail_page(thread, tail_page, draft);
                }
                other => panic!("expected reload ThreadSelected for A, got {other:?}"),
            }
            assert_eq!(store.active_thread().unwrap().transcript.len(), 40);
            assert_eq!(store.draft_for(Some(&thread_a_id)), "线程 A 的持久化草稿");

            handle.shutdown();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_persists_interaction_resolution_stop_turn_and_config_across_restart() {
        use crate::model::{
            ApprovalDetail, ApprovalTargetKind, InteractionCard, InteractionPayload,
            PendingInteractionKind, PendingInteractionRef, ThreadRunState, ToolCallRecord,
            ToolPayload, ToolStatus,
        };
        use crate::theme::ToolCategory;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-runtime-interactions-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        // Seed a thread with a running tool and a pending approval card directly in SQLite.
        let thread_id = {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            let now = unix_epoch_ms();
            let ws = db
                .open_or_create_project(r"D:\Projects\approval-persist", now)
                .unwrap();
            let mut thr = db
                .create_thread(
                    &ws.id,
                    "审批与停止回合持久化校验",
                    HarnessKind::Codex,
                    Some("gpt-5.3-codex"),
                    Some(ThinkingLevel::High),
                    None,
                    now,
                )
                .unwrap();
            thr.state = ThreadRunState::NeedsAttention;
            thr.pending_interactions.push(PendingInteractionRef {
                id: "req-cmd-1".into(),
                kind: PendingInteractionKind::Approval,
                summary: "批准执行 cargo test".into(),
            });
            db.upsert_thread(&thr, now).unwrap();

            db.append_transcript_item(
                &thr.id,
                &TranscriptItem::tool_call(ToolCallRecord {
                    id: "tool-run-1".into(),
                    category: ToolCategory::Exec,
                    tool_name: "bash".into(),
                    summary: "cargo test --workspace".into(),
                    status: ToolStatus::Running,
                    line_count: None,
                    duration_ms: None,
                    payload: ToolPayload::Command {
                        command: "cargo test --workspace".into(),
                        output: "running...".into(),
                        exit_code: None,
                        cwd: None,
                    },
                    expanded: false,
                }),
                now + 10,
            )
            .unwrap();
            db.append_transcript_item(
                &thr.id,
                &TranscriptItem::interaction(
                    "item-int-1",
                    InteractionCard {
                        id: "req-cmd-1".into(),
                        related_tool_id: Some("tool-run-1".into()),
                        title: "执行命令审批".into(),
                        summary: "批准执行 cargo test".into(),
                        payload: InteractionPayload::Approval(ApprovalDetail {
                            target: ApprovalTargetKind::Command,
                            command: Some("cargo test".into()),
                            cwd: None,
                            diff_files: Vec::new(),
                            reason: None,
                        }),
                        resolution: None,
                    },
                ),
                now + 20,
            )
            .unwrap();
            thr.id
        };

        // Drive mutations through CoreRuntime.
        {
            let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::UpdateThreadConfig {
                    thread_id: thread_id.clone(),
                    model_id: Some("o4-mini".into()),
                    thinking_level: Some(ThinkingLevel::Low),
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadConfigUpdated {
                    model_id,
                    thinking_level,
                    ..
                } => {
                    assert_eq!(model_id.as_deref(), Some("o4-mini"));
                    assert_eq!(thinking_level, Some(ThinkingLevel::Low));
                }
                other => panic!("expected ThreadConfigUpdated, got {other:?}"),
            }

            handle
                .try_send(UiCommand::UpdateNativeSessionId {
                    thread_id: thread_id.clone(),
                    native_session_id: Some("codex-session-xyz".into()),
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::NativeSessionUpdated {
                    native_session_id, ..
                } => assert_eq!(native_session_id.as_deref(), Some("codex-session-xyz")),
                other => panic!("expected NativeSessionUpdated, got {other:?}"),
            }

            handle
                .try_send(UiCommand::ResolveApproval {
                    thread_id: thread_id.clone(),
                    interaction_id: "req-cmd-1".into(),
                    approved: true,
                    note: Some("允许本地单测".into()),
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InteractionResolved {
                    updated_thread,
                    resolution,
                    ..
                } => {
                    assert!(updated_thread.pending_interactions.is_empty());
                    assert!(updated_thread.state.is_running());
                    assert_eq!(
                        resolution,
                        InteractionResolution::Approved {
                            note: Some("允许本地单测".into())
                        }
                    );
                }
                other => panic!("expected InteractionResolved, got {other:?}"),
            }

            // Now stop the running turn -> settles running tool & appends SystemNotice audit row.
            handle
                .try_send(UiCommand::StopTurn {
                    thread_id: thread_id.clone(),
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TurnStopped {
                    updated_thread,
                    notice_item,
                    ..
                } => {
                    assert_eq!(updated_thread.state, ThreadRunState::Idle);
                    assert!(matches!(
                        notice_item.item,
                        TranscriptItem::SystemNotice { .. }
                    ));
                }
                other => panic!("expected TurnStopped, got {other:?}"),
            }

            handle.shutdown();
        }

        // Reopen DB from disk and verify everything survived cleanly.
        {
            let db = WorkbenchDb::open(&db_path).unwrap();
            let meta = db
                .get_thread_metadata(&thread_id, unix_epoch_ms())
                .unwrap()
                .expect("thread exists");
            assert_eq!(meta.model_id.as_deref(), Some("o4-mini"));
            assert_eq!(meta.thinking_level, Some(ThinkingLevel::Low));
            assert_eq!(
                meta.native_session_id.as_deref(),
                Some("codex-session-xyz")
            );
            assert!(meta.pending_interactions.is_empty());
            assert_eq!(meta.state, ThreadRunState::Idle);

            let tail = db.load_transcript_tail(&thread_id, 40).unwrap();
            assert_eq!(tail.items.len(), 3);
            assert!(matches!(
                tail.items[0].item,
                TranscriptItem::ToolCall(ref rec) if rec.status == ToolStatus::Failed
            ));
            assert!(matches!(
                tail.items[1].item,
                TranscriptItem::Interaction { ref card, .. } if card.is_resolved()
            ));
            assert!(matches!(
                tail.items[2].item,
                TranscriptItem::SystemNotice { .. }
            ));

            let journal = db
                .read_journal_events(Some(&thread_id), 0, 20)
                .unwrap();
            assert_eq!(journal.len(), 2);
            assert_eq!(journal[0].event_type, "interaction.resolved");
            assert_eq!(journal[1].event_type, "turn.stopped");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_lazily_starts_codex_persists_native_session_streams_and_resumes_after_restart() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-codex-lazy-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let start_calls = Arc::new(AtomicUsize::new(0));
        let resume_calls = Arc::new(AtomicUsize::new(0));
        let interrupt_calls = Arc::new(AtomicUsize::new(0));

        let make_factory = |spawns: Arc<AtomicUsize>,
                            starts: Arc<AtomicUsize>,
                            resumes: Arc<AtomicUsize>,
                            interrupts: Arc<AtomicUsize>|
         -> CodexClientFactory {
            Arc::new(move || {
                spawns.fetch_add(1, Ordering::SeqCst);
                let (c2s_read, c2s_write) = std::io::pipe().unwrap();
                let (s2c_read, s2c_write) = std::io::pipe().unwrap();
                let starts_c = Arc::clone(&starts);
                let resumes_c = Arc::clone(&resumes);
                let interrupts_c = Arc::clone(&interrupts);

                thread::spawn(move || {
                    let mut br = BufReader::new(c2s_read);
                    let mut w = s2c_write;
                    let mut line = String::new();
                    let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                        let s = serde_json::to_string(&val).unwrap();
                        let _ = w.write_all(s.as_bytes());
                        let _ = w.write_all(b"\n");
                        let _ = w.flush();
                    };
                    loop {
                        line.clear();
                        if br.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                        let method = msg["method"].as_str().unwrap_or("");
                        let id = msg.get("id").cloned();
                        match method {
                            "initialize" => send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "userAgent": "mock-codex/0.177.0",
                                        "codexHome": "C:\\codex",
                                        "platformFamily": "windows",
                                        "platformOs": "windows"
                                    }
                                }),
                            ),
                            "initialized" => {}
                            "model/list" => send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "data": [{
                                            "id": "gpt-6-luna",
                                            "model": "gpt-6-luna",
                                            "displayName": "GPT-6-Luna",
                                            "description": "Live model",
                                            "defaultReasoningEffort": "high",
                                            "supportedReasoningEfforts": [],
                                            "isDefault": true,
                                            "hidden": false
                                        }],
                                        "nextCursor": null
                                    }
                                }),
                            ),
                            "thread/start" => {
                                starts_c.fetch_add(1, Ordering::SeqCst);
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": {
                                            "thread": { "id": "codex-native-9001" },
                                            "model": "gpt-6-luna",
                                            "cwd": msg["params"]["cwd"]
                                        }
                                    }),
                                );
                            }
                            "thread/resume" => {
                                resumes_c.fetch_add(1, Ordering::SeqCst);
                                assert_eq!(msg["params"]["threadId"], "codex-native-9001");
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": {
                                            "thread": { "id": "codex-native-9001" },
                                            "model": "gpt-6-luna",
                                            "cwd": msg["params"]["cwd"]
                                        }
                                    }),
                                );
                            }
                            "turn/start" => {
                                let prompt = msg["params"]["input"][0]["text"].as_str().unwrap_or("");
                                if prompt.contains("first") {
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "id": id.unwrap(),
                                            "result": { "turn": { "id": "turn-a", "status": "inProgress", "items": [] } }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "turn/started",
                                            "params": { "threadId": "codex-native-9001", "turn": { "id": "turn-a", "status": "inProgress", "items": [] } }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "item/reasoning/summaryTextDelta",
                                            "params": { "threadId": "codex-native-9001", "turnId": "turn-a", "itemId": "rsn-a", "summaryIndex": 0, "delta": "分析本地工程" }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "item/started",
                                            "params": {
                                                "threadId": "codex-native-9001",
                                                "turnId": "turn-a",
                                                "startedAtMs": 10,
                                                "item": { "id": "cmd-a", "type": "commandExecution", "command": "cargo check", "status": "inProgress" }
                                            }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "item/commandExecution/outputDelta",
                                            "params": { "threadId": "codex-native-9001", "turnId": "turn-a", "itemId": "cmd-a", "delta": "Checking workbench-core\n" }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "item/completed",
                                            "params": {
                                                "threadId": "codex-native-9001",
                                                "turnId": "turn-a",
                                                "completedAtMs": 90,
                                                "item": { "id": "cmd-a", "type": "commandExecution", "command": "cargo check", "status": "completed", "aggregatedOutput": "Checking workbench-core\nFinished.", "exitCode": 0, "durationMs": 80 }
                                            }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "item/agentMessage/delta",
                                            "params": { "threadId": "codex-native-9001", "turnId": "turn-a", "itemId": "msg-a", "delta": "编译检查已通过！" }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "item/completed",
                                            "params": {
                                                "threadId": "codex-native-9001",
                                                "turnId": "turn-a",
                                                "completedAtMs": 120,
                                                "item": { "id": "msg-a", "type": "agentMessage", "text": "编译检查已通过！" }
                                            }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "thread/tokenUsage/updated",
                                            "params": {
                                                "threadId": "codex-native-9001",
                                                "turnId": "turn-a",
                                                "tokenUsage": {
                                                    "total": { "totalTokens": 1200, "inputTokens": 900, "cachedInputTokens": 0, "outputTokens": 300, "reasoningOutputTokens": 50 },
                                                    "last": { "totalTokens": 1200, "inputTokens": 900, "cachedInputTokens": 0, "outputTokens": 300, "reasoningOutputTokens": 50 },
                                                    "modelContextWindow": 200000
                                                }
                                            }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "turn/completed",
                                            "params": { "threadId": "codex-native-9001", "turn": { "id": "turn-a", "status": "completed", "items": [], "durationMs": 1500 } }
                                        }),
                                    );
                                } else {
                                    // Second turn stays open so StopTurn tests turn/interrupt.
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "id": id.unwrap(),
                                            "result": { "turn": { "id": "turn-b", "status": "inProgress", "items": [] } }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "turn/started",
                                            "params": { "threadId": "codex-native-9001", "turn": { "id": "turn-b", "status": "inProgress", "items": [] } }
                                        }),
                                    );
                                }
                            }
                            "turn/interrupt" => {
                                interrupts_c.fetch_add(1, Ordering::SeqCst);
                                assert_eq!(msg["params"]["turnId"], "turn-b");
                                send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
                            }
                            _ => {}
                        }
                    }
                });

                Ok(CodexClient::from_io(s2c_read, c2s_write, None))
            })
        };

        // Session 1: verify zero Codex spawn while browsing/drafting, then lazy spawn on SubmitPrompt.
        let (ws_id, thread_id) = {
            let handle = CoreRuntime::spawn_file_with_codex_factory(
                db_path.clone(),
                CoreRuntimeConfig::default(),
                make_factory(
                    Arc::clone(&spawn_count),
                    Arc::clone(&start_calls),
                    Arc::clone(&resume_calls),
                    Arc::clone(&interrupt_calls),
                ),
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::LoadInitialState {
                    thread_page_size: 20,
                })
                .unwrap();
            assert!(matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::InitialStateLoaded(_)
            ));

            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: r"D:\Projects\codex-lazy".into(),
                })
                .unwrap();
            let ws_id = match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, .. } => project.id,
                other => panic!("expected WorkspaceOpened, got {other:?}"),
            };

            handle
                .try_send(UiCommand::SaveDraft {
                    thread_id_or_empty: String::new(),
                    text: "草稿编辑绝不拉起 Codex".into(),
                })
                .unwrap();
            assert!(matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::DraftSaved { .. }
            ));

            handle.try_send(UiCommand::SampleMemoryTelemetry).unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::MemoryTelemetryUpdated(t) => {
                    assert_eq!(t.alive_child_processes, 0);
                    assert!(t.app_private_ws_bytes > 0);
                }
                other => panic!("expected MemoryTelemetryUpdated, got {other:?}"),
            }

            // CRITICAL INVARIANT: zero Codex spawns during cold start, workspace open, drafts, and telemetry!
            assert_eq!(spawn_count.load(Ordering::SeqCst), 0);

            // First SubmitPrompt lazily spawns Codex, runs thread/start + turn/start, and streams deltas.
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id.clone(),
                    thread_id: None,
                    content: "first prompt to trigger codex".into(),
                    harness: HarnessKind::Codex,
                    model_id: Some("gpt-6-luna".into()),
                    thinking_level: Some(ThinkingLevel::High),
                })
                .unwrap();

            let mut local_tid = String::new();
            let mut saw_native_session = false;
            let mut saw_stream_delta = false;
            let mut saw_reasoning_delta = false;
            let mut saw_tool_delta = false;
            let mut saw_token_usage = false;
            let mut saw_completed = false;

            while !saw_completed {
                let ev = wait_event(&handle, &mut guard).event;
                match ev {
                    CoreEvent::PromptSubmitted { thread, .. } => {
                        local_tid = thread.id;
                    }
                    CoreEvent::NativeSessionUpdated {
                        native_session_id, ..
                    } => {
                        assert_eq!(native_session_id.as_deref(), Some("codex-native-9001"));
                        saw_native_session = true;
                    }
                    CoreEvent::StreamTextDelta { delta, .. } => {
                        if delta.contains("编译检查已通过") {
                            saw_stream_delta = true;
                        }
                    }
                    CoreEvent::ReasoningDelta {
                        delta, is_summary, ..
                    } => {
                        if is_summary && delta.contains("分析本地工程") {
                            saw_reasoning_delta = true;
                        }
                    }
                    CoreEvent::ToolOutputDelta { delta, .. } => {
                        if delta.contains("Checking workbench-core") {
                            saw_tool_delta = true;
                        }
                    }
                    CoreEvent::TurnMetricsUpdated { turn_metrics, .. } => {
                        if turn_metrics.context_used_tokens == Some(1200)
                            && turn_metrics.context_window_tokens == Some(200_000)
                        {
                            saw_token_usage = true;
                        }
                    }
                    CoreEvent::ThreadStateUpdated {
                        state: ThreadRunState::Completed,
                        turn_metrics,
                        ..
                    } => {
                        assert_eq!(turn_metrics.elapsed_secs, Some(2));
                        saw_completed = true;
                    }
                    _ => {}
                }
            }

            assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
            assert_eq!(start_calls.load(Ordering::SeqCst), 1);
            assert_eq!(resume_calls.load(Ordering::SeqCst), 0);
            assert!(saw_native_session);
            assert!(saw_stream_delta);
            assert!(saw_reasoning_delta);
            assert!(saw_tool_delta);
            assert!(saw_token_usage);

            // Also verify RefreshModels reuses the already-running Codex instance without re-spawning.
            handle
                .try_send(UiCommand::RefreshModels {
                    harness: HarnessKind::Codex,
                })
                .unwrap();
            loop {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::ModelsLoaded { models, .. } => {
                        assert_eq!(models.len(), 1);
                        assert_eq!(models[0].id, "gpt-6-luna");
                        break;
                    }
                    CoreEvent::MemoryTelemetryUpdated(_) => continue,
                    other => panic!("expected ModelsLoaded, got {other:?}"),
                }
            }
            assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

            handle.shutdown();
            (ws_id, local_tid)
        };

        // Session 2: reopen SQLite DB in a fresh CoreRuntime, verify persisted native_session_id
        // & transcript items, then send follow-up prompt -> must call thread/resume + turn/interrupt!
        {
            let db = WorkbenchDb::open(&db_path).unwrap();
            let meta = db
                .get_thread_metadata(&thread_id, unix_epoch_ms())
                .unwrap()
                .expect("persisted thread");
            assert_eq!(
                meta.native_session_id.as_deref(),
                Some("codex-native-9001")
            );
            assert_eq!(meta.turn_metrics.context_used_tokens, Some(1200));
            let tail = db.load_transcript_tail(&thread_id, 40).unwrap();
            assert!(tail.items.len() >= 3, "user + command + assistant persisted");
            drop(db);

            let handle = CoreRuntime::spawn_file_with_codex_factory(
                db_path.clone(),
                CoreRuntimeConfig::default(),
                make_factory(
                    Arc::clone(&spawn_count),
                    Arc::clone(&start_calls),
                    Arc::clone(&resume_calls),
                    Arc::clone(&interrupt_calls),
                ),
            );
            let mut guard = EventSeqGuard::new();

            // Selecting the thread to browse history MUST NOT spawn Codex.
            handle
                .try_send(UiCommand::SelectThread {
                    thread_id: thread_id.clone(),
                    tail_limit: 40,
                })
                .unwrap();
            assert!(matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::ThreadSelected { .. }
            ));
            assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

            // Sending follow-up prompt lazily spawns session 2 Codex and invokes thread/resume!
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id,
                    thread_id: Some(thread_id.clone()),
                    content: "follow-up prompt to interrupt".into(),
                    harness: HarnessKind::Codex,
                    model_id: Some("gpt-6-luna".into()),
                    thinking_level: Some(ThinkingLevel::High),
                })
                .unwrap();

            // Wait until the resumed turn enters Running state.
            loop {
                let ev = wait_event(&handle, &mut guard).event;
                if matches!(
                    ev,
                    CoreEvent::ThreadStateUpdated {
                        state: ThreadRunState::Running { .. },
                        ..
                    }
                ) {
                    break;
                }
            }
            assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
            assert_eq!(start_calls.load(Ordering::SeqCst), 1);
            assert_eq!(resume_calls.load(Ordering::SeqCst), 1);

            // StopTurn forwards turn/interrupt to Codex and settles SQLite cleanly.
            handle
                .try_send(UiCommand::StopTurn {
                    thread_id: thread_id.clone(),
                })
                .unwrap();
            loop {
                if matches!(
                    wait_event(&handle, &mut guard).event,
                    CoreEvent::TurnStopped { .. }
                ) {
                    break;
                }
            }
            assert_eq!(interrupt_calls.load(Ordering::SeqCst), 1);

            handle.shutdown();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
