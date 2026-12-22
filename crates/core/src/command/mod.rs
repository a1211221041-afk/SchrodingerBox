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

use base64::Engine as _;
use flume::{Receiver, Selector, Sender, TrySendError};

use crate::control::{
    CodexToolCallBinding, ControlCall, ControlClient, ControlError, ControlOneshotSender,
    ControlRequest, ControlResponse, DEFAULT_CONTROL_CHANNEL_CAPACITY, ENV_SB_CLI_PATH,
    ENV_SB_CONTROL_PIPE, ENV_SB_SESSION_TOKEN, ENV_WORKBENCH_CLI_PATH,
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
    ensure_worktree_allowed, execute_dynamic_tool_call, format_prompt_with_thread_references,
    get_delegation, get_delegation_by_key, list_delegations, mark_accepted, mark_dispatching,
    mark_terminal, mark_unknown_dispatch, parse_delegate_model_and_thinking,
    parse_delegate_watch_option, parse_delegate_worktree_spec, parse_thread_read_pin_args,
    parse_thread_reference_target, provision_managed_worktree, reconcile_in_flight_delegations,
    register_delegation, resolve_thread_target_with_optional_host, set_delegation_worktree_path,
    validate_worktree_spec_parts,
};
use crate::harness::agy::{
    AgyAvailableModel, AgyClient, AgyConfigOption, AgyElicitationRequest, AgyEvent, AgyImageBlock,
    AgyLaunchConfig, AgyModesState, AgyPermissionRequest, AgySessionUpdate, AgyToolCallUpdate,
    build_agy_tool_call_record, extract_tool_output_text, is_agy_fork_unsupported_error,
    project_agy_config_options, resolve_agy_model_config_target,
    resolve_agy_thought_level_target,
};
use crate::harness::agy_background::{
    AgyBackgroundTracker, AgyNativeStateReader, AgyNativeStatus, AgyWakeObserver,
    BackgroundTaskSettlementKind, FsAgyNativeStateReader, TrackedBackgroundTask,
    TrackedSubagent, background_settlement_item_id, detect_agy_background_task,
    detect_agy_subagent_spawn, evaluate_agy_background_gate, extract_killed_background_task_id,
    extract_killed_subagents, format_agy_background_summary, wake_reply_item_id,
    wake_thought_item_id,
};
use crate::harness::agy_rollback::{
    agy_conversations_dir, clone_and_truncate_agy_native_db, remove_derived_agy_db,
};
use crate::harness::agy_usage::{
    AgyQuotaErrorKind, AgyQuotaFetchError, AgyTurnObservation, DEFAULT_AGY_QUOTA_TIMEOUT,
    apply_agy_acp_turn_completion, collect_agy_session_usage, fetch_agy_quota_cancellable,
};
use crate::harness::bili::{BiliLaunchInjector, BiliManager};
use crate::harness::pricing::{ModelPriceCatalog, PricedUsageRequest};
use crate::harness::codex::{
    CodexClient, CodexDynamicToolCallRequest, CodexDynamicToolCallResponse,
    CodexDynamicToolOutputItem, CodexEvent, CodexLaunchConfig, CodexModelInfo,
    CodexRateLimitsUpdate, CodexResumeErrorKind, CodexRpcHandle, CodexServerRequest,
    CodexThreadItem, CodexThreadStatus, CodexTurnStatus, ThreadForkRequest, ThreadResumeRequest,
    ThreadStartRequest, TurnStartRequest, TurnStartResult, TurnSteerResult,
    build_codex_turn_input_items, classify_codex_resume_error, default_workbench_dynamic_tools,
    format_codex_resume_error_message, is_codex_already_unarchived_error,
    is_codex_fork_unsupported_error, is_codex_steer_fallback_error, is_codex_usage_limit_exceeded,
};
use crate::harness::pi::{
    PiClient, PiCompactionOutcome, PiEvent, PiExtensionUiRequest, PiImageContent, PiLaunchConfig,
    PiNativeModel, build_pi_tool_call_record, inspect_pi_session_file,
    is_pi_fork_unsupported_error, split_pi_model_ref, validate_pi_thinking_level,
};
use crate::harness::{
    HarnessError, pi_thinking_level_str, thinking_level_from_pi, validate_agy_supports_images,
    validate_codex_model_and_effort, validate_codex_model_supports_images,
    validate_pi_model_supports_images, workbench_cli_system_instructions,
};
use crate::lifecycle::{
    BackgroundTasksState, DisconnectReconcileOutcome, PendingDisconnectCheck,
    ProcessLifecycleQueue, ProcessReclaimReport, PromptEnqueueAction, ReclaimBlockerKind,
    ReclaimDecision, ReclaimPhase, ReclaimTransition, SessionReclaimSnapshot,
    evaluate_shared_process_reclaim, format_reclaim_blockers_summary,
    parse_codex_thread_read_turns, reconcile_disconnect_against_native_turns,
};
use crate::model::{
    AgyBackgroundStatus, BiliActionFeedback, BiliConfig, BiliEnvFingerprint, BiliPiPluginStatus,
    BiliServiceStatus, BiliSessionOffload, CodexRateLimitsSnapshot,
    DEFAULT_FORK_EXCERPT_MAX_BYTES, DEFAULT_FORK_EXCERPT_MAX_MESSAGES,
    DEFAULT_MANUAL_EXCERPT_MAX_BYTES, DEFAULT_TRANSCRIPT_PAGE_SIZE, DiscoveredBiliBinary,
    DraftPayload, ForkMode, HarnessKind, ImageAttachment, MAX_INITIAL_USER_BACKFILL_ITEMS,
    MAX_MANUAL_EXCERPT_BYTES, MIN_INITIAL_TRANSCRIPT_ITEMS, ModelOption, PeerTransportKind,
    REMOTE_FORK_UNSUPPORTED_MESSAGE, SequencedTranscriptItem, SubmitOrigin, ThinkingLevel,
    ThreadForkInfo, ThreadReference, ThreadReferenceExcerpt, ThreadRunState, ThreadSummary,
    ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem, TurnMetrics, UnifiedDiffFile,
    build_fork_excerpt_context_prefix, merge_confirmed_diff_files,
    validate_image_attachments_batch,
};
use crate::theme::ToolCategory;
use crate::peer::{
    ActiveRemoteStreamHandle, HostIdentity, HostIdentitySummary, ListRemoteThreadsParams,
    ListRemoteThreadsResponse, ListSharedWorkspacesResponse, LivePeerTrustStore,
    METHOD_CREATE_THREAD, METHOD_DELEGATE_RECONCILE, METHOD_DELEGATE_START,
    METHOD_DELEGATE_STATUS, METHOD_GET_CAPABILITIES, METHOD_LIST_CHANGES, METHOD_LIST_DIR,
    METHOD_LIST_SHARED_WORKSPACES, METHOD_LIST_THREADS, METHOD_READ_FILE, METHOD_READ_THREAD,
    METHOD_THREAD_CANCEL, METHOD_THREAD_SEND, METHOD_THREAD_TRANSCRIPT_SNAPSHOT,
    METHOD_UPDATE_THREAD_CONFIG, METHOD_WATCH_REGISTER, METHOD_WATCH_TERMINAL_CALLBACK,
    PairingNonceRegistry, PeerDialTarget, PeerError, PeerMtlsAcceptor, PeerMtlsConnector,
    PeerNetworkRuntime, PeerRpcBackend, PeerRpcClient, PeerRpcError, PeerRpcServerMetrics,
    PeerRuntimeShared, ReadRemoteThreadParams, RelayRegistrationState, RelayTlsConfig,
    RemoteCapabilitiesResponse, RemoteChangeSummary, RemoteCreateThreadParams,
    RemoteCreateThreadResponse, RemoteDelegateReconcileParams, RemoteDelegateReconcileResponse,
    RemoteDelegateStartParams, RemoteDelegateStartResponse, RemoteDelegateStatusParams,
    RemoteDirEntry, RemoteGetCapabilitiesParams, RemoteHostThreadsPage, RemoteHostViewManager,
    RemoteListChangesParams, RemoteListChangesResponse, RemoteListDirParams, RemoteListDirResponse,
    RemoteReadFileParams, RemoteReadFileResponse, RemoteResyncReason, RemoteSharedWorkspaceInfo,
    RemoteThreadCancelParams, RemoteThreadSendParams, RemoteThreadSummary,
    RemoteUpdateThreadConfigParams, RemoteUpdateThreadConfigResponse, RemoteWatchRegisterParams,
    RemoteWatchRegisterResponse, RemoteViewPushOutcome, RemoteViewStreamSignal,
    SubscribeThreadViewParams, ThreadTranscriptSnapshotParams, WatchTerminalCallbackParams,
    audit_remote_json_value, connect_peer_with_fallback, consume_peer_pairing_code_into_db,
    discover_local_interface_tailnet_ips, normalize_sha256_hex, send_watch_terminal_callback,
    spawn_remote_thread_stream_task, validate_opaque_remote_id,
};
use crate::peer::rpc::{
    AuthorizedThreadViewSnapshot, METHOD_AUTHORIZE_THREAD_VIEW,
    canonical_remote_delegate_payload_hash_with_worktree,
};
use crate::process::{ENV_SB_PARENT_PID, ENV_WORKBENCH_PARENT_PID, ProcessTreeSampler};
use crate::store::{
    InteractionResolveAction, StoreError, WorkbenchDb, truncate_utf8_bytes, unix_epoch_ms,
};
use crate::watch::{
    InitialTerminalSnapshot, MAX_WATCH_DELIVERY_FAILURES, RegisterWatchRequest,
    TargetSettlementContext, WatchListFilter, WatchState, WatchTerminalOutcome,
    can_settle_watch_for_target, cancel_undelivered_watches_for_target,
    claim_pending_watches_for_parent, count_undelivered_watches_for_notify_thread,
    expire_timed_out_watches, format_watch_wake_message,
    get_watch, get_watch_delivery_retry_state, has_active_or_pending_watches,
    has_armed_watch_for_target,
    list_ready_pending_notify_thread_ids, list_watches, mark_watches_delivered,
    mark_watches_undeliverable, normalize_watch_timeout_ms, reconcile_watches_on_startup,
    record_watch_delivery_failure, register_watch, settle_armed_watches_for_remote_target,
    settle_armed_watches_for_target,
};
use self::watch::Watchdog;
#[cfg(test)]
use self::watch::WatchdogObservationState;

