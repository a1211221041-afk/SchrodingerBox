//! Bounded GPUI <-> Rust Core command/event channel, monotonic sequence guard, and
//! dedicated background `CoreRuntime` worker thread (M1-01).
//!
//! All SQLite I/O runs strictly on the background `CoreRuntime` thread; GPUI interacts
//! exclusively via non-blocking `try_send` commands (with explicit `Backpressure` errors
//! and coalescing for collapsible draft saves) and async event consumption guarded by
//! [`EventSeqGuard`].

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use flume::{Receiver, Sender, TrySendError};

use crate::model::{
    HarnessKind, InitialStoreSnapshot, InteractionResolution, PayloadBlobKind, PayloadBlobMeta,
    PayloadSlice, PayloadSliceRange, SequencedTranscriptItem, StopTurnOutcome, ThinkingLevel,
    ThreadSearchPage, ThreadSummary, TranscriptItem, TranscriptPage, WorkspaceProject,
};
use crate::store::{InteractionResolveAction, WorkbenchDb, unix_epoch_ms};

/// Default bounded capacity for UI -> Core commands.
pub const DEFAULT_COMMAND_CHANNEL_CAPACITY: usize = 256;
/// Default bounded capacity for Core -> UI sequenced events.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Configuration for [`CoreRuntime`] bounded channel capacities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreRuntimeConfig {
    pub command_channel_capacity: usize,
    pub event_channel_capacity: usize,
}

impl Default for CoreRuntimeConfig {
    fn default() -> Self {
        Self {
            command_channel_capacity: DEFAULT_COMMAND_CHANNEL_CAPACITY,
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
        }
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
    Error {
        operation: String,
        message: String,
    },
    ShutdownComplete,
}

impl CoreEvent {
    fn is_coalescable_notification(&self) -> bool {
        matches!(self, Self::DraftSaved { .. })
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
        Self::spawn_inner(DbSource::File(db_path), config)
    }

    /// Spawns a background core runtime backed by an in-memory SQLite database.
    pub fn spawn_in_memory(config: CoreRuntimeConfig) -> CoreHandle {
        Self::spawn_inner(DbSource::InMemory, config)
    }

