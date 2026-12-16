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
mod agy;
mod codex;
mod codex_events;
mod dispatch;
mod driver;
mod pi;
mod reclaim;
mod session;
mod watch;

use driver::run_worker_loop;
#[cfg(test)]
use reclaim::evaluate_reclaim_teardown_result;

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

#[cfg(test)]
mod tests;