/// Default bounded capacity for UI -> Core commands.
pub const DEFAULT_COMMAND_CHANNEL_CAPACITY: usize = 256;
/// Default bounded capacity for Core -> UI sequenced events.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 1024;
const ACTIVE_MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(5);
static WORKER_UNIQUE_SEQ: AtomicU64 = AtomicU64::new(1);


mod protocol;
pub use protocol::*;
mod agy;
mod bili;
mod btw;
pub use btw::{BtwPromptExcerpt, BtwPromptHistoryTurn, build_btw_explain_prompt};
mod codex;
mod codex_events;
mod dispatch;
mod driver;
mod fork;
mod peer_rpc;
mod pi;
mod reclaim;
mod remote_tools;
mod remote_views;
mod session;
mod watch;

use driver::run_worker_loop;
use peer_rpc::connect_peer_and_report_transport;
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
    staged_codex_thread_permission: Mutex<Option<String>>,
    codex_rate_limits: Mutex<Option<CodexRateLimitsSnapshot>>,
    codex_deferred_prompts: Mutex<HashMap<String, VecDeque<QueuedCodexPrompt>>>,
    latest_memory_breakdown: Mutex<Option<crate::process::memory::EngineMemoryBreakdown>>,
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

    fn stage_codex_thread_permission(&self, mode: Option<String>) {
        if let Ok(mut guard) = self.staged_codex_thread_permission.lock() {
            *guard = mode;
        }
    }

    fn take_staged_codex_thread_permission(&self) -> Option<String> {
        self.staged_codex_thread_permission
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    fn apply_codex_rate_limits_update(
        &self,
        update: &CodexRateLimitsUpdate,
    ) -> CodexRateLimitsSnapshot {
        if let Ok(mut guard) = self.codex_rate_limits.lock() {
            let snap = guard.get_or_insert_with(CodexRateLimitsSnapshot::default);
            update.apply_to(snap);
            return snap.clone();
        }
        let mut snap = CodexRateLimitsSnapshot::default();
        update.apply_to(&mut snap);
        snap
    }

    fn clear_codex_rate_limits(&self) {
        if let Ok(mut guard) = self.codex_rate_limits.lock() {
            *guard = None;
        }
    }

    fn current_codex_rate_limits(&self) -> Option<CodexRateLimitsSnapshot> {
        self.codex_rate_limits
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn enqueue_deferred_codex_prompt(&self, thread_id: String, prompt: QueuedCodexPrompt) {
        if let Ok(mut guard) = self.codex_deferred_prompts.lock() {
            guard.entry(thread_id).or_default().push_back(prompt);
        }
    }

    fn pop_deferred_codex_prompt(&self, thread_id: &str) -> Option<QueuedCodexPrompt> {
        self.codex_deferred_prompts.lock().ok().and_then(|mut guard| {
            let next = guard.get_mut(thread_id).and_then(VecDeque::pop_front);
            if guard.get(thread_id).is_some_and(VecDeque::is_empty) {
                guard.remove(thread_id);
            }
            next
        })
    }

    fn remove_deferred_codex_prompts(&self, thread_id: &str) -> usize {
        self.codex_deferred_prompts
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(thread_id))
            .map_or(0, |q| q.len())
    }

    fn clear_deferred_codex_prompts(&self) {
        if let Ok(mut guard) = self.codex_deferred_prompts.lock() {
            guard.clear();
        }
    }

    fn set_latest_memory_breakdown(
        &self,
        breakdown: crate::process::memory::EngineMemoryBreakdown,
    ) {
        if let Ok(mut guard) = self.latest_memory_breakdown.lock() {
            *guard = Some(breakdown);
        }
    }

    fn latest_memory_breakdown(&self) -> Option<crate::process::memory::EngineMemoryBreakdown> {
        self.latest_memory_breakdown
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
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

    /// Returns the most recent mutually-exclusive per-engine memory breakdown sampled by
    /// `CoreRuntime`, with external build/shell tools filtered out (`WO-107`).
    pub fn latest_memory_breakdown(&self) -> Option<crate::process::memory::EngineMemoryBreakdown> {
        self.sender.shared.latest_memory_breakdown()
    }

    /// Returns a cloneable [`ControlClient`] backed by dedicated `oneshot` (`flume::bounded(1)`)
    /// request/response envelopes (never multiplexed onto the event stream).
    pub fn control(&self) -> &ControlClient {
        &self.control
    }

    /// Returns the active local Named Pipe or Unix socket path when the control pipe server is running (`M4-04`).
    pub fn control_pipe_name(&self) -> Option<&str> {
        self.control_pipe_name.as_deref()
    }

    /// Returns `true` while the local control server is still accepting requests (`M5-04`).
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
        let bili_injector = BiliLaunchInjector::default();
        let codex_factory = factory_from_mode(&config.codex_mode, Some(bili_injector.clone()));
        let pi_factory = pi_factory_from_mode(&config.pi_mode, Some(bili_injector.clone()));
        let agy_factory = agy_factory_from_mode(&config.agy_mode, Some(bili_injector.clone()));
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
            bili_injector,
        )
    }

    /// Spawns a background core runtime backed by an in-memory SQLite database.
    pub fn spawn_in_memory(config: CoreRuntimeConfig) -> CoreHandle {
        let bili_injector = BiliLaunchInjector::default();
        let codex_factory = factory_from_mode(&config.codex_mode, Some(bili_injector.clone()));
        let pi_factory = pi_factory_from_mode(&config.pi_mode, Some(bili_injector.clone()));
        let agy_factory = agy_factory_from_mode(&config.agy_mode, Some(bili_injector.clone()));
        Self::spawn_inner(
            DbSource::InMemory,
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
            bili_injector,
        )
    }

    /// Spawns a file-backed core runtime with an explicit lazy [`CodexClientFactory`]
    /// (enables deterministic mock stdio tests exercising lazy startup, cold resume, and streaming).
    pub fn spawn_file_with_codex_factory(
        db_path: PathBuf,
        config: CoreRuntimeConfig,
        factory: CodexClientFactory,
    ) -> CoreHandle {
        let bili_injector = BiliLaunchInjector::default();
        let pi_factory = pi_factory_from_mode(&config.pi_mode, Some(bili_injector.clone()));
        let agy_factory = agy_factory_from_mode(&config.agy_mode, Some(bili_injector.clone()));
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            Some(factory),
            pi_factory,
            agy_factory,
            None,
            bili_injector,
        )
    }

    /// Spawns a file-backed core runtime with explicit lazy Codex and/or Pi factories.
    pub fn spawn_file_with_factories(
        db_path: PathBuf,
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
    ) -> CoreHandle {
        let bili_injector = BiliLaunchInjector::default();
        let agy_factory = agy_factory_from_mode(&config.agy_mode, Some(bili_injector.clone()));
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
            bili_injector,
        )
    }

    /// Spawns an in-memory core runtime with explicit lazy Codex and/or Pi factories.
    pub fn spawn_in_memory_with_factories(
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
    ) -> CoreHandle {
        let bili_injector = BiliLaunchInjector::default();
        let agy_factory = agy_factory_from_mode(&config.agy_mode, Some(bili_injector.clone()));
        Self::spawn_inner(
            DbSource::InMemory,
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
            bili_injector,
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
        let bili_injector = BiliLaunchInjector::default();
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
            bili_injector,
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
        let bili_injector = BiliLaunchInjector::default();
        Self::spawn_inner(
            DbSource::File(db_path),
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            agy_native_reader,
            bili_injector,
        )
    }

    /// Spawns an in-memory core runtime with explicit lazy Codex, Pi, and/or agy factories (`M3-01`).
    pub fn spawn_in_memory_with_all_factories(
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
        agy_factory: Option<AgyClientFactory>,
    ) -> CoreHandle {
        let bili_injector = BiliLaunchInjector::default();
        Self::spawn_inner(
            DbSource::InMemory,
            config,
            codex_factory,
            pi_factory,
            agy_factory,
            None,
            bili_injector,
        )
    }

    fn spawn_inner(
        source: DbSource,
        config: CoreRuntimeConfig,
        codex_factory: Option<CodexClientFactory>,
        pi_factory: Option<PiClientFactory>,
        agy_factory: Option<AgyClientFactory>,
        agy_native_reader: Option<Arc<dyn AgyNativeStateReader>>,
        bili_injector: BiliLaunchInjector,
    ) -> CoreHandle {
        let cmd_cap = config.command_channel_capacity.max(1);
        let ev_cap = config.event_channel_capacity.max(1);
        let pi_idle_reclaim_timeout = config.pi_idle_reclaim_timeout;
        let agy_idle_reclaim_timeout = config.agy_idle_reclaim_timeout;
        let watchdog = Watchdog::from_runtime(&config);
        let agy_wake_poll_interval = config.agy_wake_poll_interval;
        let agy_wake_expect_timeout = config.agy_wake_expect_timeout;
        let peer_identity_dir = config.peer_identity_dir.clone();
        let peer_listen_addr = config.peer_listen_addr;
        let allow_loopback_peer_for_test = config.allow_loopback_peer_for_test;
        let peer_relay_url = config.peer_relay_url.clone();
        let peer_relay_tls = config.peer_relay_tls.clone();
        let peer_disable_direct_for_test = config.peer_disable_direct_for_test;
        let bili_config = config.bili_config.clone();
        let agy_native_home = config.agy_native_home.clone();
        let codex_mode = config.codex_mode.clone();
        let pi_mode = config.pi_mode.clone();
        let agy_quota_mode = config.agy_mode.clone();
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
            NamedPipeControlServer::start(control.clone(), credentials.clone())
                .inspect_err(|err| eprintln!("Local control unavailable: {err}"))
                .ok()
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
                    watchdog,
                    agy_native_home,
                    codex_mode,
                    pi_mode,
                    agy_quota_mode,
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
                    bili_config,
                    bili_injector,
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

fn factory_from_mode(
    mode: &CoreCodexMode,
    bili_injector: Option<BiliLaunchInjector>,
) -> Option<CodexClientFactory> {
    match mode {
        CoreCodexMode::Disabled => None,
        CoreCodexMode::AutoDiscover { override_path } => {
            let override_path = override_path.clone();
            Some(Arc::new(move || {
                let mut launch = CodexLaunchConfig::discover(override_path.as_deref())?;
                if let Some(ref injector) = bili_injector {
                    let _ = injector.apply_to_codex_launch(&mut launch);
                }
                CodexClient::spawn(&launch, None)
            }))
        }
        CoreCodexMode::CustomLaunch(launch) => {
            let launch = launch.clone();
            Some(Arc::new(move || {
                let mut launch = launch.clone();
                if let Some(ref injector) = bili_injector {
                    let _ = injector.apply_to_codex_launch(&mut launch);
                }
                CodexClient::spawn(&launch, None)
            }))
        }
    }
}

fn pi_factory_from_mode(
    mode: &CorePiMode,
    bili_injector: Option<BiliLaunchInjector>,
) -> Option<PiClientFactory> {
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
                if let Some(ref injector) = bili_injector {
                    let _ = injector.apply_to_pi_launch(&mut launch);
                }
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
                if let Some(ref injector) = bili_injector {
                    let _ = injector.apply_to_pi_launch(&mut launch);
                }
                PiClient::spawn(&launch)
            }))
        }
    }
}