    fn spawn_inner(source: DbSource, config: CoreRuntimeConfig) -> CoreHandle {
        let cmd_cap = config.command_channel_capacity.max(1);
        let ev_cap = config.event_channel_capacity.max(1);
        let (cmd_tx, cmd_rx) = flume::bounded::<UiCommand>(cmd_cap);
        let (ev_tx, ev_rx) = flume::bounded::<SequencedEvent>(ev_cap);
        let shared = Arc::new(SharedChannelState::default());
        let worker_shared = Arc::clone(&shared);

        let worker = thread::Builder::new()
            .name("workbench-core-runtime".to_string())
            .spawn(move || {
                run_worker_loop(source, cmd_rx, ev_tx, worker_shared);
            })
            .expect("failed to spawn workbench-core-runtime thread");

        CoreHandle {
            sender: CoreCommandSender::new(cmd_tx, cmd_cap, shared),
            receiver: CoreEventReceiver { event_rx: ev_rx },
            worker: Some(worker),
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

fn run_worker_loop(
    source: DbSource,
    cmd_rx: Receiver<UiCommand>,
    ev_tx: Sender<SequencedEvent>,
    shared: Arc<SharedChannelState>,
) {
    let seq_gen = SeqGenerator::new();
    let db_res = match source {
        DbSource::File(ref path) => WorkbenchDb::open(path),
        DbSource::InMemory => WorkbenchDb::open_in_memory(),
    };
    let mut db = match db_res {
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

    while let Ok(cmd) = cmd_rx.recv() {
        let should_exit = matches!(cmd, UiCommand::Shutdown);
        if should_exit {
            flush_coalesced_drafts(&mut db, &seq_gen, &ev_tx, &shared);
            emit_event(&seq_gen, &ev_tx, &shared, CoreEvent::ShutdownComplete);
            break;
        }

        handle_command(&mut db, cmd, &seq_gen, &ev_tx, &shared);
        flush_coalesced_drafts(&mut db, &seq_gen, &ev_tx, &shared);

        if shared.shutdown_requested.load(Ordering::Acquire) && cmd_rx.is_empty() {
            emit_event(&seq_gen, &ev_tx, &shared, CoreEvent::ShutdownComplete);
            break;
        }
    }
}

fn handle_command(
    db: &mut WorkbenchDb,
    cmd: UiCommand,
    seq_gen: &SeqGenerator,
    ev_tx: &Sender<SequencedEvent>,
    shared: &SharedChannelState,
) {
    let op = cmd.kind_name();
    let now = unix_epoch_ms();

    let result: Result<Option<CoreEvent>, String> = match cmd {
        UiCommand::LoadInitialState { thread_page_size } => db
            .load_initial_snapshot(thread_page_size, now)
            .map(|snap| Some(CoreEvent::InitialStateLoaded(snap)))
            .map_err(|e| e.to_string()),
        UiCommand::OpenWorkspace { path } => db
            .open_or_create_project(&path, now)
            .and_then(|project| {
                let projects = db.list_projects(now)?;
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
        } => db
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
                let tail_page = db.load_transcript_tail(&thread.id, 40)?;
                Ok(Some(CoreEvent::ThreadCreated { thread, tail_page }))
            })
            .map_err(|e| e.to_string()),
        UiCommand::SelectThread {
            thread_id,
            tail_limit,
        } => match db.get_thread_metadata(&thread_id, now) {
            Ok(Some(thread)) => db
                .load_transcript_tail(&thread_id, tail_limit)
                .and_then(|tail_page| {
                    let draft = db.load_draft(Some(&thread_id))?;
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
        } => db
            .search_threads(&query, inbox_only, page, page_size, now)
            .map(|res| Some(CoreEvent::SearchResults(res)))
            .map_err(|e| e.to_string()),
        UiCommand::LoadOlderTranscriptPage {
            thread_id,
            before_seq,
            limit,
        } => db
            .load_transcript_before(&thread_id, before_seq, limit)
            .map(|page| Some(CoreEvent::OlderTranscriptPageLoaded(page)))
            .map_err(|e| e.to_string()),
        UiCommand::LoadPayloadChunk { item_id, range } => match db.read_payload_slice(&item_id, range)
        {
            Ok(Some(slice)) => Ok(Some(CoreEvent::PayloadChunkLoaded(slice))),
            Ok(None) => Err(format!("payload blob '{item_id}' not found")),
            Err(e) => Err(e.to_string()),
        },
        UiCommand::SaveDraft {
            thread_id_or_empty,
            text,
        } => {
            let opt_tid = if thread_id_or_empty.is_empty() {
                None
            } else {
                Some(thread_id_or_empty.as_str())
            };
            db.save_draft(opt_tid, &text, now)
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
        } => db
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
        } => db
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
        UiCommand::SubmitPrompt {
            workspace_id,
            thread_id,
            content,
            harness,
            model_id,
            thinking_level,
        } => db
            .submit_prompt(
                &workspace_id,
                thread_id.as_deref(),
                &content,
                harness,
                model_id.as_deref(),
                thinking_level,
                now,
            )
            .map(|(thread, user_item, created_new_thread)| {
                Some(CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                })
            })
            .map_err(|e| e.to_string()),
        UiCommand::StopTurn { thread_id } => db
            .stop_turn(&thread_id, now)
            .map(|opt| {
                opt.map(
                    |(updated_thread, outcome, notice_item)| CoreEvent::TurnStopped {
                        updated_thread,
                        outcome,
                        notice_item,
                    },
                )
            })
            .map_err(|e| e.to_string()),
        UiCommand::ResolveApproval {
            thread_id,
            interaction_id,
            approved,
            note,
        } => db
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
        } => db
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
        } => db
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
        UiCommand::AppendTranscriptItem { thread_id, item } => db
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
        } => db
            .put_payload_blob(&item_id, &thread_id, kind, &content, now)
            .map(|meta| Some(CoreEvent::PayloadBlobStored { meta }))
            .map_err(|e| e.to_string()),
        UiCommand::Shutdown => Ok(None),
    };

    match result {
        Ok(Some(event)) => emit_event(seq_gen, ev_tx, shared, event),
        Ok(None) => {}
        Err(message) => emit_event(
            seq_gen,
            ev_tx,
            shared,
            CoreEvent::Error {
                operation: op.to_string(),
                message,
            },
        ),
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
}
