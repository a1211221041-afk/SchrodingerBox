//! Bounded GPUI <-> Rust Core command/event channel, monotonic sequence guard, and
//! dedicated background `CoreRuntime` worker thread (M1-01).
//!
//! All SQLite I/O runs strictly on the background `CoreRuntime` thread; GPUI interacts
//! exclusively via non-blocking `try_send` commands (with explicit `Backpressure` errors
//! and coalescing for collapsible draft saves) and async event consumption guarded by
//! [`EventSeqGuard`].

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use flume::{Receiver, Selector, Sender, TrySendError};

use crate::control::{
    CodexToolCallBinding, ControlCall, ControlClient, ControlError, ControlOneshotSender,
    ControlRequest, ControlResponse, DEFAULT_CONTROL_CHANNEL_CAPACITY, ENV_WORKBENCH_CLI_PATH,
    ENV_WORKBENCH_CONTROL_PIPE, ENV_WORKBENCH_SESSION_TOKEN, EventSubscription,
    EventSubscriptionRegistry, NamedPipeControlServer, PeerRpcControlReply, PendingTurnLaunch,
    PendingTurnLaunchGuard, SessionControlCommand, SessionCredentialRegistry, SessionToolReply,
    SubscriberFrame, discover_workbench_cli_binary,
};
use crate::delegation::{
    DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES, DEFAULT_THREAD_READ_RESULT_MAX_BYTES,
    DelegationListFilter, DelegationPhase, DelegationRecord, MAX_THREAD_READ_MESSAGES_MAX_BYTES,
    MAX_THREAD_READ_RESULT_MAX_BYTES, NativeAcceptanceEvidence, RegisterDelegationOutcome,
    RegisterDelegationRequest, VerifiedToolCaller, create_manual_retry_attempt,
    execute_dynamic_tool_call, format_prompt_with_thread_references, get_delegation,
    get_delegation_by_key, list_delegations, mark_accepted, mark_dispatching, mark_terminal,
    mark_unknown_dispatch, parse_delegate_watch_option, parse_thread_reference_target,
    reconcile_in_flight_delegations, register_delegation, resolve_thread_target_with_optional_host,
};
use crate::harness::agy::{
    AgyAvailableModel, AgyClient, AgyConfigOption, AgyElicitationRequest, AgyEvent,
    AgyLaunchConfig, AgyModesState, AgyPermissionRequest, AgySessionUpdate, AgyToolCallUpdate,
    build_agy_tool_call_record, extract_tool_output_text, project_agy_config_options,
    resolve_agy_model_config_target, resolve_agy_thought_level_target,
};
use crate::harness::agy_background::{
    AgyBackgroundTracker, AgyNativeStateReader, AgyNativeStatus, AgyWakeObserver,
    BackgroundTaskSettlementKind, FsAgyNativeStateReader, TrackedBackgroundTask,
    TrackedSubagent, background_settlement_item_id, detect_agy_background_task,
    detect_agy_subagent_spawn, evaluate_agy_background_gate, extract_killed_background_task_id,
    extract_killed_subagents, format_agy_background_summary, wake_reply_item_id,
    wake_thought_item_id,
};
use crate::harness::codex::{
    CodexClient, CodexDynamicToolCallRequest, CodexDynamicToolCallResponse,
    CodexDynamicToolOutputItem, CodexEvent, CodexLaunchConfig, CodexRpcHandle, CodexServerRequest,
    CodexThreadItem, CodexThreadStatus, CodexTurnStatus, ThreadResumeRequest, ThreadStartRequest,
    TurnStartRequest, TurnStartResult, default_workbench_dynamic_tools,
};
use crate::harness::pi::{
    PiClient, PiCompactionOutcome, PiEvent, PiExtensionUiRequest, PiLaunchConfig, PiNativeModel,
    build_pi_tool_call_record, inspect_pi_session_file, split_pi_model_ref,
};
use crate::harness::{
    HarnessError, codex_reasoning_effort, pi_thinking_level_str, thinking_level_from_pi,
    workbench_cli_system_instructions,
};
use crate::lifecycle::{
    BackgroundTasksState, DisconnectReconcileOutcome, PendingDisconnectCheck,
    ProcessLifecycleQueue, ProcessReclaimReport, PromptEnqueueAction, ReclaimBlockerKind,
    ReclaimDecision, ReclaimPhase, ReclaimTransition, SessionReclaimSnapshot,
    evaluate_shared_process_reclaim, format_reclaim_blockers_summary,
    parse_codex_thread_read_turns, reconcile_disconnect_against_native_turns,
};
use crate::model::{
    AgyBackgroundStatus, DEFAULT_MANUAL_EXCERPT_MAX_BYTES, DraftPayload, HarnessKind,
    MAX_MANUAL_EXCERPT_BYTES, ModelOption, PeerTransportKind, SequencedTranscriptItem,
    SubmitOrigin, ThinkingLevel, ThreadReference, ThreadReferenceExcerpt, ThreadRunState,
    ThreadSummary, ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem, TurnMetrics,
    UnifiedDiffFile, merge_confirmed_diff_files,
};
use crate::theme::ToolCategory;
use crate::peer::{
    ActiveRemoteStreamHandle, HostIdentity, HostIdentitySummary, ListRemoteThreadsParams,
    ListRemoteThreadsResponse, ListSharedWorkspacesResponse, LivePeerTrustStore,
    METHOD_DELEGATE_RECONCILE, METHOD_DELEGATE_START, METHOD_DELEGATE_STATUS,
    METHOD_LIST_SHARED_WORKSPACES, METHOD_LIST_THREADS, METHOD_READ_THREAD, METHOD_THREAD_CANCEL,
    METHOD_THREAD_SEND, METHOD_THREAD_TRANSCRIPT_SNAPSHOT, METHOD_WATCH_REGISTER,
    METHOD_WATCH_TERMINAL_CALLBACK, PairingNonceRegistry, PeerDialTarget, PeerError,
    PeerMtlsAcceptor, PeerMtlsConnector, PeerNetworkRuntime, PeerRpcBackend, PeerRpcClient,
    PeerRpcError, PeerRpcServerMetrics, PeerRuntimeShared, ReadRemoteThreadParams,
    RelayRegistrationState, RelayTlsConfig, RemoteDelegateReconcileParams,
    RemoteDelegateReconcileResponse, RemoteDelegateStartParams, RemoteDelegateStartResponse,
    RemoteDelegateStatusParams, RemoteHostThreadsPage, RemoteHostViewManager,
    RemoteSharedWorkspaceInfo, RemoteThreadCancelParams, RemoteThreadSendParams,
    RemoteThreadSummary, RemoteViewPushOutcome, RemoteViewStreamSignal, RemoteWatchRegisterParams,
    RemoteWatchRegisterResponse, SubscribeThreadViewParams, ThreadTranscriptSnapshotParams,
    WatchTerminalCallbackParams, audit_remote_json_value, canonical_remote_delegate_payload_hash,
    connect_peer_with_fallback, consume_peer_pairing_code_into_db,
    discover_local_interface_tailnet_ips, send_watch_terminal_callback,
    spawn_remote_thread_stream_task, validate_opaque_remote_id,
};
use crate::peer::rpc::{AuthorizedThreadViewSnapshot, METHOD_AUTHORIZE_THREAD_VIEW};
use crate::process::{ENV_WORKBENCH_PARENT_PID, ProcessTreeSampler};
use crate::store::{InteractionResolveAction, WorkbenchDb, truncate_utf8_bytes, unix_epoch_ms};
use crate::watch::{
    InitialTerminalSnapshot, RegisterWatchRequest, TargetSettlementContext, WatchListFilter,
    WatchState, WatchTerminalOutcome, can_settle_watch_for_target,
    cancel_undelivered_watches_for_target, claim_pending_watches_for_parent,
    expire_timed_out_watches, format_watch_wake_message, get_watch, has_active_or_pending_watches,
    has_armed_watch_for_target, list_pending_notify_thread_ids, list_watches,
    mark_watches_delivered, mark_watches_undeliverable, normalize_watch_timeout_ms,
    reconcile_watches_on_startup, register_watch, revert_delivering_watches_to_pending,
    settle_armed_watches_for_remote_target, settle_armed_watches_for_target,
};

/// Default bounded capacity for UI -> Core commands.
pub const DEFAULT_COMMAND_CHANNEL_CAPACITY: usize = 256;
/// Default bounded capacity for Core -> UI sequenced events.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 1024;
const ACTIVE_MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(5);
static WORKER_UNIQUE_SEQ: AtomicU64 = AtomicU64::new(1);


mod protocol;
pub use protocol::*;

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
    coalesced_drafts: Mutex<BTreeMap<String, DraftPayload>>,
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

    fn stash_draft(&self, payload: DraftPayload) {
        if let Ok(mut guard) = self.coalesced_drafts.lock() {
            let should_store = guard
                .get(&payload.draft_key)
                .is_none_or(|existing| payload.version >= existing.version);
            if should_store {
                guard.insert(payload.draft_key.clone(), payload);
            }
        }
        self.coalesced_draft_count.fetch_add(1, Ordering::Relaxed);
    }

    fn take_coalesced_drafts(&self) -> BTreeMap<String, DraftPayload> {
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
            Err(TrySendError::Full(UiCommand::SaveDraft { payload })) => {
                self.shared.stash_draft(payload);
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

/// Receiver end of the primary Core -> UI bounded event subscription, backed by
/// [`EventSubscriptionRegistry`] (non-`Clone` to forbid competing MPMC consumption).
pub struct CoreEventReceiver {
    subscription: EventSubscription<SequencedEvent>,
}

impl CoreEventReceiver {
    pub fn try_recv(&self) -> Option<SequencedEvent> {
        loop {
            match self.subscription.try_recv()? {
                SubscriberFrame::Event(ev) => return Some(ev),
                SubscriberFrame::Lagged { .. } => {
                    // Preserve lagged state for explicit inspection/resync while allowing
                    // legacy pollers to observe stream continuity.
                    continue;
                }
            }
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<SequencedEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.subscription.recv_timeout(remaining)? {
                SubscriberFrame::Event(ev) => return Some(ev),
                SubscriberFrame::Lagged { .. } => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                }
            }
        }
    }

    /// Suspends asynchronously until the next [`SequencedEvent`] arrives or the core disconnects.
    pub async fn recv_async(&self) -> Option<SequencedEvent> {
        loop {
            match self.subscription.recv_async().await? {
                SubscriberFrame::Event(ev) => return Some(ev),
                SubscriberFrame::Lagged { .. } => continue,
            }
        }
    }

    /// Drains all immediately available queued events without blocking.
    pub fn drain_ready(&self) -> Vec<SequencedEvent> {
        self.subscription
            .drain_ready()
            .into_iter()
            .filter_map(|frame| match frame {
                SubscriberFrame::Event(ev) => Some(ev),
                SubscriberFrame::Lagged { .. } => None,
            })
            .collect()
    }

    /// Returns `Some(missed_from_seq)` if this primary receiver fell behind its bounded queue.
    pub fn lagged_from_seq(&self) -> Option<u64> {
        self.subscription.lagged_from_seq()
    }

    /// Resets the lagged flag after snapshot resynchronization.
    pub fn ack_resync(&self) {
        self.subscription.ack_resync();
    }
}

/// Handle to a running background [`CoreRuntime`] worker thread.
pub struct CoreHandle {
    sender: CoreCommandSender,
    receiver: CoreEventReceiver,
    control: ControlClient,
    subscriptions: EventSubscriptionRegistry<SequencedEvent>,
    credentials: SessionCredentialRegistry,
    peer_shared: Arc<PeerRuntimeShared>,
    control_pipe_name: Option<String>,
    pipe_server: Mutex<Option<NamedPipeControlServer>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl CoreHandle {
    pub fn sender(&self) -> &CoreCommandSender {
        &self.sender
    }

    pub fn receiver(&self) -> &CoreEventReceiver {
        &self.receiver
    }

    /// Returns a cloneable [`ControlClient`] backed by dedicated `oneshot` (`flume::bounded(1)`)
    /// request/response envelopes (never multiplexed onto the event stream).
    pub fn control(&self) -> &ControlClient {
        &self.control
    }

    /// Returns the active local Windows Named Pipe path when the control pipe server is running (`M4-04`).
    pub fn control_pipe_name(&self) -> Option<&str> {
        self.control_pipe_name.as_deref()
    }

    /// Returns `true` while the local Named Pipe control server is still accepting requests (`M5-04`).
    pub fn is_control_pipe_running(&self) -> bool {
        self.pipe_server
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }

    /// Returns `true` while the background `CoreRuntime` worker thread is still alive (`M5-04`).
    pub fn is_running(&self) -> bool {
        !self.sender.shared.shutdown_requested.load(Ordering::Acquire)
            && self
                .worker
                .lock()
                .map(|guard| guard.is_some())
                .unwrap_or(false)
    }

    /// Returns the runtime's per-session bearer credential registry (`M4-04`).
    pub fn session_credentials(&self) -> &SessionCredentialRegistry {
        &self.credentials
    }

    /// Registers a brand-new isolated event subscriber with its own bounded queue and
    /// `Lagged { missed_from_seq }` snapshot-resync signaling (`M4-01`).
    pub fn subscribe_events(&self, capacity: usize) -> EventSubscription<SequencedEvent> {
        self.subscriptions.subscribe(capacity)
    }

    /// Returns the local host's initialized Ed25519 identity summary (`M6-01`/`M6-04`).
    pub fn host_identity_summary(&self) -> Option<HostIdentitySummary> {
        self.peer_shared.host_identity_summary()
    }

    /// Returns the bound mTLS Peer RPC listen address when the peer server is running (`M6-04`).
    pub fn peer_server_addr(&self) -> Option<SocketAddr> {
        self.peer_shared.server_addr()
    }

    /// Returns live Peer RPC server metrics when the peer server is running (`M6-04`/`M6-05`).
    pub fn peer_server_metrics(&self) -> Option<Arc<PeerRpcServerMetrics>> {
        self.peer_shared.server_metrics()
    }

    /// Returns the live DB-synced mTLS trust store (`M6-02`).
    pub fn peer_trust_store(&self) -> &LivePeerTrustStore {
        self.peer_shared.trust_store()
    }

    /// Constructs a generic-stream `PeerMtlsConnector` using this runtime's host identity and live
    /// trust store (reusable by both M6 Tailscale TCP and M7 Relay WSS tunnels).
    pub fn peer_mtls_connector(&self) -> Option<PeerMtlsConnector> {
        self.peer_shared.mtls_connector()
    }

    /// Constructs a generic-stream `PeerMtlsAcceptor` using this runtime's host identity and live
    /// trust store (reusable by both M6 Tailscale TCP and M7 Relay WSS tunnels).
    pub fn peer_mtls_acceptor(&self) -> Result<PeerMtlsAcceptor, PeerError> {
        self.peer_shared.mtls_acceptor()
    }

    /// Returns the local host's current `workbench-relay` registration state (`M7-03`).
    pub fn peer_relay_state(&self) -> RelayRegistrationState {
        self.peer_shared.relay_state()
    }

    /// Returns the last observed active transport path (`TailscaleDirect`/`Direct`/`Relay`) for `host_id` (`M7-03`).
    pub fn peer_active_transport(&self, host_id: &str) -> Option<PeerTransportKind> {
        self.peer_shared.peer_active_transport(host_id)
    }

    /// Constructs a [`PeerRpcBackend`] bound to this runtime's `ControlClient` and
    /// `EventSubscriptionRegistry` (for serving Peer RPC over any generic M7 Relay stream).
    pub fn peer_rpc_backend(&self) -> Option<PeerRpcBackend> {
        let id = self.peer_shared.host_identity_summary()?;
        Some(PeerRpcBackend::new(
            id.host_id,
            self.control.clone(),
            self.subscriptions.clone(),
        ))
    }

    /// Returns the number of cached transcript items currently resident in the active remote
    /// thread view (`0` on boot and immediately `0` after closing/switching away, `M6-05`).
    pub fn remote_view_cached_items(&self) -> usize {
        self.peer_shared.remote_view_cached_items()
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

    /// Idempotently revokes credentials, stops the Named Pipe control server, signals
    /// `UiCommand::Shutdown`, and joins the background worker thread so every managed Job Object
    /// child process tree is torn down before returning (`M4-05` / `M5-04`).
    ///
    /// Safe to invoke via shared `Arc<CoreHandle>` as well as [`Self::shutdown`].
    pub fn shutdown_sync(&self) {
        self.credentials.revoke_all();
        if let Ok(mut guard) = self.pipe_server.lock()
            && let Some(mut srv) = guard.take()
        {
            srv.shutdown();
        }
        self.sender
            .shared
            .shutdown_requested
            .store(true, Ordering::Release);
        let _ = self
            .sender
            .cmd_tx
            .send_timeout(UiCommand::Shutdown, Duration::from_secs(2));
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }

    /// Requests graceful shutdown and joins the background worker thread.
    pub fn shutdown(self) {
        self.shutdown_sync();
    }
}

impl Drop for CoreHandle {
    fn drop(&mut self) {
        self.shutdown_sync();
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
        let codex_factory = factory_from_mode(&config.codex_mode);
        let pi_factory = pi_factory_from_mode(&config.pi_mode);
        let agy_factory = agy_factory_from_mode(&config.agy_mode);
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
        )
    }

    /// Spawns a background core runtime backed by an in-memory SQLite database.
    pub fn spawn_in_memory(config: CoreRuntimeConfig) -> CoreHandle {
        let codex_factory = factory_from_mode(&config.codex_mode);
        let pi_factory = pi_factory_from_mode(&config.pi_mode);
        let agy_factory = agy_factory_from_mode(&config.agy_mode);
        Self::spawn_inner(
            DbSource::InMemory,
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
        )
    }

    /// Spawns a file-backed core runtime with an explicit lazy [`CodexClientFactory`]
    /// (enables deterministic mock stdio tests exercising lazy startup, cold resume, and streaming).
    pub fn spawn_file_with_codex_factory(
        db_path: PathBuf,
        config: CoreRuntimeConfig,
        factory: CodexClientFactory,
    ) -> CoreHandle {
        let pi_factory = pi_factory_from_mode(&config.pi_mode);
        let agy_factory = agy_factory_from_mode(&config.agy_mode);
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            Some(factory),
            pi_factory,
            agy_factory,
            None,
        )
    }

    /// Spawns a file-backed core runtime with explicit lazy Codex and/or Pi factories.
    pub fn spawn_file_with_factories(
        db_path: PathBuf,
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
    ) -> CoreHandle {
        let agy_factory = agy_factory_from_mode(&config.agy_mode);
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
        )
    }

    /// Spawns an in-memory core runtime with explicit lazy Codex and/or Pi factories.
    pub fn spawn_in_memory_with_factories(
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
    ) -> CoreHandle {
        let agy_factory = agy_factory_from_mode(&config.agy_mode);
        Self::spawn_inner(
            DbSource::InMemory,
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
        )
    }

    /// Spawns a file-backed core runtime with explicit lazy Codex, Pi, and/or agy factories (`M3-01`).
    pub fn spawn_file_with_all_factories(
        db_path: PathBuf,
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
        agy_factory: Option<AgyClientFactory>,
    ) -> CoreHandle {
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
        )
    }

    /// Spawns a file-backed core runtime with explicit Harness factories and a custom
    /// [`AgyNativeStateReader`] (`M3-03`/`M3-04` deterministic native-status & wake tests).
    pub fn spawn_file_with_all_factories_and_agy_reader(
        db_path: PathBuf,
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
        agy_factory: Option<AgyClientFactory>,
        agy_native_reader: Option<Arc<dyn AgyNativeStateReader>>,
    ) -> CoreHandle {
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            agy_native_reader,
        )
    }

    /// Spawns an in-memory core runtime with explicit lazy Codex, Pi, and/or agy factories (`M3-01`).
    pub fn spawn_in_memory_with_all_factories(
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
        agy_factory: Option<AgyClientFactory>,
    ) -> CoreHandle {
        Self::spawn_inner(
            DbSource::InMemory,
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
        )
    }

    fn spawn_inner(
        source: DbSource,
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
        agy_factory: Option<AgyClientFactory>,
        agy_native_reader: Option<Arc<dyn AgyNativeStateReader>>,
    ) -> CoreHandle {
        let cmd_cap = config.command_channel_capacity.max(1);
        let ev_cap = config.event_channel_capacity.max(1);
        let pi_idle_reclaim_timeout = config.pi_idle_reclaim_timeout;
        let agy_idle_reclaim_timeout = config.agy_idle_reclaim_timeout;
        let agy_wake_poll_interval = config.agy_wake_poll_interval;
        let agy_wake_expect_timeout = config.agy_wake_expect_timeout;
        let peer_identity_dir = config.peer_identity_dir.clone();
        let peer_listen_addr = config.peer_listen_addr;
        let allow_loopback_peer_for_test = config.allow_loopback_peer_for_test;
        let peer_relay_url = config.peer_relay_url.clone();
        let peer_relay_tls = config.peer_relay_tls.clone();
        let peer_disable_direct_for_test = config.peer_disable_direct_for_test;
        let agy_native_reader = agy_native_reader
            .unwrap_or_else(|| Arc::new(FsAgyNativeStateReader::new(config.agy_native_home)));
        let (cmd_tx, cmd_rx) = flume::bounded::<UiCommand>(cmd_cap);
        let (control_tx, control_rx) =
            flume::bounded::<ControlCall>(DEFAULT_CONTROL_CHANNEL_CAPACITY);
        let control = ControlClient::new(control_tx);
        let worker_control = control.clone();
        let credentials = SessionCredentialRegistry::new();
        let peer_shared = Arc::new(PeerRuntimeShared::new());
        let worker_peer_shared = Arc::clone(&peer_shared);
        let pipe_server = if config.enable_control_pipe {
            NamedPipeControlServer::start(control.clone(), credentials.clone()).ok()
        } else {
            None
        };
        let control_pipe_name = pipe_server
            .as_ref()
            .map(|srv| srv.pipe_name().to_string());
        let handle_pipe_name = control_pipe_name.clone();
        let worker_credentials = credentials.clone();
        let subscriptions = EventSubscriptionRegistry::<SequencedEvent>::new();
        let primary_subscription = subscriptions.subscribe(ev_cap);
        let worker_subscriptions = subscriptions.clone();
        let shared = Arc::new(SharedChannelState::default());
        let worker_shared = Arc::clone(&shared);

        let worker = thread::Builder::new()
            .name("workbench-core-runtime".to_string())
            .spawn(move || {
                run_worker_loop(
                    source,
                    cmd_rx,
                    control_rx,
                    worker_control,
                    worker_subscriptions,
                    worker_shared,
                    codex_factory,
                    pi_factory,
                    agy_factory,
                    pi_idle_reclaim_timeout,
                    agy_idle_reclaim_timeout,
                    agy_native_reader,
                    agy_wake_poll_interval,
                    agy_wake_expect_timeout,
                    control_pipe_name,
                    worker_credentials,
                    peer_identity_dir,
                    peer_listen_addr,
                    allow_loopback_peer_for_test,
                    peer_relay_url,
                    peer_relay_tls,
                    peer_disable_direct_for_test,
                    worker_peer_shared,
                );
            })
            .expect("failed to spawn workbench-core-runtime thread");

        CoreHandle {
            sender: CoreCommandSender::new(cmd_tx, cmd_cap, shared),
            receiver: CoreEventReceiver {
                subscription: primary_subscription,
            },
            control,
            subscriptions,
            credentials,
            peer_shared,
            control_pipe_name: handle_pipe_name,
            pipe_server: Mutex::new(pipe_server),
            worker: Mutex::new(Some(worker)),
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

fn pi_factory_from_mode(mode: &CorePiMode) -> Option<PiClientFactory> {
    match mode {
        CorePiMode::Disabled => None,
        CorePiMode::AutoDiscover { override_path } => {
            let override_path = override_path.clone();
            Some(Arc::new(move |req: &PiSessionLaunchRequest| {
                let mut launch = PiLaunchConfig::discover(override_path.as_deref())?;
                if let Some(ref cwd) = req.cwd {
                    launch = launch.with_cwd(cwd);
                }
                if let Some(ref session_file) = req.session_file {
                    launch = launch.with_session_file(session_file);
                }
                if let Some(ref prompt) = req.append_system_prompt {
                    launch = launch.with_append_system_prompt(prompt.clone());
                }
                launch = launch.with_env_vars(&req.env);
                PiClient::spawn(&launch)
            }))
        }
        CorePiMode::CustomLaunch(base) => {
            let base = base.clone();
            Some(Arc::new(move |req: &PiSessionLaunchRequest| {
                let mut launch = base.clone();
                if let Some(ref cwd) = req.cwd {
                    launch = launch.with_cwd(cwd);
                }
                if let Some(ref session_file) = req.session_file {
                    launch = launch.with_session_file(session_file);
                }
                if let Some(ref prompt) = req.append_system_prompt {
                    launch = launch.with_append_system_prompt(prompt.clone());
                }
                launch = launch.with_env_vars(&req.env);
                PiClient::spawn(&launch)
            }))
        }
    }
}

fn agy_factory_from_mode(mode: &CoreAgyMode) -> Option<AgyClientFactory> {
    match mode {
        CoreAgyMode::Disabled => None,
        CoreAgyMode::AutoDiscover { override_path } => {
            let override_path = override_path.clone();
            Some(Arc::new(move |req: &AgySessionLaunchRequest| {
                let mut launch = AgyLaunchConfig::discover(override_path.as_deref())?;
                if let Some(ref cwd) = req.cwd {
                    launch = launch.with_cwd(cwd);
                }
                launch = launch.with_env_vars(&req.env);
                AgyClient::spawn(&launch)
            }))
        }
        CoreAgyMode::CustomLaunch(base) => {
            let base = base.clone();
            Some(Arc::new(move |req: &AgySessionLaunchRequest| {
                let mut launch = base.clone();
                if let Some(ref cwd) = req.cwd {
                    launch = launch.with_cwd(cwd);
                }
                launch = launch.with_env_vars(&req.env);
                AgyClient::spawn(&launch)
            }))
        }
    }
}

fn emit_event(
    seq_gen: &SeqGenerator,
    subscriptions: &EventSubscriptionRegistry<SequencedEvent>,
    shared: &SharedChannelState,
    event: CoreEvent,
) {
    let sequenced = SequencedEvent {
        seq: seq_gen.next_seq(),
        event,
    };
    let stats = subscriptions.publish(sequenced.seq, &sequenced);
    let missed = stats.newly_lagged.saturating_add(stats.already_lagged);
    if missed > 0 {
        shared
            .dropped_events_backpressure
            .fetch_add(missed as u64, Ordering::Relaxed);
    }
}

fn flush_coalesced_drafts(
    db: &mut WorkbenchDb,
    seq_gen: &SeqGenerator,
    subscriptions: &EventSubscriptionRegistry<SequencedEvent>,
    shared: &SharedChannelState,
) {
    let pending = shared.take_coalesced_drafts();
    let now = unix_epoch_ms();
    for (_key, payload) in pending {
        let saved_len = payload.text.len();
        let draft_key = payload.draft_key.clone();
        let version = payload.version;
        match db.save_draft(&payload, now) {
            Ok(applied) => emit_event(
                seq_gen,
                subscriptions,
                shared,
                CoreEvent::DraftSaved {
                    draft_key,
                    version,
                    saved_len,
                    applied,
                },
            ),
            Err(err) => emit_event(
                seq_gen,
                subscriptions,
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
    /// Connection generation of the `CodexClient` that owns this turn (`M4-03`).
    connection_generation: u64,
    /// Monotonic launch ID from [`PendingTurnLaunch`] guarding against `StopTurn` + immediate
    /// resend `TurnStarted` races (`R-018`).
    launch_id: u64,
    native_thread_id: String,
    turn_id: String,
    prompt_text: String,
    model_id: Option<String>,
    thinking_level: Option<ThinkingLevel>,
    started_at: Instant,
    last_elapsed_secs: u64,
    last_action_summary: String,
    turn_metrics: TurnMetrics,
    in_flight_text: HashMap<String, String>,
    in_flight_reasoning: HashMap<String, String>,
    in_flight_tool_output: HashMap<String, String>,
    pending_file_previews: HashMap<String, Vec<UnifiedDiffFile>>,
    confirmed_file_changes: Vec<UnifiedDiffFile>,
}

struct QueuedCodexPrompt {
    thread: ThreadSummary,
    content: String,
    model_id: Option<String>,
    thinking_level: Option<ThinkingLevel>,
    submitted_at: Instant,
}

struct ReclaimTeardownOutcome {
    ok: bool,
    remaining_pids: Vec<u32>,
    error: Option<String>,
    elapsed_ms: u64,
}

struct PendingCodexServerRequest {
    request_key: String,
    local_thread_id: String,
    request: CodexServerRequest,
}

struct ActivePiToolState {
    tool_name: String,
    args: serde_json::Value,
    output: String,
    started_at: Instant,
}

struct ActivePiTurn {
    /// Monotonic per-turn generation token (`R-012`) guarding against stale `AgentEnd` after `StopTurn`.
    turn_token: u64,
    /// Becomes `true` once the matching `AgentStart` frame arrives on stdout.
    agent_started: bool,
    started_at: Instant,
    last_elapsed_secs: u64,
    last_action_summary: String,
    turn_metrics: TurnMetrics,
    active_message_id: Option<String>,
    in_flight_text: HashMap<String, String>,
    in_flight_thinking: HashMap<String, String>,
    in_flight_tools: HashMap<String, ActivePiToolState>,
    confirmed_file_changes: Vec<UnifiedDiffFile>,
    had_error: bool,
}

struct QueuedPiPrompt {
    thread: ThreadSummary,
    content: String,
    model_id: Option<String>,
    thinking_level: Option<ThinkingLevel>,
    submitted_at: Instant,
}

struct PiReclaimTeardownOutcome {
    thread_id: String,
    ok: bool,
    remaining_pids: Vec<u32>,
    error: Option<String>,
    elapsed_ms: u64,
    auto_triggered: bool,
}

struct PiEnsureOutcome {
    cold_resumed: bool,
    resumed_session_id: Option<String>,
    resume_latency_ms: Option<u64>,
    empty_config_restored: bool,
}

struct PendingPiInteraction {
    local_thread_id: String,
    request: PiExtensionUiRequest,
}

struct ActiveAgyToolState {
    item_id: String,
    update: AgyToolCallUpdate,
    started_at: Instant,
}

struct ActiveAgyTurn {
    in_flight_prompt_ids: HashSet<i64>,
    started_at: Instant,
    last_elapsed_secs: u64,
    last_action_summary: String,
    turn_metrics: TurnMetrics,
    active_text_item_id: Option<String>,
    in_flight_text: String,
    active_thought_item_id: Option<String>,
    in_flight_thought: String,
    tools_by_wire_id: HashMap<String, ActiveAgyToolState>,
    confirmed_file_changes: Vec<UnifiedDiffFile>,
}

enum PendingAgyInteractionKind {
    Permission(Box<AgyPermissionRequest>),
    Elicitation(Box<AgyElicitationRequest>),
}

struct PendingAgyInteraction {
    local_thread_id: String,
    request_key: String,
    kind: PendingAgyInteractionKind,
}

struct QueuedAgyPrompt {
    thread: ThreadSummary,
    content: String,
    model_id: Option<String>,
    thinking_level: Option<ThinkingLevel>,
    submitted_at: Instant,
}

struct AgyReclaimTeardownOutcome {
    thread_id: String,
    ok: bool,
    remaining_pids: Vec<u32>,
    error: Option<String>,
    elapsed_ms: u64,
    auto_triggered: bool,
}

struct AgyEnsureOutcome {
    session_id: String,
    cold_resumed: bool,
    resume_latency_ms: Option<u64>,
}

struct CodexPreparedThread {
    native_tid: String,
    cold_resume_info: Option<(String, u64)>,
    newly_started: bool,
}

enum WorkerAsyncResult {
    CodexThreadPrepared {
        thread: ThreadSummary,
        content: String,
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        effort: Option<String>,
        cwd: Option<String>,
        launch: PendingTurnLaunch,
        result: Result<CodexPreparedThread, HarnessError>,
    },
    CodexTurnStarted {
        thread: ThreadSummary,
        native_tid: String,
        content: String,
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        launch: PendingTurnLaunch,
        result: Result<TurnStartResult, HarnessError>,
    },
    /// Completed on-demand `list_threads` RPC for an expanded remote host (`M6-05`).
    RemoteHostThreadsLoaded {
        host_id: String,
        shared_workspace_id: Option<String>,
        search: String,
        is_append: bool,
        result: Result<ListRemoteThreadsResponse, PeerRpcError>,
    },
    /// Completed on-demand remote `read_thread` excerpt request for composer insertion (`M6-06`).
    RemoteReferenceExcerptLoaded {
        target_draft_key: String,
        reference: ThreadReference,
        max_bytes: usize,
        result: Result<serde_json::Value, PeerRpcError>,
    },
    /// Completed UI-initiated remote `thread_send` prompt submission (`M6-06`).
    RemotePromptSent {
        host_id: String,
        thread_id: String,
        draft_key: String,
        draft_version: u64,
        result: Result<serde_json::Value, PeerRpcError>,
    },
    /// Live remote thread view stream signal (Opened / Push / Resynced / Error, `M6-05`).
    RemoteViewStream(RemoteViewStreamSignal),
    /// Completed remote delegation `delegate_start` RPC initiated by a local tool call (`M6-04`).
    RemoteDelegateStartFinished {
        local_delegation_id: String,
        target_host_id: String,
        caller_thread_id: String,
        caller_principal: String,
        watch_timeout_ms: Option<i64>,
        result: Result<RemoteDelegateStartResponse, PeerRpcError>,
        reply_target: RemoteToolReplyTarget,
    },
    /// Completed generic remote tool RPC (`thread_read` / `thread_send` / `thread_cancel` / `thread_watch`).
    RemoteSimpleToolFinished {
        caller_thread_id: String,
        caller_principal: String,
        host_id: String,
        thread_id: Option<String>,
        watch_registration: Option<RemoteWatchLocalRegistration>,
        result: Result<serde_json::Value, PeerRpcError>,
        reply_target: RemoteToolReplyTarget,
    },
    /// Completed `delegate_reconcile` RPC batch for in-flight `Dispatching` remote delegations (`M6-04`).
    RemoteDelegationReconciled {
        host_id: String,
        entries: Vec<(String, Result<RemoteDelegateReconcileResponse, PeerRpcError>)>,
    },
    /// Active transport kind observed on a successful outbound peer RPC (`M7-03`).
    PeerTransportObserved {
        host_id: String,
        transport: PeerTransportKind,
    },
    /// Host-side Relay `/register` daemon state transition (`M7-03`).
    PeerRelayStateChanged(RelayRegistrationState),
}

enum RemoteToolReplyTarget {
    SessionControl(ControlOneshotSender<Result<ControlResponse, ControlError>>),
    CodexDynamicTool {
        rpc: CodexRpcHandle,
        request_key: String,
    },
}

#[derive(Debug, Clone)]
struct RemoteWatchLocalRegistration {
    target_host_id: String,
    target_thread_id: String,
    notify_thread_id: String,
    delegation_request_id: Option<String>,
    timeout_ms: Option<i64>,
}

#[derive(Debug, Clone)]
struct RemoteWatchSubscriber {
    caller_host_id: String,
    target_thread_id: String,
    notify_thread_id: String,
    delegation_request_id: Option<String>,
    expires_at_ms: i64,
}

enum WorkerInput {
    Command(Result<UiCommand, flume::RecvError>),
    Control(Result<ControlCall, flume::RecvError>),
    Async(Box<Result<WorkerAsyncResult, flume::RecvError>>),
    Codex(Result<CodexEvent, flume::RecvError>),
    Pi {
        thread_id: String,
        event: Result<PiEvent, flume::RecvError>,
    },
    Agy {
        thread_id: String,
        event: Result<AgyEvent, flume::RecvError>,
    },
    ReclaimDone(Result<ReclaimTeardownOutcome, flume::RecvError>),
    PiReclaimDone {
        thread_id: String,
        outcome: Result<PiReclaimTeardownOutcome, flume::RecvError>,
    },
    AgyReclaimDone {
        thread_id: String,
        outcome: Result<AgyReclaimTeardownOutcome, flume::RecvError>,
    },
}

struct CoreWorker {
    db: WorkbenchDb,
    seq_gen: SeqGenerator,
    subscriptions: EventSubscriptionRegistry<SequencedEvent>,
    shared: Arc<SharedChannelState>,
    async_result_tx: Sender<WorkerAsyncResult>,
    async_result_rx: Receiver<WorkerAsyncResult>,
    pending_turn_launches: PendingTurnLaunchGuard,
    codex_dispatch_workers: Vec<JoinHandle<()>>,
    codex_factory: Option<CodexClientFactory>,
    codex_client: Option<CodexClient>,
    pi_factory: Option<PiClientFactory>,
    agy_factory: Option<AgyClientFactory>,
    agy_native_reader: Arc<dyn AgyNativeStateReader>,
    agy_idle_reclaim_timeout: Option<Duration>,
    agy_wake_poll_interval: Duration,
    agy_wake_expect_timeout: Duration,
    agy_clients: HashMap<String, AgyClient>,
    agy_session_ids: HashMap<String, String>,
    agy_config_options: HashMap<String, Vec<AgyConfigOption>>,
    agy_available_models: HashMap<String, Vec<AgyAvailableModel>>,
    agy_current_modes: HashMap<String, String>,
    active_agy_turns: HashMap<String, ActiveAgyTurn>,
    agy_aborted_prompt_ids: HashMap<String, HashSet<i64>>,
    pending_agy_interactions: HashMap<String, PendingAgyInteraction>,
    agy_lifecycles: HashMap<String, ProcessLifecycleQueue<QueuedAgyPrompt>>,
    agy_last_activity_at: HashMap<String, Instant>,
    agy_auto_reclaim_blocked_kinds: HashMap<String, Vec<ReclaimBlockerKind>>,
    agy_reclaim_done_rxs: HashMap<String, Receiver<AgyReclaimTeardownOutcome>>,
    agy_reclaim_workers: HashMap<String, JoinHandle<()>>,
    last_agy_resume_latency_ms: Option<u64>,
    last_agy_resumed_session_id: Option<String>,
    agy_background_trackers: HashMap<String, AgyBackgroundTracker>,
    agy_wake_observers: HashMap<String, AgyWakeObserver>,
    agy_last_emitted_bg_status: HashMap<String, AgyBackgroundStatus>,
    pi_idle_reclaim_timeout: Option<Duration>,
    pi_clients: HashMap<String, PiClient>,
    pi_catalog: Vec<PiNativeModel>,
    active_pi_turns: HashMap<String, ActivePiTurn>,
    next_pi_turn_token: u64,
    /// FIFO queue of `(turn_token, had_agent_started)` cancelled via `StopTurn` whose late
    /// `AgentEnd` has not yet arrived (`R-012`).
    pi_aborted_turn_tokens: HashMap<String, VecDeque<(u64, bool)>>,
    pi_compacting_threads: HashSet<String>,
    pi_lifecycles: HashMap<String, ProcessLifecycleQueue<QueuedPiPrompt>>,
    pi_last_activity_at: HashMap<String, Instant>,
    /// Tracks last auto-reclaim blocker signature per Pi thread so idle ticks don't spam identical events.
    pi_auto_reclaim_blocked_kinds: HashMap<String, Vec<ReclaimBlockerKind>>,
    pi_reclaim_done_rxs: HashMap<String, Receiver<PiReclaimTeardownOutcome>>,
    pi_reclaim_workers: HashMap<String, JoinHandle<()>>,
    last_pi_resume_latency_ms: Option<u64>,
    last_pi_resumed_session_id: Option<String>,
    pending_pi_interactions: HashMap<String, PendingPiInteraction>,
    codex_lifecycle: ProcessLifecycleQueue<QueuedCodexPrompt>,
    codex_hosted_threads: HashSet<String>,
    compacting_threads: HashSet<String>,
    interrupting_turns: HashMap<String, String>,
    active_background_tasks: HashMap<String, HashSet<String>>,
    reclaim_done_rx: Option<Receiver<ReclaimTeardownOutcome>>,
    reclaim_worker: Option<JoinHandle<()>>,
    last_resume_latency_ms: Option<u64>,
    last_resumed_session_id: Option<String>,
    native_to_local_thread: HashMap<String, String>,
    attached_native_threads: HashSet<String>,
    active_turns: HashMap<String, ActiveCodexTurn>,
    cancelled_codex_turns: HashMap<String, HashSet<String>>,
    codex_cancelled_unconfirmed_launches: HashMap<String, usize>,
    pending_server_requests: HashMap<String, PendingCodexServerRequest>,
    pending_disconnect_checks: HashMap<String, PendingDisconnectCheck>,
    pending_disconnect_retries: HashMap<String, PendingDisconnectCheck>,
    last_completed_turn_ids: HashMap<String, String>,
    memory_sampler: ProcessTreeSampler,
    last_memory_sample_at: Instant,
    notice_seq: u64,
    control_pipe_name: Option<String>,
    session_credentials: SessionCredentialRegistry,
    /// Maps locally spawned delegated `child_thread_id -> delegation_id` for native acceptance
    /// and terminal phase persistence (`M4-10`).
    active_delegations_by_child: HashMap<String, String>,
    /// Tracks in-flight `SubmitOrigin::WatchWake` dispatches keyed by parent `notify_thread_id`
    /// awaiting native Harness acceptance proof before transitioning `Delivering -> Delivered` (`M5-02`).
    in_flight_watch_wakes: HashMap<String, InFlightWatchWake>,
    /// Local host Ed25519 identity + self-signed X.509 certificate (`M6-01`).
    host_identity: HostIdentity,
    /// Single-use pairing nonce registry preventing replay/expired pairing consumption (`M6-01`).
    pairing_nonces: PairingNonceRegistry,
    /// Live mTLS trust store synchronized with SQLite `paired_peers` (`M6-02`).
    peer_trust_store: LivePeerTrustStore,
    /// Shared peer state readable from `CoreHandle` (`M6-04`/`M6-05`).
    peer_shared: Arc<PeerRuntimeShared>,
    /// Lazy Tokio networking runtime hosting Peer RPC server & outbound mTLS tasks (`M6-04`/`M6-05`).
    peer_net: Arc<PeerNetworkRuntime>,
    /// Control client passed to [`PeerRpcBackend`] so incoming mTLS Peer RPC frames route cleanly
    /// through the dedicated control channel (`M6-04`).
    peer_control_client: ControlClient,
    /// On-demand remote host sidebar pagination + single active remote view cache (`M6-05`).
    remote_views: RemoteHostViewManager,
    /// Active remote view stream subscription task handle (cancelled immediately on switch/close).
    active_remote_stream: Option<ActiveRemoteStreamHandle>,
    /// Monotonic generation token guarding against stale signals from closed remote streams.
    remote_stream_gen: u64,
    /// Remote peers subscribed to local thread terminal watch callbacks (`target_thread_id -> list`).
    remote_watch_subscribers: HashMap<String, Vec<RemoteWatchSubscriber>>,
    /// Configured default cloud Relay WSS URL persisted in SQLite `app_preferences` (`M7-03`).
    peer_relay_url: Option<String>,
    /// Outer TLS trust config for outbound WSS Relay connections (`M7-03`).
    peer_relay_tls: RelayTlsConfig,
    /// When `true`, skips all direct TCP endpoints to force Relay-only mode (`M7-04`).
    peer_disable_direct_for_test: bool,
}

#[derive(Debug, Clone)]
struct InFlightWatchWake {
    watch_ids: Vec<String>,
    harness: HarnessKind,
    codex_launch_id: Option<u64>,
    dispatch_attempted: bool,
}

impl CoreWorker {
    fn emit(&self, event: CoreEvent) {
        emit_event(&self.seq_gen, &self.subscriptions, &self.shared, event);
    }

    fn next_notice_id(&mut self, prefix: &str) -> String {
        self.notice_seq = self.notice_seq.saturating_add(1);
        let global_seq = WORKER_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{:x}-{global_seq}", unix_epoch_ms())
    }

    fn flush_drafts(&mut self) {
        flush_coalesced_drafts(&mut self.db, &self.seq_gen, &self.subscriptions, &self.shared);
    }

    fn prune_finished_dispatch_workers(&mut self) {
        let mut idx = 0;
        while idx < self.codex_dispatch_workers.len() {
            if self.codex_dispatch_workers[idx].is_finished() {
                let handle = self.codex_dispatch_workers.swap_remove(idx);
                let _ = handle.join();
            } else {
                idx += 1;
            }
        }
    }

    fn handle_control_call(&mut self, call: ControlCall) {
        let now = unix_epoch_ms();
        let ControlCall { request, reply_tx } = call;
        let response: Result<ControlResponse, ControlError> = match request {
            ControlRequest::RegisterDelegation(req) => register_delegation(&mut self.db, &req, now)
                .map(ControlResponse::DelegationRegistered)
                .map_err(ControlError::from),
            ControlRequest::GetDelegation { delegation_id } => {
                get_delegation(&self.db, &delegation_id)
                    .map(ControlResponse::Delegation)
                    .map_err(ControlError::from)
            }
            ControlRequest::GetDelegationByKey {
                caller_principal,
                request_id,
            } => get_delegation_by_key(&self.db, &caller_principal, &request_id)
                .map(ControlResponse::Delegation)
                .map_err(ControlError::from),
            ControlRequest::ListDelegations { filter } => list_delegations(&self.db, &filter)
                .map(ControlResponse::Delegations)
                .map_err(ControlError::from),
            ControlRequest::MarkDelegationDispatching {
                delegation_id,
                child_thread_id,
            } => mark_dispatching(&mut self.db, &delegation_id, child_thread_id.as_deref(), now)
                .map(ControlResponse::DelegationUpdated)
                .map_err(ControlError::from),
            ControlRequest::MarkDelegationAccepted {
                delegation_id,
                child_thread_id,
                evidence,
            } => mark_accepted(
                &mut self.db,
                &delegation_id,
                child_thread_id.as_deref(),
                &evidence,
                now,
            )
            .map(ControlResponse::DelegationUpdated)
            .map_err(ControlError::from),
            ControlRequest::MarkDelegationTerminal {
                delegation_id,
                phase,
                result_cursor_seq,
                error_message,
            } => mark_terminal(
                &mut self.db,
                &delegation_id,
                phase,
                result_cursor_seq,
                error_message.as_deref(),
                now,
            )
            .map(ControlResponse::DelegationUpdated)
            .map_err(ControlError::from),
            ControlRequest::CancelDelegation {
                delegation_id,
                reason,
            } => {
                let res = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Cancelled,
                    None,
                    reason.as_deref(),
                    now,
                )
                .map_err(ControlError::from);
                if let Ok(ref rec) = res
                    && let Some(ref child_tid) = rec.child_thread_id
                {
                    let cancel_reason = reason
                        .as_deref()
                        .unwrap_or("委派已主动取消，未投递 Watch 已清理");
                    let _ = cancel_undelivered_watches_for_target(
                        &mut self.db,
                        child_tid,
                        cancel_reason,
                        now,
                    );
                }
                res.map(ControlResponse::DelegationUpdated)
            }
            ControlRequest::ReconcileInFlightDelegations { reason } => {
                reconcile_in_flight_delegations(&mut self.db, &reason, now)
                    .map(ControlResponse::ReconciledDelegations)
                    .map_err(ControlError::from)
            }
            ControlRequest::CreateManualRetryAttempt(req) => {
                create_manual_retry_attempt(&mut self.db, &req, now)
                    .map(ControlResponse::DelegationRegistered)
                    .map_err(ControlError::from)
            }
            ControlRequest::RegisterWatch(req) => self
                .register_watch_and_maybe_drain(&req, now)
                .map(ControlResponse::WatchRegistered)
                .map_err(ControlError::from),
            ControlRequest::GetWatch { watch_id } => get_watch(&self.db, &watch_id)
                .map(ControlResponse::Watch)
                .map_err(ControlError::from),
            ControlRequest::ListWatches { filter } => list_watches(&self.db, &filter)
                .map(ControlResponse::Watches)
                .map_err(ControlError::from),
            ControlRequest::CancelWatchesForTarget {
                target_thread_id,
                reason,
            } => cancel_undelivered_watches_for_target(
                &mut self.db,
                &target_thread_id,
                reason.as_deref().unwrap_or("目标会话已主动取消"),
                now,
            )
            .map(ControlResponse::WatchesUpdated)
            .map_err(ControlError::from),
            ControlRequest::ExecuteSessionTool {
                caller_thread_id,
                harness,
                caller_principal,
                command,
                arguments,
            } => {
                if let Some(reply_tx) = self.try_dispatch_remote_session_tool(
                    &caller_thread_id,
                    &caller_principal,
                    command,
                    &arguments,
                    reply_tx,
                    now,
                ) {
                    let reply = self.handle_session_control_tool(
                        &caller_thread_id,
                        harness,
                        &caller_principal,
                        command,
                        &arguments,
                        now,
                    );
                    let _ = reply_tx.send(Ok(ControlResponse::SessionToolResult(reply)));
                }
                return;
            }
            ControlRequest::PeerRpcCall {
                caller_host_id,
                method,
                params,
            } => Ok(ControlResponse::PeerRpcResult(self.handle_peer_rpc_call(
                &caller_host_id,
                &method,
                params,
                now,
            ))),
        };
        let _ = reply_tx.send(response);
    }

    fn build_session_control_env(
        &self,
        local_tid: &str,
        harness: HarnessKind,
    ) -> Vec<(String, String)> {
        let mut env = vec![(
            ENV_WORKBENCH_PARENT_PID.to_string(),
            std::process::id().to_string(),
        )];
        if let Some(ref pipe_name) = self.control_pipe_name
            && let Ok(cred) = self.session_credentials.issue(local_tid, harness, None)
        {
            env.push((ENV_WORKBENCH_CONTROL_PIPE.to_string(), pipe_name.clone()));
            env.push((ENV_WORKBENCH_SESSION_TOKEN.to_string(), cred.token));
            if let Some(cli_path) = discover_workbench_cli_binary() {
                env.push((
                    ENV_WORKBENCH_CLI_PATH.to_string(),
                    cli_path.to_string_lossy().into_owned(),
                ));
            }
        }
        env
    }

    fn extract_thread_reference_excerpt(
        &self,
        target_draft_key: String,
        reference: &ThreadReference,
        max_bytes: usize,
        now: i64,
    ) -> ThreadReferenceExcerpt {
        let budget = if max_bytes == 0 {
            DEFAULT_MANUAL_EXCERPT_MAX_BYTES
        } else {
            max_bytes.min(MAX_MANUAL_EXCERPT_BYTES)
        };
        let canonical_uri = reference.canonical_uri();

        if reference.is_remote() {
            return ThreadReferenceExcerpt {
                target_draft_key,
                thread_id: reference.thread_id.clone(),
                uri: canonical_uri,
                title: reference.title.clone(),
                harness: reference.harness,
                excerpt: String::new(),
                item_seq: None,
                byte_len: 0,
                truncated: false,
                available: false,
                unavailable_reason: Some(format!(
                    "远端主机 '{}' 离线或未连通，暂无法拉取会话摘录",
                    reference.host_id.as_deref().unwrap_or("remote")
                )),
            };
        }

        let target_tid = if !reference.thread_id.trim().is_empty() {
            reference.thread_id.trim().to_string()
        } else {
            match parse_thread_reference_target(&reference.uri) {
                Ok(parsed) if parsed.host_id.is_none() => parsed.thread_id,
                _ => {
                    return ThreadReferenceExcerpt {
                        target_draft_key,
                        thread_id: reference.thread_id.clone(),
                        uri: canonical_uri,
                        title: reference.title.clone(),
                        harness: reference.harness,
                        excerpt: String::new(),
                        item_seq: None,
                        byte_len: 0,
                        truncated: false,
                        available: false,
                        unavailable_reason: Some("无效的引用会话标识".to_string()),
                    };
                }
            }
        };

        let meta = self.db.get_thread_metadata(&target_tid, now).ok().flatten();
        let title = meta
            .as_ref()
            .map(|m| m.title.clone())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| reference.title.clone());
        let harness = meta.as_ref().map(|m| m.harness).unwrap_or(reference.harness);

        if let Ok(result_view) = self.db.read_thread_result(&target_tid, budget)
            && let Some(item) = result_view.result
        {
            return ThreadReferenceExcerpt {
                target_draft_key,
                thread_id: target_tid,
                uri: canonical_uri,
                title,
                harness,
                excerpt: item.content,
                item_seq: Some(item.item_seq),
                byte_len: item.byte_len,
                truncated: item.truncated,
                available: true,
                unavailable_reason: None,
            };
        }

        if let Ok(msg_view) = self
            .db
            .read_thread_messages(&target_tid, None, None, 1, budget)
            && let Some(last_msg) = msg_view.messages.into_iter().last()
        {
            return ThreadReferenceExcerpt {
                target_draft_key,
                thread_id: target_tid,
                uri: canonical_uri,
                title,
                harness,
                excerpt: last_msg.content,
                item_seq: Some(last_msg.item_seq),
                byte_len: last_msg.byte_len,
                truncated: last_msg.truncated,
                available: true,
                unavailable_reason: None,
            };
        }

        ThreadReferenceExcerpt {
            target_draft_key,
            thread_id: target_tid,
            uri: canonical_uri,
            title,
            harness,
            excerpt: String::new(),
            item_seq: None,
            byte_len: 0,
            truncated: false,
            available: false,
            unavailable_reason: Some("该引用会话尚无可摘录的已提交消息".to_string()),
        }
    }

    fn has_harness_factory(&self, harness: HarnessKind) -> bool {
        match harness {
            HarnessKind::Codex => self.codex_factory.is_some(),
            HarnessKind::Pi => self.pi_factory.is_some(),
            HarnessKind::Agy => self.agy_factory.is_some(),
        }
    }

    /// After a brand-new local `delegate_start` is registered, automatically creates the child
    /// thread with `SubmitOrigin::Delegation` (zero focus steal, zero draft clear), transitions
    /// `delegation_requests` to `Dispatching`, dispatches to the target Harness, and returns the
    /// refreshed tool response containing `child_thread_id` and latest phase (`M4-10`).
    fn maybe_dispatch_registered_delegation(
        &mut self,
        caller: &VerifiedToolCaller,
        arguments: &serde_json::Value,
        resp: CodexDynamicToolCallResponse,
        now: i64,
    ) -> CodexDynamicToolCallResponse {
        if !resp.success {
            return resp;
        }
        let Some(mut body) = resp
            .content_items
            .first()
            .and_then(|item| match item {
                CodexDynamicToolOutputItem::InputText { text } => {
                    serde_json::from_str::<serde_json::Value>(text).ok()
                }
            })
        else {
            return resp;
        };
        let watch_timeout_opt = parse_delegate_watch_option(arguments).ok().flatten();
        if body
            .get("deduplicated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            if let Some(timeout_ms) = watch_timeout_opt
                && let Some(delegation_val) = body.get("delegation")
                && let Some(child_tid) = delegation_val
                    .get("child_thread_id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            {
                let del_id = delegation_val
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let req = RegisterWatchRequest {
                    delegation_request_id: del_id,
                    target_thread_id: child_tid.to_string(),
                    target_host_id: delegation_val
                        .get("target_host_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    notify_thread_id: caller.thread_id.clone(),
                    timeout_ms: Some(timeout_ms),
                };
                match self.register_watch_and_maybe_drain(&req, now) {
                    Ok(outcome) => {
                        if let Ok(wval) = serde_json::to_value(outcome.record()) {
                            body["watch"] = wval;
                            return CodexDynamicToolCallResponse::ok_json(&body);
                        }
                    }
                    Err(err) => {
                        body["watch"] = serde_json::json!({
                            "not_registered": true,
                            "reason": err.to_string(),
                        });
                        return CodexDynamicToolCallResponse::ok_json(&body);
                    }
                }
            }
            return resp;
        }
        let Some(delegation_val) = body.get("delegation") else {
            return resp;
        };
        if delegation_val
            .get("phase")
            .and_then(serde_json::Value::as_str)
            != Some("registered")
        {
            return resp;
        }
        if delegation_val
            .get("target_host_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|h| !h.trim().is_empty())
        {
            return resp;
        }
        let Some(delegation_id) = delegation_val
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        else {
            return resp;
        };
        let Some(workspace_id) = delegation_val
            .get("workspace_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        else {
            return resp;
        };
        let Some(target_harness) = delegation_val
            .get("harness")
            .and_then(serde_json::Value::as_str)
            .and_then(HarnessKind::from_code)
        else {
            return resp;
        };
        if !self.has_harness_factory(target_harness) {
            return resp;
        }
        let Some(prompt) = arguments
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return resp;
        };
        let model_id = arguments
            .get("model_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let thinking_level = arguments
            .get("thinking_level")
            .and_then(serde_json::Value::as_str)
            .and_then(ThinkingLevel::from_code);

        let origin = SubmitOrigin::Delegation {
            request_id: delegation_id.clone(),
            parent_thread_id: caller.thread_id.clone(),
        };
        let Ok((mut child_thread, user_item, created_new_thread)) = self.db.submit_prompt(
            &workspace_id,
            None,
            &prompt,
            target_harness,
            model_id.as_deref(),
            thinking_level,
            &origin,
            now,
        ) else {
            return resp;
        };

        if let Ok(dispatched) = mark_dispatching(
            &mut self.db,
            &delegation_id,
            Some(&child_thread.id),
            now,
        ) {
            child_thread.parent_thread_id = dispatched.parent_thread_id.clone();
            child_thread.delegation_request_id = Some(dispatched.id.clone());
            child_thread.delegation_phase = Some(dispatched.phase);
            self.active_delegations_by_child
                .insert(child_thread.id.clone(), delegation_id.clone());
        }

        self.emit(CoreEvent::PromptSubmitted {
            thread: child_thread.clone(),
            user_item,
            created_new_thread,
            origin,
        });

        // M5-02: Register durable watch BEFORE dispatching child prompt so instant completions
        // never race ahead of watch arming; watch failure never invalidates the delegation.
        let mut attached_watch_json: Option<serde_json::Value> = None;
        if let Some(timeout_ms) = watch_timeout_opt {
            let watch_req = RegisterWatchRequest {
                delegation_request_id: Some(delegation_id.clone()),
                target_thread_id: child_thread.id.clone(),
                target_host_id: None,
                notify_thread_id: caller.thread_id.clone(),
                timeout_ms: Some(timeout_ms),
            };
            match register_watch(&mut self.db, &watch_req, None, now) {
                Ok(outcome) => {
                    attached_watch_json = serde_json::to_value(outcome.record()).ok();
                }
                Err(err) => {
                    attached_watch_json = Some(serde_json::json!({
                        "not_registered": true,
                        "reason": err.to_string(),
                    }));
                }
            }
        }

        self.enqueue_and_dispatch_prompt(child_thread, prompt, model_id, thinking_level, now);

        if let Some(wjson) = attached_watch_json {
            body["watch"] = wjson;
        }
        if let Ok(Some(latest_record)) = get_delegation(&self.db, &delegation_id)
            && let Ok(val) = serde_json::to_value(&latest_record)
        {
            body["delegation"] = val;
            return CodexDynamicToolCallResponse::ok_json(&body);
        }
        if body.get("watch").is_some() {
            return CodexDynamicToolCallResponse::ok_json(&body);
        }
        resp
    }

    fn build_target_settlement_context(
        &mut self,
        target_thread_id: &str,
        meta: &ThreadSummary,
    ) -> TargetSettlementContext {
        let has_active_foreground_turn = self.active_turns.contains_key(target_thread_id)
            || self.pending_turn_launches.has_pending(target_thread_id)
            || self.active_pi_turns.contains_key(target_thread_id)
            || self.active_agy_turns.contains_key(target_thread_id);
        let has_pending_interactions = meta.has_pending_interactions()
            || self
                .pending_server_requests
                .values()
                .any(|p| p.local_thread_id == target_thread_id)
            || self
                .pending_pi_interactions
                .values()
                .any(|p| p.local_thread_id == target_thread_id)
            || self
                .pending_agy_interactions
                .values()
                .any(|p| p.local_thread_id == target_thread_id);

        let (agy_detached_tasks, agy_running_subagents, agy_wake_observing, agy_native_status) =
            if meta.harness == HarnessKind::Agy {
                let detached = self
                    .agy_background_trackers
                    .get(target_thread_id)
                    .map_or(0, AgyBackgroundTracker::active_task_count);
                let subagents = self
                    .agy_background_trackers
                    .get(target_thread_id)
                    .map_or(0, AgyBackgroundTracker::running_subagent_count);
                let observing = self
                    .agy_wake_observers
                    .get(target_thread_id)
                    .is_some_and(AgyWakeObserver::is_observing);
                let native_sid = self
                    .agy_session_ids
                    .get(target_thread_id)
                    .cloned()
                    .or_else(|| meta.native_session_id.clone());
                let native_status = native_sid
                    .as_deref()
                    .map(|sid| self.agy_native_reader.read_conversation_status(sid))
                    .unwrap_or(AgyNativeStatus::Unknown);
                if let Some(obs) = self.agy_wake_observers.get_mut(target_thread_id) {
                    obs.set_last_native_status(native_status);
                }
                (detached, subagents, observing, native_status)
            } else {
                (0, 0, false, AgyNativeStatus::Idle)
            };

        TargetSettlementContext {
            harness: meta.harness,
            has_pending_interactions,
            has_active_foreground_turn,
            agy_detached_tasks,
            agy_running_subagents,
            agy_wake_observing,
            agy_native_status,
        }
    }

    fn evaluate_initial_terminal_for_watch(
        &mut self,
        target_thread_id: &str,
        now: i64,
    ) -> Option<InitialTerminalSnapshot> {
        let meta = self.db.get_thread_metadata(target_thread_id, now).ok().flatten()?;
        let ctx = self.build_target_settlement_context(target_thread_id, &meta);
        if ctx.has_pending_interactions || ctx.has_active_foreground_turn {
            return None;
        }
        if let Some(ref del_id) = meta.delegation_request_id
            && let Ok(Some(del)) = get_delegation(&self.db, del_id)
            && let Some(outcome) = WatchTerminalOutcome::from_delegation_phase(del.phase)
        {
            if meta.harness == HarnessKind::Agy
                && outcome == WatchTerminalOutcome::Succeeded
                && !can_settle_watch_for_target(&ctx)
            {
                return None;
            }
            let cursor = del.result_cursor_seq.or_else(|| {
                self.db
                    .read_thread_result(target_thread_id, 64)
                    .ok()
                    .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq))
            });
            return Some(InitialTerminalSnapshot {
                outcome,
                result_cursor_seq: cursor,
                failure_reason: del.error_message,
            });
        }
        if meta.state == ThreadRunState::Completed && can_settle_watch_for_target(&ctx) {
            let cursor = self
                .db
                .read_thread_result(target_thread_id, 64)
                .ok()
                .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq));
            return Some(InitialTerminalSnapshot {
                outcome: WatchTerminalOutcome::Succeeded,
                result_cursor_seq: cursor,
                failure_reason: None,
            });
        }
        None
    }

    fn register_watch_and_maybe_drain(
        &mut self,
        req: &RegisterWatchRequest,
        now: i64,
    ) -> Result<crate::watch::RegisterWatchOutcome, crate::watch::WatchError> {
        let initial = self.evaluate_initial_terminal_for_watch(&req.target_thread_id, now);
        let outcome = register_watch(&mut self.db, req, initial.as_ref(), now)?;
        if outcome.record().state == WatchState::PendingDelivery {
            let parent_tid = outcome.record().notify_thread_id.clone();
            self.drain_pending_watches_for_parent(&parent_tid, now);
            if let Ok(Some(refreshed)) = get_watch(&self.db, &outcome.record().id) {
                return Ok(if outcome.is_existing() {
                    crate::watch::RegisterWatchOutcome::Existing(refreshed)
                } else {
                    crate::watch::RegisterWatchOutcome::Created(refreshed)
                });
            }
        }
        Ok(outcome)
    }

    fn handle_thread_watch_tool(
        &mut self,
        caller: &VerifiedToolCaller,
        arguments: &serde_json::Value,
        now: i64,
    ) -> CodexDynamicToolCallResponse {
        let raw_target = arguments
            .get("target_thread_id")
            .or_else(|| arguments.get("thread_id"))
            .or_else(|| arguments.get("uri"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(raw_target) = raw_target else {
            return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 400,
                "error": "invalid_arguments",
                "message": "thread_watch requires non-empty 'target_thread_id' or 'thread_id'",
                "caller_thread_id": caller.thread_id,
            }));
        };
        let parsed = match parse_thread_reference_target(raw_target) {
            Ok(t) => t,
            Err(msg) => {
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_arguments",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                }));
            }
        };
        let Some(target_meta) = self
            .db
            .get_thread_metadata(&parsed.thread_id, now)
            .ok()
            .flatten()
        else {
            return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 404,
                "error": "not_found",
                "message": format!("target thread '{}' not found", parsed.thread_id),
                "caller_thread_id": caller.thread_id,
            }));
        };

        let notify_thread_id = arguments
            .get("notify_thread_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| caller.thread_id.clone());
        let timeout_ms = match arguments
            .get("timeout_ms")
            .or_else(|| arguments.get("watch_timeout_ms"))
        {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => match v.as_i64() {
                Some(ms) => Some(ms),
                None => {
                    return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": 400,
                        "error": "invalid_arguments",
                        "message": "argument 'timeout_ms' must be an integer",
                        "caller_thread_id": caller.thread_id,
                    }));
                }
            },
        };
        let delegation_request_id = arguments
            .get("delegation_request_id")
            .or_else(|| arguments.get("delegation_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(target_meta.delegation_request_id);

        let req = RegisterWatchRequest {
            delegation_request_id,
            target_thread_id: target_meta.id,
            target_host_id: parsed.host_id,
            notify_thread_id,
            timeout_ms,
        };
        match self.register_watch_and_maybe_drain(&req, now) {
            Ok(outcome) => {
                let deduplicated = outcome.is_existing();
                let watch = outcome.record();
                let already_terminal = watch.terminal_outcome.is_some();
                CodexDynamicToolCallResponse::ok_json(&serde_json::json!({
                    "ok": true,
                    "deduplicated": deduplicated,
                    "already_terminal": already_terminal,
                    "caller_thread_id": caller.thread_id,
                    "watch": watch,
                }))
            }
            Err(err) => CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": err.status_code(),
                "error": err.to_string(),
                "caller_thread_id": caller.thread_id,
            })),
        }
    }

    fn on_target_thread_terminal(
        &mut self,
        target_thread_id: &str,
        outcome: WatchTerminalOutcome,
        reason: Option<&str>,
        now: i64,
    ) {
        let has_local_watch = has_armed_watch_for_target(&self.db, target_thread_id);
        let has_remote_watch = self.has_remote_watch_for_target(target_thread_id);
        if !has_local_watch && !has_remote_watch {
            return;
        }
        let Some(meta) = self
            .db
            .get_thread_metadata(target_thread_id, now)
            .ok()
            .flatten()
        else {
            return;
        };
        let ctx = self.build_target_settlement_context(target_thread_id, &meta);
        // `needsInput` (pending approvals / questions) NEVER consumes a watch.
        if ctx.has_pending_interactions {
            return;
        }
        // For agy natural completion, strictly enforce Gate-4 zero + confirmed native Idle.
        if meta.harness == HarnessKind::Agy
            && outcome == WatchTerminalOutcome::Succeeded
            && !can_settle_watch_for_target(&ctx)
        {
            return;
        }

        let result_cursor_seq = self
            .db
            .read_thread_result(target_thread_id, 64)
            .ok()
            .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq));

        if has_remote_watch {
            self.dispatch_remote_watch_terminal_callbacks(
                target_thread_id,
                outcome,
                result_cursor_seq,
                reason,
                now,
            );
        }

        if !has_local_watch {
            return;
        }
        let Ok(settled) = settle_armed_watches_for_target(
            &mut self.db,
            target_thread_id,
            outcome,
            result_cursor_seq,
            reason,
            now,
        ) else {
            return;
        };
        if settled.is_empty() {
            return;
        }
        let mut parents: Vec<String> = Vec::new();
        for w in settled {
            if !parents.contains(&w.notify_thread_id) {
                parents.push(w.notify_thread_id);
            }
        }
        for parent_tid in parents {
            self.drain_pending_watches_for_parent(&parent_tid, now);
        }
    }

    fn is_thread_busy_for_watch_wake(&self, thread_id: &str, harness: HarnessKind) -> bool {
        if self.in_flight_watch_wakes.contains_key(thread_id)
            || self.active_turns.contains_key(thread_id)
            || self.pending_turn_launches.has_pending(thread_id)
            || self.interrupting_turns.contains_key(thread_id)
            || self.compacting_threads.contains(thread_id)
            || self.active_pi_turns.contains_key(thread_id)
            || self.pi_compacting_threads.contains(thread_id)
            || self
                .pi_aborted_turn_tokens
                .get(thread_id)
                .is_some_and(|q| !q.is_empty())
            || self.active_agy_turns.contains_key(thread_id)
            || self
                .agy_aborted_prompt_ids
                .get(thread_id)
                .is_some_and(|s| !s.is_empty())
            || self
                .agy_background_trackers
                .get(thread_id)
                .is_some_and(AgyBackgroundTracker::has_active_work)
            || self
                .agy_wake_observers
                .get(thread_id)
                .is_some_and(AgyWakeObserver::is_observing)
            || self
                .pending_server_requests
                .values()
                .any(|p| p.local_thread_id == thread_id)
            || self
                .pending_pi_interactions
                .values()
                .any(|p| p.local_thread_id == thread_id)
            || self
                .pending_agy_interactions
                .values()
                .any(|p| p.local_thread_id == thread_id)
        {
            return true;
        }
        match harness {
            HarnessKind::Codex => self.codex_lifecycle.is_reclaiming(),
            HarnessKind::Pi => self
                .pi_lifecycles
                .get(thread_id)
                .is_some_and(ProcessLifecycleQueue::is_reclaiming),
            HarnessKind::Agy => self
                .agy_lifecycles
                .get(thread_id)
                .is_some_and(ProcessLifecycleQueue::is_reclaiming),
        }
    }

    fn drain_all_pending_watches(&mut self, now: i64) {
        let Ok(parent_ids) = list_pending_notify_thread_ids(&self.db) else {
            return;
        };
        for parent_tid in parent_ids {
            self.drain_pending_watches_for_parent(&parent_tid, now);
        }
    }

    fn drain_pending_watches_for_parent(&mut self, notify_thread_id: &str, now: i64) {
        let parent_meta = match self.db.get_thread_metadata(notify_thread_id, now) {
            Ok(Some(meta)) => meta,
            Ok(None) => {
                // Parent thread no longer exists -> mark its PendingDelivery watches Undeliverable.
                if let Ok(pending) = list_watches(
                    &self.db,
                    &WatchListFilter {
                        target_thread_id: None,
                        notify_thread_id: Some(notify_thread_id.to_string()),
                        delegation_request_id: None,
                        state: Some(WatchState::PendingDelivery),
                        include_terminal: false,
                        limit: Some(100),
                    },
                ) {
                    let ids: Vec<String> = pending.into_iter().map(|w| w.id).collect();
                    let _ = mark_watches_undeliverable(
                        &mut self.db,
                        &ids,
                        "被通知父会话已不存在，无法投递 Watch 唤醒",
                        now,
                    );
                }
                return;
            }
            Err(_) => return,
        };

        if parent_meta.has_pending_interactions()
            || self.is_thread_busy_for_watch_wake(notify_thread_id, parent_meta.harness)
        {
            return;
        }
        if !self.has_harness_factory(parent_meta.harness) {
            return;
        }

        let Ok(claimed) = claim_pending_watches_for_parent(&mut self.db, notify_thread_id, now)
        else {
            return;
        };
        if claimed.is_empty() {
            return;
        }

        let watch_ids: Vec<String> = claimed.iter().map(|w| w.id.clone()).collect();
        let items: Vec<(crate::watch::WatchRecord, Option<String>)> = claimed
            .into_iter()
            .map(|w| {
                let title = self
                    .db
                    .get_thread_metadata(&w.target_thread_id, now)
                    .ok()
                    .flatten()
                    .map(|m| m.title);
                (w, title)
            })
            .collect();
        let wake_message = format_watch_wake_message(&items);
        let origin = SubmitOrigin::WatchWake {
            watch_ids: watch_ids.clone(),
        };

        let (submitted_thread, user_item, created_new_thread) = match self.db.submit_prompt(
            &parent_meta.workspace_id,
            Some(&parent_meta.id),
            &wake_message,
            parent_meta.harness,
            parent_meta.model_id.as_deref(),
            parent_meta.thinking_level,
            &origin,
            now,
        ) {
            Ok(res) => res,
            Err(err) => {
                let _ = revert_delivering_watches_to_pending(
                    &mut self.db,
                    &watch_ids,
                    Some(&err.to_string()),
                    now,
                );
                return;
            }
        };

        self.in_flight_watch_wakes.insert(
            submitted_thread.id.clone(),
            InFlightWatchWake {
                watch_ids,
                harness: submitted_thread.harness,
                codex_launch_id: None,
                dispatch_attempted: false,
            },
        );

        self.emit(CoreEvent::PromptSubmitted {
            thread: submitted_thread.clone(),
            user_item,
            created_new_thread,
            origin,
        });

        let model_id = submitted_thread.model_id.clone();
        let thinking_level = submitted_thread.thinking_level;
        self.enqueue_and_dispatch_prompt(
            submitted_thread,
            wake_message,
            model_id,
            thinking_level,
            now,
        );
    }

    fn complete_in_flight_watch_wake_delivered(
        &mut self,
        parent_thread_id: &str,
        evidence: &NativeAcceptanceEvidence,
        now: i64,
    ) {
        let Some(in_flight) = self.in_flight_watch_wakes.remove(parent_thread_id) else {
            return;
        };
        if let Err(err) = mark_watches_delivered(
            &mut self.db,
            &in_flight.watch_ids,
            in_flight.harness,
            evidence,
            now,
        ) {
            let _ = mark_watches_undeliverable(
                &mut self.db,
                &in_flight.watch_ids,
                &format!("唤醒已提交但原生受理证据校验失败：{err}"),
                now,
            );
        }
    }

    fn revert_in_flight_watch_wake_to_pending(
        &mut self,
        parent_thread_id: &str,
        reason: &str,
        now: i64,
    ) {
        let Some(in_flight) = self.in_flight_watch_wakes.remove(parent_thread_id) else {
            return;
        };
        let _ = revert_delivering_watches_to_pending(
            &mut self.db,
            &in_flight.watch_ids,
            Some(reason),
            now,
        );
    }

    fn fail_in_flight_watch_wake_undeliverable(
        &mut self,
        parent_thread_id: &str,
        reason: &str,
        now: i64,
    ) {
        let Some(in_flight) = self.in_flight_watch_wakes.remove(parent_thread_id) else {
            return;
        };
        let _ = mark_watches_undeliverable(&mut self.db, &in_flight.watch_ids, reason, now);
    }

    fn resolve_active_delegation_id(&self, child_thread_id: &str) -> Option<String> {
        if let Some(id) = self.active_delegations_by_child.get(child_thread_id) {
            return Some(id.clone());
        }
        let (_, del_id) = self.thread_lineage(child_thread_id);
        del_id.filter(|id| {
            get_delegation(&self.db, id)
                .ok()
                .flatten()
                .is_some_and(|rec| {
                    matches!(
                        rec.phase,
                        DelegationPhase::Registered
                            | DelegationPhase::Dispatching
                            | DelegationPhase::Accepted
                    )
                })
        })
    }

    fn record_delegation_accepted_for_child(
        &mut self,
        child_thread_id: &str,
        evidence: NativeAcceptanceEvidence,
        now: i64,
    ) {
        let Some(delegation_id) = self.resolve_active_delegation_id(child_thread_id) else {
            return;
        };
        if let Ok(Some(existing)) = get_delegation(&self.db, &delegation_id)
            && existing.phase == DelegationPhase::Dispatching
        {
            let _ = mark_accepted(
                &mut self.db,
                &delegation_id,
                Some(child_thread_id),
                &evidence,
                now,
            );
        }
    }

    fn record_delegation_unknown_dispatch_for_child(
        &mut self,
        child_thread_id: &str,
        reason: &str,
        now: i64,
    ) {
        let Some(delegation_id) = self.resolve_active_delegation_id(child_thread_id) else {
            return;
        };
        if let Ok(Some(existing)) = get_delegation(&self.db, &delegation_id)
            && existing.phase == DelegationPhase::Dispatching
            && existing.native_acceptance.is_none()
        {
            let _ = mark_unknown_dispatch(&mut self.db, &delegation_id, reason, now);
            self.active_delegations_by_child.remove(child_thread_id);
        }
    }

    fn record_delegation_terminal_for_child(
        &mut self,
        child_thread_id: &str,
        phase: DelegationPhase,
        error_message: Option<&str>,
        now: i64,
    ) {
        let Some(delegation_id) = self.resolve_active_delegation_id(child_thread_id) else {
            return;
        };
        let result_cursor_seq = self
            .db
            .read_thread_result(child_thread_id, 64)
            .ok()
            .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq));
        if mark_terminal(
            &mut self.db,
            &delegation_id,
            phase,
            result_cursor_seq,
            error_message,
            now,
        )
        .is_ok()
        {
            self.active_delegations_by_child.remove(child_thread_id);
        }
    }

    fn enqueue_and_dispatch_prompt(
        &mut self,
        submitted_thread: ThreadSummary,
        harness_prompt: String,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        now: i64,
    ) {
        let effective_harness = submitted_thread.harness;
        if effective_harness == HarnessKind::Codex && self.codex_factory.is_some() {
            let queued_prompt = QueuedCodexPrompt {
                thread: submitted_thread.clone(),
                content: harness_prompt,
                model_id,
                thinking_level,
                submitted_at: Instant::now(),
            };
            match self.codex_lifecycle.enqueue_prompt(queued_prompt) {
                PromptEnqueueAction::DispatchNow(prompt) => {
                    self.dispatch_codex_prompt(
                        &prompt.thread,
                        &prompt.content,
                        prompt.model_id,
                        prompt.thinking_level,
                        prompt.submitted_at,
                    );
                }
                PromptEnqueueAction::QueuedDuringReclaim { queue_len } => {
                    let waiting_state = ThreadRunState::Running {
                        action_summary: "等待空闲进程回收完成，即将恢复会话…".to_string(),
                    };
                    let metrics = submitted_thread.turn_metrics.clone();
                    let _ = self.db.update_thread_state_and_metrics(
                        &submitted_thread.id,
                        &waiting_state,
                        &metrics,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: submitted_thread.id,
                        state: waiting_state,
                        turn_metrics: metrics,
                    });
                    self.emit_reclaim_report(
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        format!(
                            "回收中已暂存 {queue_len} 条消息，待旧进程归零后恢复并发送…"
                        ),
                    );
                }
            }
        } else if effective_harness == HarnessKind::Pi && self.pi_factory.is_some() {
            let queued_prompt = QueuedPiPrompt {
                thread: submitted_thread.clone(),
                content: harness_prompt,
                model_id,
                thinking_level,
                submitted_at: Instant::now(),
            };
            let enqueue_action = self
                .pi_lifecycles
                .entry(submitted_thread.id.clone())
                .or_default()
                .enqueue_prompt(queued_prompt);
            match enqueue_action {
                PromptEnqueueAction::DispatchNow(prompt) => {
                    self.dispatch_pi_prompt(
                        &prompt.thread,
                        &prompt.content,
                        prompt.model_id,
                        prompt.thinking_level,
                        prompt.submitted_at,
                    );
                }
                PromptEnqueueAction::QueuedDuringReclaim { queue_len } => {
                    let waiting_state = ThreadRunState::Running {
                        action_summary: "等待 Pi 空闲进程回收完成，即将恢复原会话…".to_string(),
                    };
                    let metrics = submitted_thread.turn_metrics.clone();
                    let _ = self.db.update_thread_state_and_metrics(
                        &submitted_thread.id,
                        &waiting_state,
                        &metrics,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: submitted_thread.id.clone(),
                        state: waiting_state,
                        turn_metrics: metrics,
                    });
                    self.emit_pi_reclaim_report(
                        Some(&submitted_thread.id),
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        format!(
                            "Pi 回收中已暂存 {queue_len} 条消息，待旧进程归零后恢复原会话并发送…"
                        ),
                        false,
                    );
                }
            }
        } else if effective_harness == HarnessKind::Agy && self.agy_factory.is_some() {
            let queued_prompt = QueuedAgyPrompt {
                thread: submitted_thread.clone(),
                content: harness_prompt,
                model_id,
                thinking_level,
                submitted_at: Instant::now(),
            };
            let enqueue_action = self
                .agy_lifecycles
                .entry(submitted_thread.id.clone())
                .or_default()
                .enqueue_prompt(queued_prompt);
            match enqueue_action {
                PromptEnqueueAction::DispatchNow(prompt) => {
                    self.dispatch_agy_prompt(
                        &prompt.thread,
                        &prompt.content,
                        prompt.model_id,
                        prompt.thinking_level,
                        prompt.submitted_at,
                    );
                }
                PromptEnqueueAction::QueuedDuringReclaim { queue_len } => {
                    let waiting_state = ThreadRunState::Running {
                        action_summary:
                            "等待 agy 空闲进程回收完成，即将经 session/load 恢复原会话…"
                                .to_string(),
                    };
                    let metrics = submitted_thread.turn_metrics.clone();
                    let _ = self.db.update_thread_state_and_metrics(
                        &submitted_thread.id,
                        &waiting_state,
                        &metrics,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: submitted_thread.id.clone(),
                        state: waiting_state,
                        turn_metrics: metrics,
                    });
                    self.emit_agy_reclaim_report(
                        Some(&submitted_thread.id),
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        format!(
                            "agy 回收中已暂存 {queue_len} 条消息，待旧进程归零后经 session/load 恢复并发送…"
                        ),
                        false,
                    );
                }
            }
        }
    }

    fn thread_lineage(&self, thread_id: &str) -> (Option<String>, Option<String>) {
        self.db
            .conn()
            .query_row(
                "SELECT parent_thread_id, delegation_request_id FROM threads WHERE id = ?1",
                rusqlite::params![thread_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .unwrap_or((None, None))
    }

    fn is_caller_authorized_for_thread(
        &self,
        caller_thread_id: &str,
        caller_principal: &str,
        target_thread_id: &str,
    ) -> bool {
        if caller_thread_id == target_thread_id {
            return true;
        }
        let (parent_thread_id, _) = self.thread_lineage(target_thread_id);
        if parent_thread_id.as_deref() == Some(caller_thread_id) {
            return true;
        }
        if let Ok(delegations) = list_delegations(
            &self.db,
            &DelegationListFilter {
                parent_thread_id: None,
                child_thread_id: Some(target_thread_id.to_string()),
                phase: None,
                limit: Some(50),
            },
        ) {
            return delegations.iter().any(|rec| {
                rec.caller_principal == caller_principal
                    || rec.parent_thread_id.as_deref() == Some(caller_thread_id)
            });
        }
        false
    }

    fn handle_session_control_tool(
        &mut self,
        caller_thread_id: &str,
        harness: HarnessKind,
        caller_principal: &str,
        command: SessionControlCommand,
        arguments: &serde_json::Value,
        now: i64,
    ) -> SessionToolReply {
        let Some(caller_meta) = self
            .db
            .get_thread_metadata(caller_thread_id, now)
            .ok()
            .flatten()
        else {
            return SessionToolReply::err(
                404,
                serde_json::json!({
                    "ok": false,
                    "status_code": 404,
                    "error": "caller_thread_missing",
                    "message": format!("caller thread '{caller_thread_id}' not found"),
                    "caller_thread_id": caller_thread_id,
                    "caller_principal": caller_principal,
                }),
            );
        };

        let caller = VerifiedToolCaller::for_session(
            caller_thread_id.to_string(),
            caller_meta.workspace_id.clone(),
            caller_principal.to_string(),
        );

        let reply = match command {
            SessionControlCommand::DelegateStart => {
                let resp = execute_dynamic_tool_call(
                    &mut self.db,
                    &caller,
                    "delegate_start",
                    arguments,
                    now,
                );
                let resp = self.maybe_dispatch_registered_delegation(&caller, arguments, resp, now);
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::ThreadRead => {
                let resp = execute_dynamic_tool_call(
                    &mut self.db,
                    &caller,
                    "thread_read",
                    arguments,
                    now,
                );
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::ThreadWatch => {
                let resp = self.handle_thread_watch_tool(&caller, arguments, now);
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::ThreadWatches => {
                let resp = execute_dynamic_tool_call(
                    &mut self.db,
                    &caller,
                    "thread_watches",
                    arguments,
                    now,
                );
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::ThreadStatus => {
                if let Some(target_tid) = arguments
                    .get("thread_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let Some(meta) = self.db.get_thread_metadata(target_tid, now).ok().flatten()
                    else {
                        return SessionToolReply::err(
                            404,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 404,
                                "error": "not_found",
                                "message": format!("thread '{target_tid}' not found"),
                                "caller_thread_id": caller_thread_id,
                                "caller_principal": caller_principal,
                            }),
                        );
                    };
                    if !self.is_caller_authorized_for_thread(
                        caller_thread_id,
                        caller_principal,
                        target_tid,
                    ) {
                        return SessionToolReply::err(
                            403,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 403,
                                "error": "forbidden",
                                "message": format!(
                                    "caller '{caller_thread_id}' is not authorized to inspect thread '{target_tid}'"
                                ),
                                "caller_thread_id": caller_thread_id,
                                "caller_principal": caller_principal,
                            }),
                        );
                    }
                    let (parent_thread_id, delegation_request_id) = self.thread_lineage(&meta.id);
                    let delegations = list_delegations(
                        &self.db,
                        &DelegationListFilter {
                            parent_thread_id: None,
                            child_thread_id: Some(target_tid.to_string()),
                            phase: None,
                            limit: Some(20),
                        },
                    )
                    .unwrap_or_default();
                    SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "thread": {
                            "id": meta.id,
                            "title": meta.title,
                            "workspace_id": meta.workspace_id,
                            "harness": meta.harness.code(),
                            "parent_thread_id": parent_thread_id,
                            "delegation_request_id": delegation_request_id,
                            "state": meta.state,
                            "updated_at_ms": meta.updated_at_ms,
                        },
                        "delegations": delegations,
                    }))
                } else {
                    let resp = execute_dynamic_tool_call(
                        &mut self.db,
                        &caller,
                        "delegate_status",
                        arguments,
                        now,
                    );
                    session_reply_from_dynamic_tool_response(resp)
                }
            }
            SessionControlCommand::ThreadSend => {
                let target_tid = arguments
                    .get("thread_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let message = arguments
                    .get("message")
                    .or_else(|| arguments.get("prompt"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let (Some(target_tid), Some(message)) = (target_tid, message) else {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": "thread_send requires non-empty 'thread_id' and 'message'",
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                };

                let Some(target_meta) =
                    self.db.get_thread_metadata(target_tid, now).ok().flatten()
                else {
                    return SessionToolReply::err(
                        404,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 404,
                            "error": "not_found",
                            "message": format!("thread '{target_tid}' not found"),
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                };

                if !self.is_caller_authorized_for_thread(
                    caller_thread_id,
                    caller_principal,
                    target_tid,
                ) {
                    return SessionToolReply::err(
                        403,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 403,
                            "error": "forbidden",
                            "message": format!(
                                "caller '{caller_thread_id}' is not authorized to send to thread '{target_tid}'"
                            ),
                            "caller_thread_id": caller_thread_id,
                            "caller_principal": caller_principal,
                        }),
                    );
                }

                self.handle_command(UiCommand::SubmitPrompt {
                    workspace_id: target_meta.workspace_id.clone(),
                    thread_id: Some(target_meta.id.clone()),
                    content: message.to_string(),
                    harness: target_meta.harness,
                    model_id: target_meta.model_id.clone(),
                    thinking_level: target_meta.thinking_level,
                    origin: SubmitOrigin::Delegation {
                        request_id: target_meta
                            .delegation_request_id
                            .clone()
                            .unwrap_or_else(|| format!("thread-send-{caller_thread_id}-{now}")),
                        parent_thread_id: caller_thread_id.to_string(),
                    },
                    references: Vec::new(),
                });
                let latest_seq = self
                    .db
                    .load_transcript_tail(&target_meta.id, 1)
                    .ok()
                    .and_then(|p| p.latest_seq);
                SessionToolReply::ok(serde_json::json!({
                    "ok": true,
                    "caller_thread_id": caller_thread_id,
                    "caller_principal": caller_principal,
                    "thread_id": target_meta.id,
                    "harness": target_meta.harness.code(),
                    "latest_seq": latest_seq,
                }))
            }
            SessionControlCommand::ThreadCancel => {
                let reason = arguments
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let delegation_id = arguments
                    .get("delegation_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let request_id = arguments
                    .get("request_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let thread_id = arguments
                    .get("thread_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                if delegation_id.is_none() && request_id.is_none() && thread_id.is_none() {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": "thread_cancel requires 'delegation_id', 'request_id', or 'thread_id'",
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                }

                if let Some(del_id) = delegation_id {
                    match get_delegation(&self.db, del_id) {
                        Ok(Some(rec)) => {
                            let authorized = rec.caller_principal == caller_principal
                                || rec.parent_thread_id.as_deref() == Some(caller_thread_id);
                            if !authorized {
                                return SessionToolReply::err(
                                    403,
                                    serde_json::json!({
                                        "ok": false,
                                        "status_code": 403,
                                        "error": "forbidden",
                                        "message": "delegation belongs to a different caller thread",
                                        "caller_thread_id": caller_thread_id,
                                    }),
                                );
                            }
                            if let Some(ref child_tid) = rec.child_thread_id {
                                self.handle_command(UiCommand::StopTurn {
                                    thread_id: child_tid.clone(),
                                });
                            }
                            match mark_terminal(
                                &mut self.db,
                                &rec.id,
                                DelegationPhase::Cancelled,
                                None,
                                reason.as_deref(),
                                now,
                            ) {
                                Ok(updated) => SessionToolReply::ok(serde_json::json!({
                                    "ok": true,
                                    "caller_thread_id": caller_thread_id,
                                    "caller_principal": caller_principal,
                                    "delegation": updated,
                                })),
                                Err(err) => SessionToolReply::err(
                                    err.status_code(),
                                    serde_json::json!({
                                        "ok": false,
                                        "status_code": err.status_code(),
                                        "error": err.to_string(),
                                        "caller_thread_id": caller_thread_id,
                                    }),
                                ),
                            }
                        }
                        Ok(None) => SessionToolReply::err(
                            404,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 404,
                                "error": "not_found",
                                "message": format!("delegation '{del_id}' not found"),
                                "caller_thread_id": caller_thread_id,
                            }),
                        ),
                        Err(err) => SessionToolReply::err(
                            err.status_code(),
                            serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code(),
                                "error": err.to_string(),
                                "caller_thread_id": caller_thread_id,
                            }),
                        ),
                    }
                } else if let Some(req_id) = request_id {
                    match get_delegation_by_key(&self.db, caller_principal, req_id) {
                        Ok(Some(rec)) => {
                            if let Some(ref child_tid) = rec.child_thread_id {
                                self.handle_command(UiCommand::StopTurn {
                                    thread_id: child_tid.clone(),
                                });
                            }
                            match mark_terminal(
                                &mut self.db,
                                &rec.id,
                                DelegationPhase::Cancelled,
                                None,
                                reason.as_deref(),
                                now,
                            ) {
                                Ok(updated) => SessionToolReply::ok(serde_json::json!({
                                    "ok": true,
                                    "caller_thread_id": caller_thread_id,
                                    "caller_principal": caller_principal,
                                    "delegation": updated,
                                })),
                                Err(err) => SessionToolReply::err(
                                    err.status_code(),
                                    serde_json::json!({
                                        "ok": false,
                                        "status_code": err.status_code(),
                                        "error": err.to_string(),
                                        "caller_thread_id": caller_thread_id,
                                    }),
                                ),
                            }
                        }
                        Ok(None) => SessionToolReply::err(
                            404,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 404,
                                "error": "not_found",
                                "message": format!("delegation for request_id '{req_id}' not found"),
                                "caller_thread_id": caller_thread_id,
                            }),
                        ),
                        Err(err) => SessionToolReply::err(
                            err.status_code(),
                            serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code(),
                                "error": err.to_string(),
                                "caller_thread_id": caller_thread_id,
                            }),
                        ),
                    }
                } else {
                    let target_tid = thread_id.unwrap_or_default();
                    if self
                        .db
                        .get_thread_metadata(target_tid, now)
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        return SessionToolReply::err(
                            404,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 404,
                                "error": "not_found",
                                "message": format!("thread '{target_tid}' not found"),
                                "caller_thread_id": caller_thread_id,
                            }),
                        );
                    }
                    if !self.is_caller_authorized_for_thread(
                        caller_thread_id,
                        caller_principal,
                        target_tid,
                    ) {
                        return SessionToolReply::err(
                            403,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 403,
                                "error": "forbidden",
                                "message": format!(
                                    "caller '{caller_thread_id}' is not authorized to cancel thread '{target_tid}'"
                                ),
                                "caller_thread_id": caller_thread_id,
                            }),
                        );
                    }
                    self.handle_command(UiCommand::StopTurn {
                        thread_id: target_tid.to_string(),
                    });
                    let mut cancelled_delegations = Vec::new();
                    if let Ok(records) = list_delegations(
                        &self.db,
                        &DelegationListFilter {
                            parent_thread_id: None,
                            child_thread_id: Some(target_tid.to_string()),
                            phase: None,
                            limit: Some(50),
                        },
                    ) {
                        for rec in records {
                            if (rec.caller_principal == caller_principal
                                || rec.parent_thread_id.as_deref() == Some(caller_thread_id))
                                && !rec.phase.is_terminal()
                                && rec.phase != DelegationPhase::UnknownDispatch
                                && let Ok(updated) = mark_terminal(
                                    &mut self.db,
                                    &rec.id,
                                    DelegationPhase::Cancelled,
                                    None,
                                    reason.as_deref(),
                                    now,
                                )
                            {
                                cancelled_delegations.push(updated);
                            }
                        }
                    }
                    SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "thread_id": target_tid,
                        "cancelled_delegations": cancelled_delegations,
                    }))
                }
            }
        };

        let _ = self.db.append_journal_event(
            Some(caller_thread_id),
            "pipe.control.handled",
            &serde_json::json!({
                "harness": harness.code(),
                "caller_principal": caller_principal,
                "command": command,
                "ok": reply.ok,
                "status_code": reply.status_code,
            })
            .to_string(),
            now,
        );

        reply
    }

    fn sample_and_emit_memory(&mut self) {
        let mut root_pid: Option<u32> = None;
        let mut pids: Vec<u32> = Vec::new();
        if let Some(client) = self.codex_client.as_ref() {
            match client.alive_pids() {
                Ok(alive) => {
                    root_pid = client.root_pid();
                    pids.extend(alive);
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "SampleMemoryTelemetry".into(),
                        message: format!("查询 Job Object 存活子进程失败：{}", err.message),
                    });
                    return;
                }
            }
        }
        for pi_client in self.pi_clients.values() {
            if root_pid.is_none() {
                root_pid = pi_client.root_pid();
            }
            match pi_client.alive_pids_result() {
                Ok(alive) => {
                    for pid in alive {
                        if !pids.contains(&pid) {
                            pids.push(pid);
                        }
                    }
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "SampleMemoryTelemetry".into(),
                        message: format!("查询 Pi Job Object 存活子进程失败：{}", err.message),
                    });
                    return;
                }
            }
        }
        for agy_client in self.agy_clients.values() {
            if root_pid.is_none() {
                root_pid = agy_client.root_pid();
            }
            match agy_client.alive_pids() {
                Ok(alive) => {
                    for pid in alive {
                        if !pids.contains(&pid) {
                            pids.push(pid);
                        }
                    }
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "SampleMemoryTelemetry".into(),
                        message: format!("查询 agy Job Object 存活子进程失败：{}", err.message),
                    });
                    return;
                }
            }
        }
        if let Ok(telemetry) = self.memory_sampler.sample(root_pid, &pids) {
            self.last_memory_sample_at = Instant::now();
            self.emit(CoreEvent::MemoryTelemetryUpdated(telemetry));
        }
    }

    fn current_codex_alive_child_count(&self) -> Result<usize, crate::process::JobError> {
        match self.codex_client.as_ref() {
            Some(client) => client.alive_pids().map(|pids| pids.len()),
            None => Ok(0),
        }
    }

    fn current_pi_alive_child_count(&self) -> Result<usize, crate::process::JobError> {
        let mut pids = HashSet::new();
        for client in self.pi_clients.values() {
            for pid in client.alive_pids_result()? {
                pids.insert(pid);
            }
        }
        Ok(pids.len())
    }

    fn current_agy_alive_child_count(&self) -> Result<usize, crate::process::JobError> {
        let mut pids = HashSet::new();
        for client in self.agy_clients.values() {
            for pid in client.alive_pids()? {
                pids.insert(pid);
            }
        }
        Ok(pids.len())
    }

    fn total_pi_queued_prompts(&self) -> usize {
        self.pi_lifecycles
            .values()
            .map(ProcessLifecycleQueue::queued_prompt_count)
            .sum()
    }

    fn total_agy_queued_prompts(&self) -> usize {
        self.agy_lifecycles
            .values()
            .map(ProcessLifecycleQueue::queued_prompt_count)
            .sum()
    }

    fn touch_agy_activity(&mut self, local_tid: &str) {
        if self.agy_clients.contains_key(local_tid) {
            self.agy_last_activity_at
                .insert(local_tid.to_string(), Instant::now());
        }
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
    }

    fn next_pi_turn_token(&mut self) -> u64 {
        self.next_pi_turn_token = self.next_pi_turn_token.saturating_add(1);
        self.next_pi_turn_token
    }

    fn touch_pi_activity(&mut self, local_tid: &str) {
        if self.pi_clients.contains_key(local_tid) {
            self.pi_last_activity_at
                .insert(local_tid.to_string(), Instant::now());
        }
        self.pi_auto_reclaim_blocked_kinds.remove(local_tid);
    }

    fn is_stale_pi_stream_event(&self, local_tid: &str) -> bool {
        let has_aborted = self
            .pi_aborted_turn_tokens
            .get(local_tid)
            .is_some_and(|q| !q.is_empty());
        if !has_aborted {
            return false;
        }
        // Before a newly submitted turn receives its own `AgentStart`, any streaming delta
        // arriving on stdout belongs to the previously aborted turn.
        self.active_pi_turns
            .get(local_tid)
            .is_none_or(|turn| !turn.agent_started)
    }

    /// Consumes a matching stale aborted-turn token if an arriving `AgentEnd` belongs to a
    /// previously stopped turn (`R-012`), protecting any newer `ActivePiTurn` from being removed.
    fn consume_stale_pi_agent_end(&mut self, local_tid: &str) -> bool {
        let active_token_and_started = self
            .active_pi_turns
            .get(local_tid)
            .map(|t| (t.turn_token, t.agent_started));
        let Some(queue) = self.pi_aborted_turn_tokens.get_mut(local_tid) else {
            return false;
        };
        let Some(&(old_token, had_started)) = queue.front() else {
            return false;
        };
        let is_stale = match active_token_and_started {
            None => true,
            Some((active_token, active_started)) => {
                active_token > old_token && (!active_started || had_started)
            }
        };
        if is_stale {
            let _ = queue.pop_front();
            if queue.is_empty() {
                self.pi_aborted_turn_tokens.remove(local_tid);
            }
            true
        } else {
            false
        }
    }

    fn emit_reclaim_report(
        &self,
        phase: ReclaimPhase,
        blockers: Vec<crate::lifecycle::ReclaimBlocker>,
        message: String,
    ) {
        let (alive_child_processes, final_message) = match self.current_codex_alive_child_count() {
            Ok(count) => (count, message),
            Err(err) => {
                let fallback = usize::from(
                    self.codex_client
                        .as_ref()
                        .and_then(CodexClient::root_pid)
                        .is_some(),
                );
                (
                    fallback,
                    format!("{message}（查询 Job Object 失败：{}）", err.message),
                )
            }
        };
        self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
            harness: HarnessKind::Codex,
            thread_id: None,
            phase,
            process_running: self.codex_client.is_some() || self.codex_lifecycle.is_reclaiming(),
            alive_child_processes,
            blockers,
            message: final_message,
            last_resume_latency_ms: self.last_resume_latency_ms,
            last_resumed_session_id: self.last_resumed_session_id.clone(),
            queued_prompts: self.codex_lifecycle.queued_prompt_count(),
            auto_triggered: false,
        }));
    }

    fn emit_pi_reclaim_report(
        &self,
        thread_id: Option<&str>,
        phase: ReclaimPhase,
        blockers: Vec<crate::lifecycle::ReclaimBlocker>,
        message: String,
        auto_triggered: bool,
    ) {
        let (alive_child_processes, final_message) = match self.current_pi_alive_child_count() {
            Ok(count) => (count, message),
            Err(err) => {
                let fallback = self
                    .pi_clients
                    .values()
                    .filter(|c| c.root_pid().is_some())
                    .count();
                (
                    fallback,
                    format!("{message}（查询 Pi Job Object 失败：{}）", err.message),
                )
            }
        };
        let any_reclaiming = self
            .pi_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);
        self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
            harness: HarnessKind::Pi,
            thread_id: thread_id.map(str::to_string),
            phase,
            process_running: !self.pi_clients.is_empty() || any_reclaiming,
            alive_child_processes,
            blockers,
            message: final_message,
            last_resume_latency_ms: self.last_pi_resume_latency_ms,
            last_resumed_session_id: self.last_pi_resumed_session_id.clone(),
            queued_prompts: self.total_pi_queued_prompts(),
            auto_triggered,
        }));
    }

    fn emit_agy_reclaim_report(
        &self,
        thread_id: Option<&str>,
        phase: ReclaimPhase,
        blockers: Vec<crate::lifecycle::ReclaimBlocker>,
        message: String,
        auto_triggered: bool,
    ) {
        let (alive_child_processes, final_message) = match self.current_agy_alive_child_count() {
            Ok(count) => (count, message),
            Err(err) => {
                let fallback = self
                    .agy_clients
                    .values()
                    .filter(|c| c.root_pid().is_some())
                    .count();
                (
                    fallback,
                    format!("{message}（查询 agy Job Object 失败：{}）", err.message),
                )
            }
        };
        let any_reclaiming = self
            .agy_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);
        self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
            harness: HarnessKind::Agy,
            thread_id: thread_id.map(str::to_string),
            phase,
            process_running: !self.agy_clients.is_empty() || any_reclaiming,
            alive_child_processes,
            blockers,
            message: final_message,
            last_resume_latency_ms: self.last_agy_resume_latency_ms,
            last_resumed_session_id: self.last_agy_resumed_session_id.clone(),
            queued_prompts: self.total_agy_queued_prompts(),
            auto_triggered,
        }));
    }

    fn compute_agy_background_status(
        &self,
        local_tid: &str,
        native_status_override: Option<AgyNativeStatus>,
    ) -> AgyBackgroundStatus {
        let detached_task_count = self
            .agy_background_trackers
            .get(local_tid)
            .map_or(0, AgyBackgroundTracker::active_task_count);
        let running_subagent_count = self
            .agy_background_trackers
            .get(local_tid)
            .map_or(0, AgyBackgroundTracker::running_subagent_count);
        let wake_observing = self
            .agy_wake_observers
            .get(local_tid)
            .is_some_and(AgyWakeObserver::is_observing);
        let native_status = native_status_override.unwrap_or_else(|| {
            self.agy_wake_observers
                .get(local_tid)
                .map_or(AgyNativeStatus::Unknown, AgyWakeObserver::last_native_status)
        });
        let (gate_state, _) = evaluate_agy_background_gate(
            detached_task_count,
            running_subagent_count,
            wake_observing,
            native_status,
        );
        let keepalive_active = !gate_state.is_explicitly_zero();
        let summary = format_agy_background_summary(
            detached_task_count,
            running_subagent_count,
            wake_observing,
            native_status,
        );
        AgyBackgroundStatus {
            detached_task_count,
            running_subagent_count,
            wake_observing,
            native_status: native_status.code().to_string(),
            keepalive_active,
            summary,
        }
    }

    fn emit_agy_background_status(
        &mut self,
        local_tid: &str,
        native_status_override: Option<AgyNativeStatus>,
    ) -> AgyBackgroundStatus {
        if let Some(status) = native_status_override
            && let Some(obs) = self.agy_wake_observers.get_mut(local_tid)
        {
            obs.set_last_native_status(status);
        }
        let status = self.compute_agy_background_status(local_tid, native_status_override);
        if self.agy_last_emitted_bg_status.get(local_tid) != Some(&status) {
            self.agy_last_emitted_bg_status
                .insert(local_tid.to_string(), status.clone());
            self.emit(CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: local_tid.to_string(),
                status: status.clone(),
            });
        }
        status
    }

    fn update_running_action_summary(&mut self, local_tid: &str, summary: String, now: i64) {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return;
        }
        // Never overwrite NeedsAttention while pending interactive approvals/questions remain.
        if self
            .pending_server_requests
            .values()
            .any(|p| p.local_thread_id == local_tid)
        {
            return;
        }
        let metrics = if let Some(turn) = self.active_turns.get_mut(local_tid) {
            if turn.last_action_summary == trimmed {
                return;
            }
            turn.last_action_summary = trimmed.to_string();
            turn.turn_metrics.clone()
        } else {
            self.db
                .get_thread_metadata(local_tid, now)
                .ok()
                .flatten()
                .map(|m| m.turn_metrics)
                .unwrap_or_else(TurnMetrics::empty)
        };
        let state = ThreadRunState::Running {
            action_summary: trimmed.to_string(),
        };
        let _ = self
            .db
            .update_thread_state_and_metrics(local_tid, &state, &metrics, now);
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: local_tid.to_string(),
            state,
            turn_metrics: metrics,
        });
    }

    fn ensure_codex_client(&mut self) -> Result<&CodexClient, HarnessError> {
        if self.codex_lifecycle.is_reclaiming() {
            return Err(HarnessError::new(
                "Codex 空闲回收正在进行中，等待旧进程完全退出后再操作",
            ));
        }
        if self.codex_client.is_none() {
            let Some(ref factory) = self.codex_factory else {
                return Err(HarnessError::new("Codex 适配器未启用"));
            };
            let client = factory()?;
            client.initialize()?;
            self.codex_client = Some(client);
            self.codex_lifecycle.mark_active();
            self.attached_native_threads.clear();
            self.sample_and_emit_memory();
        }
        Ok(self.codex_client.as_ref().expect("codex client present"))
    }

    fn shutdown_codex(&mut self) {
        if let Some(rx) = self.reclaim_done_rx.take() {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        if let Some(handle) = self.reclaim_worker.take() {
            let _ = handle.join();
        }
        if let Some(mut client) = self.codex_client.take() {
            let generation = client.connection_generation();
            self.pending_turn_launches.cancel_generation(generation);
            client.clear_pending_server_requests();
            let _ = client.shutdown(Duration::from_secs(3));
        }
        self.pending_turn_launches.clear();
        for handle in std::mem::take(&mut self.codex_dispatch_workers) {
            let _ = handle.join();
        }
        self.codex_lifecycle.finish_reclaim();
        self.codex_lifecycle.mark_stopped();
        self.codex_hosted_threads.clear();
        self.compacting_threads.clear();
        self.interrupting_turns.clear();
        self.active_background_tasks.clear();
        self.attached_native_threads.clear();
        self.active_turns.clear();
        self.cancelled_codex_turns.clear();
        self.codex_cancelled_unconfirmed_launches.clear();
        self.pending_server_requests.clear();
    }

    fn shutdown_all_pi(&mut self) {
        self.session_credentials.revoke_for_harness(HarnessKind::Pi);
        let rxs = std::mem::take(&mut self.pi_reclaim_done_rxs);
        for (_, rx) in rxs {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        let workers = std::mem::take(&mut self.pi_reclaim_workers);
        for (_, handle) in workers {
            let _ = handle.join();
        }
        let clients = std::mem::take(&mut self.pi_clients);
        for (_, mut client) in clients {
            let _ = client.shutdown(Duration::from_secs(3));
        }
        for queue in self.pi_lifecycles.values_mut() {
            queue.finish_reclaim();
            queue.mark_stopped();
        }
        self.pi_lifecycles.clear();
        self.pi_last_activity_at.clear();
        self.pi_auto_reclaim_blocked_kinds.clear();
        self.pi_compacting_threads.clear();
        self.pi_aborted_turn_tokens.clear();
        self.active_pi_turns.clear();
        self.pending_pi_interactions.clear();
    }

    fn shutdown_all_agy(&mut self) {
        self.session_credentials
            .revoke_for_harness(HarnessKind::Agy);
        let rxs = std::mem::take(&mut self.agy_reclaim_done_rxs);
        for (_, rx) in rxs {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        let workers = std::mem::take(&mut self.agy_reclaim_workers);
        for (_, handle) in workers {
            let _ = handle.join();
        }
        let clients = std::mem::take(&mut self.agy_clients);
        for (_, mut client) in clients {
            let _ = client.shutdown(Duration::from_secs(3));
        }
        for queue in self.agy_lifecycles.values_mut() {
            queue.finish_reclaim();
            queue.mark_stopped();
        }
        self.agy_lifecycles.clear();
        self.agy_last_activity_at.clear();
        self.agy_auto_reclaim_blocked_kinds.clear();
        self.agy_session_ids.clear();
        self.agy_config_options.clear();
        self.agy_available_models.clear();
        self.agy_current_modes.clear();
        self.active_agy_turns.clear();
        self.agy_aborted_prompt_ids.clear();
        self.pending_agy_interactions.clear();
        self.agy_background_trackers.clear();
        self.agy_wake_observers.clear();
        self.agy_last_emitted_bg_status.clear();
    }

    fn emit_agy_catalog(
        &self,
        config_options: &[AgyConfigOption],
        available_models: &[AgyAvailableModel],
        fallback_current_model: Option<&str>,
    ) -> (Option<String>, Option<ThinkingLevel>) {
        let (models, levels, current_model, current_thinking) =
            project_agy_config_options(config_options, available_models, fallback_current_model);
        if !models.is_empty() {
            self.emit(CoreEvent::ModelsLoaded {
                harness: HarnessKind::Agy,
                models,
            });
        }
        if !levels.is_empty() {
            self.emit(CoreEvent::ThinkingLevelsLoaded {
                harness: HarnessKind::Agy,
                levels,
            });
        }
        (current_model, current_thinking)
    }

    fn sync_agy_thread_config_from_options(
        &mut self,
        local_tid: &str,
        current_model: Option<String>,
        current_thinking: Option<ThinkingLevel>,
        now: i64,
    ) {
        let Some(meta) = self.db.get_thread_metadata(local_tid, now).ok().flatten() else {
            return;
        };
        let next_model = current_model.or_else(|| meta.model_id.clone());
        let next_thinking = current_thinking.or(meta.thinking_level);
        if (next_model != meta.model_id || next_thinking != meta.thinking_level)
            && self
                .db
                .update_thread_config(local_tid, next_model.as_deref(), next_thinking, now)
                .unwrap_or(false)
        {
            self.emit(CoreEvent::ThreadConfigUpdated {
                thread_id: local_tid.to_string(),
                model_id: next_model,
                thinking_level: next_thinking,
            });
        }
    }

    fn ensure_agy_client_for_thread(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        submitted_at: Option<Instant>,
        now: i64,
    ) -> Result<AgyEnsureOutcome, HarnessError> {
        if self
            .agy_lifecycles
            .get(local_tid)
            .is_some_and(ProcessLifecycleQueue::is_reclaiming)
        {
            return Err(HarnessError::new(
                "agy 空闲回收正在进行中，等待旧进程完全退出后再操作",
            ));
        }
        if self.agy_clients.contains_key(local_tid)
            && let Some(sid) = self.agy_session_ids.get(local_tid).cloned()
        {
            self.touch_agy_activity(local_tid);
            return Ok(AgyEnsureOutcome {
                session_id: sid,
                cold_resumed: false,
                resume_latency_ms: None,
            });
        }
        let Some(ref factory) = self.agy_factory else {
            return Err(HarnessError::new("agy ACP 适配器未启用"));
        };
        let saved_meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
        let saved_native_session_id = saved_meta
            .as_ref()
            .and_then(|m| m.native_session_id.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let cwd_str = self
            .db
            .get_project_path(workspace_id)
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| ".".to_string())
            });

        let session_env = self.build_session_control_env(local_tid, HarnessKind::Agy);
        let req = AgySessionLaunchRequest {
            local_thread_id: local_tid.to_string(),
            cwd: Some(PathBuf::from(&cwd_str)),
            env: session_env,
        };
        let mut client = match factory(&req) {
            Ok(client) => client,
            Err(err) => {
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                return Err(err);
            }
        };
        if let Err(err) = client.initialize() {
            let _ = client.shutdown(Duration::from_secs(2));
            self.session_credentials
                .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
            return Err(err);
        }

        let is_cold_resume = saved_native_session_id.is_some();
        let workbench_instructions = Some(workbench_cli_system_instructions());
        let mut open_res = if let Some(ref saved_sid) = saved_native_session_id {
            match client.session_load_with_system_prompt(
                saved_sid,
                &cwd_str,
                &[],
                workbench_instructions,
            ) {
                Ok(res) => {
                    if res.session_id.trim() != saved_sid {
                        let got = res.session_id.clone();
                        let _ = client.shutdown(Duration::from_secs(2));
                        self.session_credentials
                            .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                        return Err(HarnessError::new(format!(
                            "agy session/load 冷续返回的 sessionId 不匹配（期望 '{saved_sid}'，实际 '{got}'）"
                        )));
                    }
                    res
                }
                Err(err) => {
                    let _ = client.shutdown(Duration::from_secs(2));
                    self.session_credentials
                        .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                    return Err(err);
                }
            }
        } else {
            match client.session_new_with_system_prompt(&cwd_str, &[], workbench_instructions) {
                Ok(res) => res,
                Err(err) => {
                    let _ = client.shutdown(Duration::from_secs(2));
                    self.session_credentials
                        .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                    return Err(err);
                }
            }
        };

        let mut replayed_title: Option<String> = None;
        let mut replayed_usage: Option<(u64, u64)> = None;
        if is_cold_resume {
            // Drain historical `session/update` frames replayed by ACP `session/load` before
            // entering the live event loop so SQLite never duplicates prior transcript rows.
            while let Ok(ev) = client.event_receiver().try_recv() {
                if let AgyEvent::SessionUpdate { update, .. } = ev {
                    match update {
                        AgySessionUpdate::ConfigUpdate { config_options }
                            if !config_options.is_empty() =>
                        {
                            open_res.config_options = config_options;
                        }
                        AgySessionUpdate::ModeUpdate { current_mode_id } => {
                            if let Some(ref mut modes) = open_res.modes {
                                modes.current_mode_id = Some(current_mode_id);
                            } else {
                                open_res.modes = Some(AgyModesState {
                                    current_mode_id: Some(current_mode_id),
                                    available_modes: Vec::new(),
                                });
                            }
                        }
                        AgySessionUpdate::SessionInfo { title } => {
                            if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
                                replayed_title = Some(t);
                            }
                        }
                        AgySessionUpdate::UsageContext { used, size } => {
                            replayed_usage = Some((used, size));
                        }
                        _ => {}
                    }
                }
            }
        }

        let sid = open_res.session_id.trim().to_string();
        if sid.is_empty() {
            let _ = client.shutdown(Duration::from_secs(2));
            return Err(HarnessError::new("agy ACP 返回了空的 sessionId"));
        }

        let resume_latency_ms = if is_cold_resume {
            Some(submitted_at.map_or(0, |t| t.elapsed().as_millis() as u64))
        } else {
            None
        };

        let _ = self
            .db
            .update_thread_native_session(local_tid, Some(&sid), now);
        let _ = self.db.append_journal_event(
            Some(local_tid),
            "agy.session.bound",
            &serde_json::json!({
                "native_session_id": sid,
                "cold_resumed": is_cold_resume,
                "resume_latency_ms": resume_latency_ms,
            })
            .to_string(),
            now,
        );
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: local_tid.to_string(),
            native_session_id: Some(sid.clone()),
        });

        let (current_model, current_thinking) = self.emit_agy_catalog(
            &open_res.config_options,
            &open_res.available_models,
            open_res.current_model_id.as_deref(),
        );
        if saved_meta
            .as_ref()
            .is_some_and(|m| m.model_id.is_none() && m.thinking_level.is_none())
        {
            self.sync_agy_thread_config_from_options(
                local_tid,
                current_model,
                current_thinking,
                now,
            );
        }

        if let Some(ref modes) = open_res.modes
            && let Some(ref mode_id) = modes.current_mode_id
            && !mode_id.trim().is_empty()
        {
            self.agy_current_modes
                .insert(local_tid.to_string(), mode_id.clone());
            self.emit(CoreEvent::SessionModeUpdated {
                thread_id: local_tid.to_string(),
                mode_id: mode_id.clone(),
            });
        }
        if let Some(title) = replayed_title
            && self
                .db
                .update_thread_title(local_tid, &title, now)
                .unwrap_or(false)
        {
            self.emit(CoreEvent::ThreadTitleUpdated {
                thread_id: local_tid.to_string(),
                title,
            });
        }
        if let Some((used, size)) = replayed_usage {
            let mut metrics = self
                .db
                .get_thread_metadata(local_tid, now)
                .ok()
                .flatten()
                .map(|m| m.turn_metrics)
                .unwrap_or_else(TurnMetrics::empty);
            metrics.context_used_tokens = Some(used);
            if size > 0 {
                metrics.context_window_tokens = Some(size);
            }
            let _ = self.db.update_thread_turn_metrics(local_tid, &metrics, now);
            self.emit(CoreEvent::TurnMetricsUpdated {
                thread_id: local_tid.to_string(),
                turn_metrics: metrics,
            });
        }

        self.agy_config_options
            .insert(local_tid.to_string(), open_res.config_options);
        self.agy_available_models
            .insert(local_tid.to_string(), open_res.available_models);
        self.agy_session_ids
            .insert(local_tid.to_string(), sid.clone());
        self.agy_clients.insert(local_tid.to_string(), client);
        self.agy_lifecycles
            .entry(local_tid.to_string())
            .or_default()
            .mark_active();
        self.touch_agy_activity(local_tid);

        self.agy_background_trackers
            .entry(local_tid.to_string())
            .or_default();
        let mut observer = AgyWakeObserver::new();
        let initial_native_status = self.agy_native_reader.read_conversation_status(&sid);
        if is_cold_resume {
            observer.seed_baseline(self.agy_native_reader.as_ref(), &sid);
        } else {
            observer.set_last_native_status(initial_native_status);
        }
        self.agy_wake_observers
            .insert(local_tid.to_string(), observer);
        self.emit_agy_background_status(local_tid, Some(initial_native_status));

        if let Some(latency_ms) = resume_latency_ms {
            self.last_agy_resume_latency_ms = Some(latency_ms);
            self.last_agy_resumed_session_id = Some(sid.clone());
            self.emit_agy_reclaim_report(
                Some(local_tid),
                ReclaimPhase::Idle,
                Vec::new(),
                format!("已通过 session/load 冷续 agy 原会话 {sid}（耗时 {latency_ms} ms）"),
                false,
            );
        }

        self.sample_and_emit_memory();
        Ok(AgyEnsureOutcome {
            session_id: sid,
            cold_resumed: is_cold_resume,
            resume_latency_ms,
        })
    }

    fn apply_agy_config_overrides(
        &mut self,
        local_tid: &str,
        sid: &str,
        desired_model: Option<&str>,
        desired_thinking: Option<ThinkingLevel>,
    ) -> Result<(), HarnessError> {
        if let Some(mid) = desired_model {
            let current_opts = self
                .agy_config_options
                .get(local_tid)
                .cloned()
                .unwrap_or_default();
            if let Some((cfg_id, target_val)) = resolve_agy_model_config_target(&current_opts, mid)
            {
                let already_selected = current_opts
                    .iter()
                    .find(|o| o.id == cfg_id)
                    .is_some_and(|o| o.current_value == target_val);
                if !already_selected
                    && let Some(client) = self.agy_clients.get(local_tid)
                {
                    let updated = client.session_set_config_option(sid, &cfg_id, &target_val)?;
                    if !updated.is_empty() {
                        let avail = self
                            .agy_available_models
                            .get(local_tid)
                            .cloned()
                            .unwrap_or_default();
                        self.agy_config_options
                            .insert(local_tid.to_string(), updated.clone());
                        let _ = self.emit_agy_catalog(&updated, &avail, Some(&target_val));
                    }
                }
            }
        }
        if let Some(level) = desired_thinking {
            let current_opts = self
                .agy_config_options
                .get(local_tid)
                .cloned()
                .unwrap_or_default();
            if let Some((cfg_id, target_val)) =
                resolve_agy_thought_level_target(&current_opts, level)
            {
                let already_selected = current_opts
                    .iter()
                    .find(|o| o.id == cfg_id)
                    .is_some_and(|o| o.current_value.eq_ignore_ascii_case(&target_val));
                if !already_selected
                    && let Some(client) = self.agy_clients.get(local_tid)
                {
                    let updated = client.session_set_config_option(sid, &cfg_id, &target_val)?;
                    if !updated.is_empty() {
                        let avail = self
                            .agy_available_models
                            .get(local_tid)
                            .cloned()
                            .unwrap_or_default();
                        self.agy_config_options
                            .insert(local_tid.to_string(), updated.clone());
                        let _ = self.emit_agy_catalog(&updated, &avail, None);
                    }
                }
            }
        }
        Ok(())
    }

    fn dispatch_agy_prompt(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        submitted_at: Instant,
    ) {
        if self.agy_factory.is_none() {
            return;
        }
        let now = unix_epoch_ms();
        self.touch_agy_activity(&thread.id);
        if let Some(observer) = self.agy_wake_observers.get_mut(&thread.id) {
            observer.cancel_expected_wake();
        }

        // Mid-turn concurrent steering (`M3-01`): ACP supports issuing another `session/prompt`
        // while an earlier prompt is still active on the same session.
        if self.active_agy_turns.contains_key(&thread.id)
            && let (Some(client), Some(sid)) = (
                self.agy_clients.get(&thread.id),
                self.agy_session_ids.get(&thread.id).cloned(),
            )
        {
            match client.session_prompt_async(&sid, content) {
                Ok(req_id) => {
                    if let Some(turn) = self.active_agy_turns.get_mut(&thread.id) {
                        turn.in_flight_prompt_ids.insert(req_id);
                    }
                    let _ = self.db.append_journal_event(
                        Some(&thread.id),
                        "agy.turn.steered",
                        &serde_json::json!({
                            "session_id": sid,
                            "request_id": req_id,
                        })
                        .to_string(),
                        now,
                    );
                    self.update_agy_running_action_summary(
                        &thread.id,
                        "已向 agy 运行中回合注入并发引导…".to_string(),
                        now,
                    );
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "AgySteer".into(),
                        message: err.message,
                    });
                }
            }
            return;
        }

        let setup_res: Result<(String, i64), (HarnessError, bool)> = (|| {
            let ensure = self
                .ensure_agy_client_for_thread(
                    &thread.id,
                    &thread.workspace_id,
                    Some(submitted_at),
                    now,
                )
                .map_err(|err| (err, false))?;
            let sid = ensure.session_id;
            let _ = (ensure.cold_resumed, ensure.resume_latency_ms);
            let refreshed_meta = self
                .db
                .get_thread_metadata(&thread.id, now)
                .ok()
                .flatten();
            let effective_model = model_id
                .clone()
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.model_id.clone()))
                .or_else(|| thread.model_id.clone());
            let effective_thinking = thinking_level
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.thinking_level))
                .or(thread.thinking_level);

            self.apply_agy_config_overrides(
                &thread.id,
                &sid,
                effective_model.as_deref(),
                effective_thinking,
            )
            .map_err(|err| (err, false))?;

            let client = self
                .agy_clients
                .get(&thread.id)
                .ok_or_else(|| (HarnessError::new("agy ACP 会话进程未就绪"), false))?;
            if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id) {
                wake.dispatch_attempted = true;
            }
            let req_id = client
                .session_prompt_async(&sid, content)
                .map_err(|err| (err, true))?;
            Ok((sid, req_id))
        })();

        match setup_res {
            Ok((sid, req_id)) => {
                let mut in_flight_prompt_ids = HashSet::new();
                in_flight_prompt_ids.insert(req_id);
                let metrics = TurnMetrics {
                    elapsed_secs: Some(0),
                    context_used_tokens: thread.turn_metrics.context_used_tokens,
                    context_window_tokens: thread.turn_metrics.context_window_tokens,
                };
                let initial_summary = "agy 正在思考与执行…".to_string();
                self.active_agy_turns.insert(
                    thread.id.clone(),
                    ActiveAgyTurn {
                        in_flight_prompt_ids,
                        started_at: Instant::now(),
                        last_elapsed_secs: 0,
                        last_action_summary: initial_summary.clone(),
                        turn_metrics: metrics.clone(),
                        active_text_item_id: None,
                        in_flight_text: String::new(),
                        active_thought_item_id: None,
                        in_flight_thought: String::new(),
                        tools_by_wire_id: HashMap::new(),
                        confirmed_file_changes: Vec::new(),
                    },
                );
                let running = ThreadRunState::Running {
                    action_summary: initial_summary,
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&thread.id, &running, &metrics, now);
                let acceptance = NativeAcceptanceEvidence::Agy {
                    session_id: sid,
                    prompt_rpc_id: req_id,
                };
                self.complete_in_flight_watch_wake_delivered(&thread.id, &acceptance, now);
                self.record_delegation_accepted_for_child(&thread.id, acceptance, now);
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: running,
                    turn_metrics: metrics,
                });
            }
            Err((err, attempted)) => {
                let idle = ThreadRunState::Idle;
                let _ = self.db.update_thread_state_and_metrics(
                    &thread.id,
                    &idle,
                    &thread.turn_metrics,
                    now,
                );
                if attempted && is_unknown_acceptance_transport_error(&err) {
                    self.fail_in_flight_watch_wake_undeliverable(&thread.id, &err.message, now);
                } else {
                    self.revert_in_flight_watch_wake_to_pending(&thread.id, &err.message, now);
                }
                self.record_delegation_terminal_for_child(
                    &thread.id,
                    DelegationPhase::Failed,
                    Some(&err.message),
                    now,
                );
                self.on_target_thread_terminal(
                    &thread.id,
                    WatchTerminalOutcome::Failed,
                    Some(&err.message),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: idle,
                    turn_metrics: thread.turn_metrics.clone(),
                });
                self.persist_and_emit_notice(
                    &thread.id,
                    "agy-err",
                    format!("agy 启动/派发失败：{}", err.message),
                    now,
                );
                self.emit(CoreEvent::Error {
                    operation: "AgySubmitPrompt".into(),
                    message: err.message,
                });
            }
        }
    }

    fn update_agy_running_action_summary(&mut self, local_tid: &str, summary: String, now: i64) {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return;
        }
        if self
            .pending_agy_interactions
            .values()
            .any(|p| p.local_thread_id == local_tid)
        {
            return;
        }
        let metrics = if let Some(turn) = self.active_agy_turns.get_mut(local_tid) {
            if turn.last_action_summary == trimmed {
                return;
            }
            turn.last_action_summary = trimmed.to_string();
            turn.turn_metrics.clone()
        } else {
            self.db
                .get_thread_metadata(local_tid, now)
                .ok()
                .flatten()
                .map(|m| m.turn_metrics)
                .unwrap_or_else(TurnMetrics::empty)
        };
        let state = ThreadRunState::Running {
            action_summary: trimmed.to_string(),
        };
        let _ = self
            .db
            .update_thread_state_and_metrics(local_tid, &state, &metrics, now);
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: local_tid.to_string(),
            state,
            turn_metrics: metrics,
        });
    }

    fn flush_agy_thought_block(&mut self, local_tid: &str, now: i64) {
        let pending = self.active_agy_turns.get_mut(local_tid).and_then(|turn| {
            let item_id = turn.active_thought_item_id.take()?;
            let text = std::mem::take(&mut turn.in_flight_thought);
            (!text.trim().is_empty()).then_some((item_id, text))
        });
        if let Some((item_id, text)) = pending {
            let rec = ToolCallRecord {
                id: item_id,
                category: ToolCategory::Agent,
                tool_name: "reasoning".to_string(),
                summary: "agy 思考过程".to_string(),
                status: ToolStatus::Succeeded,
                line_count: Some(text.lines().count()),
                duration_ms: None,
                payload: ToolPayload::Text { detail: text },
                expanded: false,
            };
            let item = TranscriptItem::tool_call(rec);
            if let Ok((seq_item, blob_meta)) = self.db.upsert_transcript_item(local_tid, &item, now)
            {
                if let Some(meta) = blob_meta {
                    self.emit(CoreEvent::PayloadBlobStored { meta });
                }
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_string(),
                    item: seq_item,
                });
            }
        }
    }

    fn flush_agy_text_block(&mut self, local_tid: &str, now: i64) {
        let pending = self.active_agy_turns.get_mut(local_tid).and_then(|turn| {
            let item_id = turn.active_text_item_id.take()?;
            let text = std::mem::take(&mut turn.in_flight_text);
            (!text.is_empty()).then_some((item_id, text))
        });
        if let Some((item_id, text)) = pending {
            let item = TranscriptItem::assistant(item_id, text, "刚刚", false);
            if let Ok((seq_item, _)) = self.db.upsert_transcript_item(local_tid, &item, now) {
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_string(),
                    item: seq_item,
                });
            }
        }
    }

    fn is_stale_agy_stream_event(&self, local_tid: &str) -> bool {
        !self.active_agy_turns.contains_key(local_tid)
            && self
                .agy_aborted_prompt_ids
                .get(local_tid)
                .is_some_and(|ids| !ids.is_empty())
    }

    fn handle_agy_disconnect(
        &mut self,
        local_tid: String,
        reason: String,
        recent_stderr: Vec<String>,
        now: i64,
    ) {
        self.session_credentials
            .revoke_for_thread(&local_tid, Some(HarnessKind::Agy));
        if let Some(mut client) = self.agy_clients.remove(&local_tid) {
            client.clear_pending_server_requests();
            let _ = client.shutdown(Duration::from_secs(2));
        }
        self.agy_session_ids.remove(&local_tid);
        self.agy_config_options.remove(&local_tid);
        self.agy_available_models.remove(&local_tid);
        self.agy_current_modes.remove(&local_tid);
        self.agy_aborted_prompt_ids.remove(&local_tid);
        self.agy_last_activity_at.remove(&local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(&local_tid);
        self.agy_background_trackers.remove(&local_tid);
        self.agy_wake_observers.remove(&local_tid);
        if let Some(lifecycle) = self.agy_lifecycles.get_mut(&local_tid) {
            lifecycle.mark_stopped();
        }
        self.flush_agy_thought_block(&local_tid, now);
        self.flush_agy_text_block(&local_tid, now);
        let turn_opt = self.active_agy_turns.remove(&local_tid);
        let had_active_agy_turn = turn_opt.is_some();
        if let Some(in_flight) = self.in_flight_watch_wakes.remove(&local_tid) {
            if in_flight.dispatch_attempted {
                let _ = mark_watches_undeliverable(
                    &mut self.db,
                    &in_flight.watch_ids,
                    &format!("agy 唤醒派发途中连接断开，受理未知：{reason}"),
                    now,
                );
            } else {
                let _ = revert_delivering_watches_to_pending(
                    &mut self.db,
                    &in_flight.watch_ids,
                    Some(&reason),
                    now,
                );
            }
        }
        self.pending_agy_interactions
            .retain(|_, p| p.local_thread_id != local_tid);

        let settled_ids =
            self.settle_thread_pending_interactions(&local_tid, "已随 agy 进程断开结清", now);
        self.settle_running_tools_for_thread(&local_tid, now);

        let metrics = turn_opt
            .map(|t| t.turn_metrics)
            .or_else(|| {
                self.db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .map(|t| t.turn_metrics)
            })
            .unwrap_or_else(TurnMetrics::empty);
        let _ = self.db.update_thread_state_and_metrics(
            &local_tid,
            &ThreadRunState::Idle,
            &metrics,
            now,
        );
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: local_tid.clone(),
            state: ThreadRunState::Idle,
            turn_metrics: metrics,
        });

        let suffix = if recent_stderr.is_empty() {
            String::new()
        } else {
            format!("（{}）", recent_stderr.join(" ; "))
        };
        let settled_note = if settled_ids.is_empty() {
            String::new()
        } else {
            format!("，已自动结清 {} 项挂起交互", settled_ids.len())
        };
        let _ = self.db.append_journal_event(
            Some(&local_tid),
            "agy.transport.closed",
            &serde_json::json!({
                "reason": reason,
                "settled_interactions": settled_ids.len(),
            })
            .to_string(),
            now,
        );
        self.persist_and_emit_notice(
            &local_tid,
            "agy-disconnected",
            format!("agy ACP 进程已退出：{reason}{suffix}{settled_note}"),
            now,
        );
        self.emit_agy_background_status(&local_tid, Some(AgyNativeStatus::Idle));
        if had_active_agy_turn {
            self.record_delegation_terminal_for_child(
                &local_tid,
                DelegationPhase::Failed,
                Some(&reason),
                now,
            );
            self.on_target_thread_terminal(
                &local_tid,
                WatchTerminalOutcome::Failed,
                Some(&reason),
                now,
            );
        }
        self.sample_and_emit_memory();
        self.emit_agy_reclaim_report(
            Some(&local_tid),
            ReclaimPhase::Idle,
            Vec::new(),
            "agy ACP 进程已退出".to_string(),
            false,
        );
    }

    fn settle_agy_detached_task_card(
        &mut self,
        local_tid: &str,
        tracked: &TrackedBackgroundTask,
        status: ToolStatus,
        exit_code: Option<i32>,
        final_output: String,
        now: i64,
    ) {
        let duration_ms = Some(tracked.started_at.elapsed().as_millis() as u64);
        let line_count = (!final_output.is_empty()).then(|| final_output.lines().count());
        let record = if tracked.is_command {
            ToolCallRecord {
                id: tracked.tool_item_id.clone(),
                category: ToolCategory::Exec,
                tool_name: tracked.tool_name.clone(),
                summary: tracked.summary.clone(),
                status,
                line_count,
                duration_ms,
                payload: ToolPayload::Command {
                    command: tracked
                        .command
                        .clone()
                        .unwrap_or_else(|| tracked.summary.clone()),
                    output: final_output,
                    exit_code,
                    cwd: tracked.cwd.clone(),
                },
                expanded: false,
            }
        } else {
            ToolCallRecord {
                id: tracked.tool_item_id.clone(),
                category: ToolCategory::Agent,
                tool_name: tracked.tool_name.clone(),
                summary: tracked.summary.clone(),
                status,
                line_count,
                duration_ms,
                payload: ToolPayload::Text {
                    detail: final_output,
                },
                expanded: false,
            }
        };
        let item = TranscriptItem::tool_call(record);
        if let Ok((seq_item, blob_meta)) = self.db.upsert_transcript_item(local_tid, &item, now) {
            if let Some(meta) = blob_meta {
                self.emit(CoreEvent::PayloadBlobStored { meta });
            }
            self.emit(CoreEvent::TranscriptItemUpserted {
                thread_id: local_tid.to_string(),
                item: seq_item,
            });
        }
    }

    fn settle_agy_subagent_card(
        &mut self,
        local_tid: &str,
        sub: &TrackedSubagent,
        succeeded: bool,
        detail: String,
        now: i64,
    ) {
        let duration_ms = Some(sub.started_at.elapsed().as_millis() as u64);
        let record = ToolCallRecord {
            id: sub.tool_item_id.clone(),
            category: ToolCategory::Agent,
            tool_name: "invoke_subagent".to_string(),
            summary: sub.description.clone(),
            status: if succeeded {
                ToolStatus::Succeeded
            } else {
                ToolStatus::Failed
            },
            line_count: (!detail.is_empty()).then(|| detail.lines().count()),
            duration_ms,
            payload: ToolPayload::Text { detail },
            expanded: false,
        };
        let item = TranscriptItem::tool_call(record);
        if let Ok((seq_item, blob_meta)) = self.db.upsert_transcript_item(local_tid, &item, now) {
            if let Some(meta) = blob_meta {
                self.emit(CoreEvent::PayloadBlobStored { meta });
            }
            self.emit(CoreEvent::TranscriptItemUpserted {
                thread_id: local_tid.to_string(),
                item: seq_item,
            });
        }
    }

    fn handle_agy_event(&mut self, local_tid: String, event: AgyEvent) {
        let now = unix_epoch_ms();
        match event {
            AgyEvent::SessionUpdate { update, .. } => match update {
                AgySessionUpdate::UserText { .. } => {}
                AgySessionUpdate::AgentThought { text } => {
                    if text.is_empty() || self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    // Idle ACP output after foreground turn ended -> arm wake observer to sync
                    // committed autonomous wake turn from native storage without duplicating chunks.
                    if !self.active_agy_turns.contains_key(&local_tid) {
                        if !text.trim().is_empty() {
                            self.agy_wake_observers
                                .entry(local_tid.clone())
                                .or_default()
                                .observe_activity(self.agy_wake_expect_timeout, Instant::now());
                            self.emit_agy_background_status(&local_tid, None);
                        }
                        return;
                    }
                    let fallback_id = if self
                        .active_agy_turns
                        .get(&local_tid)
                        .and_then(|t| t.active_thought_item_id.as_ref())
                        .is_none()
                    {
                        Some(self.next_notice_id("agy-thought"))
                    } else {
                        None
                    };
                    let (item_id, latest_summary) =
                        if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                            let id = match turn.active_thought_item_id {
                                Some(ref id) => id.clone(),
                                None => {
                                    let new_id = fallback_id.expect("allocated thought id");
                                    turn.active_thought_item_id = Some(new_id.clone());
                                    new_id
                                }
                            };
                            turn.in_flight_thought.push_str(&text);
                            let summary = turn
                                .in_flight_thought
                                .lines()
                                .rev()
                                .find(|l| !l.trim().is_empty())
                                .map(|l| format!("思考：{}", l.trim()));
                            (id, summary)
                        } else {
                            let id = fallback_id.unwrap_or_else(|| self.next_notice_id("agy-thought"));
                            let summary = (!text.trim().is_empty())
                                .then(|| format!("思考：{}", text.trim()));
                            (id, summary)
                        };
                    if let Some(summary) = latest_summary {
                        self.update_agy_running_action_summary(&local_tid, summary, now);
                    }
                    self.emit(CoreEvent::ReasoningDelta {
                        thread_id: local_tid,
                        item_id,
                        delta: text,
                        is_summary: false,
                    });
                }
                AgySessionUpdate::AgentText { text } => {
                    if text.is_empty() || self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    if !self.active_agy_turns.contains_key(&local_tid) {
                        if !text.trim().is_empty() {
                            self.agy_wake_observers
                                .entry(local_tid.clone())
                                .or_default()
                                .observe_activity(self.agy_wake_expect_timeout, Instant::now());
                            self.emit_agy_background_status(&local_tid, None);
                        }
                        return;
                    }
                    self.flush_agy_thought_block(&local_tid, now);
                    let fallback_id = if self
                        .active_agy_turns
                        .get(&local_tid)
                        .and_then(|t| t.active_text_item_id.as_ref())
                        .is_none()
                    {
                        Some(self.next_notice_id("agy-msg"))
                    } else {
                        None
                    };
                    let item_id = if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                        let id = match turn.active_text_item_id {
                            Some(ref id) => id.clone(),
                            None => {
                                let new_id = fallback_id.expect("allocated msg id");
                                turn.active_text_item_id = Some(new_id.clone());
                                new_id
                            }
                        };
                        turn.in_flight_text.push_str(&text);
                        id
                    } else {
                        fallback_id.unwrap_or_else(|| self.next_notice_id("agy-msg"))
                    };
                    self.emit(CoreEvent::StreamTextDelta {
                        thread_id: local_tid,
                        item_id,
                        delta: text,
                    });
                }
                AgySessionUpdate::ToolCall(incoming) | AgySessionUpdate::ToolUpdate(incoming) => {
                    if self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    if !self.active_agy_turns.contains_key(&local_tid) {
                        self.agy_wake_observers
                            .entry(local_tid.clone())
                            .or_default()
                            .observe_activity(self.agy_wake_expect_timeout, Instant::now());
                    }
                    self.flush_agy_thought_block(&local_tid, now);
                    self.flush_agy_text_block(&local_tid, now);

                    let wire_id = incoming.tool_call_id.clone();
                    let fallback_cwd = self
                        .db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .and_then(|m| self.db.get_project_path(&m.workspace_id).ok().flatten());

                    let needs_tool_id = self
                        .active_agy_turns
                        .get(&local_tid)
                        .is_none_or(|t| !t.tools_by_wire_id.contains_key(&wire_id));
                    let allocated_tool_id =
                        needs_tool_id.then(|| self.next_notice_id("agy-tool"));
                    let (item_id, merged_update, duration_ms) =
                        if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                            if let Some(existing) = turn.tools_by_wire_id.get_mut(&wire_id) {
                                existing.update.merge_from(incoming);
                                let dur = (!existing.update.tool_status().is_running())
                                    .then(|| existing.started_at.elapsed().as_millis() as u64);
                                (existing.item_id.clone(), existing.update.clone(), dur)
                            } else {
                                let new_item_id = allocated_tool_id.expect("allocated tool id");
                                let dur = (!incoming.tool_status().is_running()).then_some(0);
                                let state = ActiveAgyToolState {
                                    item_id: new_item_id.clone(),
                                    update: incoming.clone(),
                                    started_at: Instant::now(),
                                };
                                turn.tools_by_wire_id.insert(wire_id, state);
                                (new_item_id, incoming, dur)
                            }
                        } else {
                            let new_item_id = allocated_tool_id
                                .unwrap_or_else(|| self.next_notice_id("agy-tool"));
                            let dur = (!incoming.tool_status().is_running()).then_some(0);
                            (new_item_id, incoming, dur)
                        };

                    let (mut record, confirmed_changes) = build_agy_tool_call_record(
                        &item_id,
                        &merged_update,
                        fallback_cwd.as_deref(),
                        duration_ms,
                    );

                    // M3-03: Detect finite detached background tasks, `manage_task(kill)`,
                    // `invoke_subagent`, and `manage_subagents(kill)` on completed tools.
                    let output_text = extract_tool_output_text(
                        merged_update.raw_output.as_ref(),
                        &merged_update.content,
                    );
                    let native_sid = self.agy_session_ids.get(&local_tid).cloned();
                    let tool_succeeded = merged_update.tool_status().is_succeeded();
                    let tool_failed = merged_update.tool_status() == ToolStatus::Failed;

                    if tool_succeeded
                        && let Some(detected) = detect_agy_background_task(
                            merged_update.display_name(),
                            merged_update.kind.as_deref(),
                            merged_update.args.as_ref(),
                            &output_text,
                            native_sid.as_deref(),
                        )
                    {
                        // Foreground tool returned task ID -> detached background task is still running!
                        record.status = ToolStatus::Running;
                        record.duration_ms = None;
                        let (is_command, command, cwd) = match &mut record.payload {
                            ToolPayload::Command {
                                command,
                                exit_code,
                                cwd,
                                ..
                            } => {
                                *exit_code = None;
                                (true, Some(command.clone()), cwd.clone())
                            }
                            _ => (false, None, fallback_cwd.clone()),
                        };
                        let tracked = TrackedBackgroundTask {
                            task_id: detected.task_id.clone(),
                            task_number: detected.task_number.clone(),
                            tool_item_id: record.id.clone(),
                            tool_name: record.tool_name.clone(),
                            summary: record.summary.clone(),
                            command,
                            cwd,
                            is_command,
                            log_offset: 0,
                            accumulated_output: output_text.clone(),
                            started_at: Instant::now(),
                        };
                        if self
                            .agy_background_trackers
                            .entry(local_tid.clone())
                            .or_default()
                            .track_task(tracked)
                        {
                            let _ = self.db.append_journal_event(
                                Some(&local_tid),
                                "agy.background_task.tracked",
                                &serde_json::json!({
                                    "task_id": detected.task_id,
                                    "task_number": detected.task_number,
                                    "tool_item_id": record.id,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if tool_succeeded
                        && let Some(killed_task_id) = extract_killed_background_task_id(
                            merged_update.display_name(),
                            merged_update.args.as_ref(),
                        )
                    {
                        let removed = self
                            .agy_background_trackers
                            .get_mut(&local_tid)
                            .and_then(|tracker| tracker.kill_task(&killed_task_id));
                        if let Some(tracked) = removed {
                            let mut out = tracked.accumulated_output.clone();
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                            out.push_str("[已通过 manage_task(kill) 终止后台任务]");
                            self.settle_agy_detached_task_card(
                                &local_tid,
                                &tracked,
                                ToolStatus::Failed,
                                Some(1),
                                out,
                                now,
                            );
                            let _ = self.db.append_journal_event(
                                Some(&local_tid),
                                "agy.background_task.killed",
                                &serde_json::json!({ "task_id": killed_task_id }).to_string(),
                                now,
                            );
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if !tool_failed
                        && let Some(sub) = detect_agy_subagent_spawn(
                            merged_update.display_name(),
                            merged_update.title.as_deref(),
                            merged_update.args.as_ref(),
                            merged_update.raw_output.as_ref(),
                            &output_text,
                        )
                    {
                        record.status = ToolStatus::Running;
                        record.duration_ms = None;
                        let tracked_sub = TrackedSubagent {
                            subagent_id: sub.subagent_id.clone(),
                            tool_item_id: record.id.clone(),
                            description: sub.description.clone(),
                            role: sub.role.clone(),
                            started_at: Instant::now(),
                        };
                        if self
                            .agy_background_trackers
                            .entry(local_tid.clone())
                            .or_default()
                            .track_subagent(tracked_sub)
                        {
                            let _ = self.db.append_journal_event(
                                Some(&local_tid),
                                "agy.subagent.tracked",
                                &serde_json::json!({
                                    "subagent_id": sub.subagent_id,
                                    "description": sub.description,
                                    "tool_item_id": record.id,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if tool_succeeded
                        && let Some(killed_subs) = extract_killed_subagents(
                            merged_update.display_name(),
                            merged_update.args.as_ref(),
                        )
                    {
                        let removed = self
                            .agy_background_trackers
                            .get_mut(&local_tid)
                            .map(|tracker| tracker.kill_subagents(&killed_subs))
                            .unwrap_or_default();
                        for sub in removed {
                            self.settle_agy_subagent_card(
                                &local_tid,
                                &sub,
                                false,
                                format!("子代理 {} 已通过 manage_subagents 终止", sub.subagent_id),
                                now,
                            );
                        }
                        self.emit_agy_background_status(&local_tid, None);
                    }

                    if record.status.is_running() {
                        self.update_agy_running_action_summary(
                            &local_tid,
                            merged_update.running_action_summary(),
                            now,
                        );
                    }
                    let t_item = TranscriptItem::tool_call(record);
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &t_item, now)
                    {
                        if let Some(meta) = blob_meta {
                            self.emit(CoreEvent::PayloadBlobStored { meta });
                        }
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid.clone(),
                            item: seq_item,
                        });
                    }
                    if !confirmed_changes.is_empty() {
                        let (merged, changed) = if let Some(turn) =
                            self.active_agy_turns.get_mut(&local_tid)
                        {
                            let next = merge_confirmed_diff_files(
                                &turn.confirmed_file_changes,
                                &confirmed_changes,
                            );
                            let diff_changed = turn.confirmed_file_changes != next;
                            turn.confirmed_file_changes = next.clone();
                            (next, diff_changed)
                        } else {
                            let existing = self
                                .db
                                .load_thread_turn_changes(&local_tid)
                                .unwrap_or_default();
                            let next = merge_confirmed_diff_files(&existing, &confirmed_changes);
                            let diff_changed = existing != next;
                            (next, diff_changed)
                        };
                        if changed && !merged.is_empty() {
                            let _ = self.db.update_thread_turn_changes(
                                &local_tid,
                                &merged,
                                Some(true),
                                now,
                            );
                            self.emit(CoreEvent::TurnChangesUpdated {
                                thread_id: local_tid,
                                changes: merged,
                            });
                        }
                    }
                }
                AgySessionUpdate::UsageContext { used, size } => {
                    let metrics = if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                        turn.turn_metrics.context_used_tokens = Some(used);
                        if size > 0 {
                            turn.turn_metrics.context_window_tokens = Some(size);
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
                        existing.context_used_tokens = Some(used);
                        if size > 0 {
                            existing.context_window_tokens = Some(size);
                        }
                        existing
                    };
                    let _ = self.db.update_thread_turn_metrics(&local_tid, &metrics, now);
                    self.emit(CoreEvent::TurnMetricsUpdated {
                        thread_id: local_tid,
                        turn_metrics: metrics,
                    });
                }
                AgySessionUpdate::ConfigUpdate { config_options } => {
                    if !config_options.is_empty() {
                        let avail = self
                            .agy_available_models
                            .get(&local_tid)
                            .cloned()
                            .unwrap_or_default();
                        self.agy_config_options
                            .insert(local_tid.clone(), config_options.clone());
                        let (current_model, current_thinking) =
                            self.emit_agy_catalog(&config_options, &avail, None);
                        self.sync_agy_thread_config_from_options(
                            &local_tid,
                            current_model,
                            current_thinking,
                            now,
                        );
                    }
                }
                AgySessionUpdate::ModeUpdate { current_mode_id } => {
                    if !current_mode_id.trim().is_empty() {
                        self.agy_current_modes
                            .insert(local_tid.clone(), current_mode_id.clone());
                        let _ = self.db.append_journal_event(
                            Some(&local_tid),
                            "agy.mode.updated",
                            &serde_json::json!({ "mode_id": current_mode_id }).to_string(),
                            now,
                        );
                        self.emit(CoreEvent::SessionModeUpdated {
                            thread_id: local_tid,
                            mode_id: current_mode_id,
                        });
                    }
                }
                AgySessionUpdate::SessionInfo { title } => {
                    if let Some(title) = title.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
                        && self
                            .db
                            .update_thread_title(&local_tid, &title, now)
                            .unwrap_or(false)
                    {
                        let _ = self.db.append_journal_event(
                            Some(&local_tid),
                            "agy.session.info",
                            &serde_json::json!({ "title": title }).to_string(),
                            now,
                        );
                        self.emit(CoreEvent::ThreadTitleUpdated {
                            thread_id: local_tid,
                            title,
                        });
                    }
                }
            },
            AgyEvent::PermissionRequested(req) => {
                if self.is_stale_agy_stream_event(&local_tid) {
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            AgyPermissionRequest::cancel_response(),
                        );
                    }
                    return;
                }
                self.flush_agy_thought_block(&local_tid, now);
                self.flush_agy_text_block(&local_tid, now);
                let related_tool_id = req.tool_call_id.as_deref().and_then(|wid| {
                    self.active_agy_turns
                        .get(&local_tid)
                        .and_then(|t| t.tools_by_wire_id.get(wid))
                        .map(|st| st.item_id.clone())
                });
                let interaction_id = self.next_notice_id("agy-ui");
                let (card, pending_ref) =
                    req.to_interaction_card(interaction_id.clone(), related_tool_id);
                let transcript_item =
                    TranscriptItem::interaction(format!("item-{interaction_id}"), card);
                match self.db.record_pending_interaction(
                    &local_tid,
                    &transcript_item,
                    pending_ref,
                    now,
                ) {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_agy_interactions.insert(
                            interaction_id,
                            PendingAgyInteraction {
                                local_thread_id: local_tid,
                                request_key: req.request_key.clone(),
                                kind: PendingAgyInteractionKind::Permission(req),
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyPermissionRequest::cancel_response(),
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyPermissionRequest::cancel_response(),
                            );
                        }
                        self.emit(CoreEvent::Error {
                            operation: "AgyPermissionRequested".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            AgyEvent::ElicitationRequested(req) => {
                if self.is_stale_agy_stream_event(&local_tid) {
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            AgyElicitationRequest::cancel_response(),
                        );
                    }
                    return;
                }
                self.flush_agy_thought_block(&local_tid, now);
                self.flush_agy_text_block(&local_tid, now);
                let related_tool_id = req.tool_call_id.as_deref().and_then(|wid| {
                    self.active_agy_turns
                        .get(&local_tid)
                        .and_then(|t| t.tools_by_wire_id.get(wid))
                        .map(|st| st.item_id.clone())
                });
                let interaction_id = self.next_notice_id("agy-ui");
                let (card, pending_ref) =
                    req.to_interaction_card(interaction_id.clone(), related_tool_id);
                let transcript_item =
                    TranscriptItem::interaction(format!("item-{interaction_id}"), card);
                match self.db.record_pending_interaction(
                    &local_tid,
                    &transcript_item,
                    pending_ref,
                    now,
                ) {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_agy_interactions.insert(
                            interaction_id,
                            PendingAgyInteraction {
                                local_thread_id: local_tid,
                                request_key: req.request_key.clone(),
                                kind: PendingAgyInteractionKind::Elicitation(req),
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyElicitationRequest::cancel_response(),
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyElicitationRequest::cancel_response(),
                            );
                        }
                        self.emit(CoreEvent::Error {
                            operation: "AgyElicitationRequested".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            AgyEvent::ServerRequestRejected { method, reason, .. } => {
                let notice_text =
                    format!("暂未支持的 agy 双向请求 `{method}`（已返回 -32601）：{reason}");
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.server_request.rejected",
                    &serde_json::json!({
                        "method": method,
                        "reason": reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &local_tid,
                    "agy-srvreq-unsupported",
                    notice_text,
                    now,
                );
            }
            AgyEvent::PromptCompleted {
                request_id,
                stop_reason,
                usage,
                error,
                ..
            } => {
                if let Some(aborted) = self.agy_aborted_prompt_ids.get_mut(&local_tid)
                    && aborted.remove(&request_id)
                {
                    if aborted.is_empty() {
                        self.agy_aborted_prompt_ids.remove(&local_tid);
                    }
                    return;
                }

                if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                    turn.in_flight_prompt_ids.remove(&request_id);
                    if let Some(ref u) = usage
                        && turn.turn_metrics.context_used_tokens.is_none()
                        && let Some(tokens) = u.total_tokens.or(u.input_tokens)
                    {
                        turn.turn_metrics.context_used_tokens = Some(tokens);
                    }
                    if !turn.in_flight_prompt_ids.is_empty() {
                        return;
                    }
                }

                self.flush_agy_thought_block(&local_tid, now);
                self.flush_agy_text_block(&local_tid, now);
                let finished_turn = self.active_agy_turns.remove(&local_tid);
                self.touch_agy_activity(&local_tid);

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
                if let Some(ref turn) = finished_turn {
                    metrics.elapsed_secs = Some(turn.started_at.elapsed().as_secs());
                }

                let is_cancelled = stop_reason == "cancelled";
                let had_error = error.is_some();
                if is_cancelled || had_error {
                    self.settle_running_tools_for_thread(&local_tid, now);
                }

                let native_status = self
                    .agy_session_ids
                    .get(&local_tid)
                    .map(|sid| self.agy_native_reader.read_conversation_status(sid))
                    .unwrap_or(AgyNativeStatus::Unknown);
                let bg_status = self.emit_agy_background_status(&local_tid, Some(native_status));
                let has_active_bg_work = self
                    .agy_background_trackers
                    .get(&local_tid)
                    .is_some_and(AgyBackgroundTracker::has_active_work)
                    || self
                        .agy_wake_observers
                        .get(&local_tid)
                        .is_some_and(AgyWakeObserver::is_observing);

                let has_pending_interactions = self
                    .db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .is_some_and(|meta| meta.has_pending_interactions());
                let final_state = if has_pending_interactions {
                    ThreadRunState::NeedsAttention
                } else if is_cancelled || had_error {
                    ThreadRunState::Idle
                } else if has_active_bg_work {
                    ThreadRunState::Running {
                        action_summary: bg_status.summary,
                    }
                } else {
                    ThreadRunState::Completed
                };

                let _ = self.db.update_thread_state_and_metrics(
                    &local_tid,
                    &final_state,
                    &metrics,
                    now,
                );
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.turn.completed",
                    &serde_json::json!({
                        "request_id": request_id,
                        "stop_reason": stop_reason,
                        "had_error": had_error,
                        "background_listening": has_active_bg_work,
                    })
                    .to_string(),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: local_tid.clone(),
                    state: final_state,
                    turn_metrics: metrics,
                });

                if let Some(err) = error {
                    self.record_delegation_terminal_for_child(
                        &local_tid,
                        DelegationPhase::Failed,
                        Some(&err.message),
                        now,
                    );
                    self.on_target_thread_terminal(
                        &local_tid,
                        WatchTerminalOutcome::Failed,
                        Some(&err.message),
                        now,
                    );
                    self.persist_and_emit_notice(
                        &local_tid,
                        "agy-turn-failed",
                        format!("agy 回合失败：{}", err.message),
                        now,
                    );
                    self.emit(CoreEvent::Error {
                        operation: "AgyTurn".into(),
                        message: err.message,
                    });
                } else if is_cancelled {
                    self.record_delegation_terminal_for_child(
                        &local_tid,
                        DelegationPhase::Cancelled,
                        Some("agy 回合已取消"),
                        now,
                    );
                    self.on_target_thread_terminal(
                        &local_tid,
                        WatchTerminalOutcome::Cancelled,
                        Some("agy 回合已取消"),
                        now,
                    );
                } else if !has_active_bg_work && !has_pending_interactions {
                    let has_armed_watch = has_armed_watch_for_target(&self.db, &local_tid);
                    let gate_ready = !has_armed_watch || native_status == AgyNativeStatus::Idle;
                    if gate_ready {
                        self.record_delegation_terminal_for_child(
                            &local_tid,
                            DelegationPhase::Succeeded,
                            None,
                            now,
                        );
                    }
                    // `on_target_thread_terminal` strictly checks agy Gate-4 (including `Idle`).
                    self.on_target_thread_terminal(
                        &local_tid,
                        WatchTerminalOutcome::Succeeded,
                        None,
                        now,
                    );
                }
                if !has_pending_interactions {
                    self.drain_pending_watches_for_parent(&local_tid, now);
                }
                self.sample_and_emit_memory();
            }
            AgyEvent::TransportClosed {
                reason,
                recent_stderr,
            } => {
                self.handle_agy_disconnect(local_tid, reason, recent_stderr, now);
            }
        }
    }

    fn tick_agy_background_and_wake_observers(&mut self, now: i64) {
        if self.agy_clients.is_empty() {
            return;
        }
        let poll_now = Instant::now();
        let mut active_tids: Vec<String> = self.agy_clients.keys().cloned().collect();
        active_tids.sort();

        for local_tid in active_tids {
            let Some(native_sid) = self.agy_session_ids.get(&local_tid).cloned() else {
                continue;
            };
            let has_local_bg = self
                .agy_background_trackers
                .get(&local_tid)
                .is_some_and(AgyBackgroundTracker::has_active_work);
            let is_observing = self
                .agy_wake_observers
                .get(&local_tid)
                .is_some_and(AgyWakeObserver::is_observing);
            let last_native_running = self
                .agy_wake_observers
                .get(&local_tid)
                .is_some_and(|obs| obs.last_native_status() == AgyNativeStatus::Running);
            let has_armed_watch = has_armed_watch_for_target(&self.db, &local_tid);
            if !has_local_bg && !is_observing && !last_native_running && !has_armed_watch {
                continue;
            }
            let due = self
                .agy_wake_observers
                .get(&local_tid)
                .is_none_or(|obs| obs.should_poll(self.agy_wake_poll_interval, poll_now));
            if !due {
                continue;
            }

            let has_active_fg = self.active_agy_turns.contains_key(&local_tid);
            let reader = Arc::clone(&self.agy_native_reader);
            let wake_window = self.agy_wake_expect_timeout;

            let mut tracker = self
                .agy_background_trackers
                .remove(&local_tid)
                .unwrap_or_default();
            let mut observer = self
                .agy_wake_observers
                .remove(&local_tid)
                .unwrap_or_default();
            let outcome = observer.poll(
                &native_sid,
                reader.as_ref(),
                &mut tracker,
                has_active_fg,
                wake_window,
                poll_now,
            );
            let remaining_bg_work = tracker.has_active_work() || observer.is_observing();
            self.agy_background_trackers
                .insert(local_tid.clone(), tracker);
            self.agy_wake_observers.insert(local_tid.clone(), observer);

            let mut had_meaningful_activity = false;

            // 1. Stream incremental task log deltas to UI.
            for log_delta in outcome.task_log_deltas {
                had_meaningful_activity = true;
                self.emit(CoreEvent::ToolOutputDelta {
                    thread_id: local_tid.clone(),
                    item_id: log_delta.tool_item_id,
                    delta: log_delta.delta,
                });
            }

            // 2. Persist & emit settled subagents.
            for settled_sub in outcome.settled_subagents {
                had_meaningful_activity = true;
                let detail = if settled_sub.succeeded {
                    format!("子代理 {} 已执行完成（CASCADE_RUN_STATUS_IDLE）", settled_sub.subagent.subagent_id)
                } else {
                    format!("子代理 {} 归属核验异常已结清", settled_sub.subagent.subagent_id)
                };
                self.settle_agy_subagent_card(
                    &local_tid,
                    &settled_sub.subagent,
                    settled_sub.succeeded,
                    detail,
                    now,
                );
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.subagent.settled",
                    &serde_json::json!({
                        "subagent_id": settled_sub.subagent.subagent_id,
                        "succeeded": settled_sub.succeeded,
                    })
                    .to_string(),
                    now,
                );
            }

            // 3. Persist & emit settled detached background tasks (tool card + idempotent notice).
            for settled_task in outcome.settled_tasks {
                had_meaningful_activity = true;
                let settlement = settled_task.settlement;
                let tool_status = match settlement.kind {
                    BackgroundTaskSettlementKind::Cancelled => ToolStatus::Failed,
                    BackgroundTaskSettlementKind::Finished => {
                        if settlement.exit_code.is_some_and(|code| code != 0) {
                            ToolStatus::Failed
                        } else {
                            ToolStatus::Succeeded
                        }
                    }
                };
                if let Some(tracked) = settled_task.tracked {
                    let final_output = if tracked.accumulated_output.trim().is_empty() {
                        settlement.result_text.clone()
                    } else if !settlement.result_text.trim().is_empty()
                        && !tracked.accumulated_output.contains(settlement.result_text.trim())
                    {
                        format!("{}\n{}", tracked.accumulated_output, settlement.result_text)
                    } else {
                        tracked.accumulated_output.clone()
                    };
                    self.settle_agy_detached_task_card(
                        &local_tid,
                        &tracked,
                        tool_status,
                        settlement.exit_code.or(Some(if tool_status.is_succeeded() { 0 } else { 1 })),
                        final_output,
                        now,
                    );
                }

                let notice_id = background_settlement_item_id(
                    &native_sid,
                    &settlement.task_number,
                    settlement.step_index,
                );
                let summary_text = match settlement.kind {
                    BackgroundTaskSettlementKind::Finished => {
                        if let Some(code) = settlement.exit_code {
                            format!(
                                "后台任务 {} 已结清（finished，exit_code={}）",
                                settlement.task_id, code
                            )
                        } else {
                            format!("后台任务 {} 已结清（finished）", settlement.task_id)
                        }
                    }
                    BackgroundTaskSettlementKind::Cancelled => {
                        format!("后台任务 {} 已取消（cancelled）", settlement.task_id)
                    }
                };
                let notice = TranscriptItem::system_notice(notice_id, summary_text, "刚刚");
                if let Ok((seq_item, _)) = self.db.upsert_transcript_item(&local_tid, &notice, now)
                {
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.background_task.settled",
                    &serde_json::json!({
                        "task_id": settlement.task_id,
                        "step_index": settlement.step_index,
                        "kind": settlement.kind.as_str(),
                        "exit_code": settlement.exit_code,
                    })
                    .to_string(),
                    now,
                );
            }

            // 4. Persist & emit autonomous wake replies idempotently via deterministic item IDs.
            for reply in outcome.wake_replies {
                had_meaningful_activity = true;
                if let Some(ref thought) = reply.thinking {
                    let thought_id = wake_thought_item_id(&native_sid, reply.step_index);
                    let rec = ToolCallRecord {
                        id: thought_id,
                        category: ToolCategory::Agent,
                        tool_name: "reasoning".to_string(),
                        summary: "agy 自主唤醒思考".to_string(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(thought.lines().count()),
                        duration_ms: None,
                        payload: ToolPayload::Text {
                            detail: thought.clone(),
                        },
                        expanded: false,
                    };
                    let item = TranscriptItem::tool_call(rec);
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &item, now)
                    {
                        if let Some(meta) = blob_meta {
                            self.emit(CoreEvent::PayloadBlobStored { meta });
                        }
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid.clone(),
                            item: seq_item,
                        });
                    }
                }
                let reply_id = wake_reply_item_id(&native_sid, reply.step_index);
                let msg = TranscriptItem::assistant(reply_id, reply.content.clone(), "刚刚", false);
                if let Ok((seq_item, _)) = self.db.upsert_transcript_item(&local_tid, &msg, now) {
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.wake.reply_synced",
                    &serde_json::json!({
                        "step_index": reply.step_index,
                        "native_session_id": native_sid,
                    })
                    .to_string(),
                    now,
                );
            }

            if had_meaningful_activity {
                self.touch_agy_activity(&local_tid);
            }

            let bg_status = self.emit_agy_background_status(&local_tid, Some(outcome.native_status));

            // 5. Reconcile thread run state between "后台监听中" and Completed once settled.
            if !has_active_fg
                && let Ok(Some(meta)) = self.db.get_thread_metadata(&local_tid, now)
                && !meta.has_pending_interactions()
            {
                if remaining_bg_work {
                    let listening_state = ThreadRunState::Running {
                        action_summary: bg_status.summary,
                    };
                    if meta.state != listening_state {
                        let _ = self.db.update_thread_state_and_metrics(
                            &local_tid,
                            &listening_state,
                            &meta.turn_metrics,
                            now,
                        );
                        self.emit(CoreEvent::ThreadStateUpdated {
                            thread_id: local_tid.clone(),
                            state: listening_state,
                            turn_metrics: meta.turn_metrics,
                        });
                    }
                } else if meta
                    .state
                    .running_summary()
                    .is_some_and(|s| s.starts_with("后台监听中"))
                {
                    let completed = ThreadRunState::Completed;
                    let _ = self.db.update_thread_state_and_metrics(
                        &local_tid,
                        &completed,
                        &meta.turn_metrics,
                        now,
                    );
                    self.record_delegation_terminal_for_child(
                        &local_tid,
                        DelegationPhase::Succeeded,
                        None,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: local_tid.clone(),
                        state: completed,
                        turn_metrics: meta.turn_metrics,
                    });
                    self.touch_agy_activity(&local_tid);
                }
                if !remaining_bg_work && outcome.native_status == AgyNativeStatus::Idle {
                    if has_armed_watch {
                        self.record_delegation_terminal_for_child(
                            &local_tid,
                            DelegationPhase::Succeeded,
                            None,
                            now,
                        );
                        self.on_target_thread_terminal(
                            &local_tid,
                            WatchTerminalOutcome::Succeeded,
                            None,
                            now,
                        );
                    }
                    self.drain_pending_watches_for_parent(&local_tid, now);
                }
            }
        }
    }

    fn refresh_pi_catalog_from(&mut self, client: &PiClient) {
        if let Ok(raw_models) = client.get_available_models()
            && !raw_models.is_empty()
        {
            self.pi_catalog = raw_models.clone();
            let models: Vec<ModelOption> = raw_models
                .into_iter()
                .map(|m| m.to_model_option())
                .collect();
            self.emit(CoreEvent::ModelsLoaded {
                harness: HarnessKind::Pi,
                models,
            });
        }
        if let Ok(Some(raw_levels)) = client.get_available_thinking_levels() {
            let mut levels = Vec::new();
            for raw in raw_levels {
                if let Some(lvl) = thinking_level_from_pi(&raw)
                    && !levels.contains(&lvl)
                {
                    levels.push(lvl);
                }
            }
            if !levels.is_empty() {
                self.emit(CoreEvent::ThinkingLevelsLoaded {
                    harness: HarnessKind::Pi,
                    levels,
                });
            }
        }
    }

    fn ensure_pi_client_for_thread(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        now: i64,
        resume_started_at: Option<Instant>,
    ) -> Result<PiEnsureOutcome, HarnessError> {
        if self.pi_clients.contains_key(local_tid) {
            self.touch_pi_activity(local_tid);
            return Ok(PiEnsureOutcome {
                cold_resumed: false,
                resumed_session_id: None,
                resume_latency_ms: None,
                empty_config_restored: false,
            });
        }
        if self
            .pi_lifecycles
            .get(local_tid)
            .is_some_and(ProcessLifecycleQueue::is_reclaiming)
        {
            return Err(HarnessError::new(
                "Pi 空闲回收正在进行中，等待旧进程完全退出后再操作",
            ));
        }
        let Some(ref factory) = self.pi_factory else {
            return Err(HarnessError::new("Pi RPC 适配器未启用"));
        };
        let saved_meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
        let saved_native_session_id = saved_meta
            .as_ref()
            .and_then(|m| m.native_session_id.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let cwd_str = self.db.get_project_path(workspace_id).ok().flatten();
        let saved_session_file = self
            .db
            .get_thread_native_session_file(local_tid)
            .ok()
            .flatten();

        // M2-01 & M2-03: validate persisted native JSONL v3 session header (`type=="session"`,
        // `version==3`, `id == saved_native_session_id`, normalized `cwd` match) AND inspect
        // empty-session `model_change` / `thinking_level_change` entries BEFORE spawning Pi.
        let pre_inspection = if let Some(ref sf) = saved_session_file {
            let path = PathBuf::from(sf);
            let inspected = inspect_pi_session_file(
                &path,
                saved_native_session_id.as_deref(),
                cwd_str.as_deref(),
            )
            .map_err(|err| HarnessError::new(format!("校验 Pi JSONL v3 会话文件失败：{err}")))?;
            Some((path, inspected))
        } else {
            None
        };
        let is_cold_resume = pre_inspection.is_some();
        let expected_session_id = saved_native_session_id
            .as_deref()
            .or_else(|| pre_inspection.as_ref().map(|(_, i)| i.header.id.as_str()));

        let session_env = self.build_session_control_env(local_tid, HarnessKind::Pi);
        let req = PiSessionLaunchRequest {
            local_thread_id: local_tid.to_string(),
            cwd: cwd_str.as_deref().map(PathBuf::from),
            session_file: pre_inspection.as_ref().map(|(p, _)| p.clone()),
            append_system_prompt: Some(workbench_cli_system_instructions().to_string()),
            env: session_env,
        };
        let mut client = match factory(&req) {
            Ok(client) => client,
            Err(err) => {
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
                return Err(err);
            }
        };
        let state = match client.get_state() {
            Ok(st) => st,
            Err(err) => {
                let _ = client.shutdown(Duration::from_secs(2));
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
                return Err(err);
            }
        };

        // M2-03: strictly assert the live process `sessionId` matches SQLite's persisted
        // `native_session_id` (and JSONL v3 header `id`); terminate immediately on mismatch
        // rather than silently switching session identity.
        let returned_sid = state.session_id.trim();
        if let Some(expected_id) = expected_session_id {
            if returned_sid != expected_id {
                let _ = client.shutdown(Duration::from_secs(2));
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
                return Err(HarnessError::new(format!(
                    "Pi 冷续原会话 ID 校验失败：期望 `{expected_id}`，进程实际返回 `{}`（已终止进程并拒绝切换会话身份）",
                    if returned_sid.is_empty() {
                        "<empty>"
                    } else {
                        returned_sid
                    }
                )));
            }
        } else if returned_sid.is_empty() {
            let _ = client.shutdown(Duration::from_secs(2));
            self.session_credentials
                .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
            return Err(HarnessError::new("Pi 进程 get_state 返回了空的 sessionId"));
        }

        let native_sid = (!returned_sid.is_empty()).then(|| returned_sid.to_string());
        let native_file = state
            .session_file
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or(saved_session_file);

        // If Pi reported a live sessionFile on disk, verify its JSONL v3 header (`id` + `cwd`).
        if let Some(ref sf) = native_file
            && PathBuf::from(sf).is_file()
            && let Err(err) = inspect_pi_session_file(
                PathBuf::from(sf).as_path(),
                native_sid.as_deref(),
                cwd_str.as_deref(),
            )
        {
            let _ = client.shutdown(Duration::from_secs(2));
            self.session_credentials
                .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
            return Err(HarnessError::new(format!(
                "Pi 进程返回的会话文件未通过 JSONL v3 校验：{err}"
            )));
        }

        if self.pi_catalog.is_empty() {
            self.refresh_pi_catalog_from(&client);
        }

        // M2-03: empty (message-free) Pi sessions restart at global defaults in Pi; explicitly
        // restore persisted model & thinking level from JSONL v3 entries / SQLite metadata.
        let mut empty_config_restored = false;
        let is_empty_session = pre_inspection
            .as_ref()
            .is_some_and(|(_, i)| i.is_empty_session)
            && state.message_count.unwrap_or(0) == 0;
        if is_cold_resume && is_empty_session {
            let file_cfg = pre_inspection
                .as_ref()
                .and_then(|(_, i)| i.empty_config.as_ref());

            let desired_model: Option<(String, String)> = file_cfg
                .and_then(|c| c.model.clone())
                .or_else(|| {
                    saved_meta
                        .as_ref()
                        .and_then(|m| m.model_id.as_deref())
                        .and_then(|mid| split_pi_model_ref(mid, &self.pi_catalog))
                });
            let desired_thinking: Option<String> = file_cfg
                .and_then(|c| c.thinking_level.clone())
                .or_else(|| {
                    saved_meta
                        .as_ref()
                        .and_then(|m| m.thinking_level)
                        .map(|lvl| pi_thinking_level_str(lvl).to_string())
                });

            if let Some((ref provider, ref model_id)) = desired_model {
                let state_matches = state.model.as_ref().is_some_and(|m| {
                    m.provider.eq_ignore_ascii_case(provider)
                        && m.id.eq_ignore_ascii_case(model_id)
                });
                if !state_matches {
                    if let Err(err) = client.set_model(provider, model_id) {
                        let _ = client.shutdown(Duration::from_secs(2));
                        return Err(err);
                    }
                    empty_config_restored = true;
                }
            }
            if let Some(ref level_str) = desired_thinking {
                let state_matches = state
                    .thinking_level
                    .as_deref()
                    .is_some_and(|cur| cur.eq_ignore_ascii_case(level_str));
                if !state_matches {
                    if let Err(err) = client.set_thinking_level(level_str) {
                        let _ = client.shutdown(Duration::from_secs(2));
                        return Err(err);
                    }
                    empty_config_restored = true;
                }
            }

            let restored_model_ref = desired_model.as_ref().map(|(p, id)| {
                if p.trim().is_empty() || id.contains('/') {
                    id.clone()
                } else {
                    format!("{}/{}", p.trim(), id.trim())
                }
            });
            let restored_thinking = desired_thinking
                .as_deref()
                .and_then(thinking_level_from_pi);
            let db_model = saved_meta.as_ref().and_then(|m| m.model_id.as_deref());
            let db_thinking = saved_meta.as_ref().and_then(|m| m.thinking_level);
            if (restored_model_ref.is_some() && restored_model_ref.as_deref() != db_model)
                || (restored_thinking.is_some() && restored_thinking != db_thinking)
            {
                let final_model = restored_model_ref.or_else(|| db_model.map(str::to_string));
                let final_thinking = restored_thinking.or(db_thinking);
                if self
                    .db
                    .update_thread_config(local_tid, final_model.as_deref(), final_thinking, now)
                    .unwrap_or(false)
                {
                    self.emit(CoreEvent::ThreadConfigUpdated {
                        thread_id: local_tid.to_string(),
                        model_id: final_model,
                        thinking_level: final_thinking,
                    });
                }
            }
        }

        let resume_latency_ms = if is_cold_resume {
            Some(
                resume_started_at
                    .map(|started| started.elapsed().as_millis() as u64)
                    .unwrap_or(0),
            )
        } else {
            None
        };

        let _ = self.db.update_thread_native_session_with_file(
            local_tid,
            native_sid.as_deref(),
            native_file.as_deref(),
            now,
        );
        let _ = self.db.append_journal_event(
            Some(local_tid),
            "pi.session.bound",
            &serde_json::json!({
                "native_session_id": native_sid,
                "native_session_file": native_file,
                "cold_resumed": is_cold_resume,
                "empty_config_restored": empty_config_restored,
            })
            .to_string(),
            now,
        );
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: local_tid.to_string(),
            native_session_id: native_sid.clone(),
        });
        self.emit(CoreEvent::NativeSessionFileUpdated {
            thread_id: local_tid.to_string(),
            native_session_file: native_file,
        });

        self.pi_clients.insert(local_tid.to_string(), client);
        self.pi_lifecycles
            .entry(local_tid.to_string())
            .or_default()
            .mark_active();
        self.touch_pi_activity(local_tid);
        self.sample_and_emit_memory();

        if is_cold_resume
            && let (Some(resumed_sid), Some(latency_ms)) = (&native_sid, resume_latency_ms)
        {
            self.last_pi_resume_latency_ms = Some(latency_ms);
            self.last_pi_resumed_session_id = Some(resumed_sid.clone());
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "pi.session.resumed",
                &serde_json::json!({
                    "native_session_id": resumed_sid,
                    "resume_latency_ms": latency_ms,
                    "empty_config_restored": empty_config_restored,
                })
                .to_string(),
                now,
            );
            let msg = if empty_config_restored {
                format!("已冷续 Pi 空会话并还原配置（耗时 {latency_ms} ms）")
            } else {
                format!("已恢复 Pi 原会话（冷续耗时 {latency_ms} ms）")
            };
            self.emit_pi_reclaim_report(Some(local_tid), ReclaimPhase::Idle, Vec::new(), msg, false);
        } else {
            self.emit_pi_reclaim_report(
                Some(local_tid),
                ReclaimPhase::Idle,
                Vec::new(),
                "Pi 会话进程已启动（空闲达阈值将按门禁自动回收）".to_string(),
                false,
            );
        }

        Ok(PiEnsureOutcome {
            cold_resumed: is_cold_resume,
            resumed_session_id: if is_cold_resume { native_sid } else { None },
            resume_latency_ms,
            empty_config_restored,
        })
    }

    fn handle_prepare_pi_session(&mut self, thread_id: String, now: i64) {
        let Some(thread) = self
            .db
            .get_thread_metadata(&thread_id, now)
            .ok()
            .flatten()
        else {
            self.emit(CoreEvent::Error {
                operation: "PreparePiSession".into(),
                message: format!("thread '{thread_id}' not found"),
            });
            return;
        };
        if thread.harness != HarnessKind::Pi || self.pi_factory.is_none() {
            return;
        }
        let started_at = Instant::now();
        match self.ensure_pi_client_for_thread(
            &thread.id,
            &thread.workspace_id,
            now,
            Some(started_at),
        ) {
            Ok(outcome) => {
                // On initial creation of an empty Pi session (not a cold resume), persist any
                // thread-level model & thinking overrides into the native JSONL v3 file right away.
                if !outcome.cold_resumed
                    && let Some(client) = self.pi_clients.get(&thread.id)
                {
                    let mut config_err: Option<HarnessError> = None;
                    if let Some(ref model_ref) = thread.model_id
                        && let Some((provider, id)) =
                            split_pi_model_ref(model_ref, &self.pi_catalog)
                        && let Err(err) = client.set_model(&provider, &id)
                    {
                        config_err = Some(err);
                    }
                    if config_err.is_none()
                        && let Some(level) = thread.thinking_level
                        && let Err(err) = client.set_thinking_level(pi_thinking_level_str(level))
                    {
                        config_err = Some(err);
                    }
                    if let Some(err) = config_err {
                        self.emit(CoreEvent::Error {
                            operation: "PreparePiSession".into(),
                            message: err.message,
                        });
                    } else {
                        self.touch_pi_activity(&thread.id);
                    }
                }
            }
            Err(err) => {
                self.persist_and_emit_notice(
                    &thread.id,
                    "pi-prepare-err",
                    format!("Pi 会话冷续/准备失败：{}", err.message),
                    now,
                );
                self.emit(CoreEvent::Error {
                    operation: "PreparePiSession".into(),
                    message: err.message,
                });
            }
        }
    }

    fn dispatch_pi_prompt(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        submitted_at: Instant,
    ) {
        if self.pi_factory.is_none() {
            return;
        }
        let now = unix_epoch_ms();

        // If Pi already has an active turn on this thread, inject via `steer`.
        if self.active_pi_turns.contains_key(&thread.id)
            && let Some(client) = self.pi_clients.get(&thread.id)
        {
            match client.steer(content) {
                Ok(res) => {
                    self.touch_pi_activity(&thread.id);
                    let _ = self.db.append_journal_event(
                        Some(&thread.id),
                        "pi.turn.steered",
                        &serde_json::json!({ "disposition": res.disposition }).to_string(),
                        now,
                    );
                    self.update_pi_running_action_summary(
                        &thread.id,
                        "已向 Pi 运行中回合注入引导消息…".to_string(),
                        now,
                    );
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "PiSteer".into(),
                        message: err.message,
                    });
                }
            }
            return;
        }

        let explicit_model = model_id.clone();
        let explicit_thinking = thinking_level;

        let setup_res: Result<(), (HarnessError, bool)> = (|| {
            let ensured = self
                .ensure_pi_client_for_thread(&thread.id, &thread.workspace_id, now, Some(submitted_at))
                .map_err(|err| (err, false))?;
            let refreshed_meta = self
                .db
                .get_thread_metadata(&thread.id, now)
                .ok()
                .flatten();
            let effective_model = explicit_model
                .clone()
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.model_id.clone()))
                .or_else(|| thread.model_id.clone());
            let effective_thinking = explicit_thinking
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.thinking_level))
                .or(thread.thinking_level);

            let client = self
                .pi_clients
                .get(&thread.id)
                .ok_or_else(|| (HarnessError::new("Pi 会话进程未就绪"), false))?;
            // Skip redundant `set_model`/`set_thinking_level` when empty-session cold resume just
            // restored the exact saved config and the caller did not supply an explicit override.
            let should_apply_model = !ensured.empty_config_restored || explicit_model.is_some();
            let should_apply_thinking =
                !ensured.empty_config_restored || explicit_thinking.is_some();

            if should_apply_model
                && let Some(ref model_ref) = effective_model
                && let Some((provider, id)) = split_pi_model_ref(model_ref, &self.pi_catalog)
            {
                let _ = client.set_model(&provider, &id).map_err(|err| (err, false))?;
            }
            if should_apply_thinking && let Some(level) = effective_thinking {
                client
                    .set_thinking_level(pi_thinking_level_str(level))
                    .map_err(|err| (err, false))?;
            }
            let _ = (ensured.resumed_session_id, ensured.resume_latency_ms);
            if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id) {
                wake.dispatch_attempted = true;
            }
            client.prompt(content).map_err(|err| (err, true))?;
            Ok(())
        })();

        match setup_res {
            Ok(()) => {
                self.touch_pi_activity(&thread.id);
                let turn_token = self.next_pi_turn_token();
                let metrics = TurnMetrics {
                    elapsed_secs: Some(0),
                    context_used_tokens: thread.turn_metrics.context_used_tokens,
                    context_window_tokens: thread.turn_metrics.context_window_tokens,
                };
                let initial_summary = "Pi 正在思考与执行…".to_string();
                self.active_pi_turns.insert(
                    thread.id.clone(),
                    ActivePiTurn {
                        turn_token,
                        agent_started: false,
                        started_at: Instant::now(),
                        last_elapsed_secs: 0,
                        last_action_summary: initial_summary.clone(),
                        turn_metrics: metrics.clone(),
                        active_message_id: None,
                        in_flight_text: HashMap::new(),
                        in_flight_thinking: HashMap::new(),
                        in_flight_tools: HashMap::new(),
                        confirmed_file_changes: Vec::new(),
                        had_error: false,
                    },
                );
                let running = ThreadRunState::Running {
                    action_summary: initial_summary,
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&thread.id, &running, &metrics, now);
                let pi_acceptance = self
                    .db
                    .get_thread_metadata(&thread.id, now)
                    .ok()
                    .flatten()
                    .and_then(|meta| {
                        let sid = meta.native_session_id.filter(|s| !s.trim().is_empty())?;
                        let sfile = self
                            .db
                            .get_thread_native_session_file(&thread.id)
                            .ok()
                            .flatten()
                            .filter(|s| !s.trim().is_empty())?;
                        Some(NativeAcceptanceEvidence::Pi {
                            session_id: sid,
                            session_file: sfile,
                            rpc_command_id: None,
                        })
                    });
                if let Some(acceptance) = pi_acceptance {
                    self.complete_in_flight_watch_wake_delivered(&thread.id, &acceptance, now);
                    self.record_delegation_accepted_for_child(&thread.id, acceptance, now);
                } else if self.in_flight_watch_wakes.contains_key(&thread.id) {
                    self.fail_in_flight_watch_wake_undeliverable(
                        &thread.id,
                        "Pi RPC 已返回成功但缺少完整 session_id/session_file 原生受理证据，已标为 Undeliverable（未自动重发）",
                        now,
                    );
                }
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: running,
                    turn_metrics: metrics,
                });
            }
            Err((err, attempted)) => {
                let idle = ThreadRunState::Idle;
                let _ = self.db.update_thread_state_and_metrics(
                    &thread.id,
                    &idle,
                    &thread.turn_metrics,
                    now,
                );
                if attempted && is_unknown_acceptance_transport_error(&err) {
                    self.fail_in_flight_watch_wake_undeliverable(&thread.id, &err.message, now);
                } else {
                    self.revert_in_flight_watch_wake_to_pending(&thread.id, &err.message, now);
                }
                self.record_delegation_terminal_for_child(
                    &thread.id,
                    DelegationPhase::Failed,
                    Some(&err.message),
                    now,
                );
                self.on_target_thread_terminal(
                    &thread.id,
                    WatchTerminalOutcome::Failed,
                    Some(&err.message),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: idle,
                    turn_metrics: thread.turn_metrics.clone(),
                });
                self.persist_and_emit_notice(
                    &thread.id,
                    "pi-err",
                    format!("Pi 启动/派发失败：{}", err.message),
                    now,
                );
                self.emit(CoreEvent::Error {
                    operation: "PiSubmitPrompt".into(),
                    message: err.message,
                });
            }
        }
    }

    fn update_pi_running_action_summary(&mut self, local_tid: &str, summary: String, now: i64) {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return;
        }
        if self
            .pending_pi_interactions
            .values()
            .any(|p| p.local_thread_id == local_tid)
        {
            return;
        }
        let metrics = if let Some(turn) = self.active_pi_turns.get_mut(local_tid) {
            if turn.last_action_summary == trimmed {
                return;
            }
            turn.last_action_summary = trimmed.to_string();
            turn.turn_metrics.clone()
        } else {
            self.db
                .get_thread_metadata(local_tid, now)
                .ok()
                .flatten()
                .map(|m| m.turn_metrics)
                .unwrap_or_else(TurnMetrics::empty)
        };
        let state = ThreadRunState::Running {
            action_summary: trimmed.to_string(),
        };
        let _ = self
            .db
            .update_thread_state_and_metrics(local_tid, &state, &metrics, now);
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: local_tid.to_string(),
            state,
            turn_metrics: metrics,
        });
    }

    fn handle_pi_disconnect(
        &mut self,
        local_tid: String,
        reason: String,
        recent_stderr: Vec<String>,
        now: i64,
    ) {
        self.session_credentials
            .revoke_for_thread(&local_tid, Some(HarnessKind::Pi));
        if let Some(mut client) = self.pi_clients.remove(&local_tid) {
            client.clear_pending_extension_ui();
            let _ = client.shutdown(Duration::from_secs(2));
        }
        if let Some(lifecycle) = self.pi_lifecycles.get_mut(&local_tid) {
            lifecycle.mark_stopped();
        }
        self.pi_last_activity_at.remove(&local_tid);
        self.pi_auto_reclaim_blocked_kinds.remove(&local_tid);
        self.pi_compacting_threads.remove(&local_tid);
        self.pi_aborted_turn_tokens.remove(&local_tid);
        let turn_opt = self.active_pi_turns.remove(&local_tid);
        let had_active_pi_turn = turn_opt.is_some();
        if let Some(in_flight) = self.in_flight_watch_wakes.remove(&local_tid) {
            if in_flight.dispatch_attempted {
                let _ = mark_watches_undeliverable(
                    &mut self.db,
                    &in_flight.watch_ids,
                    &format!("Pi 唤醒派发途中连接断开，受理未知：{reason}"),
                    now,
                );
            } else {
                let _ = revert_delivering_watches_to_pending(
                    &mut self.db,
                    &in_flight.watch_ids,
                    Some(&reason),
                    now,
                );
            }
        }
        self.pending_pi_interactions
            .retain(|_, p| p.local_thread_id != local_tid);

        let settled_ids =
            self.settle_thread_pending_interactions(&local_tid, "已随 Pi 进程断开结清", now);
        self.settle_running_tools_for_thread(&local_tid, now);

        let metrics = turn_opt
            .map(|t| t.turn_metrics)
            .or_else(|| {
                self.db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .map(|t| t.turn_metrics)
            })
            .unwrap_or_else(TurnMetrics::empty);
        let _ = self.db.update_thread_state_and_metrics(
            &local_tid,
            &ThreadRunState::Idle,
            &metrics,
            now,
        );
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: local_tid.clone(),
            state: ThreadRunState::Idle,
            turn_metrics: metrics,
        });

        let suffix = if recent_stderr.is_empty() {
            String::new()
        } else {
            format!("（{}）", recent_stderr.join(" ; "))
        };
        let settled_note = if settled_ids.is_empty() {
            String::new()
        } else {
            format!("，已自动结清 {} 项挂起交互", settled_ids.len())
        };
        let _ = self.db.append_journal_event(
            Some(&local_tid),
            "pi.transport.closed",
            &serde_json::json!({
                "reason": reason,
                "settled_interactions": settled_ids.len(),
            })
            .to_string(),
            now,
        );
        self.persist_and_emit_notice(
            &local_tid,
            "pi-disconnected",
            format!("Pi RPC 进程已退出：{reason}{suffix}{settled_note}"),
            now,
        );
        if had_active_pi_turn {
            self.record_delegation_terminal_for_child(
                &local_tid,
                DelegationPhase::Failed,
                Some(&reason),
                now,
            );
            self.on_target_thread_terminal(
                &local_tid,
                WatchTerminalOutcome::Failed,
                Some(&reason),
                now,
            );
        }
        self.sample_and_emit_memory();
        self.emit_pi_reclaim_report(
            Some(&local_tid),
            ReclaimPhase::Idle,
            Vec::new(),
            "Pi 会话进程已退出".to_string(),
            false,
        );
    }

    fn handle_pi_event(&mut self, local_tid: String, event: PiEvent) {
        let now = unix_epoch_ms();
        match event {
            PiEvent::AgentStart => {
                self.touch_pi_activity(&local_tid);
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    if !turn.agent_started {
                        turn.agent_started = true;
                        // Drop any aborted-before-start tokens that will never emit `AgentEnd`,
                        // while preserving tokens whose `AgentStart` had already fired so their
                        // late `AgentEnd` still gets absorbed cleanly (`R-012`).
                        if let Some(queue) = self.pi_aborted_turn_tokens.get_mut(&local_tid) {
                            queue.retain(|&(_, had_started)| had_started);
                            if queue.is_empty() {
                                self.pi_aborted_turn_tokens.remove(&local_tid);
                            }
                        }
                    }
                } else if self
                    .pi_aborted_turn_tokens
                    .get(&local_tid)
                    .is_some_and(|q| !q.is_empty())
                {
                    // Stale `AgentStart` for a turn that was already stopped before starting;
                    // mark it started so its paired `AgentEnd` will be consumed when it arrives.
                    if let Some(queue) = self.pi_aborted_turn_tokens.get_mut(&local_tid)
                        && let Some((_, had_started)) = queue.iter_mut().find(|(_, s)| !*s)
                    {
                        *had_started = true;
                    }
                    return;
                } else {
                    let turn_token = self.next_pi_turn_token();
                    let metrics = self
                        .db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .map(|m| m.turn_metrics)
                        .unwrap_or_else(TurnMetrics::empty);
                    self.active_pi_turns.insert(
                        local_tid.clone(),
                        ActivePiTurn {
                            turn_token,
                            agent_started: true,
                            started_at: Instant::now(),
                            last_elapsed_secs: 0,
                            last_action_summary: "Pi 正在执行回合…".to_string(),
                            turn_metrics: TurnMetrics {
                                elapsed_secs: Some(0),
                                ..metrics
                            },
                            active_message_id: None,
                            in_flight_text: HashMap::new(),
                            in_flight_thinking: HashMap::new(),
                            in_flight_tools: HashMap::new(),
                            confirmed_file_changes: Vec::new(),
                            had_error: false,
                        },
                    );
                }
                self.update_pi_running_action_summary(
                    &local_tid,
                    "Pi 正在执行回合…".to_string(),
                    now,
                );
            }
            PiEvent::MessageStart { message_id } => {
                if self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                self.touch_pi_activity(&local_tid);
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    turn.active_message_id = Some(message_id);
                }
            }
            PiEvent::TextDelta { message_id, delta } => {
                if delta.is_empty() || self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                self.touch_pi_activity(&local_tid);
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    turn.active_message_id = Some(message_id.clone());
                    turn.in_flight_text
                        .entry(message_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::StreamTextDelta {
                    thread_id: local_tid,
                    item_id: message_id,
                    delta,
                });
            }
            PiEvent::TextEnd {
                message_id,
                content,
            } => {
                if self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                if let Some(text) = content.filter(|s| !s.is_empty())
                    && let Some(turn) = self.active_pi_turns.get_mut(&local_tid)
                {
                    turn.in_flight_text.insert(message_id, text);
                }
            }
            PiEvent::ThinkingDelta { message_id, delta } => {
                if delta.is_empty() || self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                self.touch_pi_activity(&local_tid);
                let reasoning_id = format!("{message_id}-thinking");
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    turn.in_flight_thinking
                        .entry(reasoning_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::ReasoningDelta {
                    thread_id: local_tid,
                    item_id: reasoning_id,
                    delta,
                    is_summary: false,
                });
            }
            PiEvent::ThinkingEnd {
                message_id,
                content,
            } => {
                if self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                let reasoning_id = format!("{message_id}-thinking");
                let text = content
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        self.active_pi_turns
                            .get_mut(&local_tid)
                            .and_then(|t| t.in_flight_thinking.remove(&reasoning_id))
                    })
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    let rec = ToolCallRecord {
                        id: reasoning_id,
                        category: ToolCategory::Agent,
                        tool_name: "reasoning".to_string(),
                        summary: "Pi 思考过程".to_string(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(text.lines().count()),
                        duration_ms: None,
                        payload: ToolPayload::Text { detail: text },
                        expanded: false,
                    };
                    let item = TranscriptItem::tool_call(rec);
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &item, now)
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
            }
            PiEvent::MessageEnd {
                message_id,
                stop_reason,
                error_message,
                text,
                thinking,
            } => {
                if self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                self.touch_pi_activity(&local_tid);
                let reasoning_id = format!("{message_id}-thinking");
                let final_thinking = thinking
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        self.active_pi_turns
                            .get_mut(&local_tid)
                            .and_then(|t| t.in_flight_thinking.remove(&reasoning_id))
                    });
                if let Some(think_text) = final_thinking {
                    let rec = ToolCallRecord {
                        id: reasoning_id,
                        category: ToolCategory::Agent,
                        tool_name: "reasoning".to_string(),
                        summary: "Pi 思考过程".to_string(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(think_text.lines().count()),
                        duration_ms: None,
                        payload: ToolPayload::Text { detail: think_text },
                        expanded: false,
                    };
                    let item = TranscriptItem::tool_call(rec);
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &item, now)
                    {
                        if let Some(meta) = blob_meta {
                            self.emit(CoreEvent::PayloadBlobStored { meta });
                        }
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid.clone(),
                            item: seq_item,
                        });
                    }
                }

                let streamed = self
                    .active_pi_turns
                    .get_mut(&local_tid)
                    .and_then(|t| t.in_flight_text.remove(&message_id));
                let final_text = text
                    .filter(|s| !s.is_empty())
                    .or(streamed)
                    .unwrap_or_default();
                if !final_text.is_empty() {
                    let item =
                        TranscriptItem::assistant(message_id, final_text, "刚刚", false);
                    if let Ok((seq_item, _)) =
                        self.db.upsert_transcript_item(&local_tid, &item, now)
                    {
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid.clone(),
                            item: seq_item,
                        });
                    }
                }

                if stop_reason.as_deref() == Some("error") || error_message.is_some() {
                    if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                        turn.had_error = true;
                    }
                    let msg = error_message.unwrap_or_else(|| "Pi 消息以错误终止".to_string());
                    self.persist_and_emit_notice(
                        &local_tid,
                        "pi-msg-err",
                        format!("Pi 执行异常：{msg}"),
                        now,
                    );
                }
            }
            PiEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    turn.in_flight_tools.insert(
                        tool_call_id.clone(),
                        ActivePiToolState {
                            tool_name: tool_name.clone(),
                            args: args.clone(),
                            output: String::new(),
                            started_at: Instant::now(),
                        },
                    );
                }
                let rec = build_pi_tool_call_record(
                    &tool_call_id,
                    &tool_name,
                    &args,
                    ToolStatus::Running,
                    "",
                    Vec::new(),
                    None,
                );
                let action_summary = format!("Pi 执行工具：{}", rec.summary);
                let item = TranscriptItem::tool_call(rec);
                if let Ok((seq_item, _)) = self.db.upsert_transcript_item(&local_tid, &item, now) {
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                self.update_pi_running_action_summary(&local_tid, action_summary, now);
            }
            PiEvent::ToolExecutionUpdate {
                tool_call_id,
                output,
                ..
            } => {
                if output.is_empty() {
                    return;
                }
                let delta = if let Some(turn) = self.active_pi_turns.get_mut(&local_tid)
                    && let Some(tool) = turn.in_flight_tools.get_mut(&tool_call_id)
                {
                    if output.starts_with(&tool.output) {
                        let d = output[tool.output.len()..].to_string();
                        tool.output = output;
                        d
                    } else {
                        tool.output.push_str(&output);
                        output
                    }
                } else {
                    output
                };
                if !delta.is_empty() {
                    self.emit(CoreEvent::ToolOutputDelta {
                        thread_id: local_tid,
                        item_id: tool_call_id,
                        delta,
                    });
                }
            }
            PiEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result_text,
                diff_files,
                is_error,
            } => {
                let prev_state = self
                    .active_pi_turns
                    .get_mut(&local_tid)
                    .and_then(|t| t.in_flight_tools.remove(&tool_call_id));
                let (effective_name, args, fallback_out, duration_ms) = match prev_state {
                    Some(st) => (
                        if tool_name.is_empty() {
                            st.tool_name
                        } else {
                            tool_name
                        },
                        st.args,
                        st.output,
                        Some(st.started_at.elapsed().as_millis() as u64),
                    ),
                    None => (tool_name, serde_json::Value::Null, String::new(), None),
                };
                let final_output = if result_text.is_empty() {
                    fallback_out
                } else {
                    result_text
                };
                let status = if is_error {
                    ToolStatus::Failed
                } else {
                    ToolStatus::Succeeded
                };
                let confirmed_diffs: Vec<UnifiedDiffFile> = if !is_error {
                    diff_files
                        .iter()
                        .filter(|f| f.confirmed && !f.path.trim().is_empty())
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                let rec = build_pi_tool_call_record(
                    &tool_call_id,
                    &effective_name,
                    &args,
                    status,
                    &final_output,
                    diff_files,
                    duration_ms,
                );
                let item = TranscriptItem::tool_call(rec);
                if let Ok((seq_item, blob_meta)) =
                    self.db.upsert_transcript_item(&local_tid, &item, now)
                {
                    if let Some(meta) = blob_meta {
                        self.emit(CoreEvent::PayloadBlobStored { meta });
                    }
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }

                if !confirmed_diffs.is_empty() {
                    let merged = if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                        turn.confirmed_file_changes =
                            merge_confirmed_diff_files(&turn.confirmed_file_changes, &confirmed_diffs);
                        turn.confirmed_file_changes.clone()
                    } else {
                        let existing = self
                            .db
                            .load_thread_turn_changes(&local_tid)
                            .unwrap_or_default();
                        merge_confirmed_diff_files(&existing, &confirmed_diffs)
                    };
                    let _ = self.db.update_thread_turn_changes(
                        &local_tid,
                        &merged,
                        Some(true),
                        now,
                    );
                    self.emit(CoreEvent::TurnChangesUpdated {
                        thread_id: local_tid,
                        changes: merged,
                    });
                }
            }
            PiEvent::CompactionStarted { reason } => {
                self.pi_compacting_threads.insert(local_tid.clone());
                self.touch_pi_activity(&local_tid);
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "pi.compaction.started",
                    &serde_json::json!({ "reason": reason }).to_string(),
                    now,
                );
                self.update_pi_running_action_summary(
                    &local_tid,
                    "Pi 正在压缩上下文…".to_string(),
                    now,
                );
            }
            PiEvent::CompactionCompleted {
                outcome,
                summary,
                error_message,
            } => {
                self.pi_compacting_threads.remove(&local_tid);
                self.touch_pi_activity(&local_tid);
                let text = match outcome {
                    PiCompactionOutcome::Completed => summary
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| format!("Pi 上下文压缩完成：{s}"))
                        .unwrap_or_else(|| "Pi 上下文压缩已完成。".to_string()),
                    PiCompactionOutcome::Aborted => "Pi 上下文压缩已中止。".to_string(),
                    PiCompactionOutcome::Failed => {
                        let err = error_message.unwrap_or_else(|| "未知错误".to_string());
                        format!("Pi 上下文压缩失败：{err}")
                    }
                };
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "pi.compaction.completed",
                    &serde_json::json!({ "text": text }).to_string(),
                    now,
                );
                self.persist_and_emit_notice(&local_tid, "pi-compaction", text, now);
            }
            PiEvent::ExtensionUiRequest(req) => {
                self.touch_pi_activity(&local_tid);
                let interaction_id = self.next_notice_id("pi-ui");
                let (card, pending_ref) =
                    req.to_interaction_card_with_id(interaction_id.clone());
                let item = TranscriptItem::interaction(format!("int-{interaction_id}"), card);
                match self
                    .db
                    .record_pending_interaction(&local_tid, &item, pending_ref, now)
                {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_pi_interactions.insert(
                            interaction_id,
                            PendingPiInteraction {
                                local_thread_id: local_tid,
                                request: req,
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(client) = self.pi_clients.get(&local_tid) {
                            let _ = client.respond_extension_ui(req.build_cancel_response());
                        }
                    }
                    Err(err) => {
                        if let Some(client) = self.pi_clients.get(&local_tid) {
                            let _ = client.respond_extension_ui(req.build_cancel_response());
                        }
                        self.emit(CoreEvent::Error {
                            operation: "PiExtensionUiRequest".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            PiEvent::ExtensionUiNotify { message, .. } => {
                self.persist_and_emit_notice(&local_tid, "pi-notify", message, now);
            }
            PiEvent::Error { message } => {
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    turn.had_error = true;
                }
                self.persist_and_emit_notice(
                    &local_tid,
                    "pi-runtime-err",
                    format!("Pi 错误：{message}"),
                    now,
                );
                self.emit(CoreEvent::Error {
                    operation: "PiRuntime".into(),
                    message,
                });
            }
            PiEvent::AgentEnd {
                stop_reason,
                error_message,
                authoritative_text,
                authoritative_thinking,
            } => {
                // R-012: ignore stale `AgentEnd` belonging to a previously stopped turn so it
                // never deletes or clobbers a newly started `ActivePiTurn`.
                if self.consume_stale_pi_agent_end(&local_tid) {
                    self.touch_pi_activity(&local_tid);
                    return;
                }
                self.pi_compacting_threads.remove(&local_tid);
                self.touch_pi_activity(&local_tid);
                let turn_opt = self.active_pi_turns.remove(&local_tid);
                let mut had_error = false;
                let mut metrics = self
                    .db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .map(|m| m.turn_metrics)
                    .unwrap_or_else(TurnMetrics::empty);

                if let Some(turn) = turn_opt {
                    had_error = turn.had_error;
                    metrics = turn.turn_metrics;
                    metrics.elapsed_secs = Some(turn.started_at.elapsed().as_secs());

                    for (think_id, think_text) in turn.in_flight_thinking {
                        if !think_text.trim().is_empty() {
                            let rec = ToolCallRecord {
                                id: think_id,
                                category: ToolCategory::Agent,
                                tool_name: "reasoning".to_string(),
                                summary: "Pi 思考过程".to_string(),
                                status: ToolStatus::Succeeded,
                                line_count: Some(think_text.lines().count()),
                                duration_ms: None,
                                payload: ToolPayload::Text { detail: think_text },
                                expanded: false,
                            };
                            let item = TranscriptItem::tool_call(rec);
                            if let Ok((seq_item, _)) =
                                self.db.upsert_transcript_item(&local_tid, &item, now)
                            {
                                self.emit(CoreEvent::TranscriptItemUpserted {
                                    thread_id: local_tid.clone(),
                                    item: seq_item,
                                });
                            }
                        }
                    }

                    let mut flushed_any_text = false;
                    for (msg_id, text) in turn.in_flight_text {
                        if !text.is_empty() {
                            flushed_any_text = true;
                            let item =
                                TranscriptItem::assistant(msg_id, text, "刚刚", false);
                            if let Ok((seq_item, _)) =
                                self.db.upsert_transcript_item(&local_tid, &item, now)
                            {
                                self.emit(CoreEvent::TranscriptItemUpserted {
                                    thread_id: local_tid.clone(),
                                    item: seq_item,
                                });
                            }
                        }
                    }
                    if !flushed_any_text
                        && let Some(auth_text) = authoritative_text.filter(|s| !s.is_empty())
                        && let Some(msg_id) = turn.active_message_id
                    {
                        let item = TranscriptItem::assistant(msg_id, auth_text, "刚刚", false);
                        if let Ok((seq_item, _)) =
                            self.db.upsert_transcript_item(&local_tid, &item, now)
                        {
                            self.emit(CoreEvent::TranscriptItemUpserted {
                                thread_id: local_tid.clone(),
                                item: seq_item,
                            });
                        }
                    }
                    let _ = authoritative_thinking;
                }

                // Refresh truthful context usage and sessionFile binding if Pi is still alive.
                if let Some(client) = self.pi_clients.get(&local_tid)
                    && let Ok(state) = client.get_state()
                {
                    if let Some(usage) = state.context_usage {
                        if usage.tokens.is_some() {
                            metrics.context_used_tokens = usage.tokens;
                        }
                        if usage.context_window.is_some() {
                            metrics.context_window_tokens = usage.context_window;
                        }
                    }
                    if let Some(sf) = state.session_file.filter(|s| !s.trim().is_empty()) {
                        let sid = (!state.session_id.trim().is_empty())
                            .then(|| state.session_id.clone());
                        let _ = self.db.update_thread_native_session_with_file(
                            &local_tid,
                            sid.as_deref(),
                            Some(&sf),
                            now,
                        );
                        self.emit(CoreEvent::NativeSessionFileUpdated {
                            thread_id: local_tid.clone(),
                            native_session_file: Some(sf),
                        });
                    }
                }

                self.settle_running_tools_for_thread(&local_tid, now);

                let pi_err_notice = error_message.filter(|s| !s.trim().is_empty());
                if let Some(ref err_msg) = pi_err_notice {
                    had_error = true;
                    self.persist_and_emit_notice(
                        &local_tid,
                        "pi-turn-err",
                        format!("Pi 回合失败：{err_msg}"),
                        now,
                    );
                }

                let has_pending = self
                    .db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .is_some_and(|m| m.has_pending_interactions());
                let final_state = if has_pending {
                    ThreadRunState::NeedsAttention
                } else if had_error
                    || matches!(stop_reason.as_deref(), Some("aborted") | Some("error"))
                {
                    ThreadRunState::Idle
                } else {
                    ThreadRunState::Completed
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&local_tid, &final_state, &metrics, now);
                if !has_pending {
                    let (del_phase, watch_outcome, del_err) = if had_error
                        || matches!(stop_reason.as_deref(), Some("error"))
                    {
                        (
                            DelegationPhase::Failed,
                            WatchTerminalOutcome::Failed,
                            pi_err_notice.as_deref().or(Some("Pi 回合执行失败")),
                        )
                    } else if matches!(stop_reason.as_deref(), Some("aborted")) {
                        (
                            DelegationPhase::Cancelled,
                            WatchTerminalOutcome::Cancelled,
                            Some("Pi 回合已取消"),
                        )
                    } else {
                        (DelegationPhase::Succeeded, WatchTerminalOutcome::Succeeded, None)
                    };
                    self.record_delegation_terminal_for_child(&local_tid, del_phase, del_err, now);
                    self.on_target_thread_terminal(&local_tid, watch_outcome, del_err, now);
                }
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: local_tid.clone(),
                    state: final_state,
                    turn_metrics: metrics,
                });
                if !has_pending {
                    self.drain_pending_watches_for_parent(&local_tid, now);
                }
            }
            PiEvent::TransportClosed {
                reason,
                recent_stderr,
            } => {
                self.handle_pi_disconnect(local_tid, reason, recent_stderr, now);
            }
        }
    }

    fn collect_codex_reclaim_snapshots(&self, now: i64) -> Vec<SessionReclaimSnapshot> {
        let mut thread_ids: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut push_tid = |tid: &str| {
            if !tid.is_empty() && seen.insert(tid.to_string()) {
                thread_ids.push(tid.to_string());
            }
        };

        for tid in &self.codex_hosted_threads {
            push_tid(tid);
        }
        for tid in self.active_turns.keys() {
            push_tid(tid);
        }
        for tid in self.pending_turn_launches.pending_thread_ids() {
            push_tid(&tid);
        }
        for tid in &self.compacting_threads {
            push_tid(tid);
        }
        for tid in self.interrupting_turns.keys() {
            push_tid(tid);
        }
        for pending in self.pending_server_requests.values() {
            push_tid(&pending.local_thread_id);
        }
        for tid in self.active_background_tasks.keys() {
            push_tid(tid);
        }
        if let Ok(db_active) = self
            .db
            .list_active_or_pending_thread_ids_for_harness(HarnessKind::Codex)
        {
            for tid in db_active {
                push_tid(&tid);
            }
        }
        thread_ids.sort();

        let mut snapshots = Vec::with_capacity(thread_ids.len());
        let mut mapped_server_reqs = 0usize;

        for tid in thread_ids {
            let meta = self.db.get_thread_metadata(&tid, now).ok().flatten();
            let (title, native_session_id, db_running, pending_interactions) = match meta {
                Some(m) => (
                    m.title,
                    m.native_session_id,
                    m.state.is_running(),
                    m.pending_interactions.len(),
                ),
                None => (tid.clone(), None, false, 0),
            };
            let resume_credential_persisted = native_session_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty());
            let pending_srv = self
                .pending_server_requests
                .values()
                .filter(|p| p.local_thread_id == tid)
                .count();
            mapped_server_reqs = mapped_server_reqs.saturating_add(pending_srv);
            let bg_count = self
                .active_background_tasks
                .get(&tid)
                .map_or(0, HashSet::len);
            let queued_messages = self
                .codex_lifecycle
                .queued_prompt_count_matching(|p| p.thread.id == tid);

            snapshots.push(SessionReclaimSnapshot {
                thread_id: tid.clone(),
                thread_title: title,
                native_session_id,
                resume_credential_persisted,
                has_active_turn: self.active_turns.contains_key(&tid)
                    || self.pending_turn_launches.has_pending(&tid)
                    || db_running,
                is_compacting: self.compacting_threads.contains(&tid),
                is_interrupting: self.interrupting_turns.contains_key(&tid),
                pending_interactions,
                pending_server_requests: pending_srv,
                background_tasks: BackgroundTasksState::Known(bg_count),
                background_detail: None,
                queued_messages,
                pending_steers: 0,
            });
        }

        // Safety net: catch any unanswered server request registered on the transport that
        // was not yet mapped to a local thread ID.
        if let Some(ref client) = self.codex_client {
            let transport_pending = client.pending_server_request_count();
            if transport_pending > mapped_server_reqs {
                snapshots.push(SessionReclaimSnapshot {
                    thread_id: "codex-transport".to_string(),
                    thread_title: "Codex 共享进程".to_string(),
                    native_session_id: Some("transport".to_string()),
                    resume_credential_persisted: true,
                    has_active_turn: false,
                    is_compacting: false,
                    is_interrupting: false,
                    pending_interactions: 0,
                    pending_server_requests: transport_pending - mapped_server_reqs,
                    background_tasks: BackgroundTasksState::Known(0),
                    background_detail: None,
                    queued_messages: 0,
                    pending_steers: 0,
                });
            }
        }

        snapshots
    }

    fn collect_pi_reclaim_snapshot(&self, local_tid: &str, now: i64) -> SessionReclaimSnapshot {
        let meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
        let (title, native_session_id, db_running, db_pending_interactions) = match meta {
            Some(m) => (
                m.title,
                m.native_session_id,
                m.state.is_running(),
                m.pending_interactions.len(),
            ),
            None => (local_tid.to_string(), None, false, 0),
        };
        let session_file = self
            .db
            .get_thread_native_session_file(local_tid)
            .ok()
            .flatten();
        let resume_credential_persisted = native_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
            && session_file
                .as_deref()
                .is_some_and(|sf| PathBuf::from(sf).is_file());
        let pending_pi_local = self
            .pending_pi_interactions
            .values()
            .filter(|p| p.local_thread_id == local_tid)
            .count();
        let transport_pending = self
            .pi_clients
            .get(local_tid)
            .map_or(0, PiClient::pending_interaction_count);
        let queued_messages = self
            .pi_lifecycles
            .get(local_tid)
            .map_or(0, ProcessLifecycleQueue::queued_prompt_count);
        let is_interrupting = self
            .pi_aborted_turn_tokens
            .get(local_tid)
            .is_some_and(|q| !q.is_empty());

        SessionReclaimSnapshot {
            thread_id: local_tid.to_string(),
            thread_title: title,
            native_session_id,
            resume_credential_persisted,
            has_active_turn: self.active_pi_turns.contains_key(local_tid) || db_running,
            is_compacting: self.pi_compacting_threads.contains(local_tid),
            is_interrupting,
            pending_interactions: db_pending_interactions.max(pending_pi_local),
            pending_server_requests: transport_pending.max(pending_pi_local),
            background_tasks: BackgroundTasksState::Known(0),
            background_detail: None,
            queued_messages,
            pending_steers: 0,
        }
    }

    /// Evaluates the 5 reclaim gates for one Pi session and starts background Job Object
    /// teardown if allowed. Returns `Ok(true)` if teardown began, `Ok(false)` if already stopped/
    /// reclaiming, or `Err(blockers)` if blocked by safety gates.
    fn try_reclaim_pi_thread(
        &mut self,
        local_tid: &str,
        auto_triggered: bool,
        now: i64,
    ) -> Result<bool, Vec<crate::lifecycle::ReclaimBlocker>> {
        if self
            .pi_lifecycles
            .get(local_tid)
            .is_some_and(ProcessLifecycleQueue::is_reclaiming)
        {
            if !auto_triggered {
                self.emit_pi_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "Pi 空闲回收正在进行中，等待旧进程树归零…".to_string(),
                    false,
                );
            }
            return Ok(false);
        }

        if !self.pi_clients.contains_key(local_tid) {
            if let Some(lifecycle) = self.pi_lifecycles.get_mut(local_tid) {
                lifecycle.mark_stopped();
            }
            return Ok(false);
        }

        let snapshot = self.collect_pi_reclaim_snapshot(local_tid, now);
        match evaluate_shared_process_reclaim(&[snapshot]) {
            ReclaimDecision::Blocked(blockers) => {
                let summary = format_reclaim_blockers_summary(&blockers);
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "pi.reclaim.blocked",
                    &serde_json::json!({
                        "auto_triggered": auto_triggered,
                        "blocker_count": blockers.len(),
                        "summary": summary,
                    })
                    .to_string(),
                    now,
                );
                if auto_triggered {
                    let kinds: Vec<ReclaimBlockerKind> =
                        blockers.iter().map(|b| b.kind).collect();
                    self.pi_auto_reclaim_blocked_kinds
                        .insert(local_tid.to_string(), kinds);
                }
                self.emit_pi_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Blocked,
                    blockers.clone(),
                    if auto_triggered {
                        format!("自动空闲回收被{summary}")
                    } else {
                        summary
                    },
                    auto_triggered,
                );
                Err(blockers)
            }
            ReclaimDecision::Allowed => {
                let lifecycle = self.pi_lifecycles.entry(local_tid.to_string()).or_default();
                lifecycle.mark_active();
                if lifecycle.begin_reclaim() != ReclaimTransition::BeginReclaim {
                    return Ok(false);
                }
                let Some(mut client) = self.pi_clients.remove(local_tid) else {
                    if let Some(q) = self.pi_lifecycles.get_mut(local_tid) {
                        q.finish_reclaim();
                    }
                    return Ok(false);
                };
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
                let job = client.job();
                self.pi_last_activity_at.remove(local_tid);
                self.pi_auto_reclaim_blocked_kinds.remove(local_tid);
                self.pi_compacting_threads.remove(local_tid);
                self.pi_aborted_turn_tokens.remove(local_tid);

                self.emit_pi_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    if auto_triggered {
                        "空闲达阈值且门禁通过，正在自动停止 Pi 并核对 Job 子进程归零…".to_string()
                    } else {
                        "门禁通过，正在停止 Pi 会话并核对 Job 子进程归零…".to_string()
                    },
                    auto_triggered,
                );

                let (tx, rx) = flume::bounded(1);
                let tid_owned = local_tid.to_string();
                let worker = thread::Builder::new()
                    .name("pi-reclaim-teardown".to_string())
                    .spawn(move || {
                        let started = Instant::now();
                        let shutdown_res = client.shutdown(Duration::from_secs(3));
                        let alive_pids_res = job.as_ref().map(|j| j.alive_pids());
                        let (ok, remaining_pids, error) =
                            evaluate_reclaim_teardown_result(shutdown_res, alive_pids_res);
                        let _ = tx.send(PiReclaimTeardownOutcome {
                            thread_id: tid_owned,
                            ok,
                            remaining_pids,
                            error,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            auto_triggered,
                        });
                    })
                    .expect("failed to spawn pi-reclaim-teardown thread");
                self.pi_reclaim_done_rxs
                    .insert(local_tid.to_string(), rx);
                self.pi_reclaim_workers
                    .insert(local_tid.to_string(), worker);
                Ok(true)
            }
        }
    }

    fn handle_pi_reclaim_idle_process(&mut self, now: i64) {
        let mut active_tids: Vec<String> = self.pi_clients.keys().cloned().collect();
        active_tids.sort();
        let any_reclaiming = self
            .pi_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);

        if active_tids.is_empty() {
            if any_reclaiming {
                self.emit_pi_reclaim_report(
                    None,
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "Pi 空闲回收正在进行中，等待旧进程树归零…".to_string(),
                    false,
                );
            } else {
                self.sample_and_emit_memory();
                self.emit_pi_reclaim_report(
                    None,
                    ReclaimPhase::Idle,
                    Vec::new(),
                    "当前无活跃 Pi 进程，无需回收".to_string(),
                    false,
                );
            }
            return;
        }

        for tid in active_tids {
            let _ = self.try_reclaim_pi_thread(&tid, false, now);
        }
    }

    fn handle_pi_reclaim_completed(&mut self, outcome: PiReclaimTeardownOutcome, now: i64) {
        let tid = outcome.thread_id.clone();
        self.pi_reclaim_done_rxs.remove(&tid);
        if let Some(handle) = self.pi_reclaim_workers.remove(&tid) {
            let _ = handle.join();
        }
        let queued = self
            .pi_lifecycles
            .entry(tid.clone())
            .or_default()
            .finish_reclaim();
        self.sample_and_emit_memory();

        let _ = self.db.append_journal_event(
            Some(&tid),
            "pi.reclaim.completed",
            &serde_json::json!({
                "ok": outcome.ok,
                "remaining_pids": outcome.remaining_pids,
                "elapsed_ms": outcome.elapsed_ms,
                "queued_prompts": queued.len(),
                "auto_triggered": outcome.auto_triggered,
            })
            .to_string(),
            now,
        );

        let alive_now = self.current_pi_alive_child_count().unwrap_or(0);
        let any_reclaiming = self
            .pi_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);

        if outcome.ok {
            let msg = if queued.is_empty() {
                if outcome.auto_triggered {
                    format!(
                        "已自动回收 Pi 空闲进程，Job 存活子进程 0（耗时 {} ms）",
                        outcome.elapsed_ms
                    )
                } else {
                    format!(
                        "已回收 Pi 空闲进程，Job 存活子进程 0（耗时 {} ms）",
                        outcome.elapsed_ms
                    )
                }
            } else {
                format!(
                    "旧 Pi 进程已归零，正在冷续原会话并发送 {} 条暂存消息…",
                    queued.len()
                )
            };
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Pi,
                thread_id: Some(tid.clone()),
                phase: ReclaimPhase::Reclaimed,
                process_running: !self.pi_clients.is_empty() || any_reclaiming,
                alive_child_processes: alive_now,
                blockers: Vec::new(),
                message: msg,
                last_resume_latency_ms: self.last_pi_resume_latency_ms,
                last_resumed_session_id: self.last_pi_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: outcome.auto_triggered,
            }));

            for pending in queued {
                let fresh_thread = self
                    .db
                    .get_thread_metadata(&pending.thread.id, now)
                    .ok()
                    .flatten()
                    .unwrap_or(pending.thread);
                self.dispatch_pi_prompt(
                    &fresh_thread,
                    &pending.content,
                    pending.model_id,
                    pending.thinking_level,
                    pending.submitted_at,
                );
            }
            self.drain_pending_watches_for_parent(&tid, now);
        } else {
            let err_msg = outcome
                .error
                .unwrap_or_else(|| "回收 Pi 进程树失败".to_string());
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Pi,
                thread_id: Some(tid.clone()),
                phase: ReclaimPhase::Failed,
                process_running: !outcome.remaining_pids.is_empty()
                    || !self.pi_clients.is_empty()
                    || any_reclaiming,
                alive_child_processes: outcome.remaining_pids.len().max(alive_now),
                blockers: Vec::new(),
                message: err_msg.clone(),
                last_resume_latency_ms: self.last_pi_resume_latency_ms,
                last_resumed_session_id: self.last_pi_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: outcome.auto_triggered,
            }));
            self.emit(CoreEvent::Error {
                operation: "ReclaimIdleProcess".into(),
                message: err_msg.clone(),
            });
            for pending in queued {
                let idle = ThreadRunState::Idle;
                let _ = self.db.update_thread_state_and_metrics(
                    &pending.thread.id,
                    &idle,
                    &pending.thread.turn_metrics,
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: pending.thread.id.clone(),
                    state: idle,
                    turn_metrics: pending.thread.turn_metrics.clone(),
                });
                self.persist_and_emit_notice(
                    &pending.thread.id,
                    "pi-reclaim-err",
                    format!("旧 Pi 进程回收失败，暂存消息未发出：{err_msg}"),
                    now,
                );
            }
        }
    }

    fn check_pi_auto_idle_reclaim(&mut self, now: i64) {
        let Some(timeout) = self.pi_idle_reclaim_timeout else {
            return;
        };
        if self.pi_clients.is_empty() {
            return;
        }
        let mut candidates: Vec<String> = self
            .pi_clients
            .keys()
            .filter(|tid| {
                self.pi_last_activity_at
                    .get(*tid)
                    .is_some_and(|last| last.elapsed() >= timeout)
            })
            .cloned()
            .collect();
        candidates.sort();

        for tid in candidates {
            let snapshot = self.collect_pi_reclaim_snapshot(&tid, now);
            match evaluate_shared_process_reclaim(&[snapshot]) {
                ReclaimDecision::Allowed => {
                    let _ = self.try_reclaim_pi_thread(&tid, true, now);
                }
                ReclaimDecision::Blocked(blockers) => {
                    let kinds: Vec<ReclaimBlockerKind> =
                        blockers.iter().map(|b| b.kind).collect();
                    let already_notified = self
                        .pi_auto_reclaim_blocked_kinds
                        .get(&tid)
                        .is_some_and(|prev| prev == &kinds);
                    if !already_notified {
                        let _ = self.try_reclaim_pi_thread(&tid, true, now);
                    }
                }
            }
        }
    }

    fn collect_agy_reclaim_snapshot(
        &self,
        local_tid: &str,
        now: i64,
    ) -> (SessionReclaimSnapshot, AgyNativeStatus) {
        let meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
        let (title, native_session_id, db_pending_interactions) = match meta {
            Some(m) => (m.title, m.native_session_id, m.pending_interactions.len()),
            None => (local_tid.to_string(), None, 0),
        };
        let effective_sid = native_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.agy_session_ids.get(local_tid).cloned());
        let resume_credential_persisted = native_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());

        let pending_agy_local = self
            .pending_agy_interactions
            .values()
            .filter(|p| p.local_thread_id == local_tid)
            .count();
        let transport_pending = self
            .agy_clients
            .get(local_tid)
            .map_or(0, AgyClient::pending_server_request_count);
        let queued_messages = self
            .agy_lifecycles
            .get(local_tid)
            .map_or(0, ProcessLifecycleQueue::queued_prompt_count);
        let is_interrupting = self
            .agy_aborted_prompt_ids
            .get(local_tid)
            .is_some_and(|ids| !ids.is_empty());

        let detached_tasks = self
            .agy_background_trackers
            .get(local_tid)
            .map_or(0, AgyBackgroundTracker::active_task_count);
        let running_subagents = self
            .agy_background_trackers
            .get(local_tid)
            .map_or(0, AgyBackgroundTracker::running_subagent_count);
        let wake_observing = self
            .agy_wake_observers
            .get(local_tid)
            .is_some_and(AgyWakeObserver::is_observing);
        let native_status = effective_sid
            .as_deref()
            .map_or(AgyNativeStatus::Unknown, |sid| {
                self.agy_native_reader.read_conversation_status(sid)
            });
        let (background_tasks, background_detail) = evaluate_agy_background_gate(
            detached_tasks,
            running_subagents,
            wake_observing,
            native_status,
        );

        let snapshot = SessionReclaimSnapshot {
            thread_id: local_tid.to_string(),
            thread_title: title,
            native_session_id,
            resume_credential_persisted,
            has_active_turn: self.active_agy_turns.contains_key(local_tid),
            is_compacting: false,
            is_interrupting,
            pending_interactions: db_pending_interactions.max(pending_agy_local),
            pending_server_requests: transport_pending.max(pending_agy_local),
            background_tasks,
            background_detail,
            queued_messages,
            pending_steers: 0,
        };
        (snapshot, native_status)
    }

    fn try_reclaim_agy_thread(
        &mut self,
        local_tid: &str,
        auto_triggered: bool,
        now: i64,
    ) -> Result<bool, Vec<crate::lifecycle::ReclaimBlocker>> {
        if self
            .agy_lifecycles
            .get(local_tid)
            .is_some_and(ProcessLifecycleQueue::is_reclaiming)
        {
            if !auto_triggered {
                self.emit_agy_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "agy 空闲回收正在进行中，等待旧进程树归零…".to_string(),
                    false,
                );
            }
            return Ok(false);
        }

        if !self.agy_clients.contains_key(local_tid) {
            if let Some(lifecycle) = self.agy_lifecycles.get_mut(local_tid) {
                lifecycle.mark_stopped();
            }
            return Ok(false);
        }

        let (snapshot, native_status) = self.collect_agy_reclaim_snapshot(local_tid, now);
        self.emit_agy_background_status(local_tid, Some(native_status));

        match evaluate_shared_process_reclaim(&[snapshot]) {
            ReclaimDecision::Blocked(blockers) => {
                let summary = format_reclaim_blockers_summary(&blockers);
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "agy.reclaim.blocked",
                    &serde_json::json!({
                        "auto_triggered": auto_triggered,
                        "native_status": native_status.code(),
                        "blocker_count": blockers.len(),
                        "summary": summary,
                    })
                    .to_string(),
                    now,
                );
                if auto_triggered {
                    let kinds: Vec<ReclaimBlockerKind> =
                        blockers.iter().map(|b| b.kind).collect();
                    self.agy_auto_reclaim_blocked_kinds
                        .insert(local_tid.to_string(), kinds);
                }
                self.emit_agy_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Blocked,
                    blockers.clone(),
                    if auto_triggered {
                        format!("自动空闲回收被{summary}")
                    } else {
                        summary
                    },
                    auto_triggered,
                );
                Err(blockers)
            }
            ReclaimDecision::Allowed => {
                let lifecycle = self.agy_lifecycles.entry(local_tid.to_string()).or_default();
                lifecycle.mark_active();
                if lifecycle.begin_reclaim() != ReclaimTransition::BeginReclaim {
                    return Ok(false);
                }
                let Some(mut client) = self.agy_clients.remove(local_tid) else {
                    if let Some(q) = self.agy_lifecycles.get_mut(local_tid) {
                        q.finish_reclaim();
                    }
                    return Ok(false);
                };
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                let job = client.job();
                self.agy_session_ids.remove(local_tid);
                self.agy_config_options.remove(local_tid);
                self.agy_available_models.remove(local_tid);
                self.agy_current_modes.remove(local_tid);
                self.agy_last_activity_at.remove(local_tid);
                self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
                self.agy_aborted_prompt_ids.remove(local_tid);
                self.agy_background_trackers.remove(local_tid);
                self.agy_wake_observers.remove(local_tid);
                self.emit_agy_background_status(local_tid, Some(AgyNativeStatus::Idle));

                self.emit_agy_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    if auto_triggered {
                        "空闲达阈值且原生状态确认 IDLE，正在自动停止 agy 并核对 Job 子进程归零…"
                            .to_string()
                    } else {
                        "全部后台与原生 IDLE 门禁通过，正在停止 agy 会话并核对 Job 子进程归零…"
                            .to_string()
                    },
                    auto_triggered,
                );

                let (tx, rx) = flume::bounded(1);
                let tid_owned = local_tid.to_string();
                let worker = thread::Builder::new()
                    .name("agy-reclaim-teardown".to_string())
                    .spawn(move || {
                        let started = Instant::now();
                        let shutdown_res = client.shutdown(Duration::from_secs(3));
                        let alive_pids_res = job.as_ref().map(|j| j.alive_pids());
                        let (ok, remaining_pids, error) =
                            evaluate_reclaim_teardown_result(shutdown_res, alive_pids_res);
                        let _ = tx.send(AgyReclaimTeardownOutcome {
                            thread_id: tid_owned,
                            ok,
                            remaining_pids,
                            error,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            auto_triggered,
                        });
                    })
                    .expect("failed to spawn agy-reclaim-teardown thread");
                self.agy_reclaim_done_rxs
                    .insert(local_tid.to_string(), rx);
                self.agy_reclaim_workers
                    .insert(local_tid.to_string(), worker);
                Ok(true)
            }
        }
    }

    fn handle_agy_reclaim_idle_process(&mut self, now: i64) {
        let mut active_tids: Vec<String> = self.agy_clients.keys().cloned().collect();
        active_tids.sort();
        let any_reclaiming = self
            .agy_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);

        if active_tids.is_empty() {
            if any_reclaiming {
                self.emit_agy_reclaim_report(
                    None,
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "agy 空闲回收正在进行中，等待旧进程树归零…".to_string(),
                    false,
                );
            } else {
                self.sample_and_emit_memory();
                self.emit_agy_reclaim_report(
                    None,
                    ReclaimPhase::Idle,
                    Vec::new(),
                    "当前无活跃 agy ACP 进程，无需回收".to_string(),
                    false,
                );
            }
            return;
        }

        for tid in active_tids {
            let _ = self.try_reclaim_agy_thread(&tid, false, now);
        }
    }

    fn handle_agy_reclaim_completed(&mut self, outcome: AgyReclaimTeardownOutcome, now: i64) {
        let tid = outcome.thread_id.clone();
        self.agy_reclaim_done_rxs.remove(&tid);
        if let Some(handle) = self.agy_reclaim_workers.remove(&tid) {
            let _ = handle.join();
        }
        let queued = self
            .agy_lifecycles
            .entry(tid.clone())
            .or_default()
            .finish_reclaim();
        self.sample_and_emit_memory();

        let _ = self.db.append_journal_event(
            Some(&tid),
            "agy.reclaim.completed",
            &serde_json::json!({
                "ok": outcome.ok,
                "remaining_pids": outcome.remaining_pids,
                "elapsed_ms": outcome.elapsed_ms,
                "queued_prompts": queued.len(),
                "auto_triggered": outcome.auto_triggered,
            })
            .to_string(),
            now,
        );

        let alive_now = self.current_agy_alive_child_count().unwrap_or(0);
        let any_reclaiming = self
            .agy_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);

        if outcome.ok {
            let msg = if queued.is_empty() {
                if outcome.auto_triggered {
                    format!(
                        "已自动回收 agy 空闲进程，Job 存活子进程 0（耗时 {} ms）",
                        outcome.elapsed_ms
                    )
                } else {
                    format!(
                        "已回收 agy 空闲进程，Job 存活子进程 0（耗时 {} ms）",
                        outcome.elapsed_ms
                    )
                }
            } else {
                format!(
                    "旧 agy 进程已归零，正在经 session/load 冷续原会话并发送 {} 条暂存消息…",
                    queued.len()
                )
            };
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Agy,
                thread_id: Some(tid.clone()),
                phase: ReclaimPhase::Reclaimed,
                process_running: !self.agy_clients.is_empty() || any_reclaiming,
                alive_child_processes: alive_now,
                blockers: Vec::new(),
                message: msg,
                last_resume_latency_ms: self.last_agy_resume_latency_ms,
                last_resumed_session_id: self.last_agy_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: outcome.auto_triggered,
            }));

            for pending in queued {
                let fresh_thread = self
                    .db
                    .get_thread_metadata(&pending.thread.id, now)
                    .ok()
                    .flatten()
                    .unwrap_or(pending.thread);
                self.dispatch_agy_prompt(
                    &fresh_thread,
                    &pending.content,
                    pending.model_id,
                    pending.thinking_level,
                    pending.submitted_at,
                );
            }
            self.drain_pending_watches_for_parent(&tid, now);
        } else {
            let err_msg = outcome
                .error
                .unwrap_or_else(|| "回收 agy 进程树失败".to_string());
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Agy,
                thread_id: Some(tid.clone()),
                phase: ReclaimPhase::Failed,
                process_running: !outcome.remaining_pids.is_empty()
                    || !self.agy_clients.is_empty()
                    || any_reclaiming,
                alive_child_processes: outcome.remaining_pids.len().max(alive_now),
                blockers: Vec::new(),
                message: err_msg.clone(),
                last_resume_latency_ms: self.last_agy_resume_latency_ms,
                last_resumed_session_id: self.last_agy_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: outcome.auto_triggered,
            }));
            self.emit(CoreEvent::Error {
                operation: "ReclaimIdleProcess".into(),
                message: err_msg.clone(),
            });
            for pending in queued {
                let idle = ThreadRunState::Idle;
                let _ = self.db.update_thread_state_and_metrics(
                    &pending.thread.id,
                    &idle,
                    &pending.thread.turn_metrics,
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: pending.thread.id.clone(),
                    state: idle,
                    turn_metrics: pending.thread.turn_metrics.clone(),
                });
                self.persist_and_emit_notice(
                    &pending.thread.id,
                    "agy-reclaim-err",
                    format!("旧 agy 进程回收失败，暂存消息未发出：{err_msg}"),
                    now,
                );
            }
        }
    }

    fn check_agy_auto_idle_reclaim(&mut self, now: i64) {
        let Some(timeout) = self.agy_idle_reclaim_timeout else {
            return;
        };
        if self.agy_clients.is_empty() {
            return;
        }
        let mut candidates: Vec<String> = self
            .agy_clients
            .keys()
            .filter(|tid| {
                self.agy_last_activity_at
                    .get(*tid)
                    .is_some_and(|last| last.elapsed() >= timeout)
            })
            .cloned()
            .collect();
        candidates.sort();

        for tid in candidates {
            let (snapshot, native_status) = self.collect_agy_reclaim_snapshot(&tid, now);
            self.emit_agy_background_status(&tid, Some(native_status));
            match evaluate_shared_process_reclaim(&[snapshot]) {
                ReclaimDecision::Allowed => {
                    let _ = self.try_reclaim_agy_thread(&tid, true, now);
                }
                ReclaimDecision::Blocked(blockers) => {
                    let kinds: Vec<ReclaimBlockerKind> =
                        blockers.iter().map(|b| b.kind).collect();
                    let already_notified = self
                        .agy_auto_reclaim_blocked_kinds
                        .get(&tid)
                        .is_some_and(|prev| prev == &kinds);
                    if !already_notified {
                        let _ = self.try_reclaim_agy_thread(&tid, true, now);
                    }
                }
            }
        }
    }

    fn handle_reclaim_idle_process(&mut self, harness: HarnessKind, now: i64) {
        if harness == HarnessKind::Pi {
            self.handle_pi_reclaim_idle_process(now);
            return;
        }
        if harness == HarnessKind::Agy {
            self.handle_agy_reclaim_idle_process(now);
            return;
        }
        if harness != HarnessKind::Codex {
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness,
                thread_id: None,
                phase: ReclaimPhase::Idle,
                process_running: false,
                alive_child_processes: 0,
                blockers: Vec::new(),
                message: format!("当前版本仅托管 Codex / Pi 进程回收（{} 尚未接入）", harness.label()),
                last_resume_latency_ms: None,
                last_resumed_session_id: None,
                queued_prompts: 0,
                auto_triggered: false,
            }));
            return;
        }

        if self.codex_lifecycle.is_reclaiming() {
            self.emit_reclaim_report(
                ReclaimPhase::Reclaiming,
                Vec::new(),
                "空闲回收正在进行中，等待旧进程树归零…".to_string(),
            );
            return;
        }

        if self.codex_client.is_none() {
            self.codex_lifecycle.mark_stopped();
            self.sample_and_emit_memory();
            self.emit_reclaim_report(
                ReclaimPhase::Idle,
                Vec::new(),
                "当前无活跃 Codex 进程，无需回收".to_string(),
            );
            return;
        }

        let snapshots = self.collect_codex_reclaim_snapshots(now);
        match evaluate_shared_process_reclaim(&snapshots) {
            ReclaimDecision::Blocked(blockers) => {
                let summary = format_reclaim_blockers_summary(&blockers);
                let _ = self.db.append_journal_event(
                    None,
                    "codex.reclaim.blocked",
                    &serde_json::json!({
                        "blocker_count": blockers.len(),
                        "summary": summary,
                    })
                    .to_string(),
                    now,
                );
                self.emit_reclaim_report(ReclaimPhase::Blocked, blockers, summary);
            }
            ReclaimDecision::Allowed => {
                if self.codex_lifecycle.begin_reclaim() != ReclaimTransition::BeginReclaim {
                    return;
                }
                let Some(mut client) = self.codex_client.take() else {
                    self.codex_lifecycle.finish_reclaim();
                    return;
                };
                let job = client.job();
                self.attached_native_threads.clear();
                self.codex_hosted_threads.clear();
                self.compacting_threads.clear();
                self.interrupting_turns.clear();
                self.active_background_tasks.clear();
                self.cancelled_codex_turns.clear();
                self.codex_cancelled_unconfirmed_launches.clear();

                self.emit_reclaim_report(
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "门禁通过，正在停止 Codex 并核对 Job 子进程归零…".to_string(),
                );

                let (tx, rx) = flume::bounded(1);
                let worker = thread::Builder::new()
                    .name("codex-reclaim-teardown".to_string())
                    .spawn(move || {
                        let started = Instant::now();
                        client.clear_pending_server_requests();
                        let shutdown_res = client.shutdown(Duration::from_secs(3));
                        let alive_pids_res = job.as_ref().map(|j| j.alive_pids());
                        let (ok, remaining_pids, error) =
                            evaluate_reclaim_teardown_result(shutdown_res, alive_pids_res);
                        let _ = tx.send(ReclaimTeardownOutcome {
                            ok,
                            remaining_pids,
                            error,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        });
                    })
                    .expect("failed to spawn codex-reclaim-teardown thread");
                self.reclaim_done_rx = Some(rx);
                self.reclaim_worker = Some(worker);
            }
        }
    }

    fn handle_reclaim_completed(&mut self, outcome: ReclaimTeardownOutcome, now: i64) {
        self.reclaim_done_rx = None;
        if let Some(handle) = self.reclaim_worker.take() {
            let _ = handle.join();
        }
        let queued = self.codex_lifecycle.finish_reclaim();
        self.sample_and_emit_memory();

        let _ = self.db.append_journal_event(
            None,
            "codex.reclaim.completed",
            &serde_json::json!({
                "ok": outcome.ok,
                "remaining_pids": outcome.remaining_pids,
                "elapsed_ms": outcome.elapsed_ms,
                "queued_prompts": queued.len(),
            })
            .to_string(),
            now,
        );

        if outcome.ok {
            let msg = if queued.is_empty() {
                format!(
                    "已回收空闲进程，存活子进程 0（耗时 {} ms）",
                    outcome.elapsed_ms
                )
            } else {
                format!(
                    "旧进程已归零，正在恢复原会话并发送 {} 条暂存消息…",
                    queued.len()
                )
            };
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Codex,
                thread_id: None,
                phase: ReclaimPhase::Reclaimed,
                process_running: false,
                alive_child_processes: 0,
                blockers: Vec::new(),
                message: msg,
                last_resume_latency_ms: self.last_resume_latency_ms,
                last_resumed_session_id: self.last_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: false,
            }));
        } else {
            let err_msg = outcome
                .error
                .unwrap_or_else(|| "回收 Codex 进程树失败".to_string());
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Codex,
                thread_id: None,
                phase: ReclaimPhase::Failed,
                process_running: !outcome.remaining_pids.is_empty(),
                alive_child_processes: outcome.remaining_pids.len(),
                blockers: Vec::new(),
                message: err_msg.clone(),
                last_resume_latency_ms: self.last_resume_latency_ms,
                last_resumed_session_id: self.last_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: false,
            }));
            self.emit(CoreEvent::Error {
                operation: "ReclaimIdleProcess".into(),
                message: err_msg,
            });
        }

        // Dispatch any prompts buffered while the old process was shutting down.
        for pending in queued {
            let fresh_thread = self
                .db
                .get_thread_metadata(&pending.thread.id, now)
                .ok()
                .flatten()
                .unwrap_or(pending.thread);
            self.dispatch_codex_prompt(
                &fresh_thread,
                &pending.content,
                pending.model_id,
                pending.thinking_level,
                pending.submitted_at,
            );
        }
        self.drain_all_pending_watches(now);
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
        for (local_tid, turn) in &mut self.active_pi_turns {
            let elapsed = turn.started_at.elapsed().as_secs();
            if elapsed > turn.last_elapsed_secs {
                turn.last_elapsed_secs = elapsed;
                turn.turn_metrics.elapsed_secs = Some(elapsed);
                metrics_updates.push((local_tid.clone(), turn.turn_metrics.clone()));
            }
        }
        for (local_tid, turn) in &mut self.active_agy_turns {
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

        self.tick_agy_background_and_wake_observers(now);
        let _ = expire_timed_out_watches(&mut self.db, now);
        self.drain_all_pending_watches(now);
        self.check_pi_auto_idle_reclaim(now);
        self.check_agy_auto_idle_reclaim(now);

        if (self.codex_client.is_some()
            || !self.pi_clients.is_empty()
            || !self.agy_clients.is_empty())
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
        submitted_at: Instant,
    ) {
        if self.codex_factory.is_none() {
            return;
        }
        self.prune_finished_dispatch_workers();
        let now = unix_epoch_ms();
        let cwd = self
            .db
            .get_project_path(&thread.workspace_id)
            .ok()
            .flatten();
        let effective_model = model_id.or_else(|| thread.model_id.clone());
        let effective_thinking = thinking_level.or(thread.thinking_level);
        let effort = codex_reasoning_effort(effective_thinking).map(str::to_string);

        // M4-01 guard: enforce at most 1 pending turn launch per local thread to prevent
        // cross-turn interleaving under concurrent dispatch or rapid retries.
        if self.pending_turn_launches.has_pending(&thread.id) {
            self.revert_in_flight_watch_wake_to_pending(
                &thread.id,
                "父会话已有正在启动的 Codex 回合",
                now,
            );
            self.persist_and_emit_notice(
                &thread.id,
                "codex-launch-guard",
                "当前会话已有正在启动的 Codex 回合，已拒绝并发重复启动以防串轮。".to_string(),
                now,
            );
            return;
        }

        let rpc = match self.ensure_codex_client().and_then(CodexClient::rpc_handle) {
            Ok(rpc) => rpc,
            Err(err) => {
                self.handle_codex_dispatch_error(
                    thread,
                    content,
                    effective_model,
                    effective_thinking,
                    None,
                    false,
                    err,
                    now,
                );
                return;
            }
        };

        let launch = match self
            .pending_turn_launches
            .begin_launch(&thread.id, rpc.connection_generation())
        {
            Ok(token) => token,
            Err(_) => {
                self.revert_in_flight_watch_wake_to_pending(
                    &thread.id,
                    "父会话已有正在启动的 Codex 回合",
                    now,
                );
                self.persist_and_emit_notice(
                    &thread.id,
                    "codex-launch-guard",
                    "当前会话已有正在启动的 Codex 回合，已拒绝并发重复启动以防串轮。".to_string(),
                    now,
                );
                return;
            }
        };
        if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id) {
            wake.codex_launch_id = Some(launch.launch_id);
        }

        let existing_native = thread.native_session_id.clone();
        let already_attached = existing_native
            .as_ref()
            .is_some_and(|id| self.attached_native_threads.contains(id));

        if already_attached && let Some(native_tid) = existing_native {
            self.spawn_codex_turn_start(
                rpc,
                thread.clone(),
                native_tid,
                content.to_string(),
                effective_model,
                effective_thinking,
                effort,
                cwd,
                launch,
            );
            return;
        }

        // Non-blocking Phase 1: run `thread/start` or `thread/resume` off the CoreWorker loop
        // so inbound `item/tool/call`, approvals, and control-plane `oneshot` calls never deadlock.
        let result_tx = self.async_result_tx.clone();
        let thread_owned = thread.clone();
        let content_owned = content.to_string();
        let model_for_rpc = effective_model.clone();
        let cwd_for_rpc = cwd.clone();
        let handle = thread::Builder::new()
            .name("codex-thread-prepare".to_string())
            .spawn(move || {
                let res = match existing_native {
                    Some(native_id) => rpc
                        .thread_resume(&ThreadResumeRequest {
                            thread_id: native_id,
                            cwd: cwd_for_rpc,
                            model: model_for_rpc,
                            exclude_turns: true,
                        })
                        .map(|resumed| {
                            let latency_ms = submitted_at.elapsed().as_millis() as u64;
                            CodexPreparedThread {
                                native_tid: resumed.thread_id.clone(),
                                cold_resume_info: Some((resumed.thread_id, latency_ms)),
                                newly_started: false,
                            }
                        }),
                    None => rpc
                        .thread_start(&ThreadStartRequest {
                            cwd: cwd_for_rpc,
                            model: model_for_rpc,
                            dynamic_tools: default_workbench_dynamic_tools(),
                            ..Default::default()
                        })
                        .map(|started| CodexPreparedThread {
                            native_tid: started.thread_id,
                            cold_resume_info: None,
                            newly_started: true,
                        }),
                };
                let _ = result_tx.send(WorkerAsyncResult::CodexThreadPrepared {
                    thread: thread_owned,
                    content: content_owned,
                    effective_model,
                    effective_thinking,
                    effort,
                    cwd,
                    launch,
                    result: res,
                });
            })
            .expect("failed to spawn codex-thread-prepare worker");
        self.codex_dispatch_workers.push(handle);
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_codex_turn_start(
        &mut self,
        rpc: CodexRpcHandle,
        thread: ThreadSummary,
        native_tid: String,
        content: String,
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        effort: Option<String>,
        cwd: Option<String>,
        launch: PendingTurnLaunch,
    ) {
        self.codex_hosted_threads.insert(thread.id.clone());
        self.interrupting_turns.remove(&thread.id);
        self.native_to_local_thread
            .insert(native_tid.clone(), thread.id.clone());

        let metrics = TurnMetrics {
            elapsed_secs: Some(0),
            context_used_tokens: thread.turn_metrics.context_used_tokens,
            context_window_tokens: thread.turn_metrics.context_window_tokens,
        };
        let initial_summary = "Codex 正在思考与执行…".to_string();
        // Pre-register `active_turns` BEFORE `turn/start` returns so early `turn/started` /
        // streaming notifications emitted by the reader thread immediately map to this turn.
        // Defer emitting `ThreadStateUpdated(Running)` until `turn_id` is confirmed by either
        // `CodexTurnStarted` or `CodexEvent::TurnStarted`.
        self.active_turns.insert(
            thread.id.clone(),
            ActiveCodexTurn {
                connection_generation: launch.connection_generation,
                launch_id: launch.launch_id,
                native_thread_id: native_tid.clone(),
                turn_id: String::new(),
                prompt_text: content.clone(),
                model_id: effective_model.clone(),
                thinking_level: effective_thinking,
                started_at: Instant::now(),
                last_elapsed_secs: 0,
                last_action_summary: initial_summary,
                turn_metrics: metrics,
                in_flight_text: HashMap::new(),
                in_flight_reasoning: HashMap::new(),
                in_flight_tool_output: HashMap::new(),
                pending_file_previews: HashMap::new(),
                confirmed_file_changes: Vec::new(),
            },
        );

        let result_tx = self.async_result_tx.clone();
        if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id)
            && wake.codex_launch_id.is_none_or(|lid| lid == launch.launch_id)
        {
            wake.dispatch_attempted = true;
        }
        let req = TurnStartRequest {
            thread_id: native_tid.clone(),
            input_text: content.clone(),
            model: effective_model.clone(),
            effort,
            cwd,
        };
        let handle = thread::Builder::new()
            .name("codex-turn-start".to_string())
            .spawn(move || {
                let res = rpc.turn_start(&req);
                let _ = result_tx.send(WorkerAsyncResult::CodexTurnStarted {
                    thread,
                    native_tid,
                    content,
                    effective_model,
                    effective_thinking,
                    launch,
                    result: res,
                });
            })
            .expect("failed to spawn codex-turn-start worker");
        self.codex_dispatch_workers.push(handle);
    }

    fn handle_worker_async_result(&mut self, result: WorkerAsyncResult, now: i64) {
        self.prune_finished_dispatch_workers();
        let live_generation = self
            .codex_client
            .as_ref()
            .map(CodexClient::connection_generation)
            .unwrap_or(0);

        match result {
            WorkerAsyncResult::CodexThreadPrepared {
                thread,
                content,
                effective_model,
                effective_thinking,
                effort,
                cwd,
                launch,
                result,
            } => {
                if !self
                    .pending_turn_launches
                    .is_current(&thread.id, launch, live_generation)
                {
                    // Stale callback from a cancelled launch or superseded Codex process generation.
                    return;
                }
                match result {
                    Ok(prepared) => {
                        if prepared.newly_started {
                            let _ = self.db.update_thread_native_session(
                                &thread.id,
                                Some(&prepared.native_tid),
                                now,
                            );
                            let _ = self.db.append_journal_event(
                                Some(&thread.id),
                                "codex.thread.started",
                                &serde_json::json!({ "native_session_id": prepared.native_tid })
                                    .to_string(),
                                now,
                            );
                            self.emit(CoreEvent::NativeSessionUpdated {
                                thread_id: thread.id.clone(),
                                native_session_id: Some(prepared.native_tid.clone()),
                            });
                        }
                        self.attached_native_threads
                            .insert(prepared.native_tid.clone());
                        if let Some((resumed_id, latency_ms)) = prepared.cold_resume_info {
                            self.last_resume_latency_ms = Some(latency_ms);
                            self.last_resumed_session_id = Some(resumed_id.clone());
                            let _ = self.db.append_journal_event(
                                Some(&thread.id),
                                "codex.thread.resumed",
                                &serde_json::json!({
                                    "native_session_id": resumed_id,
                                    "resume_latency_ms": latency_ms,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit_reclaim_report(
                                ReclaimPhase::Idle,
                                Vec::new(),
                                format!("已恢复原会话（冷续耗时 {latency_ms} ms）"),
                            );
                        }
                        let Some(rpc) = self
                            .codex_client
                            .as_ref()
                            .and_then(|c| c.rpc_handle().ok())
                        else {
                            self.pending_turn_launches
                                .complete(&thread.id, launch, live_generation);
                            self.handle_codex_dispatch_error(
                                &thread,
                                &content,
                                effective_model,
                                effective_thinking,
                                Some(prepared.native_tid),
                                false,
                                HarnessError::new("codex stdio client is shut down"),
                                now,
                            );
                            return;
                        };
                        self.spawn_codex_turn_start(
                            rpc,
                            thread,
                            prepared.native_tid,
                            content,
                            effective_model,
                            effective_thinking,
                            effort,
                            cwd,
                            launch,
                        );
                    }
                    Err(err) => {
                        self.pending_turn_launches
                            .complete(&thread.id, launch, live_generation);
                        self.handle_codex_dispatch_error(
                            &thread,
                            &content,
                            effective_model,
                            effective_thinking,
                            thread.native_session_id.clone(),
                            false,
                            err,
                            now,
                        );
                    }
                }
            }
            WorkerAsyncResult::CodexTurnStarted {
                thread,
                native_tid,
                content,
                effective_model,
                effective_thinking,
                launch,
                result,
            } => {
                if !self
                    .pending_turn_launches
                    .complete(&thread.id, launch, live_generation)
                {
                    if let Some(count) = self
                        .codex_cancelled_unconfirmed_launches
                        .get_mut(&thread.id)
                    {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            self.codex_cancelled_unconfirmed_launches.remove(&thread.id);
                        }
                    }
                    // Cancelled before `turn/start` replied (e.g. `StopTurn` or reconnect):
                    // record the cancelled turn_id and interrupt any orphan remote turn on the
                    // same generation without mutating any newer active turn.
                    if let Ok(turn) = result
                        && launch.connection_generation == live_generation
                    {
                        let already_completed = !turn.turn_id.trim().is_empty()
                            && self
                                .last_completed_turn_ids
                                .get(&thread.id)
                                .is_some_and(|done_id| done_id == &turn.turn_id);
                        if already_completed {
                            return;
                        }
                        if !turn.turn_id.trim().is_empty() {
                            self.cancelled_codex_turns
                                .entry(thread.id.clone())
                                .or_default()
                                .insert(turn.turn_id.clone());
                            if let Some(active) = self.active_turns.get_mut(&thread.id)
                                && active.launch_id != launch.launch_id
                                && active.turn_id == turn.turn_id
                            {
                                active.turn_id.clear();
                            }
                        }
                        if let Some(rpc) = self
                            .codex_client
                            .as_ref()
                            .and_then(|c| c.rpc_handle().ok())
                        {
                            let tid_bg = native_tid;
                            let turn_id_bg = turn.turn_id;
                            let handle = thread::Builder::new()
                                .name("codex-orphan-interrupt".to_string())
                                .spawn(move || {
                                    let _ = rpc.turn_interrupt(&tid_bg, &turn_id_bg);
                                })
                                .expect("failed to spawn codex-orphan-interrupt worker");
                            self.codex_dispatch_workers.push(handle);
                        }
                    }
                    return;
                }

                match result {
                    Ok(turn) => {
                        let accepted_turn_id = turn.turn_id.clone();
                        let emit_running = if let Some(active) = self.active_turns.get_mut(&thread.id)
                            && active.launch_id == launch.launch_id
                            && active.connection_generation == launch.connection_generation
                            && active.turn_id.is_empty()
                        {
                            active.turn_id = turn.turn_id;
                            Some((
                                ThreadRunState::Running {
                                    action_summary: active.last_action_summary.clone(),
                                },
                                active.turn_metrics.clone(),
                            ))
                        } else {
                            None
                        };
                        if !accepted_turn_id.trim().is_empty() {
                            let acceptance = NativeAcceptanceEvidence::Codex {
                                native_thread_id: native_tid.clone(),
                                turn_id: accepted_turn_id,
                                connection_generation: Some(launch.connection_generation),
                            };
                            self.complete_in_flight_watch_wake_delivered(
                                &thread.id,
                                &acceptance,
                                now,
                            );
                            self.record_delegation_accepted_for_child(
                                &thread.id,
                                acceptance,
                                now,
                            );
                        }
                        if let Some((running, metrics)) = emit_running {
                            let _ = self.db.update_thread_state_and_metrics(
                                &thread.id,
                                &running,
                                &metrics,
                                now,
                            );
                            self.emit(CoreEvent::ThreadStateUpdated {
                                thread_id: thread.id.clone(),
                                state: running,
                                turn_metrics: metrics,
                            });
                        }
                    }
                    Err(err) => {
                        if self.active_turns.get(&thread.id).is_some_and(|active| {
                            active.launch_id == launch.launch_id
                                && active.connection_generation == launch.connection_generation
                        }) {
                            self.active_turns.remove(&thread.id);
                        }
                        self.handle_codex_dispatch_error(
                            &thread,
                            &content,
                            effective_model,
                            effective_thinking,
                            Some(native_tid),
                            true,
                            err,
                            now,
                        );
                    }
                }
            }
            WorkerAsyncResult::RemoteHostThreadsLoaded {
                host_id,
                shared_workspace_id,
                search,
                is_append,
                result,
            } => match result {
                Ok(resp) => {
                    let page = RemoteHostThreadsPage {
                        host_id: resp.host_id,
                        shared_workspace_id,
                        search,
                        threads: resp.threads,
                        next_cursor: resp.next_cursor,
                        has_more: resp.has_more,
                        is_append,
                    };
                    self.remote_views.record_host_threads_page(page.clone());
                    self.emit(CoreEvent::RemoteHostThreadsLoaded(page));
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteHostThreads({host_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteReferenceExcerptLoaded {
                target_draft_key,
                reference,
                max_bytes,
                result,
            } => {
                let excerpt = self.finish_remote_thread_reference_excerpt(
                    target_draft_key,
                    &reference,
                    max_bytes,
                    result,
                );
                self.emit(CoreEvent::ThreadReferenceExcerptReady(excerpt));
            }
            WorkerAsyncResult::RemotePromptSent {
                host_id,
                thread_id,
                draft_key,
                draft_version,
                result,
            } => match result {
                Ok(_) => {
                    let _ = self.db.save_draft_versioned(
                        (!draft_key.is_empty()).then_some(draft_key.as_str()),
                        "",
                        draft_version as i64,
                        "[]",
                        now,
                    );
                    self.emit(CoreEvent::RemotePromptSubmitted {
                        host_id,
                        thread_id,
                        draft_key,
                        draft_version,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("SendRemoteThreadPrompt({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteViewStream(signal) => {
                self.handle_remote_view_stream_signal(signal);
            }
            WorkerAsyncResult::RemoteDelegateStartFinished {
                local_delegation_id,
                target_host_id,
                caller_thread_id,
                caller_principal,
                watch_timeout_ms,
                result,
                reply_target,
            } => {
                self.finish_remote_delegate_start(
                    &local_delegation_id,
                    &target_host_id,
                    &caller_thread_id,
                    &caller_principal,
                    watch_timeout_ms,
                    result,
                    reply_target,
                    now,
                );
            }
            WorkerAsyncResult::RemoteSimpleToolFinished {
                caller_thread_id,
                caller_principal,
                host_id,
                thread_id,
                watch_registration,
                result,
                reply_target,
            } => {
                self.finish_remote_simple_tool(
                    &caller_thread_id,
                    &caller_principal,
                    &host_id,
                    thread_id.as_deref(),
                    watch_registration,
                    result,
                    reply_target,
                    now,
                );
            }
            WorkerAsyncResult::RemoteDelegationReconciled { host_id, entries } => {
                self.finish_remote_delegation_reconcile(&host_id, entries, now);
            }
            WorkerAsyncResult::PeerTransportObserved { host_id, transport } => {
                if self
                    .peer_shared
                    .set_peer_active_transport(&host_id, transport)
                {
                    self.emit(CoreEvent::PeerTransportUpdated { host_id, transport });
                }
            }
            WorkerAsyncResult::PeerRelayStateChanged(state) => {
                self.peer_shared.set_relay_state(state.clone());
                let (relay_url, connected, message) = match state {
                    RelayRegistrationState::Disabled => (None, false, "未启用".to_string()),
                    RelayRegistrationState::Connecting { relay_url } => {
                        (Some(relay_url), false, "Relay 连接中…".to_string())
                    }
                    RelayRegistrationState::Registered { relay_url } => {
                        (Some(relay_url), true, "Relay 已注册".to_string())
                    }
                    RelayRegistrationState::Error { relay_url, message } => {
                        (Some(relay_url), false, message)
                    }
                };
                self.emit(CoreEvent::PeerRelayStatusUpdated {
                    relay_url,
                    connected,
                    message,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_codex_dispatch_error(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        established_native_tid: Option<String>,
        turn_start_attempted: bool,
        err: HarnessError,
        now: i64,
    ) {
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
        // M1-09: if stdio disconnected while `turn/start` was in flight, never blindly
        // auto-resend; record a `PendingDisconnectCheck` so `thread/read` reconciles first.
        if turn_start_attempted && is_unknown_acceptance_transport_error(&err) {
            self.fail_in_flight_watch_wake_undeliverable(
                &thread.id,
                &format!("Codex 唤醒派发途中连接异常，受理未知（未自动重发）：{}", err.message),
                now,
            );
        } else {
            self.revert_in_flight_watch_wake_to_pending(&thread.id, &err.message, now);
        }
        if turn_start_attempted
            && is_transport_disconnect_error(&err)
            && let Some(native_tid) = established_native_tid
        {
            let check = PendingDisconnectCheck {
                thread_id: thread.id.clone(),
                native_session_id: native_tid.clone(),
                prompt_text: content.to_string(),
                expected_turn_id: None,
                prior_turn_id: self.last_completed_turn_ids.get(&thread.id).cloned(),
                model_id: effective_model,
                thinking_level: effective_thinking,
                disconnect_reason: err.message.clone(),
            };
            self.record_delegation_unknown_dispatch_for_child(&thread.id, &err.message, now);
            self.pending_disconnect_checks
                .insert(thread.id.clone(), check);
            let _ = self.db.append_journal_event(
                Some(&thread.id),
                "codex.disconnect.check_pending",
                &serde_json::json!({
                    "native_session_id": native_tid,
                    "expected_turn_id": serde_json::Value::Null,
                    "reason": err.message,
                })
                .to_string(),
                now,
            );
            self.persist_and_emit_notice(
                &thread.id,
                "codex-disconnect-check",
                format!(
                    "Codex 在派发回合途中连接断开（{}），未自动重发；请点击「核对并恢复」查询原生记录确认是否已受理。",
                    err.message
                ),
                now,
            );
            self.emit(CoreEvent::DisconnectCheckPending {
                thread_id: thread.id.clone(),
                native_session_id: native_tid,
                prompt_text: content.to_string(),
                expected_turn_id: None,
                reason: err.message,
            });
            self.shutdown_codex();
            self.sample_and_emit_memory();
            return;
        }
        self.record_delegation_terminal_for_child(
            &thread.id,
            DelegationPhase::Failed,
            Some(&err.message),
            now,
        );
        self.on_target_thread_terminal(
            &thread.id,
            WatchTerminalOutcome::Failed,
            Some(&err.message),
            now,
        );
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

    fn resolve_local_thread_id(&mut self, native_thread_id: &str) -> Option<String> {
        if let Some(local) = self.native_to_local_thread.get(native_thread_id) {
            return Some(local.clone());
        }
        if native_thread_id.is_empty() {
            return None;
        }
        if let Ok(Some(local)) = self.db.find_thread_id_by_native_session(native_thread_id) {
            self.native_to_local_thread
                .insert(native_thread_id.to_string(), local.clone());
            return Some(local);
        }
        None
    }

    fn settle_thread_pending_interactions(
        &mut self,
        local_tid: &str,
        reason: &str,
        now: i64,
    ) -> Vec<String> {
        let mut settled_ids = Vec::new();
        if let Ok(settled) = self
            .db
            .settle_all_pending_interactions(local_tid, reason, now)
        {
            for (updated_thread, interaction_id, resolution) in settled {
                settled_ids.push(interaction_id.clone());
                self.emit(CoreEvent::InteractionResolved {
                    updated_thread,
                    interaction_id,
                    resolution,
                });
            }
        }
        settled_ids
    }

    fn settle_running_tools_for_thread(&mut self, local_tid: &str, now: i64) {
        if let Ok(updated_tools) = self.db.fail_running_tool_calls(local_tid, now) {
            for seq_item in updated_tools {
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_string(),
                    item: seq_item,
                });
            }
        }
    }

    fn handle_codex_disconnect(&mut self, reason: String, recent_stderr: Vec<String>, now: i64) {
        let mut affected_threads: HashSet<String> = self.active_turns.keys().cloned().collect();
        for tid in self.pending_turn_launches.clear() {
            affected_threads.insert(tid);
        }
        for pending in self.pending_server_requests.values() {
            affected_threads.insert(pending.local_thread_id.clone());
        }
        let codex_watch_parents: Vec<String> = self
            .in_flight_watch_wakes
            .iter()
            .filter(|(_, w)| w.harness == HarnessKind::Codex)
            .map(|(tid, _)| tid.clone())
            .collect();
        for tid in codex_watch_parents {
            if let Some(in_flight) = self.in_flight_watch_wakes.remove(&tid) {
                if in_flight.dispatch_attempted {
                    let _ = mark_watches_undeliverable(
                        &mut self.db,
                        &in_flight.watch_ids,
                        &format!("Codex 唤醒派发途中连接断开，受理未知（未自动重发）：{reason}"),
                        now,
                    );
                } else {
                    let _ = revert_delivering_watches_to_pending(
                        &mut self.db,
                        &in_flight.watch_ids,
                        Some(&reason),
                        now,
                    );
                }
            }
        }
        self.pending_server_requests.clear();
        self.cancelled_codex_turns.clear();
        self.codex_cancelled_unconfirmed_launches.clear();
        let remaining_turns = std::mem::take(&mut self.active_turns);

        let suffix = if recent_stderr.is_empty() {
            String::new()
        } else {
            format!("（{}）", recent_stderr.join(" ; "))
        };

        let full_reason = format!("{reason}{suffix}");
        let mut pending_checks_to_emit = Vec::new();

        for local_tid in affected_threads {
            let settled_ids =
                self.settle_thread_pending_interactions(&local_tid, "已随进程断开结清", now);
            self.settle_running_tools_for_thread(&local_tid, now);
            let turn_opt = remaining_turns.get(&local_tid);
            let metrics = turn_opt
                .map(|t| t.turn_metrics.clone())
                .or_else(|| {
                    self.db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .map(|t| t.turn_metrics)
                })
                .unwrap_or_else(TurnMetrics::empty);
            let _ = self.db.update_thread_state_and_metrics(
                &local_tid,
                &ThreadRunState::Idle,
                &metrics,
                now,
            );
            self.emit(CoreEvent::ThreadStateUpdated {
                thread_id: local_tid.clone(),
                state: ThreadRunState::Idle,
                turn_metrics: metrics,
            });
            let settled_note = if settled_ids.is_empty() {
                String::new()
            } else {
                format!("，已自动结清 {} 项挂起交互", settled_ids.len())
            };

            // M1-09: record an in-flight turn for `thread/read` native reconciliation instead
            // of blindly auto-resending after abnormal process exit / stdio EOF.
            if let Some(turn) = turn_opt
                && !turn.native_thread_id.trim().is_empty()
                && !turn.prompt_text.trim().is_empty()
            {
                let check = PendingDisconnectCheck {
                    thread_id: local_tid.clone(),
                    native_session_id: turn.native_thread_id.clone(),
                    prompt_text: turn.prompt_text.clone(),
                    expected_turn_id: (!turn.turn_id.trim().is_empty())
                        .then(|| turn.turn_id.clone()),
                    prior_turn_id: self.last_completed_turn_ids.get(&local_tid).cloned(),
                    model_id: turn.model_id.clone(),
                    thinking_level: turn.thinking_level,
                    disconnect_reason: full_reason.clone(),
                };
                self.pending_disconnect_checks
                    .insert(local_tid.clone(), check.clone());
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "codex.disconnect.check_pending",
                    &serde_json::json!({
                        "native_session_id": check.native_session_id,
                        "expected_turn_id": check.expected_turn_id,
                        "reason": full_reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &local_tid,
                    "codex-disconnected",
                    format!(
                        "Codex 连接已关闭：{full_reason}{settled_note}。未自动重发本次回合，请点击「核对并恢复」查询原生记录确认状态。"
                    ),
                    now,
                );
                pending_checks_to_emit.push(check);
            } else {
                self.persist_and_emit_notice(
                    &local_tid,
                    "codex-disconnected",
                    format!("Codex 连接已关闭：{full_reason}{settled_note}"),
                    now,
                );
            }
        }
        self.shutdown_codex();
        for check in pending_checks_to_emit {
            self.emit(CoreEvent::DisconnectCheckPending {
                thread_id: check.thread_id,
                native_session_id: check.native_session_id,
                prompt_text: check.prompt_text,
                expected_turn_id: check.expected_turn_id,
                reason: check.disconnect_reason,
            });
        }
        self.sample_and_emit_memory();
        self.emit_reclaim_report(
            ReclaimPhase::Idle,
            Vec::new(),
            "Codex 进程已退出".to_string(),
        );
    }

    fn handle_check_disconnect_recovery(&mut self, thread_id: String, now: i64) {
        let Some(check) = self.pending_disconnect_checks.get(&thread_id).cloned() else {
            return;
        };
        if self.codex_lifecycle.is_reclaiming() {
            self.emit(CoreEvent::Error {
                operation: "CheckDisconnectRecovery".into(),
                message: "Codex 空闲回收正在进行中，请等待旧进程完全退出后再核对原生记录"
                    .to_string(),
            });
            return;
        }

        let read_res = self
            .ensure_codex_client()
            .and_then(|client| client.thread_read(&check.native_session_id, true));

        let raw_thread = match read_res {
            Ok(val) => val,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: "CheckDisconnectRecovery".into(),
                    message: format!("查询 Codex 原生记录失败：{}", err.message),
                });
                return;
            }
        };

        let native_turns = parse_codex_thread_read_turns(&raw_thread);
        match reconcile_disconnect_against_native_turns(&check, &native_turns) {
            DisconnectReconcileOutcome::AlreadyAccepted {
                matched_turn_id,
                turn_status,
                missing_items,
                duration_ms,
                error_message,
            } => {
                self.pending_disconnect_checks.remove(&thread_id);
                self.pending_disconnect_retries.remove(&thread_id);
                self.last_completed_turn_ids
                    .insert(thread_id.clone(), matched_turn_id.clone());

                let mut synced_count = 0usize;
                for item in missing_items {
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&thread_id, &item, now)
                    {
                        synced_count += 1;
                        if let Some(meta) = blob_meta {
                            self.emit(CoreEvent::PayloadBlobStored { meta });
                        }
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: thread_id.clone(),
                            item: seq_item,
                        });
                    }
                }

                let mut metrics = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                    .map(|m| m.turn_metrics)
                    .unwrap_or_else(TurnMetrics::empty);
                if let Some(ms) = duration_ms {
                    metrics.elapsed_secs = Some(ms.div_ceil(1000));
                }
                let final_state = match turn_status {
                    CodexTurnStatus::Completed => ThreadRunState::Completed,
                    _ => ThreadRunState::Idle,
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&thread_id, &final_state, &metrics, now);
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread_id.clone(),
                    state: final_state,
                    turn_metrics: metrics,
                });

                let mut notice_text = if synced_count > 0 {
                    format!(
                        "原生记录已受理本次回合，已跳过重复发送（已同步 {synced_count} 条缺失结果）。"
                    )
                } else {
                    "原生记录已受理本次回合，已跳过重复发送。".to_string()
                };
                if let Some(err_msg) = error_message.filter(|m| !m.trim().is_empty()) {
                    notice_text.push_str(&format!("（原生回合状态异常：{err_msg}）"));
                }
                let _ = self.db.append_journal_event(
                    Some(&thread_id),
                    "codex.disconnect.reconciled",
                    &serde_json::json!({
                        "matched_turn_id": matched_turn_id,
                        "synced_items": synced_count,
                        "accepted_by_native": true,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &thread_id,
                    "codex-recovery-accepted",
                    notice_text.clone(),
                    now,
                );
                self.emit(CoreEvent::DisconnectRecoveryResolved {
                    thread_id,
                    accepted_by_native: true,
                    message: notice_text,
                });
            }
            DisconnectReconcileOutcome::NotFound { reason } => {
                self.pending_disconnect_checks.remove(&thread_id);
                let prompt_text = check.prompt_text.clone();
                self.pending_disconnect_retries
                    .insert(thread_id.clone(), check);
                let _ = self.db.append_journal_event(
                    Some(&thread_id),
                    "codex.disconnect.retry_prompted",
                    &serde_json::json!({
                        "reason": reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &thread_id,
                    "codex-recovery-not-found",
                    format!("核对原生记录未查到本次回合：{reason}。请确认是否重试发送或放弃。"),
                    now,
                );
                self.emit(CoreEvent::DisconnectRetryPrompt {
                    thread_id,
                    prompt_text,
                    reason,
                });
            }
        }
    }

    fn handle_confirm_disconnect_retry(&mut self, thread_id: String, now: i64) {
        let Some(check) = self
            .pending_disconnect_retries
            .remove(&thread_id)
            .or_else(|| self.pending_disconnect_checks.remove(&thread_id))
        else {
            return;
        };
        let Some(thread) = self
            .db
            .get_thread_metadata(&thread_id, now)
            .ok()
            .flatten()
        else {
            self.emit(CoreEvent::Error {
                operation: "ConfirmDisconnectRetry".into(),
                message: format!("thread '{thread_id}' not found"),
            });
            return;
        };

        self.emit(CoreEvent::DisconnectRecoveryResolved {
            thread_id: thread_id.clone(),
            accepted_by_native: false,
            message: "用户已确认重试发送".to_string(),
        });
        self.persist_and_emit_notice(
            &thread_id,
            "codex-recovery-retry",
            "已按用户确认重试发送断连前的未受理消息…".to_string(),
            now,
        );

        let queued_prompt = QueuedCodexPrompt {
            thread: thread.clone(),
            content: check.prompt_text,
            model_id: check.model_id,
            thinking_level: check.thinking_level,
            submitted_at: Instant::now(),
        };
        match self.codex_lifecycle.enqueue_prompt(queued_prompt) {
            PromptEnqueueAction::DispatchNow(prompt) => {
                self.dispatch_codex_prompt(
                    &prompt.thread,
                    &prompt.content,
                    prompt.model_id,
                    prompt.thinking_level,
                    prompt.submitted_at,
                );
            }
            PromptEnqueueAction::QueuedDuringReclaim { queue_len } => {
                let waiting_state = ThreadRunState::Running {
                    action_summary: "等待空闲进程回收完成，即将重试发送…".to_string(),
                };
                let metrics = thread.turn_metrics.clone();
                let _ = self.db.update_thread_state_and_metrics(
                    &thread.id,
                    &waiting_state,
                    &metrics,
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id,
                    state: waiting_state,
                    turn_metrics: metrics,
                });
                self.emit_reclaim_report(
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    format!("回收中已暂存 {queue_len} 条消息，待旧进程归零后恢复并发送…"),
                );
            }
        }
    }

    fn handle_dismiss_disconnect_retry(&mut self, thread_id: String, now: i64) {
        let had_pending = self.pending_disconnect_checks.remove(&thread_id).is_some()
            | self.pending_disconnect_retries.remove(&thread_id).is_some();
        if !had_pending {
            return;
        }
        self.persist_and_emit_notice(
            &thread_id,
            "codex-recovery-dismissed",
            "已放弃重试发送断连前的未确认消息。".to_string(),
            now,
        );
        self.emit(CoreEvent::DisconnectRecoveryResolved {
            thread_id,
            accepted_by_native: false,
            message: "已放弃重试发送".to_string(),
        });
    }

    fn handle_resolve_interaction_command(
        &mut self,
        op: &str,
        thread_id: String,
        interaction_id: String,
        action: InteractionResolveAction,
        now: i64,
    ) {
        match self
            .db
            .resolve_interaction(&thread_id, &interaction_id, action, now)
        {
            Ok(Some((updated_thread, resolution))) => {
                if let Some(pending) = self.pending_server_requests.remove(&interaction_id)
                    && let Some(ref client) = self.codex_client
                {
                    let reply = pending.request.build_response(&resolution);
                    if let Err(err) = client.reply_server_request(&pending.request_key, reply) {
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: format!("写回 Codex 双向请求响应失败：{}", err.message),
                        });
                    }
                }
                if let Some(pending) = self.pending_pi_interactions.remove(&interaction_id) {
                    if let Some(client) = self.pi_clients.get(&pending.local_thread_id) {
                        let reply = pending.request.build_response(&resolution);
                        if let Err(err) = client.respond_extension_ui(reply) {
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!("写回 Pi extension_ui_response 失败：{}", err.message),
                            });
                        }
                    }
                    self.touch_pi_activity(&pending.local_thread_id);
                }
                if let Some(pending) = self.pending_agy_interactions.remove(&interaction_id) {
                    if let Some(client) = self.agy_clients.get(&pending.local_thread_id) {
                        let reply = match &pending.kind {
                            PendingAgyInteractionKind::Permission(req) => {
                                req.build_response(&resolution)
                            }
                            PendingAgyInteractionKind::Elicitation(req) => {
                                req.build_response(&resolution)
                            }
                        };
                        if let Err(err) = client.reply_server_request(&pending.request_key, reply) {
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!("写回 agy ACP 双向请求响应失败：{}", err.message),
                            });
                        }
                    }
                    self.touch_agy_activity(&pending.local_thread_id);
                }
                self.emit(CoreEvent::InteractionResolved {
                    updated_thread,
                    interaction_id,
                    resolution,
                });
                self.drain_pending_watches_for_parent(&thread_id, now);
            }
            Ok(None) => {
                // Already resolved or settled; ensure no stale pending slot remains and never send twice.
                if let Some(pending) = self.pending_server_requests.remove(&interaction_id)
                    && let Some(ref client) = self.codex_client
                {
                    client.cancel_pending_server_request(&pending.request_key);
                }
                let _ = self.pending_pi_interactions.remove(&interaction_id);
                let _ = self.pending_agy_interactions.remove(&interaction_id);
            }
            Err(err) => self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message: err.to_string(),
            }),
        }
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

    fn send_codex_dynamic_tool_reply(
        &mut self,
        rpc: &CodexRpcHandle,
        request_key: &str,
        response: &CodexDynamicToolCallResponse,
    ) {
        self.prune_finished_dispatch_workers();
        match rpc.try_respond_dynamic_tool_call_or_defer(request_key, response) {
            Ok(None) => {}
            Ok(Some(encoded)) => {
                let rpc_bg = rpc.clone();
                let handle = thread::Builder::new()
                    .name("codex-tool-reply".to_string())
                    .spawn(move || {
                        let _ = rpc_bg.send_encoded_reply_reliable(encoded);
                    })
                    .expect("failed to spawn codex-tool-reply worker");
                self.codex_dispatch_workers.push(handle);
            }
            Err(_) => {}
        }
    }

    fn handle_codex_dynamic_tool_call(
        &mut self,
        req: CodexDynamicToolCallRequest,
        now: i64,
    ) {
        let binding = CodexToolCallBinding::new(
            req.connection_generation,
            &req.thread_id,
            &req.turn_id,
            &req.call_id,
        );

        let Some(client) = self.codex_client.as_ref() else {
            return;
        };
        let live_generation = client.connection_generation();
        if binding.connection_generation != live_generation {
            // Stale callback from a superseded Codex connection generation: drop silently.
            return;
        }
        let Ok(rpc) = client.rpc_handle() else {
            return;
        };

        // Caller identity MUST come solely from protocol wire `threadId`, never from `arguments`.
        let Some(caller_local_tid) = self.resolve_local_thread_id(&binding.native_thread_id) else {
            let err_resp = CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 404,
                "error": "unknown_caller_thread",
                "message": "protocol threadId does not map to any known local workbench thread",
            }));
            self.send_codex_dynamic_tool_reply(&rpc, &req.request_key, &err_resp);
            return;
        };

        let is_cancelled_turn = self
            .cancelled_codex_turns
            .get(&caller_local_tid)
            .is_some_and(|turns| turns.contains(&binding.turn_id));
        let has_unconfirmed_cancel = self
            .codex_cancelled_unconfirmed_launches
            .get(&caller_local_tid)
            .copied()
            .unwrap_or(0)
            > 0;

        let valid_live_turn = if is_cancelled_turn || binding.turn_id.trim().is_empty() {
            false
        } else if let Some(active) = self.active_turns.get(&caller_local_tid) {
            if active.connection_generation != live_generation {
                false
            } else if active.turn_id.trim().is_empty() {
                !has_unconfirmed_cancel
                    && binding.matches_live_turn(live_generation, &active.native_thread_id, None)
            } else {
                binding.matches_live_turn(
                    live_generation,
                    &active.native_thread_id,
                    Some(&active.turn_id),
                )
            }
        } else {
            false
        };

        if !valid_live_turn {
            let _ = self.db.append_journal_event(
                Some(&caller_local_tid),
                "codex.tool_call.rejected_stale_binding",
                &serde_json::json!({
                    "binding": binding,
                    "tool": req.tool,
                    "cancelled_turn": is_cancelled_turn,
                    "has_unconfirmed_cancel": has_unconfirmed_cancel,
                })
                .to_string(),
                now,
            );
            let err_resp = CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 409,
                "error": "stale_turn_binding",
                "message": "rejected dynamic tool call from cancelled or inactive turn",
                "caller_thread_id": caller_local_tid,
                "turn_id": req.turn_id,
                "call_id": req.call_id,
            }));
            self.send_codex_dynamic_tool_reply(&rpc, &req.request_key, &err_resp);
            return;
        }

        let Some(caller_meta) = self
            .db
            .get_thread_metadata(&caller_local_tid, now)
            .ok()
            .flatten()
        else {
            let err_resp = CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 404,
                "error": "caller_thread_missing",
                "message": "caller thread metadata missing from SQLite",
            }));
            self.send_codex_dynamic_tool_reply(&rpc, &req.request_key, &err_resp);
            return;
        };

        let caller = VerifiedToolCaller::for_codex(
            caller_local_tid.clone(),
            binding.native_thread_id.clone(),
            caller_meta.workspace_id,
        );
        if self.try_dispatch_remote_codex_tool(
            &caller,
            req.tool.trim(),
            &req.arguments,
            rpc.clone(),
            req.request_key.clone(),
            now,
        ) {
            return;
        }
        let response = if req.tool.trim() == "thread_watch" {
            self.handle_thread_watch_tool(&caller, &req.arguments, now)
        } else {
            let base = execute_dynamic_tool_call(&mut self.db, &caller, &req.tool, &req.arguments, now);
            if req.tool.trim() == "delegate_start" {
                self.maybe_dispatch_registered_delegation(&caller, &req.arguments, base, now)
            } else {
                base
            }
        };

        let _ = self.db.append_journal_event(
            Some(&caller_local_tid),
            "codex.tool_call.handled",
            &serde_json::json!({
                "binding": binding,
                "tool": req.tool,
                "success": response.success,
            })
            .to_string(),
            now,
        );

        self.send_codex_dynamic_tool_reply(&rpc, &req.request_key, &response);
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
                if self
                    .cancelled_codex_turns
                    .get(&local_tid)
                    .is_some_and(|turns| turns.contains(&turn_id))
                {
                    return;
                }
                let has_unconfirmed_cancel = self
                    .codex_cancelled_unconfirmed_launches
                    .get(&local_tid)
                    .copied()
                    .unwrap_or(0)
                    > 0;
                if has_unconfirmed_cancel {
                    // R-018 race guard: while an aborted `turn/start` RPC reply is still in flight,
                    // ignore ambiguous `TurnStarted` notifications so an old cancelled turn cannot
                    // clobber a newly re-submitted turn's `turn_id` before `CodexTurnStarted` confirms it.
                    let matches_confirmed_active = self.active_turns.get(&local_tid).is_some_and(
                        |t| !t.turn_id.trim().is_empty() && t.turn_id == turn_id,
                    );
                    if !matches_confirmed_active {
                        return;
                    }
                }
                if let Some(active) = self.active_turns.get(&local_tid)
                    && !active.turn_id.trim().is_empty()
                    && active.turn_id != turn_id
                {
                    return;
                }
                self.codex_hosted_threads.insert(local_tid.clone());
                self.interrupting_turns.remove(&local_tid);
                let summary = "Codex 正在执行回合…".to_string();
                let (metrics, conn_gen) = if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.turn_id = turn_id.clone();
                    turn.started_at = Instant::now();
                    turn.last_elapsed_secs = 0;
                    turn.last_action_summary = summary.clone();
                    turn.turn_metrics.elapsed_secs = Some(0);
                    turn.pending_file_previews.clear();
                    turn.confirmed_file_changes.clear();
                    (turn.turn_metrics.clone(), Some(turn.connection_generation))
                } else {
                    (
                        TurnMetrics {
                            elapsed_secs: Some(0),
                            ..TurnMetrics::empty()
                        },
                        self.codex_client.as_ref().map(CodexClient::connection_generation),
                    )
                };
                if !turn_id.trim().is_empty() {
                    let acceptance = NativeAcceptanceEvidence::Codex {
                        native_thread_id: native_tid.clone(),
                        turn_id: turn_id.clone(),
                        connection_generation: conn_gen,
                    };
                    self.complete_in_flight_watch_wake_delivered(&local_tid, &acceptance, now);
                }
                let state = ThreadRunState::Running {
                    action_summary: summary,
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
                self.codex_hosted_threads.insert(local_tid.clone());
                match &item {
                    CodexThreadItem::Other { item_type, .. }
                        if item_type == "contextCompaction" =>
                    {
                        self.compacting_threads.insert(local_tid.clone());
                    }
                    CodexThreadItem::CollabAgentToolCall { id, .. } => {
                        self.active_background_tasks
                            .entry(local_tid.clone())
                            .or_default()
                            .insert(id.clone());
                    }
                    _ => {}
                }
                if let CodexThreadItem::FileChange {
                    ref id,
                    ref changes,
                    ..
                } = item
                    && !changes.is_empty()
                    && let Some(turn) = self.active_turns.get_mut(&local_tid)
                {
                    let previews: Vec<UnifiedDiffFile> = changes
                        .iter()
                        .filter(|c| !c.path.trim().is_empty())
                        .map(|c| UnifiedDiffFile::from_unified_diff(c.path.clone(), &c.diff, false))
                        .collect();
                    turn.pending_file_previews.insert(id.clone(), previews);
                }
                if let Some(summary) = item.running_action_summary() {
                    self.update_running_action_summary(&local_tid, summary, now);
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
                let latest_summary = if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    let buf = turn.in_flight_reasoning.entry(item_id.clone()).or_default();
                    buf.push_str(&delta);
                    buf.lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .map(|l| format!("思考：{}", l.trim()))
                } else {
                    (!delta.trim().is_empty()).then(|| format!("思考：{}", delta.trim()))
                };
                if let Some(summary) = latest_summary {
                    self.update_running_action_summary(&local_tid, summary, now);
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
            CodexEvent::FileChangePatchUpdated {
                thread_id: native_tid,
                item_id,
                changes,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                // Patch updates before item completion are unconfirmed previews only: update the
                // in-progress tool card & approval preview cache, never the right-panel "改动" tab.
                let previews: Vec<UnifiedDiffFile> = changes
                    .iter()
                    .filter(|c| !c.path.trim().is_empty())
                    .map(|c| UnifiedDiffFile::from_unified_diff(c.path.clone(), &c.diff, false))
                    .collect();
                if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.pending_file_previews
                        .insert(item_id.clone(), previews.clone());
                }
                if !previews.is_empty() {
                    let action_summary = match previews.as_slice() {
                        [single] => format!("编辑 {}", single.path),
                        [first, rest @ ..] => {
                            format!("编辑 {} 等 {} 个文件", first.path, rest.len() + 1)
                        }
                        [] => "应用文件改动…".to_string(),
                    };
                    self.update_running_action_summary(&local_tid, action_summary, now);
                    let summary = match previews.as_slice() {
                        [single] => format!("修改 {}", single.path),
                        [first, rest @ ..] => {
                            format!("修改 {} 等 {} 个文件", first.path, rest.len() + 1)
                        }
                        [] => "文件改动".to_string(),
                    };
                    let tool_item = TranscriptItem::tool_call(ToolCallRecord {
                        id: item_id,
                        category: ToolCategory::Edit,
                        tool_name: "edit".to_string(),
                        summary,
                        status: ToolStatus::Running,
                        line_count: None,
                        duration_ms: None,
                        payload: ToolPayload::Diff { files: previews },
                        expanded: false,
                    });
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &tool_item, now)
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
            }
            CodexEvent::ItemCompleted {
                thread_id: native_tid,
                item,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                match &item {
                    CodexThreadItem::Other { item_type, .. }
                        if item_type == "contextCompaction" =>
                    {
                        self.compacting_threads.remove(&local_tid);
                    }
                    CodexThreadItem::CollabAgentToolCall { id, .. } => {
                        if let Some(tasks) = self.active_background_tasks.get_mut(&local_tid) {
                            tasks.remove(id);
                            if tasks.is_empty() {
                                self.active_background_tasks.remove(&local_tid);
                            }
                        }
                    }
                    _ => {}
                }
                let item_id = item.id().to_string();
                let accumulated = self.active_turns.get_mut(&local_tid).and_then(|turn| {
                    turn.pending_file_previews.remove(&item_id);
                    turn.in_flight_text
                        .remove(&item_id)
                        .or_else(|| turn.in_flight_reasoning.remove(&item_id))
                        .or_else(|| turn.in_flight_tool_output.remove(&item_id))
                });
                let confirmed_from_item: Option<Vec<UnifiedDiffFile>> = match &item {
                    CodexThreadItem::FileChange {
                        status, changes, ..
                    } if *status == ToolStatus::Succeeded || *status == ToolStatus::Running => {
                        let parsed: Vec<UnifiedDiffFile> = changes
                            .iter()
                            .filter(|c| !c.path.trim().is_empty())
                            .map(|c| {
                                UnifiedDiffFile::from_unified_diff(c.path.clone(), &c.diff, true)
                            })
                            .collect();
                        (!parsed.is_empty()).then_some(parsed)
                    }
                    _ => None,
                };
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
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                if let Some(confirmed_files) = confirmed_from_item {
                    let (merged, changed) = if let Some(turn) = self.active_turns.get_mut(&local_tid)
                    {
                        let next = merge_confirmed_diff_files(
                            &turn.confirmed_file_changes,
                            &confirmed_files,
                        );
                        let diff_changed = turn.confirmed_file_changes != next;
                        turn.confirmed_file_changes = next.clone();
                        (next, diff_changed)
                    } else {
                        let existing = self
                            .db
                            .load_thread_turn_changes(&local_tid)
                            .unwrap_or_default();
                        let next = merge_confirmed_diff_files(&existing, &confirmed_files);
                        let diff_changed = existing != next;
                        (next, diff_changed)
                    };
                    if changed && !merged.is_empty() {
                        let _ = self.db.update_thread_turn_changes(
                            &local_tid,
                            &merged,
                            Some(true),
                            now,
                        );
                        self.emit(CoreEvent::TurnChangesUpdated {
                            thread_id: local_tid,
                            changes: merged,
                        });
                    }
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
                        if let Some(turn) = self.active_turns.get(&local_tid) {
                            let waiting_in_db = self
                                .db
                                .get_thread_metadata(&local_tid, now)
                                .ok()
                                .flatten()
                                .is_some_and(|m| {
                                    m.state == ThreadRunState::NeedsAttention
                                        && !m.has_pending_interactions()
                                });
                            waiting_in_db.then(|| ThreadRunState::Running {
                                action_summary: turn.last_action_summary.clone(),
                            })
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
                let is_cancelled_turn = self
                    .cancelled_codex_turns
                    .get(&local_tid)
                    .is_some_and(|turns| turns.contains(&turn_id));
                if let Some(active) = self.active_turns.get(&local_tid) {
                    let mismatched_turn = !active.turn_id.trim().is_empty()
                        && !turn_id.trim().is_empty()
                        && active.turn_id != turn_id;
                    if is_cancelled_turn || mismatched_turn {
                        // Stale completion from a previously stopped turn must never clobber a
                        // newer active turn on the same thread (`R-018`).
                        return;
                    }
                }
                let finished_turn = self.active_turns.remove(&local_tid);
                if finished_turn.is_some() {
                    let _ = self.pending_turn_launches.cancel(&local_tid);
                }
                let finished_conn_gen = finished_turn.as_ref().map(|t| t.connection_generation);
                if !turn_id.trim().is_empty() {
                    let acceptance = NativeAcceptanceEvidence::Codex {
                        native_thread_id: native_tid.clone(),
                        turn_id: turn_id.clone(),
                        connection_generation: finished_conn_gen,
                    };
                    self.complete_in_flight_watch_wake_delivered(&local_tid, &acceptance, now);
                }
                self.compacting_threads.remove(&local_tid);
                self.interrupting_turns.remove(&local_tid);
                self.active_background_tasks.remove(&local_tid);
                if !turn_id.trim().is_empty() {
                    self.last_completed_turn_ids
                        .insert(local_tid.clone(), turn_id.clone());
                }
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

                // R-008: on Failed/Interrupted turns, settle any lingering ToolStatus::Running cards
                // and clear pending ServerRequests bound to this terminated turn_id.
                if matches!(
                    status,
                    CodexTurnStatus::Failed | CodexTurnStatus::Interrupted
                ) {
                    self.settle_running_tools_for_thread(&local_tid, now);
                    let turn_pending_ids: Vec<(String, String)> = self
                        .pending_server_requests
                        .iter()
                        .filter(|(_, p)| {
                            p.local_thread_id == local_tid
                                && p.request.turn_id() == Some(turn_id.as_str())
                        })
                        .map(|(iid, p)| (iid.clone(), p.request_key.clone()))
                        .collect();
                    let settle_reason = if status == CodexTurnStatus::Interrupted {
                        "已随回合取消结清"
                    } else {
                        "已随回合失败结清"
                    };
                    for (interaction_id, request_key) in turn_pending_ids {
                        self.pending_server_requests.remove(&interaction_id);
                        if let Some(ref client) = self.codex_client {
                            client.cancel_pending_server_request(&request_key);
                        }
                        if let Ok(Some((updated_thread, resolution))) = self.db.resolve_interaction(
                            &local_tid,
                            &interaction_id,
                            InteractionResolveAction::Settle {
                                reason: settle_reason.to_string(),
                            },
                            now,
                        ) {
                            self.emit(CoreEvent::InteractionResolved {
                                updated_thread,
                                interaction_id,
                                resolution,
                            });
                        }
                    }
                }

                // R-008: preserve NeedsAttention if any unresolved pending interactions remain.
                let has_pending_interactions = self
                    .db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .is_some_and(|meta| meta.has_pending_interactions());
                let final_state = if has_pending_interactions {
                    ThreadRunState::NeedsAttention
                } else {
                    match status {
                        CodexTurnStatus::Completed => ThreadRunState::Completed,
                        CodexTurnStatus::Interrupted | CodexTurnStatus::Failed => {
                            ThreadRunState::Idle
                        }
                        CodexTurnStatus::InProgress => ThreadRunState::Idle,
                    }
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
                    if !has_pending_interactions {
                        self.record_delegation_terminal_for_child(
                            &local_tid,
                            DelegationPhase::Failed,
                            Some(&msg),
                            now,
                        );
                        self.on_target_thread_terminal(
                            &local_tid,
                            WatchTerminalOutcome::Failed,
                            Some(&msg),
                            now,
                        );
                    }
                    self.persist_and_emit_notice(
                        &local_tid,
                        "codex-turn-failed",
                        format!("Codex 回合失败：{msg}"),
                        now,
                    );
                } else if !has_pending_interactions {
                    match status {
                        CodexTurnStatus::Completed => {
                            if !turn_id.trim().is_empty() {
                                self.record_delegation_accepted_for_child(
                                    &local_tid,
                                    NativeAcceptanceEvidence::Codex {
                                        native_thread_id: native_tid.clone(),
                                        turn_id: turn_id.clone(),
                                        connection_generation: finished_conn_gen,
                                    },
                                    now,
                                );
                            }
                            self.record_delegation_terminal_for_child(
                                &local_tid,
                                DelegationPhase::Succeeded,
                                None,
                                now,
                            );
                            self.on_target_thread_terminal(
                                &local_tid,
                                WatchTerminalOutcome::Succeeded,
                                None,
                                now,
                            );
                        }
                        CodexTurnStatus::Interrupted => {
                            self.record_delegation_terminal_for_child(
                                &local_tid,
                                DelegationPhase::Cancelled,
                                Some("Codex 回合已中断"),
                                now,
                            );
                            self.on_target_thread_terminal(
                                &local_tid,
                                WatchTerminalOutcome::Cancelled,
                                Some("Codex 回合已中断"),
                                now,
                            );
                        }
                        CodexTurnStatus::Failed | CodexTurnStatus::InProgress => {}
                    }
                }
                if !has_pending_interactions {
                    self.drain_pending_watches_for_parent(&local_tid, now);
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
            CodexEvent::ServerRequestReceived(req) => {
                let Some(local_tid) = self.resolve_local_thread_id(&req.thread_id) else {
                    if let Some(ref client) = self.codex_client {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            req.build_cancel_response("未找到对应的本地会话"),
                        );
                    }
                    return;
                };
                let fallback_previews = req
                    .item_id()
                    .and_then(|iid| {
                        self.active_turns
                            .get(&local_tid)
                            .and_then(|t| t.pending_file_previews.get(iid))
                            .cloned()
                    })
                    .unwrap_or_default();
                let interaction_id = self.next_notice_id("srvreq");
                let (card, pending_ref) =
                    req.to_interaction_card(interaction_id.clone(), fallback_previews);
                let transcript_item =
                    TranscriptItem::interaction(format!("item-{interaction_id}"), card);
                match self.db.record_pending_interaction(
                    &local_tid,
                    &transcript_item,
                    pending_ref,
                    now,
                ) {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_server_requests.insert(
                            interaction_id,
                            PendingCodexServerRequest {
                                request_key: req.request_key.clone(),
                                local_thread_id: local_tid,
                                request: *req,
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(ref client) = self.codex_client {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                req.build_cancel_response("目标会话不存在"),
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(ref client) = self.codex_client {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                req.build_cancel_response("持久化交互卡失败"),
                            );
                        }
                        self.emit(CoreEvent::Error {
                            operation: "ServerRequestReceived".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            CodexEvent::DynamicToolCallRequested(req) => {
                self.handle_codex_dynamic_tool_call(*req, now);
            }
            CodexEvent::ServerRequestResolved {
                thread_id: native_tid,
                request_key,
                ..
            } => {
                if let Some(ref client) = self.codex_client {
                    client.cancel_pending_server_request(&request_key);
                }
                let matched_id = self
                    .pending_server_requests
                    .iter()
                    .find(|(_, p)| p.request_key == request_key)
                    .map(|(iid, _)| iid.clone());
                if let Some(interaction_id) = matched_id
                    && let Some(pending) = self.pending_server_requests.remove(&interaction_id)
                {
                    if let Ok(Some((updated_thread, resolution))) = self.db.resolve_interaction(
                        &pending.local_thread_id,
                        &interaction_id,
                        InteractionResolveAction::Settle {
                            reason: "服务端已结清该请求".to_string(),
                        },
                        now,
                    ) {
                        self.emit(CoreEvent::InteractionResolved {
                            updated_thread,
                            interaction_id,
                            resolution,
                        });
                    }
                } else if let Some(_local_tid) = self.resolve_local_thread_id(&native_tid) {
                    // Already resolved locally; idempotent no-op.
                }
            }
            CodexEvent::ServerRequestRejected {
                thread_id,
                method,
                reason,
                ..
            } => {
                let notice_text =
                    format!("暂未支持的服务端请求 `{method}`（已返回 -32601）：{reason}");
                let mut target_threads: Vec<String> = Vec::new();
                if let Some(ref ntid) = thread_id
                    && let Some(local_tid) = self.resolve_local_thread_id(ntid)
                {
                    target_threads.push(local_tid);
                }
                if target_threads.is_empty() {
                    target_threads = self.active_turns.keys().cloned().collect();
                }
                for local_tid in &target_threads {
                    self.persist_and_emit_notice(
                        local_tid,
                        "codex-srvreq-unsupported",
                        notice_text.clone(),
                        now,
                    );
                }
                if target_threads.is_empty() {
                    self.emit(CoreEvent::Error {
                        operation: format!("ServerRequest({method})"),
                        message: notice_text,
                    });
                }
            }
            CodexEvent::TurnDiffUpdated {
                thread_id: native_tid,
                diff,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                let parsed = UnifiedDiffFile::parse_multi_file_unified_diff(&diff, true);
                let is_explicit_clear = diff.trim().is_empty();
                if parsed.is_empty() && !is_explicit_clear {
                    // Never project diffs whose paths/hunks cannot be confirmed from the event.
                    return;
                }
                let changed = if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    let diff_changed = turn.confirmed_file_changes != parsed;
                    turn.confirmed_file_changes = parsed.clone();
                    diff_changed
                } else {
                    let existing = self
                        .db
                        .load_thread_turn_changes(&local_tid)
                        .unwrap_or_default();
                    existing != parsed
                };
                // R-009: strictly ignore duplicate identical turn/diff/updated payloads so
                // SQLite `has_unread_changes` is not re-set after the user already viewed it.
                if changed {
                    let _ = self.db.update_thread_turn_changes(
                        &local_tid,
                        &parsed,
                        Some(!parsed.is_empty()),
                        now,
                    );
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "codex.turn.diff_updated",
                        &serde_json::json!({ "file_count": parsed.len() }).to_string(),
                        now,
                    );
                    self.emit(CoreEvent::TurnChangesUpdated {
                        thread_id: local_tid,
                        changes: parsed,
                    });
                }
            }
            CodexEvent::TransportClosed {
                reason,
                recent_stderr,
            } => {
                self.handle_codex_disconnect(reason, recent_stderr, now);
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
                origin,
                references,
            } => {
                // M4-09 / WO-032: User-visible transcript retains raw user text alongside
                // structured `references` chips; Harness receives lightweight short-label +
                // canonical URI on-demand reference hints only.
                let harness_prompt = format_prompt_with_thread_references(&content, &references);
                match self.db.submit_prompt_with_references(
                    &workspace_id,
                    thread_id.as_deref(),
                    &content,
                    harness,
                    model_id.as_deref(),
                    thinking_level,
                    &origin,
                    &references,
                    now,
                ) {
                    Ok((thread, user_item, created_new_thread)) => {
                        let submitted_thread = thread.clone();
                        let had_stale_recovery = self
                            .pending_disconnect_checks
                            .remove(&submitted_thread.id)
                            .is_some()
                            | self
                                .pending_disconnect_retries
                                .remove(&submitted_thread.id)
                                .is_some();
                        if had_stale_recovery {
                            self.emit(CoreEvent::DisconnectRecoveryResolved {
                                thread_id: submitted_thread.id.clone(),
                                accepted_by_native: false,
                                message: "已发起新回合，旧断连核对已清除".to_string(),
                            });
                        }
                        self.emit(CoreEvent::PromptSubmitted {
                            thread,
                            user_item,
                            created_new_thread,
                            origin,
                        });
                        self.enqueue_and_dispatch_prompt(
                            submitted_thread,
                            harness_prompt,
                            model_id,
                            thinking_level,
                            now,
                        );
                    }
                    Err(err) => self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.to_string(),
                    }),
                }
                return;
            }
            UiCommand::StopTurn { thread_id } => {
                self.record_delegation_terminal_for_child(
                    &thread_id,
                    DelegationPhase::Cancelled,
                    Some("会话回合已主动中止"),
                    now,
                );
                let _ = cancel_undelivered_watches_for_target(
                    &mut self.db,
                    &thread_id,
                    "目标会话已主动取消",
                    now,
                );
                let active_turn = self.active_turns.remove(&thread_id);
                let _cancelled_launch = self.pending_turn_launches.cancel(&thread_id);
                if let Some(ref turn) = active_turn {
                    if !turn.turn_id.trim().is_empty() {
                        self.cancelled_codex_turns
                            .entry(thread_id.clone())
                            .or_default()
                            .insert(turn.turn_id.clone());
                    } else {
                        *self
                            .codex_cancelled_unconfirmed_launches
                            .entry(thread_id.clone())
                            .or_insert(0) += 1;
                    }
                }
                let active_pi_turn = self.active_pi_turns.remove(&thread_id);
                // R-014 Note 1: flush in-flight agy streamed thought/text to SQLite BEFORE
                // removing `active_agy_turns` so partial output before StopTurn is never lost.
                self.flush_agy_thought_block(&thread_id, now);
                self.flush_agy_text_block(&thread_id, now);
                let active_agy_turn = self.active_agy_turns.remove(&thread_id);
                // R-010: drop any mid-reclaim buffered prompts belonging to the stopped thread.
                let removed_codex_queued = self
                    .codex_lifecycle
                    .remove_queued_prompts(|p| p.thread.id == thread_id);
                if removed_codex_queued > 0 {
                    let remaining = self.codex_lifecycle.queued_prompt_count();
                    self.emit_reclaim_report(
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        if remaining == 0 {
                            "已取消回收暂存消息，继续等待旧进程归零…".to_string()
                        } else {
                            format!(
                                "已取消当前会话暂存消息，回收队列仍余 {remaining} 条待发消息…"
                            )
                        },
                    );
                }
                let removed_pi_queued = self
                    .pi_lifecycles
                    .get_mut(&thread_id)
                    .map_or(0, |q| q.remove_queued_prompts(|p| p.thread.id == thread_id));
                if removed_pi_queued > 0 {
                    let remaining = self.total_pi_queued_prompts();
                    self.emit_pi_reclaim_report(
                        Some(&thread_id),
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        if remaining == 0 {
                            "已取消 Pi 回收暂存消息，继续等待旧进程归零…".to_string()
                        } else {
                            format!(
                                "已取消当前 Pi 会话暂存消息，回收队列仍余 {remaining} 条待发消息…"
                            )
                        },
                        false,
                    );
                }
                let removed_agy_queued = self
                    .agy_lifecycles
                    .get_mut(&thread_id)
                    .map_or(0, |q| q.remove_queued_prompts(|p| p.thread.id == thread_id));
                if removed_agy_queued > 0 {
                    let remaining = self.total_agy_queued_prompts();
                    self.emit_agy_reclaim_report(
                        Some(&thread_id),
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        if remaining == 0 {
                            "已取消 agy 回收暂存消息，继续等待旧进程归零…".to_string()
                        } else {
                            format!(
                                "已取消当前 agy 会话暂存消息，回收队列仍余 {remaining} 条待发消息…"
                            )
                        },
                        false,
                    );
                }
                let removed_queued = removed_codex_queued + removed_pi_queued + removed_agy_queued;
                let pending_ids: Vec<String> = self
                    .pending_server_requests
                    .iter()
                    .filter(|(_, p)| p.local_thread_id == thread_id)
                    .map(|(iid, _)| iid.clone())
                    .collect();
                for interaction_id in &pending_ids {
                    if let Some(pending) = self.pending_server_requests.remove(interaction_id)
                        && let Some(ref client) = self.codex_client
                    {
                        let _ = client.reply_server_request(
                            &pending.request_key,
                            pending.request.build_cancel_response("已随回合取消结清"),
                        );
                    }
                }
                let pending_pi_ids: Vec<String> = self
                    .pending_pi_interactions
                    .iter()
                    .filter(|(_, p)| p.local_thread_id == thread_id)
                    .map(|(iid, _)| iid.clone())
                    .collect();
                for interaction_id in &pending_pi_ids {
                    if let Some(pending) = self.pending_pi_interactions.remove(interaction_id)
                        && let Some(client) = self.pi_clients.get(&thread_id)
                    {
                        let _ = client
                            .respond_extension_ui(pending.request.build_cancel_response());
                    }
                }
                let pending_agy_ids: Vec<String> = self
                    .pending_agy_interactions
                    .iter()
                    .filter(|(_, p)| p.local_thread_id == thread_id)
                    .map(|(iid, _)| iid.clone())
                    .collect();
                for interaction_id in &pending_agy_ids {
                    if let Some(pending) = self.pending_agy_interactions.remove(interaction_id)
                        && let Some(client) = self.agy_clients.get(&thread_id)
                    {
                        let cancel = match &pending.kind {
                            PendingAgyInteractionKind::Permission(_) => {
                                AgyPermissionRequest::cancel_response()
                            }
                            PendingAgyInteractionKind::Elicitation(_) => {
                                AgyElicitationRequest::cancel_response()
                            }
                        };
                        let _ = client.reply_server_request(&pending.request_key, cancel);
                    }
                }
                if let Some(ref turn) = active_turn
                    && !turn.turn_id.trim().is_empty()
                    && let Some(ref client) = self.codex_client
                    && client
                        .turn_interrupt(&turn.native_thread_id, &turn.turn_id)
                        .is_ok()
                {
                    self.interrupting_turns
                        .insert(thread_id.clone(), turn.turn_id.clone());
                }
                if let Some(client) = self.pi_clients.get(&thread_id) {
                    let _ = client.cancel_all_pending_extension_ui();
                    if active_pi_turn.is_some() || !pending_pi_ids.is_empty() {
                        // R-012: record the aborted turn token so a late `AgentEnd` from the
                        // aborted turn cannot delete or clobber a newly started `ActivePiTurn`.
                        if let Some(ref stopped_pi) = active_pi_turn {
                            self.pi_aborted_turn_tokens
                                .entry(thread_id.clone())
                                .or_default()
                                .push_back((stopped_pi.turn_token, stopped_pi.agent_started));
                        }
                        let _ = client.abort();
                    }
                    self.touch_pi_activity(&thread_id);
                }
                if let Some(client) = self.agy_clients.get(&thread_id) {
                    let _ = client.cancel_all_pending_server_requests();
                    if active_agy_turn.is_some() || !pending_agy_ids.is_empty() {
                        if let Some(ref stopped_agy) = active_agy_turn {
                            let aborted = self
                                .agy_aborted_prompt_ids
                                .entry(thread_id.clone())
                                .or_default();
                            aborted.extend(stopped_agy.in_flight_prompt_ids.iter().copied());
                        }
                        if let Some(sid) = self.agy_session_ids.get(&thread_id) {
                            let _ = client.session_cancel(sid);
                        }
                    }
                    self.touch_agy_activity(&thread_id);
                }
                if active_agy_turn.is_some() {
                    self.settle_running_tools_for_thread(&thread_id, now);
                }
                let settled =
                    self.settle_thread_pending_interactions(&thread_id, "已随回合取消结清", now);
                let force_stop = active_turn.is_some()
                    || active_pi_turn.is_some()
                    || active_agy_turn.is_some()
                    || !settled.is_empty()
                    || removed_queued > 0;
                match self.db.stop_turn_with_force(&thread_id, force_stop, now) {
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
                self.drain_pending_watches_for_parent(&thread_id, now);
                return;
            }
            UiCommand::ResolveApproval {
                thread_id,
                interaction_id,
                approved,
                note,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::Approval { approved, note },
                    now,
                );
                return;
            }
            UiCommand::ResolveQuestion {
                thread_id,
                interaction_id,
                selected_options,
                free_text,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::Question {
                        selected_options,
                        free_text,
                    },
                    now,
                );
                return;
            }
            UiCommand::CancelQuestion {
                thread_id,
                interaction_id,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::CancelQuestion,
                    now,
                );
                return;
            }
            UiCommand::MarkChangesRead { thread_id } => {
                if let Err(err) = self.db.mark_thread_changes_read(&thread_id) {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.to_string(),
                    });
                }
                return;
            }
            UiCommand::RefreshModels { harness } => {
                if harness == HarnessKind::Codex {
                    // R-010: never bypass the serial lifecycle queue during an in-flight reclaim.
                    if self.codex_lifecycle.is_reclaiming() {
                        let msg =
                            "Codex 空闲回收正在进行中，暂不可刷新模型列表，请待旧进程退出后再试"
                                .to_string();
                        self.emit_reclaim_report(ReclaimPhase::Reclaiming, Vec::new(), msg.clone());
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: msg,
                        });
                        return;
                    }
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
                } else if harness == HarnessKind::Pi {
                    if let Some(live_tid) = self.pi_clients.keys().next().cloned() {
                        if let Some(client) = self.pi_clients.remove(&live_tid) {
                            self.refresh_pi_catalog_from(&client);
                            self.pi_clients.insert(live_tid, client);
                        }
                    } else if let Some(ref factory) = self.pi_factory {
                        let req = PiSessionLaunchRequest {
                            local_thread_id: "__pi-catalog-probe__".to_string(),
                            cwd: None,
                            session_file: None,
                            append_system_prompt: None,
                            env: Vec::new(),
                        };
                        match factory(&req) {
                            Ok(mut probe) => {
                                self.refresh_pi_catalog_from(&probe);
                                let _ = probe.shutdown(Duration::from_secs(2));
                            }
                            Err(err) => self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: err.message,
                            }),
                        }
                    }
                } else if harness == HarnessKind::Agy {
                    if self
                        .agy_lifecycles
                        .values()
                        .any(ProcessLifecycleQueue::is_reclaiming)
                    {
                        let msg =
                            "agy 空闲回收正在进行中，暂不可刷新模型列表，请待旧进程退出后再试"
                                .to_string();
                        self.emit_agy_reclaim_report(
                            None,
                            ReclaimPhase::Reclaiming,
                            Vec::new(),
                            msg.clone(),
                            false,
                        );
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: msg,
                        });
                        return;
                    }
                    if let Some(live_tid) = self.agy_config_options.keys().next().cloned() {
                        let opts = self
                            .agy_config_options
                            .get(&live_tid)
                            .cloned()
                            .unwrap_or_default();
                        let avail = self
                            .agy_available_models
                            .get(&live_tid)
                            .cloned()
                            .unwrap_or_default();
                        let _ = self.emit_agy_catalog(&opts, &avail, None);
                    } else if let Some(ref factory) = self.agy_factory {
                        let cwd = std::env::current_dir().ok();
                        let cwd_str = cwd
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| ".".to_string());
                        let req = AgySessionLaunchRequest {
                            local_thread_id: "__agy-catalog-probe__".to_string(),
                            cwd,
                            env: Vec::new(),
                        };
                        match factory(&req) {
                            Ok(mut probe) => {
                                let res = probe
                                    .initialize()
                                    .and_then(|_| probe.session_new(&cwd_str, &[]));
                                let _ = probe.shutdown(Duration::from_secs(2));
                                match res {
                                    Ok(open_res) => {
                                        let _ = self.emit_agy_catalog(
                                            &open_res.config_options,
                                            &open_res.available_models,
                                            open_res.current_model_id.as_deref(),
                                        );
                                    }
                                    Err(err) => self.emit(CoreEvent::Error {
                                        operation: op.to_string(),
                                        message: err.message,
                                    }),
                                }
                            }
                            Err(err) => self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: err.message,
                            }),
                        }
                    }
                }
                return;
            }
            UiCommand::SetAgySessionMode { thread_id, mode_id } => {
                let Some(thread) = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                else {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!("thread '{thread_id}' not found"),
                    });
                    return;
                };
                if thread.harness != HarnessKind::Agy || self.agy_factory.is_none() {
                    return;
                }
                let res = self
                    .ensure_agy_client_for_thread(&thread.id, &thread.workspace_id, None, now)
                    .and_then(|ensure| {
                        let client = self
                            .agy_clients
                            .get(&thread.id)
                            .ok_or_else(|| HarnessError::new("agy ACP 会话进程未就绪"))?;
                        client.session_set_mode(&ensure.session_id, &mode_id)
                    });
                match res {
                    Ok(()) => {
                        self.agy_current_modes
                            .insert(thread.id.clone(), mode_id.clone());
                        let _ = self.db.append_journal_event(
                            Some(&thread.id),
                            "agy.mode.set",
                            &serde_json::json!({ "mode_id": mode_id }).to_string(),
                            now,
                        );
                        self.emit(CoreEvent::SessionModeUpdated {
                            thread_id: thread.id,
                            mode_id,
                        });
                    }
                    Err(err) => self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.message,
                    }),
                }
                return;
            }
            UiCommand::SampleMemoryTelemetry => {
                self.sample_and_emit_memory();
                return;
            }
            UiCommand::ReclaimIdleProcess { harness } => {
                self.handle_reclaim_idle_process(harness, now);
                return;
            }
            UiCommand::PreparePiSession { thread_id } => {
                self.handle_prepare_pi_session(thread_id, now);
                return;
            }
            UiCommand::CheckDisconnectRecovery { thread_id } => {
                self.handle_check_disconnect_recovery(thread_id, now);
                return;
            }
            UiCommand::ConfirmDisconnectRetry { thread_id } => {
                self.handle_confirm_disconnect_retry(thread_id, now);
                return;
            }
            UiCommand::DismissDisconnectRetry { thread_id } => {
                self.handle_dismiss_disconnect_retry(thread_id, now);
                return;
            }
            _ => {}
        }

        let result: Result<Option<CoreEvent>, String> = match cmd {
            UiCommand::LoadInitialState { thread_page_size } => self
                .db
                .load_initial_snapshot(thread_page_size, now)
                .map(|mut snap| {
                    snap.local_host_identity = Some(self.host_identity.summary());
                    if snap.peer_relay_url.is_none() {
                        snap.peer_relay_url = self.peer_relay_url.clone();
                    }
                    Some(CoreEvent::InitialStateLoaded(snap))
                })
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
            } => {
                self.close_active_remote_thread_view();
                match self.db.get_thread_metadata(&thread_id, now) {
                    Ok(Some(mut thread)) => {
                        if let Ok(Some(session_file)) =
                            self.db.get_thread_native_session_file(&thread_id)
                        {
                            self.emit(CoreEvent::NativeSessionFileUpdated {
                                thread_id: thread_id.clone(),
                                native_session_file: Some(session_file),
                            });
                        }
                        self.db
                            .load_transcript_tail(&thread_id, tail_limit)
                            .and_then(|tail_page| {
                                let draft = self.db.load_draft(Some(&thread_id))?;
                                thread.turn_changes =
                                    self.db.load_thread_turn_changes(&thread_id)?;
                                Ok(Some(CoreEvent::ThreadSelected {
                                    thread,
                                    tail_page,
                                    draft,
                                }))
                            })
                            .map_err(|e| e.to_string())
                    }
                    Ok(None) => Err(format!("thread '{thread_id}' not found")),
                    Err(e) => Err(e.to_string()),
                }
            }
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
            UiCommand::SaveDraft { payload } => {
                let draft_key = payload.draft_key.clone();
                let version = payload.version;
                let saved_len = payload.text.len();
                self.db
                    .save_draft(&payload, now)
                    .map(|applied| {
                        Some(CoreEvent::DraftSaved {
                            draft_key,
                            version,
                            saved_len,
                            applied,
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
                        let mut applied_live_pi = false;
                        if !self.active_pi_turns.contains_key(&thread_id)
                            && let Some(client) = self.pi_clients.get(&thread_id)
                        {
                            if let Some(ref mid) = model_id
                                && let Some((provider, id)) =
                                    split_pi_model_ref(mid, &self.pi_catalog)
                            {
                                let _ = client.set_model(&provider, &id);
                                applied_live_pi = true;
                            }
                            if let Some(level) = thinking_level {
                                let _ =
                                    client.set_thinking_level(pi_thinking_level_str(level));
                                applied_live_pi = true;
                            }
                        }
                        if applied_live_pi {
                            self.touch_pi_activity(&thread_id);
                        }
                        if !self.active_agy_turns.contains_key(&thread_id)
                            && let Some(sid) = self.agy_session_ids.get(&thread_id).cloned()
                        {
                            let _ = self.apply_agy_config_overrides(
                                &thread_id,
                                &sid,
                                model_id.as_deref(),
                                thinking_level,
                            );
                            self.touch_agy_activity(&thread_id);
                        }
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
            UiCommand::ExtractThreadReferenceExcerpt {
                target_draft_key,
                reference,
                max_bytes,
            } => {
                if reference.is_remote() {
                    self.dispatch_extract_remote_thread_reference_excerpt(
                        target_draft_key,
                        reference,
                        max_bytes,
                    );
                    Ok(None)
                } else {
                    let excerpt = self.extract_thread_reference_excerpt(
                        target_draft_key,
                        &reference,
                        max_bytes,
                        now,
                    );
                    Ok(Some(CoreEvent::ThreadReferenceExcerptReady(excerpt)))
                }
            }
            UiCommand::SetBackgroundHostMode { enabled } => self
                .db
                .set_background_host_mode(enabled, now)
                .map(|saved| Some(CoreEvent::BackgroundHostModeChanged { enabled: saved }))
                .map_err(|e| e.to_string()),
            UiCommand::GetLocalHostIdentity => Ok(Some(CoreEvent::LocalHostIdentityLoaded(
                self.host_identity.summary(),
            ))),
            UiCommand::GeneratePairingCode {
                display_name,
                endpoints,
                relay_url,
                ttl_ms,
            } => {
                let effective_endpoints = if !endpoints.is_empty() {
                    endpoints
                } else if self.peer_disable_direct_for_test {
                    Vec::new()
                } else if let Some(addr) = self.peer_shared.server_addr() {
                    vec![addr.to_string()]
                } else {
                    discover_local_interface_tailnet_ips()
                        .into_iter()
                        .take(2)
                        .map(|ip| match ip {
                            std::net::IpAddr::V4(v4) => format!("{v4}:41234"),
                            std::net::IpAddr::V6(v6) => format!("[{v6}]:41234"),
                        })
                        .collect()
                };
                let effective_relay = relay_url
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty())
                    .or_else(|| self.peer_relay_url.clone());
                self.pairing_nonces
                    .issue_pairing_code(
                        &self.host_identity,
                        display_name,
                        effective_endpoints,
                        effective_relay,
                        ttl_ms,
                        now,
                    )
                    .map(|issued| Some(CoreEvent::PairingCodeGenerated(issued)))
                    .map_err(|e| e.to_string())
            }
            UiCommand::ConsumePairingCode { code } => consume_peer_pairing_code_into_db(
                &mut self.db,
                self.host_identity.host_id(),
                &code,
                &self.pairing_nonces,
                now,
            )
            .and_then(|peer| {
                let _ = self.peer_trust_store.sync_from_db(&self.db)?;
                let peers = self.db.list_paired_peers(true)?;
                Ok(Some(CoreEvent::PeerPaired { peer, peers }))
            })
            .map_err(|e| e.to_string()),
            UiCommand::ListPairedPeers { include_revoked } => self
                .db
                .list_paired_peers(include_revoked)
                .map(|peers| Some(CoreEvent::PairedPeersLoaded(peers)))
                .map_err(|e| e.to_string()),
            UiCommand::SetPairedPeerRevoked { host_id, revoked } => self
                .db
                .set_paired_peer_revoked(&host_id, revoked, now)
                .map_err(|e| e.to_string())
                .and_then(|updated| {
                    if !updated {
                        return Err(format!("paired peer '{host_id}' not found"));
                    }
                    self.peer_trust_store
                        .sync_from_db(&self.db)
                        .map_err(|e| e.to_string())?;
                    let peers = self
                        .db
                        .list_paired_peers(true)
                        .map_err(|e| e.to_string())?;
                    Ok(Some(CoreEvent::PairedPeerRevocationUpdated {
                        host_id,
                        revoked,
                        peers,
                    }))
                }),
            UiCommand::RemovePairedPeer { host_id } => self
                .db
                .remove_paired_peer(&host_id)
                .map_err(|e| e.to_string())
                .and_then(|removed| {
                    if !removed {
                        return Err(format!("paired peer '{host_id}' not found"));
                    }
                    self.peer_trust_store
                        .sync_from_db(&self.db)
                        .map_err(|e| e.to_string())?;
                    self.peer_shared.clear_peer_active_transport(&host_id);
                    self.remote_views.clear_host_threads_page(&host_id);
                    if self
                        .remote_views
                        .active_view()
                        .is_some_and(|v| v.host_id == host_id)
                    {
                        self.close_active_remote_thread_view();
                    }
                    let peers = self
                        .db
                        .list_paired_peers(true)
                        .map_err(|e| e.to_string())?;
                    Ok(Some(CoreEvent::PairedPeerRemoved { host_id, peers }))
                }),
            UiCommand::SetSharedWorkspaceEnabled {
                project_id,
                shared_workspace_id,
                enabled,
            } => self
                .db
                .upsert_shared_workspace(
                    &project_id,
                    shared_workspace_id.as_deref(),
                    enabled,
                    now,
                )
                .and_then(|workspace| {
                    let workspaces = self.db.list_shared_workspaces(false)?;
                    Ok(Some(CoreEvent::SharedWorkspaceUpdated {
                        workspace,
                        workspaces,
                    }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::ListSharedWorkspaces { only_enabled } => self
                .db
                .list_shared_workspaces(only_enabled)
                .map(|workspaces| Some(CoreEvent::SharedWorkspacesLoaded(workspaces)))
                .map_err(|e| e.to_string()),
            UiCommand::StartPeerServer {
                addr,
                allow_loopback_for_test,
            } => self
                .start_peer_server(addr, allow_loopback_for_test)
                .map(|bound| {
                    Some(CoreEvent::PeerServerStarted {
                        host_id: self.host_identity.host_id().to_string(),
                        listen_addr: bound.to_string(),
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::StopPeerServer => {
                self.stop_peer_server();
                Ok(None)
            }
            UiCommand::SetPeerRelayUrl { relay_url } => self
                .db
                .set_peer_relay_url(relay_url.as_deref(), now)
                .map_err(|e| e.to_string())
                .and_then(|saved| {
                    self.peer_relay_url = saved.clone();
                    self.start_or_update_relay_registration()
                        .map_err(|e| e.to_string())?;
                    Ok(Some(CoreEvent::PeerRelayConfigUpdated { relay_url: saved }))
                }),
            UiCommand::LoadRemoteHostThreads {
                host_id,
                shared_workspace_id,
                search,
                cursor,
                limit,
            } => {
                self.dispatch_load_remote_host_threads(
                    &host_id,
                    shared_workspace_id,
                    search,
                    cursor,
                    limit,
                );
                Ok(None)
            }
            UiCommand::OpenRemoteThread {
                host_id,
                thread_id,
                shared_workspace_id,
                tail_limit,
                stream_queue_capacity,
            } => {
                self.dispatch_open_remote_thread(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    tail_limit,
                    stream_queue_capacity,
                );
                Ok(None)
            }
            UiCommand::CloseRemoteThread => {
                self.close_active_remote_thread_view();
                Ok(None)
            }
            UiCommand::SendRemoteThreadPrompt {
                host_id,
                thread_id,
                shared_workspace_id,
                content,
                references,
                draft_key,
                draft_version,
            } => {
                self.dispatch_send_remote_thread_prompt(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    content,
                    references,
                    draft_key,
                    draft_version,
                );
                Ok(None)
            }
            UiCommand::ReconcileRemoteDelegations { host_id } => {
                self.dispatch_reconcile_remote_delegations(&host_id, now);
                Ok(None)
            }
            UiCommand::SubmitPrompt { .. }
            | UiCommand::StopTurn { .. }
            | UiCommand::ResolveApproval { .. }
            | UiCommand::ResolveQuestion { .. }
            | UiCommand::CancelQuestion { .. }
            | UiCommand::MarkChangesRead { .. }
            | UiCommand::RefreshModels { .. }
            | UiCommand::SampleMemoryTelemetry
            | UiCommand::ReclaimIdleProcess { .. }
            | UiCommand::PreparePiSession { .. }
            | UiCommand::SetAgySessionMode { .. }
            | UiCommand::CheckDisconnectRecovery { .. }
            | UiCommand::ConfirmDisconnectRetry { .. }
            | UiCommand::DismissDisconnectRetry { .. }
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

    // -------------------------------------------------------------------------
    // M6-04 / M6-05: Symmetric Peer RPC server/client routing, cross-host watch
    // callbacks, disconnect reconciliation, and on-demand remote view streaming
    // -------------------------------------------------------------------------

    fn start_peer_server(
        &mut self,
        addr: SocketAddr,
        allow_loopback_for_test: bool,
    ) -> Result<SocketAddr, PeerError> {
        let acceptor = PeerMtlsAcceptor::new(
            &self.host_identity,
            Arc::new(self.peer_trust_store.clone()),
        )?;
        let backend = Arc::new(PeerRpcBackend::new(
            self.host_identity.host_id().to_string(),
            self.peer_control_client.clone(),
            self.subscriptions.clone(),
        ));
        let (bound_addr, metrics) =
            self.peer_net
                .start_server(addr, allow_loopback_for_test, acceptor, backend)?;
        self.peer_shared
            .set_server_state(Some(bound_addr), Some(metrics));
        Ok(bound_addr)
    }

    fn stop_peer_server(&mut self) {
        self.peer_net.stop_server();
        self.peer_shared.set_server_state(None, None);
    }

    fn stop_relay_registration(&mut self) {
        self.peer_net.stop_relay_registration();
        self.peer_shared.set_relay_state(RelayRegistrationState::Disabled);
    }

    fn start_or_update_relay_registration(&mut self) -> Result<(), PeerError> {
        let Some(relay_url) = self
            .peer_relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            self.stop_relay_registration();
            self.emit(CoreEvent::PeerRelayStatusUpdated {
                relay_url: None,
                connected: false,
                message: "未启用".into(),
            });
            return Ok(());
        };

        let acceptor = PeerMtlsAcceptor::new(
            &self.host_identity,
            Arc::new(self.peer_trust_store.clone()),
        )?;
        let backend = Arc::new(PeerRpcBackend::new(
            self.host_identity.host_id().to_string(),
            self.peer_control_client.clone(),
            self.subscriptions.clone(),
        ));
        if self.peer_shared.server_metrics().is_none() {
            self.peer_shared
                .set_server_state(self.peer_shared.server_addr(), Some(Arc::clone(backend.metrics())));
        }
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        self.peer_net.start_relay_registration(
            relay_url,
            self.peer_relay_tls.clone(),
            self.host_identity.clone(),
            acceptor,
            backend,
            move |state| {
                peer_shared.set_relay_state(state.clone());
                let _ = tx.send(WorkerAsyncResult::PeerRelayStateChanged(state));
            },
        )?;
        Ok(())
    }

    fn peer_mtls_connector(&self) -> PeerMtlsConnector {
        PeerMtlsConnector::new(
            self.host_identity.clone(),
            Arc::new(self.peer_trust_store.clone()),
        )
    }

    fn peer_dial_target_for_host(&self, host_id: &str) -> Result<PeerDialTarget, PeerRpcError> {
        let trimmed = host_id.trim();
        let peer = self
            .db
            .get_paired_peer(trimmed)
            .map_err(|err| PeerRpcError::new(500, "store_error", err.to_string()))?
            .ok_or_else(|| {
                PeerRpcError::transport(format!(
                    "remote host '{trimmed}' is not paired or is offline"
                ))
            })?;
        if peer.revoked {
            return Err(PeerRpcError::new(
                403,
                "peer_revoked",
                format!("remote host '{trimmed}' has been revoked"),
            ));
        }
        let relay_url = peer
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.peer_relay_url.clone());
        let has_direct = !self.peer_disable_direct_for_test && !peer.endpoints.is_empty();
        if !has_direct && relay_url.is_none() {
            return Err(PeerRpcError::transport(format!(
                "remote host '{trimmed}' has no reachable endpoints or configured relay_url"
            )));
        }
        Ok(PeerDialTarget {
            host_id: peer.host_id,
            endpoints: peer.endpoints,
            relay_url,
            relay_tls: self.peer_relay_tls.clone(),
            disable_direct: self.peer_disable_direct_for_test,
        })
    }

    fn authorize_shared_thread(
        &self,
        thread_id: &str,
        expected_shared_workspace_id: Option<&str>,
        now: i64,
    ) -> Result<(ThreadSummary, crate::peer::AuthorizedSharedWorkspace), Box<PeerRpcControlReply>> {
        let tid = validate_opaque_remote_id("thread_id", thread_id).map_err(|rej| {
            Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
        })?;
        let meta = match self.db.get_thread_metadata(&tid, now) {
            Ok(Some(m)) => m,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    404,
                    "not_found",
                    format!("thread '{tid}' not found"),
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        let auth_ws = match self
            .db
            .resolve_authorized_shared_workspace_for_project(&meta.workspace_id)
        {
            Ok(Some(ws)) => ws,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    403,
                    "workspace_not_shared",
                    format!("thread '{tid}' does not belong to an enabled shared workspace"),
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        if let Some(expected) = expected_shared_workspace_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let valid_expected =
                validate_opaque_remote_id("shared_workspace_id", expected).map_err(|rej| {
                    Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
                })?;
            if auth_ws.shared_workspace_id != valid_expected {
                return Err(Box::new(PeerRpcControlReply::err(
                    403,
                    "workspace_not_shared",
                    format!(
                        "thread '{tid}' does not belong to shared_workspace_id '{valid_expected}'"
                    ),
                )));
            }
        }
        Ok((meta, auth_ws))
    }

    fn handle_peer_rpc_call(
        &mut self,
        caller_host_id: &str,
        method: &str,
        params: serde_json::Value,
        now: i64,
    ) -> PeerRpcControlReply {
        if let Err(rej) = audit_remote_json_value(&params) {
            return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
        }
        let local_host_id = self.host_identity.host_id().to_string();
        let caller_principal = format!("peer:{caller_host_id}");

        match method {
            METHOD_LIST_SHARED_WORKSPACES => match self.db.list_authorized_shared_workspaces() {
                Ok(rows) => {
                    let workspaces: Vec<RemoteSharedWorkspaceInfo> = rows
                        .into_iter()
                        .map(|ws| RemoteSharedWorkspaceInfo {
                            shared_workspace_id: ws.shared_workspace_id,
                            name: ws.project_name,
                        })
                        .collect();
                    PeerRpcControlReply::ok(
                        serde_json::to_value(ListSharedWorkspacesResponse {
                            host_id: local_host_id,
                            workspaces,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    )
                }
                Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
            },
            METHOD_LIST_THREADS => {
                let req: ListRemoteThreadsParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref sw_id) = req.shared_workspace_id {
                    let valid = match validate_opaque_remote_id("shared_workspace_id", sw_id) {
                        Ok(v) => v,
                        Err(rej) => {
                            return PeerRpcControlReply::err(
                                rej.status_code,
                                rej.code,
                                rej.reason,
                            );
                        }
                    };
                    match self.db.resolve_authorized_shared_workspace(&valid) {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            return PeerRpcControlReply::err(
                                403,
                                "workspace_not_shared",
                                format!(
                                    "shared_workspace_id '{valid}' is not enabled in the shared workspace whitelist"
                                ),
                            );
                        }
                        Err(err) => {
                            return PeerRpcControlReply::err(500, "store_error", err.to_string());
                        }
                    }
                }
                let limit = req.limit.unwrap_or(20).clamp(1, 100);
                match self.db.list_shared_workspace_threads(
                    req.shared_workspace_id.as_deref(),
                    req.search.as_deref(),
                    req.cursor.as_deref(),
                    limit,
                    now,
                ) {
                    Ok(page) => {
                        let threads = page
                            .threads
                            .into_iter()
                            .map(|(sw_id, summary)| {
                                RemoteThreadSummary::from_local_summary(
                                    &local_host_id,
                                    &sw_id,
                                    &summary,
                                )
                            })
                            .collect();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(ListRemoteThreadsResponse {
                                host_id: local_host_id,
                                threads,
                                next_cursor: page.next_cursor,
                                has_more: page.has_more,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(400, "invalid_payload", err.to_string()),
                }
            }
            METHOD_READ_THREAD => {
                let req: ReadRemoteThreadParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_shared_thread(
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let view = req.view.trim().to_ascii_lowercase();
                let canonical_uri = format!("thread://{local_host_id}/{}", meta.id);
                if view == "result" {
                    let max_bytes = req
                        .max_bytes
                        .unwrap_or(DEFAULT_THREAD_READ_RESULT_MAX_BYTES)
                        .clamp(1, MAX_THREAD_READ_RESULT_MAX_BYTES);
                    match self.db.read_thread_result(&meta.id, max_bytes) {
                        Ok(rv) => PeerRpcControlReply::ok(serde_json::json!({
                            "ok": true,
                            "view": "result",
                            "host_id": local_host_id,
                            "thread_id": meta.id,
                            "uri": canonical_uri,
                            "title": meta.title,
                            "harness": meta.harness.code(),
                            "latest_seq": rv.latest_seq,
                            "max_bytes": rv.max_bytes,
                            "result": rv.result,
                        })),
                        Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                    }
                } else if view == "messages" {
                    if req.before_seq.is_some() && req.after_seq.is_some() {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            "before_seq and after_seq cannot be specified together",
                        );
                    }
                    let limit = req.limit.unwrap_or(20).clamp(1, 100);
                    let max_bytes = req
                        .max_bytes
                        .unwrap_or(DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES)
                        .clamp(1, MAX_THREAD_READ_MESSAGES_MAX_BYTES);
                    match self.db.read_thread_messages(
                        &meta.id,
                        req.before_seq,
                        req.after_seq,
                        limit,
                        max_bytes,
                    ) {
                        Ok(page) => PeerRpcControlReply::ok(serde_json::json!({
                            "ok": true,
                            "view": "messages",
                            "host_id": local_host_id,
                            "thread_id": meta.id,
                            "uri": canonical_uri,
                            "title": meta.title,
                            "harness": meta.harness.code(),
                            "earliest_seq": page.earliest_seq,
                            "latest_seq": page.latest_seq,
                            "next_before_seq": page.next_before_seq,
                            "next_after_seq": page.next_after_seq,
                            "has_more": page.has_more,
                            "total_bytes": page.total_bytes,
                            "max_bytes": page.max_bytes,
                            "truncated": page.truncated,
                            "messages": page.messages,
                        })),
                        Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                    }
                } else {
                    PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        format!("unsupported thread_read view '{}'", req.view),
                    )
                }
            }
            METHOD_DELEGATE_START => {
                let req: RemoteDelegateStartParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let request_id = match validate_opaque_remote_id("request_id", &req.request_id) {
                    Ok(v) => v,
                    Err(rej) => {
                        return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                    }
                };
                let shared_ws_id = match validate_opaque_remote_id(
                    "shared_workspace_id",
                    &req.shared_workspace_id,
                ) {
                    Ok(v) => v,
                    Err(rej) => {
                        return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                    }
                };
                let parent_tid = match req.parent_thread_id {
                    Some(ref p) => match validate_opaque_remote_id("parent_thread_id", p) {
                        Ok(v) => Some(v),
                        Err(rej) => {
                            return PeerRpcControlReply::err(
                                rej.status_code,
                                rej.code,
                                rej.reason,
                            );
                        }
                    },
                    None => None,
                };
                if req.prompt.trim().is_empty() {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "delegate_start prompt must not be empty",
                    );
                }
                let workspace = match self.db.resolve_authorized_shared_workspace(&shared_ws_id) {
                    Ok(Some(ws)) => ws,
                    Ok(None) => {
                        return PeerRpcControlReply::err(
                            403,
                            "workspace_not_shared",
                            format!(
                                "shared_workspace_id '{shared_ws_id}' is not enabled in the shared workspace whitelist"
                            ),
                        );
                    }
                    Err(err) => {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                };

                let computed_hash =
                    canonical_remote_delegate_payload_hash(&shared_ws_id, req.harness, &req.prompt);
                let payload_hash = req
                    .payload_hash
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or(computed_hash);

                let reg_req = RegisterDelegationRequest {
                    caller_principal: caller_principal.clone(),
                    request_id,
                    payload_hash,
                    parent_thread_id: None,
                    target_host_id: None,
                    workspace_id: workspace.project_id.clone(),
                    harness: req.harness,
                };
                let outcome = match register_delegation(&mut self.db, &reg_req, now) {
                    Ok(o) => o,
                    Err(err) => {
                        let code = if err.status_code() == 409 {
                            "idempotency_conflict"
                        } else {
                            "delegation_error"
                        };
                        return PeerRpcControlReply::err(err.status_code(), code, err.to_string());
                    }
                };

                match outcome {
                    RegisterDelegationOutcome::Deduplicated(existing) => {
                        let child_tid = existing.child_thread_id.clone();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteDelegateStartResponse {
                                host_id: local_host_id,
                                deduplicated: true,
                                delegation: existing,
                                child_thread_id: child_tid,
                                watch_id: None,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    RegisterDelegationOutcome::Created(created) => {
                        let effective_prompt =
                            format_prompt_with_thread_references(&req.prompt, &req.references);
                        let origin = SubmitOrigin::Delegation {
                            request_id: created.id.clone(),
                            // Remote parent thread lives on the caller host, not in local SQLite `threads`.
                            parent_thread_id: String::new(),
                        };
                        let (mut child_thread, user_item, created_new_thread) = match self
                            .db
                            .submit_prompt_with_references(
                                &workspace.project_id,
                                None,
                                &req.prompt,
                                req.harness,
                                req.model_id.as_deref(),
                                req.thinking_level,
                                &origin,
                                &req.references,
                                now,
                            ) {
                            Ok(triple) => triple,
                            Err(err) => {
                                let _ = mark_terminal(
                                    &mut self.db,
                                    &created.id,
                                    DelegationPhase::Failed,
                                    None,
                                    Some(&err.to_string()),
                                    now,
                                );
                                return PeerRpcControlReply::err(
                                    500,
                                    "dispatch_failed",
                                    err.to_string(),
                                );
                            }
                        };

                        if let Ok(dispatched) = mark_dispatching(
                            &mut self.db,
                            &created.id,
                            Some(&child_thread.id),
                            now,
                        ) {
                            child_thread.delegation_request_id = Some(dispatched.id.clone());
                            child_thread.delegation_phase = Some(dispatched.phase);
                            self.active_delegations_by_child
                                .insert(child_thread.id.clone(), created.id.clone());
                        }
                        self.emit(CoreEvent::PromptSubmitted {
                            thread: child_thread.clone(),
                            user_item,
                            created_new_thread,
                            origin,
                        });

                        let watch_id = if req.watch {
                            let timeout_ms = normalize_watch_timeout_ms(req.watch_timeout_ms)
                                .unwrap_or(crate::watch::DEFAULT_WATCH_TIMEOUT_MS);
                            let wid = self.next_notice_id("rwatch");
                            let sub = RemoteWatchSubscriber {
                                caller_host_id: caller_host_id.to_string(),
                                target_thread_id: child_thread.id.clone(),
                                notify_thread_id: parent_tid.unwrap_or_default(),
                                delegation_request_id: Some(created.id.clone()),
                                expires_at_ms: now.saturating_add(timeout_ms),
                            };
                            self.remote_watch_subscribers
                                .entry(child_thread.id.clone())
                                .or_default()
                                .push(sub);
                            Some(wid)
                        } else {
                            None
                        };

                        self.enqueue_and_dispatch_prompt(
                            child_thread.clone(),
                            effective_prompt,
                            req.model_id,
                            req.thinking_level,
                            now,
                        );

                        let latest_rec = get_delegation(&self.db, &created.id)
                            .ok()
                            .flatten()
                            .unwrap_or(created);
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteDelegateStartResponse {
                                host_id: local_host_id,
                                deduplicated: false,
                                delegation: latest_rec,
                                child_thread_id: Some(child_thread.id),
                                watch_id,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                }
            }
            METHOD_DELEGATE_RECONCILE => {
                let req: RemoteDelegateReconcileParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let request_id = match validate_opaque_remote_id("request_id", &req.request_id) {
                    Ok(v) => v,
                    Err(rej) => {
                        return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                    }
                };
                match get_delegation_by_key(&self.db, &caller_principal, &request_id) {
                    Ok(Some(existing)) => {
                        if existing.payload_hash != req.payload_hash.trim() {
                            return PeerRpcControlReply::err(
                                409,
                                "idempotency_conflict",
                                format!(
                                    "409 Conflict: ({caller_principal}, {request_id}) exists with a different payload_hash"
                                ),
                            );
                        }
                        let child_tid = existing.child_thread_id.clone();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteDelegateReconcileResponse {
                                host_id: local_host_id,
                                found: true,
                                delegation: Some(existing),
                                child_thread_id: child_tid,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Ok(None) => PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteDelegateReconcileResponse {
                            host_id: local_host_id,
                            found: false,
                            delegation: None,
                            child_thread_id: None,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => {
                        PeerRpcControlReply::err(err.status_code(), "store_error", err.to_string())
                    }
                }
            }
            METHOD_DELEGATE_STATUS => {
                let req: RemoteDelegateStatusParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref del_id) = req.delegation_id {
                    match get_delegation(&self.db, del_id) {
                        Ok(Some(rec)) if rec.caller_principal == caller_principal => {
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": rec,
                            }))
                        }
                        Ok(Some(_)) => PeerRpcControlReply::err(
                            403,
                            "forbidden",
                            "delegation belongs to a different peer caller",
                        ),
                        Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            format!("delegation '{del_id}' not found"),
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else if let Some(ref req_id) = req.request_id {
                    match get_delegation_by_key(&self.db, &caller_principal, req_id) {
                        Ok(Some(rec)) => PeerRpcControlReply::ok(serde_json::json!({
                            "ok": true,
                            "host_id": local_host_id,
                            "delegation": rec,
                        })),
                        Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            format!("delegation for request_id '{req_id}' not found"),
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else {
                    let limit = req.limit.unwrap_or(20).clamp(1, 100);
                    match list_delegations(
                        &self.db,
                        &DelegationListFilter {
                            parent_thread_id: None,
                            child_thread_id: None,
                            phase: None,
                            limit: Some(limit * 4),
                        },
                    ) {
                        Ok(all) => {
                            let mine: Vec<DelegationRecord> = all
                                .into_iter()
                                .filter(|r| r.caller_principal == caller_principal)
                                .take(limit)
                                .collect();
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegations": mine,
                            }))
                        }
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                }
            }
            METHOD_THREAD_SEND => {
                let req: RemoteThreadSendParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if req.message.trim().is_empty() {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "thread_send message must not be empty",
                    );
                }
                let (meta, _ws) = match self.authorize_shared_thread(
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                self.handle_command(UiCommand::SubmitPrompt {
                    workspace_id: meta.workspace_id.clone(),
                    thread_id: Some(meta.id.clone()),
                    content: req.message.clone(),
                    harness: meta.harness,
                    model_id: meta.model_id.clone(),
                    thinking_level: meta.thinking_level,
                    origin: SubmitOrigin::Delegation {
                        request_id: meta
                            .delegation_request_id
                            .clone()
                            .unwrap_or_else(|| format!("peer-send-{caller_host_id}-{now}")),
                        parent_thread_id: caller_principal,
                    },
                    references: Vec::new(),
                });
                let latest_seq = self
                    .db
                    .load_transcript_tail(&meta.id, 1)
                    .ok()
                    .and_then(|p| p.latest_seq);
                PeerRpcControlReply::ok(serde_json::json!({
                    "ok": true,
                    "host_id": local_host_id,
                    "thread_id": meta.id,
                    "harness": meta.harness.code(),
                    "latest_seq": latest_seq,
                }))
            }
            METHOD_THREAD_CANCEL => {
                let req: RemoteThreadCancelParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref del_id) = req.delegation_id {
                    match get_delegation(&self.db, del_id) {
                        Ok(Some(rec)) if rec.caller_principal == caller_principal => {
                            if let Some(ref child_tid) = rec.child_thread_id {
                                self.handle_command(UiCommand::StopTurn {
                                    thread_id: child_tid.clone(),
                                });
                                self.remote_watch_subscribers.remove(child_tid);
                            }
                            let updated = mark_terminal(
                                &mut self.db,
                                &rec.id,
                                DelegationPhase::Cancelled,
                                None,
                                req.reason.as_deref(),
                                now,
                            )
                            .unwrap_or(rec);
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": updated,
                            }))
                        }
                        Ok(Some(_)) => PeerRpcControlReply::err(
                            403,
                            "forbidden",
                            "delegation belongs to a different peer caller",
                        ),
                        Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            format!("delegation '{del_id}' not found"),
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else if let Some(ref req_id) = req.request_id {
                    match get_delegation_by_key(&self.db, &caller_principal, req_id) {
                        Ok(Some(rec)) => {
                            if let Some(ref child_tid) = rec.child_thread_id {
                                self.handle_command(UiCommand::StopTurn {
                                    thread_id: child_tid.clone(),
                                });
                                self.remote_watch_subscribers.remove(child_tid);
                            }
                            let updated = mark_terminal(
                                &mut self.db,
                                &rec.id,
                                DelegationPhase::Cancelled,
                                None,
                                req.reason.as_deref(),
                                now,
                            )
                            .unwrap_or(rec);
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": updated,
                            }))
                        }
                        Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            format!("delegation for request_id '{req_id}' not found"),
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else if let Some(ref tid) = req.thread_id {
                    let (meta, _ws) = match self.authorize_shared_thread(
                        tid,
                        req.shared_workspace_id.as_deref(),
                        now,
                    ) {
                        Ok(pair) => pair,
                        Err(reply) => return *reply,
                    };
                    self.handle_command(UiCommand::StopTurn {
                        thread_id: meta.id.clone(),
                    });
                    self.remote_watch_subscribers.remove(&meta.id);
                    PeerRpcControlReply::ok(serde_json::json!({
                        "ok": true,
                        "host_id": local_host_id,
                        "thread_id": meta.id,
                        "cancelled": true,
                    }))
                } else {
                    PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "thread_cancel requires delegation_id, request_id, or thread_id",
                    )
                }
            }
            METHOD_WATCH_REGISTER => {
                let req: RemoteWatchRegisterParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_shared_thread(
                    &req.target_thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let wid = self.next_notice_id("rwatch");
                let ctx = self.build_target_settlement_context(&meta.id, &meta);
                let already_settled =
                    !ctx.has_pending_interactions
                        && !ctx.has_active_foreground_turn
                        && meta.state == ThreadRunState::Completed
                        && can_settle_watch_for_target(&ctx);
                if already_settled {
                    let cursor = self
                        .db
                        .read_thread_result(&meta.id, 64)
                        .ok()
                        .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq));
                    PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteWatchRegisterResponse {
                            host_id: local_host_id,
                            watch_id: wid,
                            target_thread_id: meta.id,
                            already_terminal: true,
                            outcome: Some(WatchTerminalOutcome::Succeeded),
                            result_cursor_seq: cursor,
                            failure_reason: None,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    )
                } else {
                    let timeout_ms = normalize_watch_timeout_ms(req.timeout_ms)
                        .unwrap_or(crate::watch::DEFAULT_WATCH_TIMEOUT_MS);
                    let sub = RemoteWatchSubscriber {
                        caller_host_id: caller_host_id.to_string(),
                        target_thread_id: meta.id.clone(),
                        notify_thread_id: req.notify_thread_id,
                        delegation_request_id: req.delegation_request_id,
                        expires_at_ms: now.saturating_add(timeout_ms),
                    };
                    self.remote_watch_subscribers
                        .entry(meta.id.clone())
                        .or_default()
                        .push(sub);
                    PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteWatchRegisterResponse {
                            host_id: local_host_id,
                            watch_id: wid,
                            target_thread_id: meta.id,
                            already_terminal: false,
                            outcome: None,
                            result_cursor_seq: None,
                            failure_reason: None,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    )
                }
            }
            METHOD_WATCH_TERMINAL_CALLBACK => {
                let cb: WatchTerminalCallbackParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                self.handle_incoming_watch_terminal_callback(caller_host_id, cb, now)
            }
            METHOD_THREAD_TRANSCRIPT_SNAPSHOT => {
                let req: ThreadTranscriptSnapshotParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_shared_thread(
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                if req.after_seq.is_some() && req.before_seq.is_some() {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "after_seq and before_seq cannot be specified together",
                    );
                }
                let limit = req.limit.unwrap_or(100).clamp(1, 500);
                let page_res = if let Some(after) = req.after_seq {
                    self.db.load_transcript_after(&meta.id, after, limit)
                } else if let Some(before) = req.before_seq {
                    self.db.load_transcript_before(&meta.id, before, limit)
                } else {
                    self.db.load_transcript_tail(&meta.id, limit)
                };
                match page_res {
                    Ok(page) => PeerRpcControlReply::ok(
                        serde_json::to_value(page).unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_AUTHORIZE_THREAD_VIEW => {
                let req: SubscribeThreadViewParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, ws) = match self.authorize_shared_thread(
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let limit = req.tail_limit.unwrap_or(40).clamp(1, 500);
                let snapshot_res = if let Some(after) = req.after_seq {
                    self.db.load_transcript_after(&meta.id, after, limit)
                } else {
                    self.db.load_transcript_tail(&meta.id, limit)
                };
                match snapshot_res {
                    Ok(snapshot) => {
                        let summary = RemoteThreadSummary::from_local_summary(
                            &local_host_id,
                            &ws.shared_workspace_id,
                            &meta,
                        );
                        PeerRpcControlReply::ok(
                            serde_json::to_value(AuthorizedThreadViewSnapshot {
                                host_id: local_host_id,
                                thread: summary,
                                snapshot,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            other => PeerRpcControlReply::err(
                404,
                "unknown_method",
                format!("unsupported Peer RPC method '{other}'"),
            ),
        }
    }

    fn has_remote_watch_for_target(&self, target_thread_id: &str) -> bool {
        self.remote_watch_subscribers
            .get(target_thread_id)
            .is_some_and(|subs| !subs.is_empty())
    }

    fn dispatch_remote_watch_terminal_callbacks(
        &mut self,
        target_thread_id: &str,
        outcome: WatchTerminalOutcome,
        result_cursor_seq: Option<i64>,
        reason: Option<&str>,
        now: i64,
    ) {
        let Some(subs) = self.remote_watch_subscribers.remove(target_thread_id) else {
            return;
        };
        let rt = self.peer_net.handle();
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        for sub in subs {
            if sub.expires_at_ms <= now {
                continue;
            }
            let Ok(dial_target) = self.peer_dial_target_for_host(&sub.caller_host_id) else {
                continue;
            };
            let callback = WatchTerminalCallbackParams {
                target_thread_id: sub.target_thread_id,
                notify_thread_id: sub.notify_thread_id,
                delegation_request_id: sub.delegation_request_id,
                outcome,
                result_cursor_seq,
                failure_reason: reason.map(str::to_string),
            };
            let conn = connector.clone();
            let tx_c = tx.clone();
            let shared_c = Arc::clone(&peer_shared);
            let host_id = dial_target.host_id.clone();
            rt.spawn(async move {
                if let Ok(transport) =
                    send_watch_terminal_callback(conn, dial_target, callback).await
                    && shared_c.set_peer_active_transport(&host_id, transport)
                {
                    let _ = tx_c.send(WorkerAsyncResult::PeerTransportObserved { host_id, transport });
                }
            });
        }
    }

    fn handle_incoming_watch_terminal_callback(
        &mut self,
        remote_host_id: &str,
        cb: WatchTerminalCallbackParams,
        now: i64,
    ) -> PeerRpcControlReply {
        // Synchronize matching local Accepted remote delegation to terminal phase if present.
        let terminal_phase = match cb.outcome {
            WatchTerminalOutcome::Succeeded => DelegationPhase::Succeeded,
            WatchTerminalOutcome::Failed | WatchTerminalOutcome::TimedOut => {
                DelegationPhase::Failed
            }
            WatchTerminalOutcome::Cancelled | WatchTerminalOutcome::Interrupted => {
                DelegationPhase::Cancelled
            }
        };
        if let Ok(accepted_dels) = list_delegations(
            &self.db,
            &DelegationListFilter {
                parent_thread_id: None,
                child_thread_id: Some(cb.target_thread_id.clone()),
                phase: Some(DelegationPhase::Accepted),
                limit: Some(20),
            },
        ) {
            for del in accepted_dels {
                if del.target_host_id.as_deref() == Some(remote_host_id) {
                    let _ = mark_terminal(
                        &mut self.db,
                        &del.id,
                        terminal_phase,
                        cb.result_cursor_seq,
                        cb.failure_reason.as_deref(),
                        now,
                    );
                }
            }
        }

        let settled = match settle_armed_watches_for_remote_target(
            &mut self.db,
            remote_host_id,
            &cb.target_thread_id,
            cb.outcome,
            cb.result_cursor_seq,
            cb.failure_reason.as_deref(),
            now,
        ) {
            Ok(list) => list,
            Err(err) => {
                return PeerRpcControlReply::err(err.status_code(), "watch_error", err.to_string());
            }
        };

        let mut parents: Vec<String> = Vec::new();
        for w in &settled {
            if !parents.contains(&w.notify_thread_id) {
                parents.push(w.notify_thread_id.clone());
            }
        }
        for parent_tid in parents {
            self.drain_pending_watches_for_parent(&parent_tid, now);
        }

        PeerRpcControlReply::ok(serde_json::json!({
            "ok": true,
            "settled_watches": settled.len(),
            "remote_host_id": remote_host_id,
            "target_thread_id": cb.target_thread_id,
        }))
    }

    fn try_dispatch_remote_session_tool(
        &mut self,
        caller_thread_id: &str,
        caller_principal: &str,
        command: SessionControlCommand,
        arguments: &serde_json::Value,
        reply_tx: ControlOneshotSender<Result<ControlResponse, ControlError>>,
        now: i64,
    ) -> Option<ControlOneshotSender<Result<ControlResponse, ControlError>>> {
        let Some(caller_meta) = self
            .db
            .get_thread_metadata(caller_thread_id, now)
            .ok()
            .flatten()
        else {
            return Some(reply_tx);
        };
        let caller = VerifiedToolCaller::for_session(
            caller_thread_id.to_string(),
            caller_meta.workspace_id,
            caller_principal.to_string(),
        );
        let tool_name = match command {
            SessionControlCommand::DelegateStart => "delegate_start",
            SessionControlCommand::ThreadRead => "thread_read",
            SessionControlCommand::ThreadSend => "thread_send",
            SessionControlCommand::ThreadCancel => "thread_cancel",
            SessionControlCommand::ThreadWatch => "thread_watch",
            SessionControlCommand::ThreadStatus | SessionControlCommand::ThreadWatches => {
                return Some(reply_tx);
            }
        };
        if !self.is_remote_tool_invocation(tool_name, arguments) {
            return Some(reply_tx);
        }
        self.dispatch_remote_tool_async(
            &caller,
            tool_name,
            arguments,
            RemoteToolReplyTarget::SessionControl(reply_tx),
            now,
        );
        None
    }

    fn try_dispatch_remote_codex_tool(
        &mut self,
        caller: &VerifiedToolCaller,
        tool: &str,
        arguments: &serde_json::Value,
        rpc: CodexRpcHandle,
        request_key: String,
        now: i64,
    ) -> bool {
        if !self.is_remote_tool_invocation(tool, arguments) {
            return false;
        }
        self.dispatch_remote_tool_async(
            caller,
            tool,
            arguments,
            RemoteToolReplyTarget::CodexDynamicTool { rpc, request_key },
            now,
        );
        true
    }

    fn is_remote_tool_invocation(&self, tool: &str, arguments: &serde_json::Value) -> bool {
        let local_id = self.host_identity.host_id();
        match tool {
            "delegate_start" => arguments
                .get("target_host_id")
                .or_else(|| arguments.get("host_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
                .is_some_and(|h| h != local_id),
            "thread_read" | "thread_send" | "thread_watch" => {
                resolve_thread_target_with_optional_host(arguments)
                    .ok()
                    .and_then(|t| t.host_id)
                    .is_some_and(|h| h != local_id)
            }
            "thread_cancel" => {
                let explicit_host = arguments
                    .get("target_host_id")
                    .or_else(|| arguments.get("host_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
                    .map(str::to_string);
                let uri_host = arguments
                    .get("thread_id")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|raw| parse_thread_reference_target(raw).ok())
                    .and_then(|t| t.host_id);
                explicit_host.or(uri_host).is_some_and(|h| h != local_id)
            }
            _ => false,
        }
    }

    fn dispatch_remote_tool_async(
        &mut self,
        caller: &VerifiedToolCaller,
        tool: &str,
        arguments: &serde_json::Value,
        reply_target: RemoteToolReplyTarget,
        now: i64,
    ) {
        match tool {
            "delegate_start" => {
                // Step 1: Register locally (`Registered`) with `(caller_principal, request_id)` + `payload_hash`.
                let base_resp = execute_dynamic_tool_call(
                    &mut self.db,
                    caller,
                    "delegate_start",
                    arguments,
                    now,
                );
                if !base_resp.success {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                }
                let Some(body) = base_resp.content_items.first().and_then(|item| match item {
                    CodexDynamicToolOutputItem::InputText { text } => {
                        serde_json::from_str::<serde_json::Value>(text).ok()
                    }
                }) else {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                };
                if body
                    .get("deduplicated")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                }
                let Some(del_val) = body.get("delegation") else {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                };
                let Ok(local_rec) = serde_json::from_value::<DelegationRecord>(del_val.clone())
                else {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                };
                let Some(target_host_id) = local_rec.target_host_id.clone() else {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                };
                let dial_target = match self.peer_dial_target_for_host(&target_host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        let _ = mark_terminal(
                            &mut self.db,
                            &local_rec.id,
                            DelegationPhase::Failed,
                            None,
                            Some(&err.message),
                            now,
                        );
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": target_host_id,
                                "delegation_id": local_rec.id,
                            })),
                        );
                        return;
                    }
                };

                // Step 2: Transition local delegation `Registered -> Dispatching` BEFORE network I/O.
                if let Err(err) = mark_dispatching(&mut self.db, &local_rec.id, None, now) {
                    self.send_remote_tool_reply(
                        reply_target,
                        CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                            "ok": false,
                            "status_code": err.status_code(),
                            "error": err.to_string(),
                            "caller_thread_id": caller.thread_id,
                        })),
                    );
                    return;
                }

                let watch_timeout_ms = parse_delegate_watch_option(arguments).ok().flatten();
                let prompt = arguments
                    .get("prompt")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let model_id = arguments
                    .get("model_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let thinking_level = arguments
                    .get("thinking_level")
                    .and_then(serde_json::Value::as_str)
                    .and_then(ThinkingLevel::from_code);

                let rpc_params = RemoteDelegateStartParams {
                    request_id: local_rec.request_id.clone(),
                    payload_hash: Some(local_rec.payload_hash.clone()),
                    shared_workspace_id: local_rec.workspace_id.clone(),
                    harness: local_rec.harness,
                    prompt,
                    parent_thread_id: Some(caller.thread_id.clone()),
                    model_id,
                    thinking_level,
                    references: Vec::new(),
                    watch: watch_timeout_ms.is_some(),
                    watch_timeout_ms,
                };

                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let local_del_id = local_rec.id;
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        client.delegate_start(&rpc_params).await
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteDelegateStartFinished {
                        local_delegation_id: local_del_id,
                        target_host_id,
                        caller_thread_id: caller_tid,
                        caller_principal,
                        watch_timeout_ms,
                        result,
                        reply_target,
                    });
                });
            }
            "thread_read" => {
                let parsed = match resolve_thread_target_with_optional_host(arguments) {
                    Ok(t) => t,
                    Err(msg) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": "invalid_arguments",
                                "message": msg,
                                "caller_thread_id": caller.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let host_id = parsed.host_id.unwrap_or_default();
                let dial_target = match self.peer_dial_target_for_host(&host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        let status = if err.code == "remote_host_offline" {
                            501
                        } else {
                            err.status_code
                        };
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": status,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": host_id,
                                "thread_id": parsed.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let rpc_params = ReadRemoteThreadParams {
                    shared_workspace_id: arguments
                        .get("shared_workspace_id")
                        .or_else(|| arguments.get("workspace_id"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    thread_id: parsed.thread_id.clone(),
                    view: arguments
                        .get("view")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("result")
                        .to_string(),
                    before_seq: arguments.get("before_seq").and_then(serde_json::Value::as_i64),
                    after_seq: arguments.get("after_seq").and_then(serde_json::Value::as_i64),
                    limit: arguments
                        .get("limit")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok()),
                    max_bytes: arguments
                        .get("max_bytes")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok()),
                };
                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let tid = parsed.thread_id;
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        client.read_thread(&rpc_params).await
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteSimpleToolFinished {
                        caller_thread_id: caller_tid,
                        caller_principal,
                        host_id,
                        thread_id: Some(tid),
                        watch_registration: None,
                        result,
                        reply_target,
                    });
                });
            }
            "thread_send" => {
                let parsed = match resolve_thread_target_with_optional_host(arguments) {
                    Ok(t) => t,
                    Err(msg) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": "invalid_arguments",
                                "message": msg,
                                "caller_thread_id": caller.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let host_id = parsed.host_id.unwrap_or_default();
                let message = arguments
                    .get("message")
                    .or_else(|| arguments.get("prompt"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let dial_target = match self.peer_dial_target_for_host(&host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": host_id,
                                "thread_id": parsed.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let rpc_params = RemoteThreadSendParams {
                    shared_workspace_id: arguments
                        .get("shared_workspace_id")
                        .or_else(|| arguments.get("workspace_id"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    thread_id: parsed.thread_id.clone(),
                    message,
                };
                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let tid = parsed.thread_id;
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        client.thread_send(&rpc_params).await
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteSimpleToolFinished {
                        caller_thread_id: caller_tid,
                        caller_principal,
                        host_id,
                        thread_id: Some(tid),
                        watch_registration: None,
                        result,
                        reply_target,
                    });
                });
            }
            "thread_cancel" => {
                let explicit_host = arguments
                    .get("target_host_id")
                    .or_else(|| arguments.get("host_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let parsed_tid = arguments
                    .get("thread_id")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|raw| parse_thread_reference_target(raw).ok());
                let host_id = explicit_host
                    .or_else(|| parsed_tid.as_ref().and_then(|p| p.host_id.clone()))
                    .unwrap_or_default();
                let dial_target = match self.peer_dial_target_for_host(&host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": host_id,
                            })),
                        );
                        return;
                    }
                };
                let rpc_params = RemoteThreadCancelParams {
                    shared_workspace_id: arguments
                        .get("shared_workspace_id")
                        .or_else(|| arguments.get("workspace_id"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    delegation_id: arguments
                        .get("delegation_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    request_id: arguments
                        .get("request_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    thread_id: parsed_tid.as_ref().map(|p| p.thread_id.clone()),
                    reason: arguments
                        .get("reason")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                };
                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let tid_opt = rpc_params.thread_id.clone();
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        client.thread_cancel(&rpc_params).await
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteSimpleToolFinished {
                        caller_thread_id: caller_tid,
                        caller_principal,
                        host_id,
                        thread_id: tid_opt,
                        watch_registration: None,
                        result,
                        reply_target,
                    });
                });
            }
            "thread_watch" => {
                let parsed = match resolve_thread_target_with_optional_host(arguments) {
                    Ok(t) => t,
                    Err(msg) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": "invalid_arguments",
                                "message": msg,
                                "caller_thread_id": caller.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let host_id = parsed.host_id.unwrap_or_default();
                let dial_target = match self.peer_dial_target_for_host(&host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": host_id,
                                "thread_id": parsed.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let notify_tid = arguments
                    .get("notify_thread_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| caller.thread_id.clone());
                let timeout_ms = arguments
                    .get("timeout_ms")
                    .or_else(|| arguments.get("watch_timeout_ms"))
                    .and_then(serde_json::Value::as_i64);
                let del_req_id = arguments
                    .get("delegation_request_id")
                    .or_else(|| arguments.get("delegation_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);

                let rpc_params = RemoteWatchRegisterParams {
                    shared_workspace_id: arguments
                        .get("shared_workspace_id")
                        .or_else(|| arguments.get("workspace_id"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    target_thread_id: parsed.thread_id.clone(),
                    notify_thread_id: notify_tid.clone(),
                    delegation_request_id: del_req_id.clone(),
                    timeout_ms,
                };
                let local_reg = RemoteWatchLocalRegistration {
                    target_host_id: host_id.clone(),
                    target_thread_id: parsed.thread_id.clone(),
                    notify_thread_id: notify_tid,
                    delegation_request_id: del_req_id,
                    timeout_ms,
                };
                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let tid = parsed.thread_id;
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        let resp = client.watch_register(&rpc_params).await?;
                        serde_json::to_value(resp)
                            .map_err(|e| PeerRpcError::new(500, "encode_error", e.to_string()))
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteSimpleToolFinished {
                        caller_thread_id: caller_tid,
                        caller_principal,
                        host_id,
                        thread_id: Some(tid),
                        watch_registration: Some(local_reg),
                        result,
                        reply_target,
                    });
                });
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_remote_delegate_start(
        &mut self,
        local_delegation_id: &str,
        target_host_id: &str,
        caller_thread_id: &str,
        caller_principal: &str,
        watch_timeout_ms: Option<i64>,
        result: Result<RemoteDelegateStartResponse, PeerRpcError>,
        reply_target: RemoteToolReplyTarget,
        now: i64,
    ) {
        match result {
            Ok(remote_resp) => {
                let remote_child_tid = remote_resp
                    .child_thread_id
                    .clone()
                    .or_else(|| remote_resp.delegation.child_thread_id.clone());
                if let Some(ref child_tid) = remote_child_tid {
                    let evidence = NativeAcceptanceEvidence::RemotePeer {
                        target_host_id: target_host_id.to_string(),
                        remote_delegation_id: remote_resp.delegation.id.clone(),
                        remote_child_thread_id: child_tid.clone(),
                    };
                    let _ = mark_accepted(
                        &mut self.db,
                        local_delegation_id,
                        Some(child_tid),
                        &evidence,
                        now,
                    );
                    if remote_resp.delegation.phase.is_terminal() {
                        let _ = mark_terminal(
                            &mut self.db,
                            local_delegation_id,
                            remote_resp.delegation.phase,
                            remote_resp.delegation.result_cursor_seq,
                            remote_resp.delegation.error_message.as_deref(),
                            now,
                        );
                    }
                }
                let mut watch_json: Option<serde_json::Value> = None;
                if let (Some(timeout_ms), Some(child_tid)) = (watch_timeout_ms, &remote_child_tid) {
                    let initial_terminal = WatchTerminalOutcome::from_delegation_phase(
                        remote_resp.delegation.phase,
                    )
                    .map(|outcome| InitialTerminalSnapshot {
                        outcome,
                        result_cursor_seq: remote_resp.delegation.result_cursor_seq,
                        failure_reason: remote_resp.delegation.error_message.clone(),
                    });
                    let wreq = RegisterWatchRequest {
                        delegation_request_id: Some(local_delegation_id.to_string()),
                        target_thread_id: child_tid.clone(),
                        target_host_id: Some(target_host_id.to_string()),
                        notify_thread_id: caller_thread_id.to_string(),
                        timeout_ms: Some(timeout_ms),
                    };
                    if let Ok(outcome) =
                        register_watch(&mut self.db, &wreq, initial_terminal.as_ref(), now)
                    {
                        let rec = outcome.record().clone();
                        watch_json = serde_json::to_value(&rec).ok();
                        if rec.state == WatchState::PendingDelivery {
                            self.drain_pending_watches_for_parent(caller_thread_id, now);
                        }
                    }
                }
                let local_rec = get_delegation(&self.db, local_delegation_id)
                    .ok()
                    .flatten();
                let mut payload = serde_json::json!({
                    "ok": true,
                    "deduplicated": remote_resp.deduplicated,
                    "caller_thread_id": caller_thread_id,
                    "caller_principal": caller_principal,
                    "target_host_id": target_host_id,
                    "remote_child_thread_id": remote_child_tid,
                    "delegation": local_rec,
                    "remote_delegation": remote_resp.delegation,
                });
                if let Some(w) = watch_json {
                    payload["watch"] = w;
                }
                self.send_remote_tool_reply(
                    reply_target,
                    CodexDynamicToolCallResponse::ok_json(&payload),
                );
            }
            Err(err) => {
                // Definitive 4xx policy/conflict rejections prove the remote peer rejected the
                // request without starting a turn; transport errors leave the record in
                // `Dispatching` for explicit post-reconnect `delegate_reconcile` (NEVER auto-retry).
                if (400..500).contains(&err.status_code) {
                    let _ = mark_terminal(
                        &mut self.db,
                        local_delegation_id,
                        DelegationPhase::Failed,
                        None,
                        Some(&err.to_string()),
                        now,
                    );
                }
                let local_rec = get_delegation(&self.db, local_delegation_id)
                    .ok()
                    .flatten();
                self.send_remote_tool_reply(
                    reply_target,
                    CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": err.status_code,
                        "error": err.code,
                        "message": err.message,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "target_host_id": target_host_id,
                        "delegation": local_rec,
                    })),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_remote_simple_tool(
        &mut self,
        caller_thread_id: &str,
        caller_principal: &str,
        host_id: &str,
        thread_id: Option<&str>,
        watch_registration: Option<RemoteWatchLocalRegistration>,
        result: Result<serde_json::Value, PeerRpcError>,
        reply_target: RemoteToolReplyTarget,
        now: i64,
    ) {
        match result {
            Ok(mut body) => {
                if let Some(reg) = watch_registration
                    && let Ok(remote_watch) =
                        serde_json::from_value::<RemoteWatchRegisterResponse>(body.clone())
                {
                    let initial_terminal = if remote_watch.already_terminal {
                        Some(InitialTerminalSnapshot {
                            outcome: remote_watch
                                .outcome
                                .unwrap_or(WatchTerminalOutcome::Succeeded),
                            result_cursor_seq: remote_watch.result_cursor_seq,
                            failure_reason: remote_watch.failure_reason.clone(),
                        })
                    } else {
                        None
                    };
                    let wreq = RegisterWatchRequest {
                        delegation_request_id: reg.delegation_request_id,
                        target_thread_id: reg.target_thread_id,
                        target_host_id: Some(reg.target_host_id),
                        notify_thread_id: reg.notify_thread_id.clone(),
                        timeout_ms: reg.timeout_ms,
                    };
                    if let Ok(outcome) =
                        register_watch(&mut self.db, &wreq, initial_terminal.as_ref(), now)
                    {
                        let rec = outcome.record().clone();
                        if rec.state == WatchState::PendingDelivery {
                            self.drain_pending_watches_for_parent(&reg.notify_thread_id, now);
                        }
                        if let Some(obj) = body.as_object_mut() {
                            obj.insert("ok".into(), serde_json::json!(true));
                            obj.insert(
                                "watch".into(),
                                serde_json::to_value(rec).unwrap_or_else(|_| serde_json::json!({})),
                            );
                        }
                    }
                }
                if let Some(obj) = body.as_object_mut() {
                    obj.entry("ok".to_string())
                        .or_insert_with(|| serde_json::json!(true));
                    obj.insert(
                        "caller_thread_id".into(),
                        serde_json::json!(caller_thread_id),
                    );
                    obj.insert(
                        "caller_principal".into(),
                        serde_json::json!(caller_principal),
                    );
                }
                self.send_remote_tool_reply(
                    reply_target,
                    CodexDynamicToolCallResponse::ok_json(&body),
                );
            }
            Err(err) => {
                self.send_remote_tool_reply(
                    reply_target,
                    CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": err.status_code,
                        "error": err.code,
                        "message": err.message,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "host_id": host_id,
                        "thread_id": thread_id,
                    })),
                );
            }
        }
    }

    fn send_remote_tool_reply(
        &mut self,
        reply_target: RemoteToolReplyTarget,
        response: CodexDynamicToolCallResponse,
    ) {
        match reply_target {
            RemoteToolReplyTarget::SessionControl(tx) => {
                let reply = session_reply_from_dynamic_tool_response(response);
                let _ = tx.send(Ok(ControlResponse::SessionToolResult(reply)));
            }
            RemoteToolReplyTarget::CodexDynamicTool { rpc, request_key } => {
                self.send_codex_dynamic_tool_reply(&rpc, &request_key, &response);
            }
        }
    }

    fn dispatch_reconcile_remote_delegations(&mut self, host_id: &str, _now: i64) {
        let trimmed_host = host_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&trimmed_host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("ReconcileRemoteDelegations({trimmed_host})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let in_flight: Vec<DelegationRecord> = list_delegations(
            &self.db,
            &DelegationListFilter {
                parent_thread_id: None,
                child_thread_id: None,
                phase: Some(DelegationPhase::Dispatching),
                limit: Some(100),
            },
        )
        .unwrap_or_default()
        .into_iter()
        .filter(|rec| rec.target_host_id.as_deref() == Some(trimmed_host.as_str()))
        .collect();

        if in_flight.is_empty() {
            self.emit(CoreEvent::RemoteDelegationsReconciled {
                host_id: trimmed_host,
                updated: Vec::new(),
            });
            return;
        }

        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let client = match connect_peer_and_report_transport(
                &connector,
                &dial_target,
                &peer_shared,
                &tx,
            )
            .await
            {
                Ok(c) => c,
                Err(err) => {
                    let entries = in_flight
                        .into_iter()
                        .map(|r| (r.id, Err(err.clone())))
                        .collect();
                    let _ = tx.send(WorkerAsyncResult::RemoteDelegationReconciled {
                        host_id: trimmed_host,
                        entries,
                    });
                    return;
                }
            };
            let mut entries = Vec::with_capacity(in_flight.len());
            for rec in in_flight {
                let res = client
                    .delegate_reconcile(&RemoteDelegateReconcileParams {
                        request_id: rec.request_id,
                        payload_hash: rec.payload_hash,
                    })
                    .await;
                entries.push((rec.id, res));
            }
            let _ = tx.send(WorkerAsyncResult::RemoteDelegationReconciled {
                host_id: trimmed_host,
                entries,
            });
        });
    }

    fn finish_remote_delegation_reconcile(
        &mut self,
        host_id: &str,
        entries: Vec<(String, Result<RemoteDelegateReconcileResponse, PeerRpcError>)>,
        now: i64,
    ) {
        let mut updated = Vec::new();
        for (local_del_id, res) in entries {
            match res {
                Ok(reconcile) => {
                    let confirmed_remote = reconcile
                        .delegation
                        .as_ref()
                        .filter(|d| {
                            matches!(
                                d.phase,
                                DelegationPhase::Accepted
                                    | DelegationPhase::Succeeded
                                    | DelegationPhase::Failed
                                    | DelegationPhase::Cancelled
                            )
                        });
                    if reconcile.found
                        && let Some(remote_del) = confirmed_remote
                        && let Some(remote_child_tid) = reconcile
                            .child_thread_id
                            .clone()
                            .or_else(|| remote_del.child_thread_id.clone())
                    {
                        let evidence = NativeAcceptanceEvidence::RemotePeer {
                            target_host_id: host_id.to_string(),
                            remote_delegation_id: remote_del.id.clone(),
                            remote_child_thread_id: remote_child_tid.clone(),
                        };
                        if let Ok(mut rec) = mark_accepted(
                            &mut self.db,
                            &local_del_id,
                            Some(&remote_child_tid),
                            &evidence,
                            now,
                        ) {
                            if remote_del.phase.is_terminal()
                                && let Ok(term) = mark_terminal(
                                    &mut self.db,
                                    &local_del_id,
                                    remote_del.phase,
                                    remote_del.result_cursor_seq,
                                    remote_del.error_message.as_deref(),
                                    now,
                                )
                            {
                                rec = term;
                                if let Some(outcome) =
                                    WatchTerminalOutcome::from_delegation_phase(remote_del.phase)
                                    && let Ok(settled) = settle_armed_watches_for_remote_target(
                                        &mut self.db,
                                        host_id,
                                        &remote_child_tid,
                                        outcome,
                                        remote_del.result_cursor_seq,
                                        remote_del.error_message.as_deref(),
                                        now,
                                    )
                                {
                                    for w in settled {
                                        self.drain_pending_watches_for_parent(
                                            &w.notify_thread_id,
                                            now,
                                        );
                                    }
                                }
                            }
                            updated.push(rec);
                        }
                    } else {
                        // Remote has no record or remains unconfirmed -> mark UnknownDispatch, NEVER re-run.
                        if let Ok(rec) = mark_unknown_dispatch(
                            &mut self.db,
                            &local_del_id,
                            "断网重连核对：目标主机无受理证据或仍处未确认态，已标为 UnknownDispatch（未自动重跑）",
                            now,
                        ) {
                            updated.push(rec);
                        }
                    }
                }
                Err(err) if err.status_code == 409 => {
                    self.emit(CoreEvent::Error {
                        operation: format!("ReconcileRemoteDelegations({host_id})"),
                        message: err.to_string(),
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("ReconcileRemoteDelegations({host_id})"),
                        message: err.to_string(),
                    });
                }
            }
        }
        self.emit(CoreEvent::RemoteDelegationsReconciled {
            host_id: host_id.to_string(),
            updated,
        });
    }

    fn dispatch_load_remote_host_threads(
        &mut self,
        host_id: &str,
        shared_workspace_id: Option<String>,
        search: Option<String>,
        cursor: Option<String>,
        limit: usize,
    ) {
        let host = host_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("LoadRemoteHostThreads({host})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let search_text = search.clone().unwrap_or_default();
        let sw_clone = shared_workspace_id.clone();
        let is_append = cursor.as_deref().is_some_and(|c| !c.trim().is_empty());
        let params = ListRemoteThreadsParams {
            shared_workspace_id,
            search,
            cursor,
            limit: Some(limit.clamp(1, 100)),
        };
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.list_threads(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteHostThreadsLoaded {
                host_id: host,
                shared_workspace_id: sw_clone,
                search: search_text,
                is_append,
                result,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_send_remote_thread_prompt(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        content: String,
        references: Vec<ThreadReference>,
        draft_key: String,
        draft_version: u64,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("SendRemoteThreadPrompt({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let local_host_id = self.host_identity.host_id().to_string();
        let normalized_refs: Vec<ThreadReference> = references
            .into_iter()
            .map(|r| {
                if r.is_remote() {
                    r
                } else {
                    ThreadReference::remote(
                        local_host_id.clone(),
                        r.thread_id,
                        r.title,
                        r.harness,
                    )
                }
            })
            .collect();
        let message = format_prompt_with_thread_references(&content, &normalized_refs);
        let rpc_params = RemoteThreadSendParams {
            shared_workspace_id,
            thread_id: tid.clone(),
            message,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.thread_send(&rpc_params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemotePromptSent {
                host_id: host,
                thread_id: tid,
                draft_key,
                draft_version,
                result,
            });
        });
    }

    fn dispatch_extract_remote_thread_reference_excerpt(
        &mut self,
        target_draft_key: String,
        reference: ThreadReference,
        max_bytes: usize,
    ) {
        let budget = if max_bytes == 0 {
            DEFAULT_MANUAL_EXCERPT_MAX_BYTES
        } else {
            max_bytes.min(MAX_MANUAL_EXCERPT_BYTES)
        };
        let host = reference
            .host_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                let fallback = self.build_cached_remote_excerpt_fallback(
                    target_draft_key,
                    &reference,
                    budget,
                    err.to_string(),
                );
                self.emit(CoreEvent::ThreadReferenceExcerptReady(fallback));
                return;
            }
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let tid = reference.thread_id.clone();
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                let res_params = ReadRemoteThreadParams {
                    shared_workspace_id: None,
                    thread_id: tid.clone(),
                    view: "result".into(),
                    before_seq: None,
                    after_seq: None,
                    limit: None,
                    max_bytes: Some(budget),
                };
                let first = client.read_thread(&res_params).await?;
                if first.get("result").is_some_and(|v| !v.is_null()) {
                    return Ok(first);
                }
                let msg_params = ReadRemoteThreadParams {
                    shared_workspace_id: None,
                    thread_id: tid,
                    view: "messages".into(),
                    before_seq: None,
                    after_seq: None,
                    limit: Some(1),
                    max_bytes: Some(budget),
                };
                client.read_thread(&msg_params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteReferenceExcerptLoaded {
                target_draft_key,
                reference,
                max_bytes: budget,
                result,
            });
        });
    }

    fn finish_remote_thread_reference_excerpt(
        &self,
        target_draft_key: String,
        reference: &ThreadReference,
        budget: usize,
        result: Result<serde_json::Value, PeerRpcError>,
    ) -> ThreadReferenceExcerpt {
        let canonical_uri = reference.canonical_uri();
        match result {
            Ok(val) => {
                let title = val
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| reference.title.clone());
                let harness = val
                    .get("harness")
                    .and_then(serde_json::Value::as_str)
                    .and_then(HarnessKind::from_code)
                    .unwrap_or(reference.harness);

                if let Some(res_obj) = val.get("result").and_then(serde_json::Value::as_object)
                    && let Some(content) = res_obj
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .filter(|c| !c.trim().is_empty())
                {
                    let (snippet, clipped) = truncate_utf8_bytes(content, budget);
                    let truncated = clipped
                        || res_obj
                            .get("truncated")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                    let item_seq = res_obj
                        .get("item_seq")
                        .and_then(serde_json::Value::as_i64);
                    return ThreadReferenceExcerpt {
                        target_draft_key,
                        thread_id: reference.thread_id.clone(),
                        uri: canonical_uri,
                        title,
                        harness,
                        excerpt: snippet.to_string(),
                        item_seq,
                        byte_len: snippet.len(),
                        truncated,
                        available: true,
                        unavailable_reason: None,
                    };
                }

                if let Some(last_msg) = val
                    .get("messages")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|arr| arr.last())
                    .and_then(serde_json::Value::as_object)
                    && let Some(content) = last_msg
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .filter(|c| !c.trim().is_empty())
                {
                    let (snippet, clipped) = truncate_utf8_bytes(content, budget);
                    let truncated = clipped
                        || last_msg
                            .get("truncated")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                    let item_seq = last_msg
                        .get("item_seq")
                        .and_then(serde_json::Value::as_i64);
                    return ThreadReferenceExcerpt {
                        target_draft_key,
                        thread_id: reference.thread_id.clone(),
                        uri: canonical_uri,
                        title,
                        harness,
                        excerpt: snippet.to_string(),
                        item_seq,
                        byte_len: snippet.len(),
                        truncated,
                        available: true,
                        unavailable_reason: None,
                    };
                }

                self.build_cached_remote_excerpt_fallback(
                    target_draft_key,
                    reference,
                    budget,
                    "远端会话尚无可摘录的已提交消息".to_string(),
                )
            }
            Err(err) => self.build_cached_remote_excerpt_fallback(
                target_draft_key,
                reference,
                budget,
                err.to_string(),
            ),
        }
    }

    fn build_cached_remote_excerpt_fallback(
        &self,
        target_draft_key: String,
        reference: &ThreadReference,
        budget: usize,
        remote_err: String,
    ) -> ThreadReferenceExcerpt {
        let canonical_uri = reference.canonical_uri();
        let host = reference.host_id.as_deref().map(str::trim).unwrap_or("");
        if let Some(active) = self.remote_views.active_view()
            && active.host_id == host
            && active.thread_id == reference.thread_id
            && let Some((snippet, item_seq, truncated)) = active.extract_cached_excerpt(budget)
        {
            return ThreadReferenceExcerpt {
                target_draft_key,
                thread_id: reference.thread_id.clone(),
                uri: canonical_uri,
                title: active.summary.title.clone(),
                harness: active.summary.harness,
                byte_len: snippet.len(),
                excerpt: snippet,
                item_seq,
                truncated,
                available: true,
                unavailable_reason: Some(format!(
                    "对端离线（{remote_err}），已从本地缓存视图插入受限摘录"
                )),
            };
        }

        ThreadReferenceExcerpt {
            target_draft_key,
            thread_id: reference.thread_id.clone(),
            uri: canonical_uri,
            title: reference.title.clone(),
            harness: reference.harness,
            excerpt: String::new(),
            item_seq: None,
            byte_len: 0,
            truncated: false,
            available: false,
            unavailable_reason: Some(format!(
                "远端主机 '{}' 离线或不可达（{remote_err}），且本地无该会话缓存摘录",
                if host.is_empty() { "remote" } else { host }
            )),
        }
    }

    fn dispatch_open_remote_thread(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        tail_limit: usize,
        stream_queue_capacity: Option<usize>,
    ) {
        // Switching to a new remote thread immediately unsubscribes & evicts any prior remote view.
        self.close_active_remote_thread_view();

        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("OpenRemoteThread({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };

        self.remote_stream_gen = self.remote_stream_gen.saturating_add(1);
        let stream_gen = self.remote_stream_gen;
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let rt = self.peer_net.handle();
        let handle = spawn_remote_thread_stream_task(
            &rt,
            stream_gen,
            connector,
            dial_target,
            shared_workspace_id,
            tid,
            tail_limit.clamp(1, 500),
            stream_queue_capacity,
            move |signal| {
                let _ = tx.send(WorkerAsyncResult::RemoteViewStream(signal));
            },
        );
        self.active_remote_stream = Some(handle);
    }

    fn close_active_remote_thread_view(&mut self) {
        let had_stream = self.active_remote_stream.take();
        if let Some(stream) = had_stream {
            stream.cancel();
        }
        let closed = self.remote_views.close_active_view();
        self.peer_shared
            .set_remote_view_cached_items(self.remote_views.cached_active_item_count());
        if let Some(sub_ref) = closed {
            self.emit(CoreEvent::RemoteThreadClosed {
                host_id: sub_ref.host_id,
                thread_id: sub_ref.thread_id,
            });
        }
    }

    fn handle_remote_view_stream_signal(&mut self, signal: RemoteViewStreamSignal) {
        let active_gen = self.active_remote_stream.as_ref().map(|s| s.generation);
        match signal {
            RemoteViewStreamSignal::Opened {
                generation,
                transport,
                response,
            } => {
                if active_gen != Some(generation) {
                    return;
                }
                let host_id = response.host_id.clone();
                if self
                    .peer_shared
                    .set_peer_active_transport(&host_id, transport)
                {
                    self.emit(CoreEvent::PeerTransportUpdated {
                        host_id: host_id.clone(),
                        transport,
                    });
                }
                let thread = response.thread.clone();
                let snapshot = response.snapshot.clone();
                let subscription_id = response.subscription_id;
                let _ = self.remote_views.open_active_view(response);
                self.peer_shared
                    .set_remote_view_cached_items(self.remote_views.cached_active_item_count());
                self.emit(CoreEvent::RemoteThreadOpened {
                    host_id,
                    thread,
                    snapshot,
                    subscription_id,
                });
            }
            RemoteViewStreamSignal::Push { generation, event } => {
                if active_gen != Some(generation) {
                    return;
                }
                if let Some(RemoteViewPushOutcome::Updated {
                    host_id,
                    thread_id,
                    update,
                    latest_seq,
                }) = self.remote_views.apply_push_event(&event)
                {
                    self.peer_shared
                        .set_remote_view_cached_items(self.remote_views.cached_active_item_count());
                    self.emit(CoreEvent::RemoteThreadUpdated {
                        host_id,
                        thread_id,
                        update,
                        latest_seq,
                    });
                }
            }
            RemoteViewStreamSignal::Resynced {
                generation,
                host_id,
                thread_id,
                transport,
                new_subscription_id,
                snapshot,
                reason,
            } => {
                if active_gen != Some(generation) {
                    return;
                }
                if let Some(t) = transport
                    && self.peer_shared.set_peer_active_transport(&host_id, t)
                {
                    self.emit(CoreEvent::PeerTransportUpdated {
                        host_id: host_id.clone(),
                        transport: t,
                    });
                }
                if let Some((items, latest_seq)) = self.remote_views.apply_resync_snapshot(
                    &host_id,
                    &thread_id,
                    new_subscription_id,
                    snapshot,
                ) {
                    self.peer_shared
                        .set_remote_view_cached_items(self.remote_views.cached_active_item_count());
                    self.emit(CoreEvent::RemoteThreadResynced {
                        host_id,
                        thread_id,
                        items,
                        latest_seq,
                        reason,
                    });
                }
            }
            RemoteViewStreamSignal::Error {
                generation,
                host_id,
                thread_id,
                message,
            } => {
                if active_gen != Some(generation) {
                    return;
                }
                self.emit(CoreEvent::Error {
                    operation: format!("RemoteThreadStream({host_id}/{thread_id})"),
                    message,
                });
            }
        }
    }
}

fn parse_strict_rpc_params<T: serde::de::DeserializeOwned>(
    params: serde_json::Value,
) -> Result<T, Box<PeerRpcControlReply>> {
    serde_json::from_value(params).map_err(|err| {
        let msg = err.to_string();
        if msg.contains("unknown field") {
            Box::new(PeerRpcControlReply::err(400, "unknown_field", msg))
        } else {
            Box::new(PeerRpcControlReply::err(400, "invalid_payload", msg))
        }
    })
}

fn evaluate_reclaim_teardown_result(
    shutdown_res: Result<(), HarnessError>,
    alive_pids_res: Option<Result<Vec<u32>, crate::process::JobError>>,
) -> (bool, Vec<u32>, Option<String>) {
    match shutdown_res {
        Err(err) => {
            let (rem, detail) = match alive_pids_res {
                Some(Ok(pids)) => (pids, err.message),
                Some(Err(job_err)) => (
                    Vec::new(),
                    format!("{}；且核对 Job Object 失败：{}", err.message, job_err.message),
                ),
                None => (Vec::new(), err.message),
            };
            (false, rem, Some(detail))
        }
        Ok(()) => match alive_pids_res {
            None => (true, Vec::new(), None),
            Some(Ok(pids)) if pids.is_empty() => (true, Vec::new(), None),
            Some(Ok(pids)) => (
                false,
                pids.clone(),
                Some(format!("Job Object 仍有存活子进程：{pids:?}")),
            ),
            Some(Err(job_err)) => (
                false,
                Vec::new(),
                Some(format!(
                    "核对 Job Object 存活子进程失败，无法确认已归零：{}",
                    job_err.message
                )),
            ),
        },
    }
}

fn is_transport_disconnect_error(err: &HarnessError) -> bool {
    if err.rpc_code.is_some() {
        return false;
    }
    let msg = err.message.as_str();
    msg.contains("codex transport closed")
        || msg.contains("codex stdio closed")
        || msg.contains("codex stdio client is shut down")
        || msg.contains("failed to enqueue rpc request")
}

/// Returns `true` when an error occurred after handing a WatchWake prompt to the native Harness
/// transport and acceptance cannot be ruled out (disconnect / EOF / timeout -> `Undeliverable`).
fn is_unknown_acceptance_transport_error(err: &HarnessError) -> bool {
    if err.rpc_code.is_some() {
        return false;
    }
    if is_transport_disconnect_error(err) {
        return true;
    }
    let lower = err.message.to_ascii_lowercase();
    lower.contains("closed")
        || lower.contains("shut down")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("eof")
        || lower.contains("broken pipe")
        || lower.contains("disconnected")
        || err.message.contains("断开")
        || err.message.contains("超时")
        || err.message.contains("已退出")
        || err.message.contains("已关闭")
}

fn session_reply_from_dynamic_tool_response(
    resp: CodexDynamicToolCallResponse,
) -> SessionToolReply {
    let body = resp
        .content_items
        .first()
        .and_then(|item| match item {
            CodexDynamicToolOutputItem::InputText { text } => {
                serde_json::from_str::<serde_json::Value>(text).ok()
            }
        })
        .unwrap_or_else(|| serde_json::json!({ "ok": resp.success }));
    if resp.success {
        SessionToolReply::ok(body)
    } else {
        let status = body
            .get("status_code")
            .and_then(serde_json::Value::as_u64)
            .and_then(|c| u16::try_from(c).ok())
            .unwrap_or(400);
        SessionToolReply::err(status, body)
    }
}

async fn connect_peer_and_report_transport(
    connector: &PeerMtlsConnector,
    target: &PeerDialTarget,
    peer_shared: &Arc<PeerRuntimeShared>,
    async_result_tx: &Sender<WorkerAsyncResult>,
) -> Result<PeerRpcClient, PeerRpcError> {
    let connected = connect_peer_with_fallback(connector, target).await?;
    if peer_shared.set_peer_active_transport(&target.host_id, connected.transport) {
        let _ = async_result_tx.send(WorkerAsyncResult::PeerTransportObserved {
            host_id: target.host_id.clone(),
            transport: connected.transport,
        });
    }
    Ok(connected.client)
}

#[allow(clippy::too_many_arguments)]
fn run_worker_loop(
    source: DbSource,
    cmd_rx: Receiver<UiCommand>,
    control_rx: Receiver<ControlCall>,
    peer_control_client: ControlClient,
    subscriptions: EventSubscriptionRegistry<SequencedEvent>,
    shared: Arc<SharedChannelState>,
    codex_factory: Option<CodexClientFactory>,
    pi_factory: Option<PiClientFactory>,
    agy_factory: Option<AgyClientFactory>,
    pi_idle_reclaim_timeout: Option<Duration>,
    agy_idle_reclaim_timeout: Option<Duration>,
    agy_native_reader: Arc<dyn AgyNativeStateReader>,
    agy_wake_poll_interval: Duration,
    agy_wake_expect_timeout: Duration,
    control_pipe_name: Option<String>,
    session_credentials: SessionCredentialRegistry,
    peer_identity_dir: Option<PathBuf>,
    peer_listen_addr: Option<SocketAddr>,
    allow_loopback_peer_for_test: bool,
    peer_relay_url_override: Option<String>,
    peer_relay_tls: RelayTlsConfig,
    peer_disable_direct_for_test: bool,
    peer_shared: Arc<PeerRuntimeShared>,
) {
    let seq_gen = SeqGenerator::new();
    let effective_identity_dir = peer_identity_dir.or_else(|| match source {
        DbSource::File(ref path) => path.parent().map(|p| p.join("peer_identity")),
        DbSource::InMemory => None,
    });
    let host_identity = match effective_identity_dir {
        Some(ref dir) => HostIdentity::load_or_generate(dir).or_else(|_| HostIdentity::generate_ephemeral()),
        None => HostIdentity::generate_ephemeral(),
    }
    .expect("failed to initialize local Ed25519 host identity");
    peer_shared.set_host_identity(host_identity.clone());

    let db_res = match source {
        DbSource::File(ref path) => WorkbenchDb::open(path),
        DbSource::InMemory => WorkbenchDb::open_in_memory(),
    };
    let mut db = match db_res {
        Ok(db) => db,
        Err(err) => {
            emit_event(
                &seq_gen,
                &subscriptions,
                &shared,
                CoreEvent::Error {
                    operation: "OpenDatabase".into(),
                    message: err.to_string(),
                },
            );
            return;
        }
    };

    // M4-02 crash/restart reconciliation: any delegation stuck in `Dispatching` without
    // persisted native acceptance evidence is atomically marked `UnknownDispatch` and NEVER auto-retried.
    let boot_now = unix_epoch_ms();
    let _ = reconcile_in_flight_delegations(
        &mut db,
        "核心运行时重启，派发中委派缺少原生受理证据，已标为 UnknownDispatch（未自动重跑）",
        boot_now,
    );
    // M5-03 crash/restart watch reconciliation: Delivering -> Undeliverable, already-terminal Armed -> PendingDelivery,
    // interrupted running Armed -> Cancelled(Interrupted), expired Armed -> TimedOut.
    let startup_watch_reconcile = reconcile_watches_on_startup(&mut db, boot_now).ok();

    let peer_trust_store = peer_shared.trust_store().clone();
    let _ = peer_trust_store.sync_from_db(&db);
    let peer_net = Arc::new(PeerNetworkRuntime::new());
    let initial_peer_relay_url = if let Some(override_url) = peer_relay_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        db.set_peer_relay_url(Some(override_url), boot_now)
            .ok()
            .flatten()
    } else {
        db.get_peer_relay_url().ok().flatten()
    };

    let (async_result_tx, async_result_rx) = flume::bounded::<WorkerAsyncResult>(128);

    let mut worker = CoreWorker {
        db,
        seq_gen,
        subscriptions,
        shared,
        async_result_tx,
        async_result_rx,
        pending_turn_launches: PendingTurnLaunchGuard::new(),
        codex_dispatch_workers: Vec::new(),
        codex_factory,
        codex_client: None,
        pi_factory,
        agy_factory,
        agy_native_reader,
        agy_idle_reclaim_timeout,
        agy_wake_poll_interval,
        agy_wake_expect_timeout,
        agy_clients: HashMap::new(),
        agy_session_ids: HashMap::new(),
        agy_config_options: HashMap::new(),
        agy_available_models: HashMap::new(),
        agy_current_modes: HashMap::new(),
        active_agy_turns: HashMap::new(),
        agy_aborted_prompt_ids: HashMap::new(),
        pending_agy_interactions: HashMap::new(),
        agy_lifecycles: HashMap::new(),
        agy_last_activity_at: HashMap::new(),
        agy_auto_reclaim_blocked_kinds: HashMap::new(),
        agy_reclaim_done_rxs: HashMap::new(),
        agy_reclaim_workers: HashMap::new(),
        last_agy_resume_latency_ms: None,
        last_agy_resumed_session_id: None,
        agy_background_trackers: HashMap::new(),
        agy_wake_observers: HashMap::new(),
        agy_last_emitted_bg_status: HashMap::new(),
        pi_idle_reclaim_timeout,
        pi_clients: HashMap::new(),
        pi_catalog: Vec::new(),
        active_pi_turns: HashMap::new(),
        next_pi_turn_token: 0,
        pi_aborted_turn_tokens: HashMap::new(),
        pi_compacting_threads: HashSet::new(),
        pi_lifecycles: HashMap::new(),
        pi_last_activity_at: HashMap::new(),
        pi_auto_reclaim_blocked_kinds: HashMap::new(),
        pi_reclaim_done_rxs: HashMap::new(),
        pi_reclaim_workers: HashMap::new(),
        last_pi_resume_latency_ms: None,
        last_pi_resumed_session_id: None,
        pending_pi_interactions: HashMap::new(),
        codex_lifecycle: ProcessLifecycleQueue::new(),
        codex_hosted_threads: HashSet::new(),
        compacting_threads: HashSet::new(),
        interrupting_turns: HashMap::new(),
        active_background_tasks: HashMap::new(),
        reclaim_done_rx: None,
        reclaim_worker: None,
        last_resume_latency_ms: None,
        last_resumed_session_id: None,
        native_to_local_thread: HashMap::new(),
        attached_native_threads: HashSet::new(),
        active_turns: HashMap::new(),
        cancelled_codex_turns: HashMap::new(),
        codex_cancelled_unconfirmed_launches: HashMap::new(),
        pending_server_requests: HashMap::new(),
        pending_disconnect_checks: HashMap::new(),
        pending_disconnect_retries: HashMap::new(),
        last_completed_turn_ids: HashMap::new(),
        memory_sampler: ProcessTreeSampler::new(),
        last_memory_sample_at: Instant::now(),
        notice_seq: 0,
        control_pipe_name,
        session_credentials,
        active_delegations_by_child: HashMap::new(),
        in_flight_watch_wakes: HashMap::new(),
        host_identity,
        pairing_nonces: PairingNonceRegistry::new(),
        peer_trust_store,
        peer_shared,
        peer_net,
        peer_control_client,
        remote_views: RemoteHostViewManager::new(),
        active_remote_stream: None,
        remote_stream_gen: 0,
        remote_watch_subscribers: HashMap::new(),
        peer_relay_url: initial_peer_relay_url,
        peer_relay_tls,
        peer_disable_direct_for_test,
    };

    if let Some(listen_addr) = peer_listen_addr {
        match worker.start_peer_server(listen_addr, allow_loopback_peer_for_test) {
            Ok(bound) => {
                worker.emit(CoreEvent::PeerServerStarted {
                    host_id: worker.host_identity.host_id().to_string(),
                    listen_addr: bound.to_string(),
                });
            }
            Err(err) => {
                worker.emit(CoreEvent::Error {
                    operation: "StartPeerServer".into(),
                    message: err.to_string(),
                });
            }
        }
    }

    if worker.peer_relay_url.is_some()
        && let Err(err) = worker.start_or_update_relay_registration()
    {
        worker.emit(CoreEvent::Error {
            operation: "StartPeerRelay".into(),
            message: err.to_string(),
        });
    }

    if let Some(reconcile) = startup_watch_reconcile {
        let drain_now = unix_epoch_ms();
        for parent_tid in reconcile.pending_notify_thread_ids {
            worker.drain_pending_watches_for_parent(&parent_tid, drain_now);
        }
    }

    loop {
        let has_watches = has_active_or_pending_watches(&worker.db);
        let input = if worker.reclaim_done_rx.is_none()
            && worker.codex_client.is_none()
            && worker.pi_clients.is_empty()
            && worker.agy_clients.is_empty()
            && worker.pi_reclaim_done_rxs.is_empty()
            && worker.agy_reclaim_done_rxs.is_empty()
            && worker.pending_turn_launches.is_empty()
            && !has_watches
        {
            // Zero-polling idle wait when no Harness process has been lazily started.
            Some(
                Selector::new()
                    .recv(&cmd_rx, WorkerInput::Command)
                    .recv(&control_rx, WorkerInput::Control)
                    .recv(&worker.async_result_rx, |res| WorkerInput::Async(Box::new(res)))
                    .wait(),
            )
        } else {
            let codex_rx = worker
                .codex_client
                .as_ref()
                .map(CodexClient::clone_event_receiver);
            let pi_rxs: Vec<(String, Receiver<PiEvent>)> = worker
                .pi_clients
                .iter()
                .map(|(tid, client)| (tid.clone(), client.event_receiver().clone()))
                .collect();
            let agy_rxs: Vec<(String, Receiver<AgyEvent>)> = worker
                .agy_clients
                .iter()
                .map(|(tid, client)| (tid.clone(), client.event_receiver().clone()))
                .collect();
            let pi_reclaim_rxs: Vec<(String, Receiver<PiReclaimTeardownOutcome>)> = worker
                .pi_reclaim_done_rxs
                .iter()
                .map(|(tid, rx)| (tid.clone(), rx.clone()))
                .collect();
            let agy_reclaim_rxs: Vec<(String, Receiver<AgyReclaimTeardownOutcome>)> = worker
                .agy_reclaim_done_rxs
                .iter()
                .map(|(tid, rx)| (tid.clone(), rx.clone()))
                .collect();
            let mut timeout = if worker.reclaim_done_rx.is_some()
                || !worker.pi_reclaim_done_rxs.is_empty()
                || !worker.agy_reclaim_done_rxs.is_empty()
            {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(200)
            };
            if !worker.pi_clients.is_empty()
                && let Some(idle_limit) = worker.pi_idle_reclaim_timeout
            {
                let half = idle_limit / 2;
                let adaptive = half.clamp(Duration::from_millis(20), Duration::from_millis(200));
                timeout = timeout.min(adaptive);
            }
            if !worker.agy_clients.is_empty() {
                if let Some(idle_limit) = worker.agy_idle_reclaim_timeout {
                    let half = idle_limit / 2;
                    let adaptive =
                        half.clamp(Duration::from_millis(20), Duration::from_millis(200));
                    timeout = timeout.min(adaptive);
                }
                let has_agy_watch = worker
                    .agy_background_trackers
                    .values()
                    .any(AgyBackgroundTracker::has_active_work)
                    || worker
                        .agy_wake_observers
                        .values()
                        .any(|obs| obs.is_observing() || obs.last_native_status() == AgyNativeStatus::Running)
                    || has_watches;
                if has_agy_watch {
                    let adaptive = worker
                        .agy_wake_poll_interval
                        .clamp(Duration::from_millis(20), Duration::from_millis(200));
                    timeout = timeout.min(adaptive);
                }
            }
            if has_watches {
                timeout = timeout.min(Duration::from_millis(100));
            }

            let mut selector = Selector::new()
                .recv(&cmd_rx, WorkerInput::Command)
                .recv(&control_rx, WorkerInput::Control)
                .recv(&worker.async_result_rx, |res| WorkerInput::Async(Box::new(res)));
            if let Some(ref reclaim_rx) = worker.reclaim_done_rx {
                selector = selector.recv(reclaim_rx, WorkerInput::ReclaimDone);
            }
            if let Some(ref rx) = codex_rx {
                selector = selector.recv(rx, WorkerInput::Codex);
            }
            for (tid, rx) in &pi_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::Pi {
                    thread_id: tid_owned.clone(),
                    event: res,
                });
            }
            for (tid, rx) in &agy_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::Agy {
                    thread_id: tid_owned.clone(),
                    event: res,
                });
            }
            for (tid, rx) in &pi_reclaim_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::PiReclaimDone {
                    thread_id: tid_owned.clone(),
                    outcome: res,
                });
            }
            for (tid, rx) in &agy_reclaim_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::AgyReclaimDone {
                    thread_id: tid_owned.clone(),
                    outcome: res,
                });
            }
            selector.wait_timeout(timeout).ok()
        };

        match input {
            Some(WorkerInput::Command(Ok(UiCommand::Shutdown)))
            | Some(WorkerInput::Command(Err(_))) => {
                worker.flush_drafts();
                worker.close_active_remote_thread_view();
                worker.stop_relay_registration();
                worker.stop_peer_server();
                worker.shutdown_codex();
                worker.shutdown_all_pi();
                worker.shutdown_all_agy();
                worker.emit(CoreEvent::ShutdownComplete);
                break;
            }
            Some(WorkerInput::Command(Ok(cmd))) => {
                worker.handle_command(cmd);
                worker.flush_drafts();
            }
            Some(WorkerInput::Control(Ok(call))) => {
                worker.handle_control_call(call);
            }
            Some(WorkerInput::Control(Err(_))) => {}
            Some(WorkerInput::Async(res)) => {
                if let Ok(async_res) = *res {
                    worker.handle_worker_async_result(async_res, unix_epoch_ms());
                }
            }
            Some(WorkerInput::Codex(Ok(ev))) => {
                worker.handle_codex_event(ev);
            }
            Some(WorkerInput::Codex(Err(_))) => {
                worker.handle_codex_disconnect(
                    "Codex 事件通道意外断开".to_string(),
                    Vec::new(),
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::Pi {
                thread_id,
                event: Ok(ev),
            }) => {
                worker.handle_pi_event(thread_id, ev);
            }
            Some(WorkerInput::Pi {
                thread_id,
                event: Err(_),
            }) => {
                worker.handle_pi_disconnect(
                    thread_id,
                    "Pi 事件通道意外断开".to_string(),
                    Vec::new(),
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::Agy {
                thread_id,
                event: Ok(ev),
            }) => {
                worker.handle_agy_event(thread_id, ev);
            }
            Some(WorkerInput::Agy {
                thread_id,
                event: Err(_),
            }) => {
                worker.handle_agy_disconnect(
                    thread_id,
                    "agy 事件通道意外断开".to_string(),
                    Vec::new(),
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::ReclaimDone(Ok(outcome))) => {
                worker.handle_reclaim_completed(outcome, unix_epoch_ms());
            }
            Some(WorkerInput::ReclaimDone(Err(_))) => {
                worker.handle_reclaim_completed(
                    ReclaimTeardownOutcome {
                        ok: false,
                        remaining_pids: Vec::new(),
                        error: Some("回收后台线程异常退出".to_string()),
                        elapsed_ms: 0,
                    },
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::PiReclaimDone {
                outcome: Ok(outcome),
                ..
            }) => {
                worker.handle_pi_reclaim_completed(outcome, unix_epoch_ms());
            }
            Some(WorkerInput::PiReclaimDone {
                thread_id,
                outcome: Err(_),
            }) => {
                worker.handle_pi_reclaim_completed(
                    PiReclaimTeardownOutcome {
                        thread_id,
                        ok: false,
                        remaining_pids: Vec::new(),
                        error: Some("Pi 回收后台线程异常退出".to_string()),
                        elapsed_ms: 0,
                        auto_triggered: false,
                    },
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::AgyReclaimDone {
                outcome: Ok(outcome),
                ..
            }) => {
                worker.handle_agy_reclaim_completed(outcome, unix_epoch_ms());
            }
            Some(WorkerInput::AgyReclaimDone {
                thread_id,
                outcome: Err(_),
            }) => {
                worker.handle_agy_reclaim_completed(
                    AgyReclaimTeardownOutcome {
                        thread_id,
                        ok: false,
                        remaining_pids: Vec::new(),
                        error: Some("agy 回收后台线程异常退出".to_string()),
                        elapsed_ms: 0,
                        auto_triggered: false,
                    },
                    unix_epoch_ms(),
                );
            }
            None => {}
        }

        worker.tick_timers();

        if worker.shared.shutdown_requested.load(Ordering::Acquire) && cmd_rx.is_empty() {
            worker.flush_drafts();
            worker.shutdown_codex();
            worker.shutdown_all_pi();
            worker.shutdown_all_agy();
            worker.emit(CoreEvent::ShutdownComplete);
            break;
        }
    }
}

#[cfg(test)]
mod tests;