fn agy_factory_from_mode(
    mode: &CoreAgyMode,
    bili_injector: Option<BiliLaunchInjector>,
) -> Option<AgyClientFactory> {
    match mode {
        CoreAgyMode::Disabled => None,
        CoreAgyMode::AutoDiscover { override_path } => {
            let override_path = override_path.clone();
            Some(Arc::new(move |req: &AgySessionLaunchRequest| {
                let mut launch = AgyLaunchConfig::discover(override_path.as_deref())?;
                if let Some(ref cwd) = req.cwd {
                    launch = launch.with_cwd(cwd);
                }
                if req.require_skip_permissions && !launch.has_skip_permissions() {
                    launch = launch.with_skip_permissions(true);
                }
                launch = launch.with_env_vars(&req.env);
                if let Some(ref injector) = bili_injector {
                    let _ = injector.apply_to_agy_launch(&mut launch);
                }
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
                if req.require_skip_permissions && !launch.has_skip_permissions() {
                    launch = launch.with_skip_permissions(true);
                }
                launch = launch.with_env_vars(&req.env);
                if let Some(ref injector) = bili_injector {
                    let _ = injector.apply_to_agy_launch(&mut launch);
                }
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
    images: Vec<ImageAttachment>,
    image_sha256s: Vec<String>,
    model_id: Option<String>,
    thinking_level: Option<ThinkingLevel>,
    started_at: Instant,
    first_output_at: Option<Instant>,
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
    images: Vec<ImageAttachment>,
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
    first_output_at: Option<Instant>,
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
    images: Vec<ImageAttachment>,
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
    executed_model_id: Option<String>,
    started_at: Instant,
    first_output_at: Option<Instant>,
    last_elapsed_secs: u64,
    last_action_summary: String,
    turn_metrics: TurnMetrics,
    active_text_item_id: Option<String>,
    active_text_message_id: Option<String>,
    last_persisted_text_item_id: Option<String>,
    in_flight_text: String,
    active_thought_item_id: Option<String>,
    in_flight_thought: String,
    tools_by_wire_id: HashMap<String, ActiveAgyToolState>,
    confirmed_file_changes: Vec<UnifiedDiffFile>,
    prompt_is_compact: bool,
    emitted_assistant_text: bool,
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
    images: Vec<ImageAttachment>,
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
    reported_permission_mode: Option<String>,
}

enum WorkerAsyncResult {
    CodexThreadPrepared {
        thread: ThreadSummary,
        content: String,
        images: Vec<ImageAttachment>,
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
        images: Vec<ImageAttachment>,
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        launch: PendingTurnLaunch,
        result: Result<TurnStartResult, HarnessError>,
    },
    /// Completed in-progress `turn/steer` attempt (`WO-088`, `C-02`).
    CodexTurnSteered {
        thread: ThreadSummary,
        native_tid: String,
        expected_turn_id: String,
        content: String,
        images: Vec<ImageAttachment>,
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        submitted_at: Instant,
        result: Result<TurnSteerResult, HarnessError>,
    },
    /// Completed on-demand `list_threads` (+ head `list_shared_workspaces`) RPC for an expanded remote host (`M6-05`, `WO-018`).
    RemoteHostThreadsLoaded {
        host_id: String,
        shared_workspace_id: Option<String>,
        search: String,
        is_append: bool,
        shared_workspaces: Option<Vec<crate::peer::RemoteSharedWorkspaceInfo>>,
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
    /// Completed UI-initiated remote `create_thread` RPC (`WO-119C-1`).
    RemoteThreadCreated {
        host_id: String,
        shared_workspace_id: String,
        result: Result<RemoteCreateThreadResponse, PeerRpcError>,
    },
    /// Completed UI-initiated remote `thread_cancel` RPC (`WO-119C-1`).
    RemoteThreadStopped {
        host_id: String,
        thread_id: String,
        result: Result<serde_json::Value, PeerRpcError>,
    },
    /// Completed UI-initiated remote `get_capabilities` RPC (`WO-119C-1`).
    RemoteCapabilitiesLoaded {
        host_id: String,
        result: Result<RemoteCapabilitiesResponse, PeerRpcError>,
    },
    /// Completed UI-initiated remote `update_thread_config` RPC (`WO-119C-1`).
    RemoteThreadConfigUpdated {
        host_id: String,
        thread_id: String,
        result: Result<RemoteUpdateThreadConfigResponse, PeerRpcError>,
    },
    /// Completed UI-initiated remote older/newer transcript page RPC (`WO-119C-1`).
    RemoteTranscriptPageLoaded {
        host_id: String,
        thread_id: String,
        is_older: bool,
        is_newer: bool,
        result: Result<crate::model::TranscriptPage, PeerRpcError>,
    },
    /// Completed UI-initiated remote `list_dir` RPC (`WO-119C-2`).
    RemoteWorkspaceDirLoaded {
        host_id: String,
        shared_workspace_id: String,
        result: Result<RemoteListDirResponse, PeerRpcError>,
    },
    /// Completed UI-initiated remote `read_file` RPC (`WO-119C-2`).
    RemoteWorkspaceFileLoaded {
        host_id: String,
        shared_workspace_id: String,
        result: Result<RemoteReadFileResponse, PeerRpcError>,
    },
    /// Completed UI-initiated remote `list_changes` RPC (`WO-119C-2`).
    RemoteThreadChangesLoaded {
        host_id: String,
        thread_id: String,
        result: Result<RemoteListChangesResponse, PeerRpcError>,
    },
    /// Live remote thread view stream signal (Opened / Push / Resynced / Error, `M6-05`).
    RemoteViewStream(RemoteViewStreamSignal),
    /// Completed remote delegation `delegate_start` RPC initiated by a local tool call (`M6-04`).
    RemoteDelegateStartFinished {
        local_delegation_id: String,
        target_host_id: String,
        caller_thread_id: String,
        caller_principal: String,
        watch_opt: Option<Option<i64>>,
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
    /// Completed background read-only scan of local external Harness sessions (`WO-006`).
    LocalSessionsScanned(crate::model::LocalSessionScanSummary),
    /// One background-parsed external session streamed back to CoreWorker so SQLite writes
    /// run one session at a time without starving the worker event loop (`WO-006`).
    LocalSessionImportItemReady {
        batch_id: u64,
        item_result: LocalSessionPreparedItem,
    },
    /// Completed non-blocking `agy --print=/usage --output-format stream-json` query (`WO-007`).
    AgyQuotaFetched {
        result: Result<crate::model::AgyQuotaSnapshot, AgyQuotaFetchError>,
        force: bool,
    },
    /// Completed background `agy` native usage/timing/cost collection (R-007 P1-3).
    AgyUsageCollected {
        thread_id: String,
        generation: u64,
        usage: crate::model::SessionUsageSnapshot,
    },
    /// Completed on-demand `bili` status/health/binary/plugin/CA probe (`WO-022`).
    BiliStatusProbed {
        generation: u64,
        discovered_binary: Option<DiscoveredBiliBinary>,
        pi_plugin: BiliPiPluginStatus,
        service_status: BiliServiceStatus,
        codex_ca_path: Option<PathBuf>,
        codex_ca_missing_reason: Option<String>,
        checked_at: String,
        error: Option<String>,
        feedback: Option<BiliActionFeedback>,
    },
    /// Completed on-demand `/__bili/plugin/status` query for a local thread (`WO-022`).
    BiliSessionOffloadFetched {
        thread_id: String,
        result: Result<BiliSessionOffload, HarnessError>,
    },
    /// Completed asynchronous `bili plugin install pi` execution (`WO-022`).
    BiliPiPluginInstalled {
        result: Result<String, HarnessError>,
        pi_plugin: BiliPiPluginStatus,
    },
    /// Completed `TestBiliEndpoint` probe without mutating runtime config (`WO-022`).
    BiliEndpointTested {
        feedback: BiliActionFeedback,
    },
    /// Streaming text chunk from an isolated `/btw` sidebar explanation process (`WO-120B`).
    BtwExplainDelta {
        request_id: String,
        thread_id: String,
        delta: String,
    },
    /// Terminal completion signal from an isolated `/btw` sidebar explanation process (`WO-120B`).
    BtwExplainFinished {
        request_id: String,
        thread_id: String,
        ok: bool,
        error: Option<String>,
    },
}

enum LocalSessionPreparedItem {
    Ready(crate::model::LocalSessionImportItem, Vec<TranscriptItem>),
    Duplicate,
    Failed(String),
}

struct LocalImportBatchState {
    remaining: usize,
    outcome: crate::model::LocalSessionImportOutcome,
}

struct PendingAgyUsageCollect {
    generation: u64,
    native_sid: Option<String>,
    observation: AgyTurnObservation,
}

#[derive(Debug, Clone, Copy, Default)]
struct CodexBilledTotals {
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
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
    async_result_rx: Option<Receiver<WorkerAsyncResult>>,
    pending_turn_launches: PendingTurnLaunchGuard,
    codex_dispatch_workers: Vec<JoinHandle<()>>,
    codex_factory: Option<CodexClientFactory>,
    codex_client: Option<CodexClient>,
    codex_catalog: Vec<CodexModelInfo>,
    pi_factory: Option<PiClientFactory>,
    agy_factory: Option<AgyClientFactory>,
    agy_native_home: Option<PathBuf>,
    codex_mode: CoreCodexMode,
    pi_mode: CorePiMode,
    agy_quota_mode: CoreAgyMode,
    btw_tasks: HashMap<String, btw::ActiveBtwTask>,
    btw_finished_workers: Vec<JoinHandle<()>>,
    agy_quota: Option<crate::model::AgyQuotaSnapshot>,
    agy_quota_in_flight: bool,
    agy_quota_worker: Option<JoinHandle<()>>,
    agy_quota_done_rx: Option<Receiver<()>>,
    agy_quota_last_fetched_at: Option<Instant>,
    agy_quota_failure_count: u32,
    price_catalog: Arc<ModelPriceCatalog>,
    agy_usage_generations: HashMap<String, u64>,
    agy_usage_in_flight: HashSet<String>,
    agy_usage_queued: HashMap<String, PendingAgyUsageCollect>,
    codex_last_billed_totals: HashMap<String, CodexBilledTotals>,
    agy_native_reader: Arc<dyn AgyNativeStateReader>,
    agy_idle_reclaim_timeout: Option<Duration>,
    agy_wake_poll_interval: Duration,
    agy_wake_expect_timeout: Duration,
    agy_clients: HashMap<String, AgyClient>,
    agy_session_ids: HashMap<String, String>,
    agy_config_options: HashMap<String, Vec<AgyConfigOption>>,
    agy_available_models: HashMap<String, Vec<AgyAvailableModel>>,
    agy_prompt_image_support: HashMap<String, Option<bool>>,
    agy_current_modes: HashMap<String, String>,
    agy_pending_mode_restore: HashMap<String, String>,
    active_agy_turns: HashMap<String, ActiveAgyTurn>,
    // Running cards outlive a prompt. Completed tools and plan snapshots stay turn-local.
    agy_inflight_tools_by_wire_id: HashMap<String, HashMap<String, ActiveAgyToolState>>,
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
    pi_thinking_levels: Vec<ThinkingLevel>,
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
    watchdog: Watchdog,
    child_turn_last_activity_at: HashMap<String, Instant>,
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
    /// Monotonic batch ID generator for streaming local-session imports (`WO-006`).
    next_local_import_batch_id: u64,
    /// In-flight per-item streaming local-session import batches (`WO-006`).
    active_local_imports: HashMap<u64, LocalImportBatchState>,
    /// Cooperative cancellation flag set before joining local-session scan/import threads (`WO-006`).
    local_session_cancel: Arc<AtomicBool>,
    /// Dedicated background worker handles for local-session scan/import (decoupled from Codex).
    local_session_workers: Vec<JoinHandle<()>>,
    /// Active `billion-context` (`bili`) configuration (`WO-022`).
    bili_config: BiliConfig,
    /// Managed `bili` sidecar lifecycle owner (`WO-022`).
    bili_manager: BiliManager,
    /// Shared per-process Harness launch injector updated strictly by `CoreWorker` (`WO-022`).
    bili_injector: BiliLaunchInjector,
    /// Authoritative `bili` service health status (`WO-022`).
    bili_service_status: BiliServiceStatus,
    /// Last discovered `bili` binary path + source (`WO-022`).
    bili_discovered_binary: Option<DiscoveredBiliBinary>,
    /// Last read-only Pi native plugin inspection result (`WO-022`).
    bili_pi_plugin: BiliPiPluginStatus,
    /// Validated `<bili_data_dir>/ca/combined-ca.pem` path for Codex MITM (`WO-022`).
    bili_codex_ca_path: Option<PathBuf>,
    /// Truthful explanation when Codex `combined-ca.pem` is missing or rejected (`WO-022`).
    bili_codex_ca_missing_reason: Option<String>,
    /// Per-harness stale-fingerprint restart flags computed from active engines (`WO-022`).
    bili_harness_needs_restart: BTreeMap<HarnessKind, bool>,
    /// Last health check timestamp (`HH:MM:SS`, `WO-022`).
    bili_last_checked_at: Option<String>,
    /// Last non-fatal `bili` status/action error (`WO-022`).
    bili_last_error: Option<String>,
    /// Monotonic generation guarding async `bili` status probes against stale overwrites (`WO-022`).
    bili_probe_generation: u64,
    /// In-flight per-thread `/__bili/plugin/status` probe deduplication set (`WO-022`).
    bili_session_in_flight: HashSet<String>,
    /// Cooperative cancellation flag for background `bili` probe/install workers (`WO-022`).
    bili_cancel: Arc<AtomicBool>,
    /// Background `bili` probe/install worker handles joined on shutdown (`WO-022`).
    bili_workers: Vec<JoinHandle<()>>,
    /// Spawn-time `BiliEnvFingerprint` of the currently running shared Codex client (`WO-022`).
    codex_bili_fingerprint: Option<BiliEnvFingerprint>,
    /// Spawn-time `BiliEnvFingerprint` keyed by active Pi `thread_id` (`WO-022`).
    pi_bili_fingerprints: HashMap<String, BiliEnvFingerprint>,
    /// Spawn-time `BiliEnvFingerprint` keyed by active agy `thread_id` (`WO-022`).
    agy_bili_fingerprints: HashMap<String, BiliEnvFingerprint>,
}

#[derive(Debug, Clone)]
struct InFlightWatchWake {
    watch_ids: Vec<String>,
    harness: HarnessKind,
    codex_launch_id: Option<u64>,
    dispatch_attempted: bool,
    wake_digest: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WatchWakeFailureAction {
    /// Prompt was not an in-flight watch wake (regular user/delegation prompt).
    NotAWatchWake,
    /// Watch wake reverted to `PendingDelivery` with backoff; suppress duplicate failure notice.
    RetryScheduled,
    /// Watch wake hit max consecutive failures and tripped to terminal `Undeliverable`;
    /// a single concise circuit-breaker notice was already persisted to the parent transcript.
    CircuitBroken,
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
}

fn resolve_validated_local_image_paths(
    attachments_dir: &std::path::Path,
    images: &[ImageAttachment],
) -> Result<Vec<String>, HarnessError> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let abs_paths = validate_image_attachments_batch(images, Some(attachments_dir))
        .map_err(HarnessError::new)?;
    Ok(abs_paths
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect())
}

fn encode_validated_images_base64(
    attachments_dir: &std::path::Path,
    images: &[ImageAttachment],
) -> Result<Vec<(String, String)>, HarnessError> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let abs_paths = validate_image_attachments_batch(images, Some(attachments_dir))
        .map_err(HarnessError::new)?;
    let mut encoded = Vec::with_capacity(images.len());
    for (att, abs_path) in images.iter().zip(abs_paths.iter()) {
        let bytes = std::fs::read(abs_path).map_err(|err| {
            HarnessError::new(format!(
                "读取本地图片附件失败（{}）：{err}",
                att.display_name()
            ))
        })?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        encoded.push((att.mime_type.clone(), b64));
    }
    Ok(encoded)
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

#[cfg(test)]
mod tests;
