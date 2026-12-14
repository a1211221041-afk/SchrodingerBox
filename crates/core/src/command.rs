//! Bounded GPUI <-> Rust Core command/event channel, monotonic sequence guard, and
//! dedicated background `CoreRuntime` worker thread (M1-01).
//!
//! All SQLite I/O runs strictly on the background `CoreRuntime` thread; GPUI interacts
//! exclusively via non-blocking `try_send` commands (with explicit `Backpressure` errors
//! and coalescing for collapsible draft saves) and async event consumption guarded by
//! [`EventSeqGuard`].

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use flume::{Receiver, Selector, Sender, TrySendError};

use crate::control::{
    CodexToolCallBinding, ControlCall, ControlClient, ControlError, ControlRequest,
    ControlResponse, DEFAULT_CONTROL_CHANNEL_CAPACITY, ENV_WORKBENCH_CLI_PATH,
    ENV_WORKBENCH_CONTROL_PIPE, ENV_WORKBENCH_SESSION_TOKEN, EventSubscription,
    EventSubscriptionRegistry, NamedPipeControlServer, PendingTurnLaunch, PendingTurnLaunchGuard,
    SessionControlCommand, SessionCredentialRegistry, SessionToolReply, SubscriberFrame,
    discover_workbench_cli_binary,
};
use crate::delegation::{
    DelegationListFilter, DelegationPhase, NativeAcceptanceEvidence, VerifiedToolCaller,
    create_manual_retry_attempt, execute_dynamic_tool_call, format_prompt_with_thread_references,
    get_delegation, get_delegation_by_key, list_delegations, mark_accepted, mark_dispatching,
    mark_terminal, mark_unknown_dispatch, parse_delegate_watch_option,
    parse_thread_reference_target, reconcile_in_flight_delegations, register_delegation,
};
use crate::harness::agy::{
    AgyAvailableModel, AgyClient, AgyConfigOption, AgyElicitationRequest, AgyEvent,
    AgyLaunchConfig, AgyModesState, AgyPermissionRequest, AgySessionUpdate, AgyToolCallUpdate,
    build_agy_tool_call_record, extract_tool_output_text, project_agy_config_options,
    resolve_agy_model_config_target, resolve_agy_thought_level_target,
};
use crate::harness::agy_background::{
    AgyBackgroundTracker, AgyNativeStateReader, AgyNativeStatus, AgyWakeObserver,
    BackgroundTaskSettlementKind, DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
    DEFAULT_AGY_WAKE_POLL_INTERVAL, FsAgyNativeStateReader, TrackedBackgroundTask,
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
};
use crate::lifecycle::{
    BackgroundTasksState, DEFAULT_AGY_IDLE_RECLAIM_TIMEOUT, DEFAULT_PI_IDLE_RECLAIM_TIMEOUT,
    DisconnectReconcileOutcome, PendingDisconnectCheck, ProcessLifecycleQueue,
    ProcessReclaimReport, PromptEnqueueAction, ReclaimBlockerKind, ReclaimDecision, ReclaimPhase,
    ReclaimTransition, SessionReclaimSnapshot, evaluate_shared_process_reclaim,
    format_reclaim_blockers_summary, parse_codex_thread_read_turns,
    reconcile_disconnect_against_native_turns,
};
use crate::model::{
    AgyBackgroundStatus, DEFAULT_MANUAL_EXCERPT_MAX_BYTES, DraftPayload, HarnessKind,
    InitialStoreSnapshot, InteractionResolution, MAX_MANUAL_EXCERPT_BYTES, ModelOption,
    PayloadBlobKind, PayloadBlobMeta, PayloadSlice, PayloadSliceRange, SequencedTranscriptItem,
    StopTurnOutcome, SubmitOrigin, ThinkingLevel, ThreadReference, ThreadReferenceExcerpt,
    ThreadRunState, ThreadSearchPage, ThreadSummary, ToolCallRecord, ToolPayload, ToolStatus,
    TranscriptItem, TranscriptPage, TurnMetrics, UnifiedDiffFile, WorkspaceProject,
    merge_confirmed_diff_files,
};
use crate::theme::ToolCategory;
use crate::process::{ENV_WORKBENCH_PARENT_PID, ProcessTreeSampler, ProcessTreeTelemetry};
use crate::store::{InteractionResolveAction, WorkbenchDb, unix_epoch_ms};
use crate::watch::{
    InitialTerminalSnapshot, RegisterWatchRequest, TargetSettlementContext, WatchListFilter,
    WatchState, WatchTerminalOutcome, can_settle_watch_for_target,
    cancel_undelivered_watches_for_target, claim_pending_watches_for_parent,
    expire_timed_out_watches, format_watch_wake_message, get_watch, has_active_or_pending_watches,
    has_armed_watch_for_target, list_pending_notify_thread_ids, list_watches,
    mark_watches_delivered, mark_watches_undeliverable, reconcile_watches_on_startup,
    register_watch, revert_delivering_watches_to_pending, settle_armed_watches_for_target,
};

/// Default bounded capacity for UI -> Core commands.
pub const DEFAULT_COMMAND_CHANNEL_CAPACITY: usize = 256;
/// Default bounded capacity for Core -> UI sequenced events.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 1024;
const ACTIVE_MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(5);
static WORKER_UNIQUE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Factory used by [`CoreRuntime`] to lazily create a [`CodexClient`] on first demand.
pub type CodexClientFactory = Arc<dyn Fn() -> Result<CodexClient, HarnessError> + Send + Sync>;

/// Per-session launch parameters passed to [`PiClientFactory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiSessionLaunchRequest {
    pub local_thread_id: String,
    pub cwd: Option<PathBuf>,
    pub session_file: Option<PathBuf>,
    /// Per-session control-plane environment variables (`WORKBENCH_CONTROL_PIPE`,
    /// `WORKBENCH_SESSION_TOKEN`, `WORKBENCH_CLI_PATH`, `WORKBENCH_PARENT_PID`).
    pub env: Vec<(String, String)>,
}

/// Factory used by [`CoreRuntime`] to spawn one isolated [`PiClient`] per Pi session (`M2-01`).
pub type PiClientFactory =
    Arc<dyn Fn(&PiSessionLaunchRequest) -> Result<PiClient, HarnessError> + Send + Sync>;

/// Per-session launch parameters passed to [`AgyClientFactory`] (`M3-01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgySessionLaunchRequest {
    pub local_thread_id: String,
    pub cwd: Option<PathBuf>,
    /// Per-session control-plane environment variables (`WORKBENCH_CONTROL_PIPE`,
    /// `WORKBENCH_SESSION_TOKEN`, `WORKBENCH_CLI_PATH`, `WORKBENCH_PARENT_PID`).
    pub env: Vec<(String, String)>,
}

/// Factory used by [`CoreRuntime`] to spawn one isolated [`AgyClient`] per agy session (`M3-01`).
pub type AgyClientFactory =
    Arc<dyn Fn(&AgySessionLaunchRequest) -> Result<AgyClient, HarnessError> + Send + Sync>;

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

/// Controls how [`CoreRuntime`] lazily spawns per-session `pi --mode rpc` processes (`M2-01`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CorePiMode {
    /// Persistence-only mode: never spawns Pi on `SubmitPrompt`.
    #[default]
    Disabled,
    /// Production lazy mode: discovers `pi` (`--pi-path` -> `WORKBENCH_PI_PATH` -> `PATH`
    /// -> `%APPDATA%\npm\pi.cmd|pi.exe`) per session on demand.
    AutoDiscover { override_path: Option<PathBuf> },
    /// Explicit launch command (for custom binaries or subprocess integration fixtures).
    CustomLaunch(PiLaunchConfig),
}

/// Controls how [`CoreRuntime`] lazily spawns per-session `agy acp --stdio` processes (`M3-01`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CoreAgyMode {
    /// Persistence-only mode: never spawns agy on `SubmitPrompt`.
    #[default]
    Disabled,
    /// Production lazy mode: discovers `agy.EXE` (`--agy-path` -> `WORKBENCH_AGY_PATH` -> `PATH`
    /// -> `%LOCALAPPDATA%\agy\bin\agy.EXE`) per session on demand.
    AutoDiscover { override_path: Option<PathBuf> },
    /// Explicit launch command (for custom binaries or subprocess integration fixtures).
    CustomLaunch(AgyLaunchConfig),
}

/// Configuration for [`CoreRuntime`] bounded channel capacities and lazy Harness launch modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreRuntimeConfig {
    pub command_channel_capacity: usize,
    pub event_channel_capacity: usize,
    pub codex_mode: CoreCodexMode,
    pub pi_mode: CorePiMode,
    pub agy_mode: CoreAgyMode,
    /// Optional automatic idle-reclaim threshold for per-session Pi processes (`M2-04`).
    /// Defaults to 5 minutes (`DEFAULT_PI_IDLE_RECLAIM_TIMEOUT`); set `None` to disable auto reclaim
    /// or a short duration (e.g. 100–200ms) in deterministic tests.
    pub pi_idle_reclaim_timeout: Option<Duration>,
    /// Optional automatic idle-reclaim threshold for per-session agy ACP processes (`M3-04`).
    /// Defaults to 5 minutes (`DEFAULT_AGY_IDLE_RECLAIM_TIMEOUT`); set `None` to disable auto reclaim
    /// or a short duration in deterministic tests.
    pub agy_idle_reclaim_timeout: Option<Duration>,
    /// Optional override for agy's native home directory containing `.gemini/antigravity-cli`
    /// (`conversation_summaries.db`, `brain/<sid>/.system_generated/logs/transcript.jsonl`).
    pub agy_native_home: Option<PathBuf>,
    /// Poll interval for agy detached background task logs and native wake transcript fingerprints.
    pub agy_wake_poll_interval: Duration,
    /// Maximum wait window holding an agy session alive between background settlement and autonomous wake.
    pub agy_wake_expect_timeout: Duration,
    /// Whether `CoreRuntime` starts the local Windows Named Pipe control server (`M4-04`).
    pub enable_control_pipe: bool,
}

impl Default for CoreRuntimeConfig {
    fn default() -> Self {
        Self {
            command_channel_capacity: DEFAULT_COMMAND_CHANNEL_CAPACITY,
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
            codex_mode: CoreCodexMode::Disabled,
            pi_mode: CorePiMode::Disabled,
            agy_mode: CoreAgyMode::Disabled,
            pi_idle_reclaim_timeout: Some(DEFAULT_PI_IDLE_RECLAIM_TIMEOUT),
            agy_idle_reclaim_timeout: Some(DEFAULT_AGY_IDLE_RECLAIM_TIMEOUT),
            agy_native_home: None,
            agy_wake_poll_interval: DEFAULT_AGY_WAKE_POLL_INTERVAL,
            agy_wake_expect_timeout: DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
            enable_control_pipe: cfg!(windows),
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

    pub fn with_pi_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.pi_mode = CorePiMode::AutoDiscover { override_path };
        self
    }

    pub fn with_pi_launch(mut self, launch: PiLaunchConfig) -> Self {
        self.pi_mode = CorePiMode::CustomLaunch(launch);
        self
    }

    pub fn with_agy_auto(mut self, override_path: Option<PathBuf>) -> Self {
        self.agy_mode = CoreAgyMode::AutoDiscover { override_path };
        self
    }

    pub fn with_agy_launch(mut self, launch: AgyLaunchConfig) -> Self {
        self.agy_mode = CoreAgyMode::CustomLaunch(launch);
        self
    }

    pub fn with_pi_idle_reclaim_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.pi_idle_reclaim_timeout = timeout;
        self
    }

    pub fn with_agy_idle_reclaim_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.agy_idle_reclaim_timeout = timeout;
        self
    }

    pub fn with_agy_native_home(mut self, home: Option<PathBuf>) -> Self {
        self.agy_native_home = home;
        self
    }

    pub fn with_agy_wake_poll_interval(mut self, interval: Duration) -> Self {
        self.agy_wake_poll_interval = interval;
        self
    }

    pub fn with_control_pipe(mut self, enabled: bool) -> Self {
        self.enable_control_pipe = enabled;
        self
    }

    pub fn with_agy_wake_expect_timeout(mut self, timeout: Duration) -> Self {
        self.agy_wake_expect_timeout = timeout;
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
    /// Collapsible command: under channel backpressure, only the highest `version` for the same
    /// `draft_key` is retained in the coalesced map (`M4-06`).
    SaveDraft {
        payload: DraftPayload,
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
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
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
    /// Clears the unread-changes badge for `thread_id` in SQLite once viewed on the right "改动" tab.
    MarkChangesRead {
        thread_id: String,
    },
    /// Lazily initializes `harness` (if needed) and fetches its live model catalog (`model/list`).
    RefreshModels {
        harness: HarnessKind,
    },
    /// Samples `app.exe` and any managed Job Object descendant processes without spawning a Harness.
    SampleMemoryTelemetry,
    /// Evaluates the idle reclaim gate for `harness` and tears down managed process tree(s)
    /// when hosted session(s) satisfy all 5 safety gates (`M1-08` Codex / `M2-04` Pi).
    ReclaimIdleProcess {
        harness: HarnessKind,
    },
    /// Lazily spawns or cold-resumes a Pi thread's native `pi --mode rpc` session without sending
    /// a user message (persisting/restoring empty JSONL v3 session identity & config, `M2-03`/`M2-04`).
    PreparePiSession {
        thread_id: String,
    },
    /// Reconnects to Codex and queries `thread/read(includeTurns: true)` to verify whether an
    /// interrupted/disconnected prompt was already accepted by native history (`M1-09`).
    CheckDisconnectRecovery {
        thread_id: String,
    },
    /// Explicitly resends the unconfirmed prompt after `thread/read` confirmed it was not recorded (`M1-09`).
    ConfirmDisconnectRetry {
        thread_id: String,
    },
    /// Dismisses a pending disconnect check or retry prompt without resending (`M1-09`).
    DismissDisconnectRetry {
        thread_id: String,
    },
    /// Switches the active ACP operational mode for an agy thread (`session/set_mode`, `M3-01`).
    SetAgySessionMode {
        thread_id: String,
        mode_id: String,
    },
    /// Extracts a strictly byte-bounded read-only excerpt from a referenced thread for manual
    /// insertion into the composer draft when the source is offline or tool-less (`M4-09`).
    ExtractThreadReferenceExcerpt {
        target_draft_key: String,
        reference: ThreadReference,
        max_bytes: usize,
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
            Self::MarkChangesRead { .. } => "MarkChangesRead",
            Self::RefreshModels { .. } => "RefreshModels",
            Self::SampleMemoryTelemetry => "SampleMemoryTelemetry",
            Self::ReclaimIdleProcess { .. } => "ReclaimIdleProcess",
            Self::PreparePiSession { .. } => "PreparePiSession",
            Self::CheckDisconnectRecovery { .. } => "CheckDisconnectRecovery",
            Self::ConfirmDisconnectRetry { .. } => "ConfirmDisconnectRetry",
            Self::DismissDisconnectRetry { .. } => "DismissDisconnectRetry",
            Self::SetAgySessionMode { .. } => "SetAgySessionMode",
            Self::ExtractThreadReferenceExcerpt { .. } => "ExtractThreadReferenceExcerpt",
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
        draft: Option<DraftPayload>,
    },
    SearchResults(ThreadSearchPage),
    OlderTranscriptPageLoaded(TranscriptPage),
    PayloadChunkLoaded(PayloadSlice),
    DraftSaved {
        draft_key: String,
        version: u64,
        saved_len: usize,
        applied: bool,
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
    /// Native session file path persisted for a thread (e.g. Pi JSONL v3 `sessionFile`).
    NativeSessionFileUpdated {
        thread_id: String,
        native_session_file: Option<String>,
    },
    /// Thread title updated by a Harness (e.g. agy ACP `session_info_update`).
    ThreadTitleUpdated {
        thread_id: String,
        title: String,
    },
    /// Operational session mode updated by a Harness (e.g. agy ACP `current_mode_update` / `session/set_mode`).
    SessionModeUpdated {
        thread_id: String,
        mode_id: String,
    },
    PromptSubmitted {
        thread: ThreadSummary,
        user_item: SequencedTranscriptItem,
        created_new_thread: bool,
        origin: SubmitOrigin,
    },
    TurnStopped {
        updated_thread: ThreadSummary,
        outcome: StopTurnOutcome,
        notice_item: SequencedTranscriptItem,
    },
    InteractionRequested {
        updated_thread: ThreadSummary,
        item: SequencedTranscriptItem,
    },
    InteractionResolved {
        updated_thread: ThreadSummary,
        interaction_id: String,
        resolution: InteractionResolution,
    },
    /// Confirmed turn-level unified file changes projected from Codex (`turn/diff/updated` or
    /// succeeded `item/fileChange`) and persisted in SQLite for the right-panel "改动" tab.
    TurnChangesUpdated {
        thread_id: String,
        changes: Vec<UnifiedDiffFile>,
    },
    TranscriptItemAppended {
        thread_id: String,
        item: SequencedTranscriptItem,
    },
    PayloadBlobStored {
        meta: PayloadBlobMeta,
    },
    /// Live model list returned by `model/list` (Codex) or `get_available_models` (Pi).
    ModelsLoaded {
        harness: HarnessKind,
        models: Vec<ModelOption>,
    },
    /// Live thinking-level list returned by a Harness (e.g. Pi `get_available_thinking_levels`).
    ThinkingLevelsLoaded {
        harness: HarnessKind,
        levels: Vec<ThinkingLevel>,
    },
    /// Real Windows private working set breakdown for `app.exe` + managed Job Object process tree.
    MemoryTelemetryUpdated(ProcessTreeTelemetry),
    /// Manual/auto idle-reclaim gate evaluation, teardown progress, and cold-resume latency (`M1-08`/`M2-04`/`M3-04`).
    ProcessReclaimUpdated(ProcessReclaimReport),
    /// Live agy detached background tasks, running subagents, wake-observer & native-status keepalive telemetry (`M3-03`/`M3-04`).
    AgyBackgroundStatusUpdated {
        thread_id: String,
        status: AgyBackgroundStatus,
    },
    /// Emitted when an in-flight turn suffers an abnormal disconnect; awaits `thread/read` check (`M1-09`).
    DisconnectCheckPending {
        thread_id: String,
        native_session_id: String,
        prompt_text: String,
        expected_turn_id: Option<String>,
        reason: String,
    },
    /// Emitted after `thread/read` confirms native history does NOT contain the disconnected turn;
    /// UI presents explicit "重试发送 / 放弃" controls (`M1-09`).
    DisconnectRetryPrompt {
        thread_id: String,
        prompt_text: String,
        reason: String,
    },
    /// Emitted when disconnect recovery finishes (either synced from native history, retried, or dismissed).
    DisconnectRecoveryResolved {
        thread_id: String,
        accepted_by_native: bool,
        message: String,
    },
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
    /// Bounded excerpt prepared by `CoreWorker` for manual composer draft insertion (`M4-09`).
    ThreadReferenceExcerptReady(ThreadReferenceExcerpt),
    Error {
        operation: String,
        message: String,
    },
    ShutdownComplete,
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
    pipe_server: Option<NamedPipeControlServer>,
    worker: Option<JoinHandle<()>>,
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
        self.pipe_server
            .as_ref()
            .map(NamedPipeControlServer::pipe_name)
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
        self.credentials.revoke_all();
        if let Some(mut srv) = self.pipe_server.take() {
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
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CoreHandle {
    fn drop(&mut self) {
        self.credentials.revoke_all();
        if let Some(mut srv) = self.pipe_server.take() {
            srv.shutdown();
        }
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
        let agy_native_reader = agy_native_reader
            .unwrap_or_else(|| Arc::new(FsAgyNativeStateReader::new(config.agy_native_home)));
        let (cmd_tx, cmd_rx) = flume::bounded::<UiCommand>(cmd_cap);
        let (control_tx, control_rx) =
            flume::bounded::<ControlCall>(DEFAULT_CONTROL_CHANNEL_CAPACITY);
        let control = ControlClient::new(control_tx);
        let credentials = SessionCredentialRegistry::new();
        let pipe_server = if config.enable_control_pipe {
            NamedPipeControlServer::start(control.clone(), credentials.clone()).ok()
        } else {
            None
        };
        let control_pipe_name = pipe_server
            .as_ref()
            .map(|srv| srv.pipe_name().to_string());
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
            pipe_server,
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
            } => Ok(ControlResponse::SessionToolResult(
                self.handle_session_control_tool(
                    &caller_thread_id,
                    harness,
                    &caller_principal,
                    command,
                    &arguments,
                    now,
                ),
            )),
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
        if !has_armed_watch_for_target(&self.db, target_thread_id) {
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
        let mut open_res = if let Some(ref saved_sid) = saved_native_session_id {
            match client.session_load(saved_sid, &cwd_str, &[]) {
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
            match client.session_new(&cwd_str, &[]) {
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
                // M4-09: User-visible transcript & draft retain raw user text; Harness receives
                // lightweight short-label + canonical URI on-demand reference hints only.
                let harness_prompt = format_prompt_with_thread_references(&content, &references);
                match self.db.submit_prompt(
                    &workspace_id,
                    thread_id.as_deref(),
                    &content,
                    harness,
                    model_id.as_deref(),
                    thinking_level,
                    &origin,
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
                let excerpt = self.extract_thread_reference_excerpt(
                    target_draft_key,
                    &reference,
                    max_bytes,
                    now,
                );
                Ok(Some(CoreEvent::ThreadReferenceExcerptReady(excerpt)))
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

#[allow(clippy::too_many_arguments)]
fn run_worker_loop(
    source: DbSource,
    cmd_rx: Receiver<UiCommand>,
    control_rx: Receiver<ControlCall>,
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

    let (async_result_tx, async_result_rx) = flume::bounded::<WorkerAsyncResult>(64);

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
    };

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
                    draft_key: String::new(),
                    version: 1,
                    saved_len: 3,
                    applied: true,
                },
            })
            .expect("seq 1 accepted");
        assert_eq!(ev1.seq, 1);
        assert_eq!(guard.last_applied_seq(), 1);

        let ev5 = guard
            .accept(SequencedEvent {
                seq: 5,
                event: CoreEvent::DraftSaved {
                    draft_key: String::new(),
                    version: 2,
                    saved_len: 8,
                    applied: true,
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

        // Collapsible SaveDraft commands coalesce into the highest-version map per key.
        assert_eq!(
            sender
                .try_send(UiCommand::SaveDraft {
                    payload: DraftPayload {
                        draft_key: "thr-1".into(),
                        text: "draft v1".into(),
                        references: Vec::new(),
                        version: 1,
                    },
                })
                .unwrap(),
            SendDisposition::Coalesced
        );
        assert_eq!(
            sender
                .try_send(UiCommand::SaveDraft {
                    payload: DraftPayload {
                        draft_key: "thr-1".into(),
                        text: "draft v2 final".into(),
                        references: Vec::new(),
                        version: 2,
                    },
                })
                .unwrap(),
            SendDisposition::Coalesced
        );
        // Stale version (v1) arriving later MUST NOT overwrite v2 in the coalesced slot.
        assert_eq!(
            sender
                .try_send(UiCommand::SaveDraft {
                    payload: DraftPayload {
                        draft_key: "thr-1".into(),
                        text: "stale v1 overwrite".into(),
                        references: Vec::new(),
                        version: 1,
                    },
                })
                .unwrap(),
            SendDisposition::Coalesced
        );
        assert_eq!(sender.metrics().coalesced_drafts, 3);

        let coalesced = shared.take_coalesced_drafts();
        assert_eq!(coalesced.len(), 1);
        assert_eq!(
            coalesced.get("thr-1").map(|d| (d.text.as_str(), d.version)),
            Some(("draft v2 final", 2))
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
                    payload: DraftPayload {
                        draft_key: thr_a.clone(),
                        text: "线程 A 的持久化草稿".into(),
                        references: Vec::new(),
                        version: 1,
                    },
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
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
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
                    payload: DraftPayload {
                        draft_key: String::new(),
                        text: "草稿编辑绝不拉起 Codex".into(),
                        references: Vec::new(),
                        version: 1,
                    },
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
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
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
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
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

    #[test]
    fn core_runtime_m1_05_bidirectional_requests_single_reply_auto_settle_and_r008_guards() {
        use std::io::{BufRead, BufReader, Write};

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m1-05-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let server_replies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let replies_clone = Arc::clone(&server_replies);

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let replies_srv = Arc::clone(&replies_clone);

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
                    if msg.get("method").is_none() && msg.get("id").is_some() {
                        replies_srv.lock().unwrap().push(msg.clone());
                        // Trigger next phase once previous bidirectional request is answered.
                        if msg["id"] == serde_json::json!(201) {
                            // 2. Request user input
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 202,
                                    "method": "item/tool/requestUserInput",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turnId": "turn-1",
                                        "itemId": "q-bi-1",
                                        "isBlocking": true,
                                        "questions": [{
                                            "id": "choice",
                                            "header": "确认分支",
                                            "question": "选择目标分支",
                                            "isOther": true,
                                            "isSecret": false,
                                            "options": [
                                                { "label": "main", "description": "主分支" },
                                                { "label": "dev", "description": "开发分支" }
                                            ]
                                        }]
                                    }
                                }),
                            );
                        } else if msg["id"] == serde_json::json!(202) {
                            // 3. Cancel-question + fileChange preview approval + elicitation + permissions + unsupported -32601
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 210,
                                    "method": "item/tool/requestUserInput",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turnId": "turn-1",
                                        "itemId": "q-cancel-1",
                                        "isBlocking": true,
                                        "questions": [{
                                            "id": "optional_note",
                                            "header": "可选说明",
                                            "question": "是否附带说明",
                                            "isOther": true,
                                            "isSecret": false,
                                            "options": null
                                        }]
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/fileChange/patchUpdated",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turnId": "turn-1",
                                        "itemId": "fc-bi-1",
                                        "changes": [{
                                            "path": "src/pending_patch.rs",
                                            "kind": { "type": "update" },
                                            "diff": "@@ -1,1 +1,2 @@\n fn a() {}\n+fn pending() {}"
                                        }]
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 211,
                                    "method": "item/fileChange/requestApproval",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turnId": "turn-1",
                                        "itemId": "fc-bi-1",
                                        "reason": "确认修改 src/pending_patch.rs",
                                        "startedAtMs": 1995
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 203,
                                    "method": "mcpServer/elicitation/request",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "serverName": "docs-mcp",
                                        "mode": "url",
                                        "message": "打开 OAuth 授权链接",
                                        "url": "https://example.local/auth",
                                        "elicitationId": "el-1"
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 204,
                                    "method": "item/permissions/requestApproval",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turnId": "turn-1",
                                        "itemId": "perm-bi-1",
                                        "cwd": r"D:\Projects\bi",
                                        "reason": "请求写权限",
                                        "startedAtMs": 2000,
                                        "permissions": { "network": { "enabled": true } }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 205,
                                    "method": "account/chatgptAuthTokens/refresh",
                                    "params": { "reason": "unauthorized" }
                                }),
                            );
                        } else if msg["id"] == serde_json::json!(204) {
                            // 4. Issue a request that server resolves remotely, plus a running tool
                            // + a turnless elicitation, then fail turn-1 to test R-008!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 206,
                                    "method": "item/commandExecution/requestApproval",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turnId": "turn-1",
                                        "itemId": "cmd-srv-resolved",
                                        "command": "echo auto-resolved",
                                        "startedAtMs": 2010
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "serverRequest/resolved",
                                    "params": { "threadId": "codex-bi-1", "requestId": 206 }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/started",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turnId": "turn-1",
                                        "item": {
                                            "id": "cmd-lingering",
                                            "type": "commandExecution",
                                            "command": "cargo clippy",
                                            "status": "inProgress"
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 207,
                                    "method": "mcpServer/elicitation/request",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "serverName": "keep-attention-mcp",
                                        "mode": "form",
                                        "message": "跨回合保留的待处理确认",
                                        "requestedSchema": { "type": "object", "properties": {} }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turn": {
                                            "id": "turn-1",
                                            "status": "failed",
                                            "items": [],
                                            "error": { "message": "simulated failure" }
                                        }
                                    }
                                }),
                            );
                        }
                        continue;
                    }

                    let method = msg["method"].as_str().unwrap_or("");
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-bi-1" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "turn/start" => {
                            let text = msg["params"]["input"][0]["text"].as_str().unwrap_or("");
                            if text.contains("turn-1") {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-1", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": { "threadId": "codex-bi-1", "turn": { "id": "turn-1", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                // 1. Command approval
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": 201,
                                        "method": "item/commandExecution/requestApproval",
                                        "params": {
                                            "threadId": "codex-bi-1",
                                            "turnId": "turn-1",
                                            "itemId": "cmd-bi-1",
                                            "command": "cargo test",
                                            "cwd": r"D:\Projects\bi",
                                            "startedAtMs": 1990
                                        }
                                    }),
                                );
                            } else if text.contains("disconnect-turn") {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-3", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": { "threadId": "codex-bi-1", "turn": { "id": "turn-3", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": 209,
                                        "method": "item/fileChange/requestApproval",
                                        "params": {
                                            "threadId": "codex-bi-1",
                                            "turnId": "turn-3",
                                            "itemId": "fc-crash",
                                            "reason": "进程即将异常退出",
                                            "startedAtMs": 3000
                                        }
                                    }),
                                );
                                // Brief pause so client receives 209 before abrupt EOF crash.
                                thread::sleep(Duration::from_millis(80));
                                break;
                            }
                        }
                        "turn/interrupt" => {
                            send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
                        }
                        _ => {}
                    }
                }
            });

            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\bi".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "run turn-1 bidirectional flow".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut local_tid = String::new();
        let mut cmd_req_id = String::new();
        let mut q_req_id = String::new();
        let mut q_cancel_req_id = String::new();
        let mut fc_req_id = String::new();
        let mut elicit_req_id = String::new();
        let mut perm_req_id = String::new();
        let mut saw_unsupported_notice = false;
        let mut saw_server_settled = false;
        let mut saw_lingering_tool_failed = false;
        let mut saw_needs_attention_preserved = false;

        // Wait for req 201 (command approval).
        while cmd_req_id.is_empty() {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
                CoreEvent::InteractionRequested {
                    updated_thread,
                    item,
                } => {
                    assert_eq!(updated_thread.state, ThreadRunState::NeedsAttention);
                    assert_eq!(updated_thread.pending_interactions.len(), 1);
                    cmd_req_id = item.item.interaction_id().unwrap().to_string();
                }
                _ => {}
            }
        }

        // Approve 201 twice -> strictly single reply!
        for _ in 0..2 {
            handle
                .try_send(UiCommand::ResolveApproval {
                    thread_id: local_tid.clone(),
                    interaction_id: cmd_req_id.clone(),
                    approved: true,
                    note: None,
                })
                .unwrap();
        }

        // Wait for req 202 (structured question).
        while q_req_id.is_empty() {
            if let CoreEvent::InteractionRequested { item, .. } = wait_event(&handle, &mut guard).event
            {
                q_req_id = item.item.interaction_id().unwrap().to_string();
            }
        }
        handle
            .try_send(UiCommand::ResolveQuestion {
                thread_id: local_tid.clone(),
                interaction_id: q_req_id.clone(),
                selected_options: vec!["opt-0".into()],
                free_text: Some("立即合入".into()),
            })
            .unwrap();

        // Wait for req 210 (cancelable question), req 211 (fileChange approval with attached unconfirmed preview),
        // req 203 (elicitation), req 204 (permissions), and -32601 notice.
        while q_cancel_req_id.is_empty()
            || fc_req_id.is_empty()
            || elicit_req_id.is_empty()
            || perm_req_id.is_empty()
            || !saw_unsupported_notice
        {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InteractionRequested { item, .. } => {
                    let iid = item.item.interaction_id().unwrap().to_string();
                    if let TranscriptItem::Interaction { card, .. } = &item.item {
                        match &card.payload {
                            crate::model::InteractionPayload::Question(_) => {
                                q_cancel_req_id = iid;
                            }
                            crate::model::InteractionPayload::Approval(detail) => {
                                match detail.target {
                                    crate::model::ApprovalTargetKind::FileChange => {
                                        assert_eq!(detail.diff_files.len(), 1);
                                        assert_eq!(detail.diff_files[0].path, "src/pending_patch.rs");
                                        assert!(
                                            !detail.diff_files[0].confirmed,
                                            "approval preview must stay unconfirmed"
                                        );
                                        fc_req_id = iid;
                                    }
                                    crate::model::ApprovalTargetKind::Elicitation => {
                                        elicit_req_id = iid;
                                    }
                                    crate::model::ApprovalTargetKind::Permissions => {
                                        perm_req_id = iid;
                                    }
                                    crate::model::ApprovalTargetKind::Command
                                    | crate::model::ApprovalTargetKind::Confirm => {}
                                }
                            }
                        }
                    }
                }
                CoreEvent::TranscriptItemAppended { item, .. } => {
                    if let TranscriptItem::SystemNotice { content, .. } = item.item
                        && content.contains("-32601")
                        && content.contains("account/chatgptAuthTokens/refresh")
                    {
                        saw_unsupported_notice = true;
                    }
                }
                CoreEvent::TurnChangesUpdated { .. } => {
                    panic!("unconfirmed patchUpdated preview must never emit TurnChangesUpdated");
                }
                _ => {}
            }
        }

        // Cancel question (210), decline fileChange (211), confirm elicitation (203), reject permissions (204).
        handle
            .try_send(UiCommand::CancelQuestion {
                thread_id: local_tid.clone(),
                interaction_id: q_cancel_req_id,
            })
            .unwrap();
        handle
            .try_send(UiCommand::ResolveApproval {
                thread_id: local_tid.clone(),
                interaction_id: fc_req_id,
                approved: false,
                note: None,
            })
            .unwrap();
        handle
            .try_send(UiCommand::ResolveApproval {
                thread_id: local_tid.clone(),
                interaction_id: elicit_req_id,
                approved: true,
                note: None,
            })
            .unwrap();
        handle
            .try_send(UiCommand::ResolveApproval {
                thread_id: local_tid.clone(),
                interaction_id: perm_req_id,
                approved: false,
                note: None,
            })
            .unwrap();

        // Wait for serverRequest/resolved (206), lingering tool failure (R-008), and
        // TurnCompleted(Failed) preserving NeedsAttention because 207 is still pending (R-008).
        while !(saw_server_settled && saw_lingering_tool_failed && saw_needs_attention_preserved) {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InteractionResolved { resolution, .. } => {
                    if matches!(resolution, InteractionResolution::Settled { ref reason } if reason.contains("服务端已结清"))
                    {
                        saw_server_settled = true;
                    }
                }
                CoreEvent::TranscriptItemUpserted { item, .. } => {
                    if let TranscriptItem::ToolCall(rec) = item.item
                        && rec.id == "cmd-lingering"
                        && rec.status == ToolStatus::Failed
                    {
                        saw_lingering_tool_failed = true;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::NeedsAttention,
                    ..
                } if saw_lingering_tool_failed => {
                    saw_needs_attention_preserved = true;
                }
                _ => {}
            }
        }

        // Now StopTurn while 207 is pending -> auto-settles 207 with "已随回合取消结清" and zeroes inbox!
        handle
            .try_send(UiCommand::StopTurn {
                thread_id: local_tid.clone(),
            })
            .unwrap();
        let mut saw_stop_settled = false;
        let mut saw_turn_stopped = false;
        while !(saw_stop_settled && saw_turn_stopped) {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InteractionResolved {
                    updated_thread,
                    resolution,
                    ..
                } => {
                    if matches!(resolution, InteractionResolution::Settled { ref reason } if reason.contains("已随回合取消结清"))
                    {
                        assert!(updated_thread.pending_interactions.is_empty());
                        saw_stop_settled = true;
                    }
                }
                CoreEvent::TurnStopped { updated_thread, .. } => {
                    assert_eq!(updated_thread.state, ThreadRunState::Idle);
                    assert!(updated_thread.pending_interactions.is_empty());
                    saw_turn_stopped = true;
                }
                _ => {}
            }
        }

        // Finally start a turn whose Codex subprocess abruptly disconnects while 209 is pending.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(local_tid.clone()),
                content: "disconnect-turn crash test".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_disconnect_settled = false;
        let mut saw_disconnect_idle = false;
        while !(saw_disconnect_settled && saw_disconnect_idle) {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InteractionResolved {
                    updated_thread,
                    resolution,
                    ..
                } => {
                    if matches!(resolution, InteractionResolution::Settled { ref reason } if reason.contains("已随进程断开结清"))
                    {
                        assert!(updated_thread.pending_interactions.is_empty());
                        saw_disconnect_settled = true;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Idle,
                    ..
                } if saw_disconnect_settled => {
                    saw_disconnect_idle = true;
                }
                _ => {}
            }
        }

        handle.shutdown();

        // Verify exact wire replies written back to codex app-server (strictly single-reply per ID).
        let wire = server_replies.lock().unwrap();
        let count_for = |id: i64| wire.iter().filter(|m| m["id"] == serde_json::json!(id)).count();
        assert_eq!(count_for(201), 1, "command approval must be answered strictly once");
        assert_eq!(count_for(202), 1);
        assert_eq!(count_for(210), 1);
        assert_eq!(count_for(211), 1);
        assert_eq!(count_for(203), 1);
        assert_eq!(count_for(204), 1);
        assert_eq!(count_for(205), 1);
        assert_eq!(count_for(206), 0, "server-resolved 206 must not be replied to");
        assert_eq!(count_for(207), 1, "StopTurn must send cancel reply for pending 207");

        let reply_for = |id: i64| {
            wire.iter()
                .find(|m| m["id"] == serde_json::json!(id))
                .cloned()
                .unwrap()
        };
        assert_eq!(reply_for(201)["result"]["decision"], "accept");
        assert_eq!(
            reply_for(202)["result"]["answers"]["choice"]["answers"],
            serde_json::json!(["main", "立即合入"])
        );
        assert_eq!(reply_for(210)["result"]["answers"], serde_json::json!({}));
        assert_eq!(reply_for(211)["result"]["decision"], "decline");
        assert_eq!(reply_for(203)["result"]["action"], "accept");
        assert_eq!(reply_for(204)["result"]["permissions"], serde_json::json!({}));
        assert_eq!(reply_for(205)["error"]["code"], serde_json::json!(-32601));
        assert_eq!(reply_for(207)["result"]["action"], "cancel");

        // Reopen SQLite from disk and verify zero pending interactions survive after disconnect.
        let db = WorkbenchDb::open(&db_path).unwrap();
        let meta = db
            .get_thread_metadata(&local_tid, unix_epoch_ms())
            .unwrap()
            .expect("thread persisted");
        assert!(meta.pending_interactions.is_empty());
        assert_eq!(meta.state, ThreadRunState::Idle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_m1_06_projects_confirmed_file_changes_and_persists_unread_flag() {
        use std::io::{BufRead, BufReader, Write};

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m1-06-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let factory: CodexClientFactory = Arc::new(|| {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-diff-1" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "turn/start" => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-diff-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-diff-1", "turn": { "id": "turn-diff-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            // 1. Unconfirmed patchUpdated preview -> must NOT trigger TurnChangesUpdated!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/fileChange/patchUpdated",
                                    "params": {
                                        "threadId": "codex-diff-1",
                                        "turnId": "turn-diff-1",
                                        "itemId": "fc-preview",
                                        "changes": [{
                                            "path": "src/preview_only.rs",
                                            "kind": { "type": "update" },
                                            "diff": "@@ -1,1 +1,2 @@\n a\n+preview"
                                        }]
                                    }
                                }),
                            );
                            // 2. Failed fileChange item -> must NOT enter right-panel confirmed changes!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-diff-1",
                                        "turnId": "turn-diff-1",
                                        "item": {
                                            "id": "fc-preview",
                                            "type": "fileChange",
                                            "status": "declined",
                                            "changes": [{
                                                "path": "src/preview_only.rs",
                                                "kind": { "type": "update" },
                                                "diff": "@@ -1,1 +1,2 @@\n a\n+preview"
                                            }]
                                        }
                                    }
                                }),
                            );
                            // 3. Confirmed completed fileChange item -> projects to TurnChangesUpdated!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-diff-1",
                                        "turnId": "turn-diff-1",
                                        "item": {
                                            "id": "fc-ok",
                                            "type": "fileChange",
                                            "status": "completed",
                                            "changes": [{
                                                "path": "src/alpha.rs",
                                                "kind": { "type": "update" },
                                                "diff": "@@ -1,1 +1,2 @@\n pub fn alpha() {}\n+pub fn alpha_v2() {}"
                                            }]
                                        }
                                    }
                                }),
                            );
                            // 4. Authoritative multi-file turn/diff/updated snapshot!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/diff/updated",
                                    "params": {
                                        "threadId": "codex-diff-1",
                                        "turnId": "turn-diff-1",
                                        "diff": "diff --git a/src/alpha.rs b/src/alpha.rs\n--- a/src/alpha.rs\n+++ b/src/alpha.rs\n@@ -1,1 +1,2 @@\n pub fn alpha() {}\n+pub fn alpha_v2() {}\ndiff --git a/src/beta.rs b/src/beta.rs\n--- /dev/null\n+++ b/src/beta.rs\n@@ -0,0 +1,2 @@\n+pub fn beta() {}\n+pub fn beta_two() {}\n"
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-diff-1",
                                        "turn": { "id": "turn-diff-1", "status": "completed", "items": [], "durationMs": 500 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let local_tid = {
            let handle = CoreRuntime::spawn_file_with_codex_factory(
                db_path.clone(),
                CoreRuntimeConfig::default(),
                factory,
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: r"D:\Projects\diff-lab".into(),
                })
                .unwrap();
            let ws_id = match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, .. } => project.id,
                other => panic!("expected WorkspaceOpened, got {other:?}"),
            };

            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id,
                    thread_id: None,
                    content: "apply confirmed edits".into(),
                    harness: HarnessKind::Codex,
                    model_id: Some("gpt-6-luna".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();

            let mut tid = String::new();
            let mut change_events: Vec<Vec<UnifiedDiffFile>> = Vec::new();
            loop {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
                    CoreEvent::TurnChangesUpdated { changes, .. } => change_events.push(changes),
                    CoreEvent::ThreadStateUpdated {
                        state: ThreadRunState::Completed,
                        ..
                    } => break,
                    _ => {}
                }
            }

            // Strictly 2 TurnChangesUpdated events (completed fc-ok + turn/diff/updated), zero previews/declined!
            assert_eq!(change_events.len(), 2);
            assert!(
                change_events
                    .iter()
                    .flatten()
                    .all(|f| f.path != "src/preview_only.rs" && f.confirmed)
            );
            let latest = change_events.last().unwrap();
            assert_eq!(latest.len(), 2);
            assert_eq!(latest[0].path, "src/alpha.rs");
            assert_eq!((latest[0].additions, latest[0].deletions), (1, 0));
            assert_eq!(latest[1].path, "src/beta.rs");
            assert_eq!((latest[1].additions, latest[1].deletions), (2, 0));

            handle.shutdown();
            tid
        };

        // Reopen SQLite in fresh CoreRuntime: verify confirmed turn_changes & has_unread_changes persist,
        // and MarkChangesRead clears the unread flag persistently.
        {
            let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::SelectThread {
                    thread_id: local_tid.clone(),
                    tail_limit: 40,
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadSelected { thread, .. } => {
                    assert!(thread.has_unread_changes);
                    assert_eq!(thread.turn_changes.len(), 2);
                    assert_eq!(thread.confirmed_diff_totals(), (2, 3, 0));
                }
                other => panic!("expected ThreadSelected, got {other:?}"),
            }

            handle
                .try_send(UiCommand::MarkChangesRead {
                    thread_id: local_tid.clone(),
                })
                .unwrap();
            handle
                .try_send(UiCommand::SelectThread {
                    thread_id: local_tid.clone(),
                    tail_limit: 40,
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadSelected { thread, .. } => {
                    assert!(!thread.has_unread_changes);
                    assert_eq!(thread.turn_changes.len(), 2);
                }
                other => panic!("expected ThreadSelected after MarkChangesRead, got {other:?}"),
            }

            handle.shutdown();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_m1_07_recent_project_ordering_and_live_action_summary_updates() {
        use std::io::{BufRead, BufReader, Write};

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m1-07-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let factory: CodexClientFactory = Arc::new(|| {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-m107-1" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "turn/start" => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-m107-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-m107-1", "turn": { "id": "turn-m107-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/started",
                                    "params": {
                                        "threadId": "codex-m107-1",
                                        "turnId": "turn-m107-1",
                                        "item": { "id": "rsn-1", "type": "reasoning", "summary": [], "content": [] }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/reasoning/summaryTextDelta",
                                    "params": {
                                        "threadId": "codex-m107-1",
                                        "turnId": "turn-m107-1",
                                        "itemId": "rsn-1",
                                        "summaryIndex": 0,
                                        "delta": "分析目录结构与构建脚本"
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/started",
                                    "params": {
                                        "threadId": "codex-m107-1",
                                        "turnId": "turn-m107-1",
                                        "item": {
                                            "id": "cmd-1",
                                            "type": "commandExecution",
                                            "command": "cargo test -p workbench-core",
                                            "status": "inProgress"
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/fileChange/patchUpdated",
                                    "params": {
                                        "threadId": "codex-m107-1",
                                        "turnId": "turn-m107-1",
                                        "itemId": "fc-1",
                                        "changes": [{
                                            "path": "crates/app/src/sidebar/mod.rs",
                                            "kind": { "type": "update" },
                                            "diff": "@@ -1,1 +1,2 @@\n a\n+b"
                                        }]
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-m107-1",
                                        "turn": { "id": "turn-m107-1", "status": "completed", "items": [], "durationMs": 320 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let alpha_id;
        let beta_id;
        {
            let handle = CoreRuntime::spawn_file_with_codex_factory(
                db_path.clone(),
                CoreRuntimeConfig::default(),
                factory,
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: r"D:\Projects\alpha-app".into(),
                })
                .unwrap();
            alpha_id = match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, projects } => {
                    assert_eq!(projects[0].id, project.id);
                    project.id
                }
                other => panic!("expected WorkspaceOpened(alpha), got {other:?}"),
            };

            // Ensure strictly advancing epoch ms between consecutive opens.
            thread::sleep(Duration::from_millis(5));
            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: r"D:\Projects\beta-app".into(),
                })
                .unwrap();
            beta_id = match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, projects } => {
                    assert_eq!(projects.len(), 2);
                    assert_eq!(projects[0].id, project.id);
                    assert_eq!(projects[1].id, alpha_id);
                    project.id
                }
                other => panic!("expected WorkspaceOpened(beta), got {other:?}"),
            };

            // Re-opening/switching back to alpha promotes alpha to the top.
            thread::sleep(Duration::from_millis(5));
            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: r"D:\Projects\alpha-app".into(),
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, projects } => {
                    assert_eq!(project.id, alpha_id);
                    assert_eq!(projects[0].id, alpha_id);
                    assert_eq!(projects[1].id, beta_id);
                }
                other => panic!("expected WorkspaceOpened(alpha promoted), got {other:?}"),
            }

            // Submit prompt and collect live action_summary transitions pushed for the sidebar tree.
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: alpha_id.clone(),
                    thread_id: None,
                    content: "inspect sidebar summary updates".into(),
                    harness: HarnessKind::Codex,
                    model_id: Some("gpt-6-luna".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();

            let mut store = WorkbenchStore::empty_for_persistence();
            let mut summaries: Vec<String> = Vec::new();
            loop {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::PromptSubmitted {
                        thread,
                        user_item,
                        created_new_thread,
                    origin,
                    } => {
                        store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                    }
                    CoreEvent::ThreadStateUpdated {
                        thread_id,
                        state,
                        turn_metrics,
                    } => {
                        if let ThreadRunState::Running { ref action_summary } = state {
                            summaries.push(action_summary.clone());
                        }
                        store.apply_thread_state_updated(&thread_id, state.clone(), turn_metrics);
                        if state == ThreadRunState::Completed {
                            break;
                        }
                    }
                    _ => {}
                }
            }

            assert!(
                summaries.iter().any(|s| s.contains("思考：分析目录结构与构建脚本")),
                "expected reasoning summary delta update, got {summaries:?}"
            );
            assert!(
                summaries.iter().any(|s| s.contains("执行命令：cargo test -p workbench-core")),
                "expected command execution summary update, got {summaries:?}"
            );
            assert!(
                summaries.iter().any(|s| s.contains("编辑 crates/app/src/sidebar/mod.rs")),
                "expected file patch summary update, got {summaries:?}"
            );

            handle.shutdown();
        }

        // Cold restart: verify recent project order persisted in SQLite (`alpha` pinned above `beta`).
        {
            let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
            let mut guard = EventSeqGuard::new();
            handle
                .try_send(UiCommand::LoadInitialState {
                    thread_page_size: 20,
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InitialStateLoaded(snap) => {
                    assert_eq!(snap.projects.len(), 2);
                    assert_eq!(snap.projects[0].id, alpha_id);
                    assert_eq!(snap.projects[1].id, beta_id);
                }
                other => panic!("expected InitialStateLoaded, got {other:?}"),
            }
            handle.shutdown();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn core_runtime_m1_08_reclaim_gate_job_zero_survivors_and_mid_reclaim_prompt_buffer_resume() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};
        use std::sync::atomic::AtomicUsize;

        use crate::lifecycle::{ReclaimBlockerKind, ReclaimPhase};
        use crate::process::{ManagedProcessTree, ProcessJob};

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m1-08-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let spawn_count_factory = Arc::clone(&spawn_count);
        let first_job_slot: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
        let first_job_factory = Arc::clone(&first_job_slot);

        // Gates allowing the test to hold the mock server at exact protocol checkpoints.
        let (release_turn1_tx, release_turn1_rx) = flume::bounded::<()>(1);
        let (release_eof_tx, release_eof_rx) = flume::bounded::<()>(1);
        let (eof_reached_tx, eof_reached_rx) = flume::bounded::<()>(1);
        let resumed_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let resumed_calls_factory = Arc::clone(&resumed_calls);
        let turn_inputs_after_resume: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let turn_inputs_factory = Arc::clone(&turn_inputs_after_resume);

        let factory: CodexClientFactory = Arc::new(move || {
            let instance = spawn_count_factory.fetch_add(1, Ordering::SeqCst) + 1;
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();

            if instance == 1 {
                // Attach a real multi-process Windows Job Object (cmd.exe + grandchild ping.exe)
                // to prove ReclaimIdleProcess drains real OS Job PIDs to zero.
                let mut cmd = Command::new("cmd.exe");
                cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let tree = ManagedProcessTree::spawn(&mut cmd)
                    .expect("spawn real multi-process Windows Job Object");
                let job = tree.job();
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if job.alive_pids().map(|p| p.len()).unwrap_or(0) >= 2 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(30));
                }
                *first_job_factory.lock().unwrap() = Some(job);

                let rel_turn1 = release_turn1_rx.clone();
                let rel_eof = release_eof_rx.clone();
                let eof_tx = eof_reached_tx.clone();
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
                            // Hold stdout open while CoreWorker is in `Reclaiming` so the test
                            // can submit a new prompt strictly during the reclaim window.
                            let _ = eof_tx.send(());
                            let _ = rel_eof.recv_timeout(Duration::from_secs(5));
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
                                    "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                                }),
                            ),
                            "initialized" => {}
                            "thread/start" => send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "thread": { "id": "codex-m108-thr-1" }, "model": "gpt-6-luna" }
                                }),
                            ),
                            "turn/start" => {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-m108-1", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": { "threadId": "codex-m108-thr-1", "turn": { "id": "turn-m108-1", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                // Trigger compaction, background subagent, and pending approval simultaneously!
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/started",
                                        "params": {
                                            "threadId": "codex-m108-thr-1",
                                            "turnId": "turn-m108-1",
                                            "item": { "id": "cmp-1", "type": "contextCompaction" }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/started",
                                        "params": {
                                            "threadId": "codex-m108-thr-1",
                                            "turnId": "turn-m108-1",
                                            "item": { "id": "sub-1", "type": "collabAgentToolCall", "tool": "spawnAgent", "status": "inProgress" }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": 901,
                                        "method": "item/commandExecution/requestApproval",
                                        "params": {
                                            "threadId": "codex-m108-thr-1",
                                            "turnId": "turn-m108-1",
                                            "itemId": "cmd-901",
                                            "command": "git status"
                                        }
                                    }),
                                );
                            }
                            "turn/interrupt" => {
                                send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
                                // Hold TurnCompleted(interrupted) until the test verifies InterruptSettling blocks reclaim.
                                let _ = rel_turn1.recv_timeout(Duration::from_secs(5));
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "codex-m108-thr-1",
                                            "turn": { "id": "turn-m108-1", "status": "interrupted", "items": [], "durationMs": 120 }
                                        }
                                    }),
                                );
                            }
                            _ => {}
                        }
                    }
                });

                Ok(CodexClient::from_io_with_process(tree, s2c_read, c2s_write, None))
            } else {
                // Second fresh Codex process spawned automatically after reclaim drains to zero.
                let resumed_log = Arc::clone(&resumed_calls_factory);
                let inputs_log = Arc::clone(&turn_inputs_factory);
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
                                    "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                                }),
                            ),
                            "initialized" => {}
                            "thread/resume" => {
                                let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                                resumed_log.lock().unwrap().push(tid.clone());
                                // Small measurable resume delay so latency telemetry exercises real clock.
                                thread::sleep(Duration::from_millis(12));
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "thread": { "id": tid }, "model": "gpt-6-luna" }
                                    }),
                                );
                            }
                            "turn/start" => {
                                let text = msg["params"]["input"][0]["text"]
                                    .as_str()
                                    .unwrap()
                                    .to_string();
                                inputs_log.lock().unwrap().push(text);
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-m108-2", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": { "threadId": "codex-m108-thr-1", "turn": { "id": "turn-m108-2", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": "codex-m108-thr-1",
                                            "turnId": "turn-m108-2",
                                            "item": {
                                                "id": "msg-resumed-1",
                                                "type": "agentMessage",
                                                "text": "已从原会话恢复并处理暂存消息！"
                                            }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "codex-m108-thr-1",
                                            "turn": { "id": "turn-m108-2", "status": "completed", "items": [], "durationMs": 45 }
                                        }
                                    }),
                                );
                            }
                            _ => {}
                        }
                    }
                });
                Ok(CodexClient::from_io(s2c_read, c2s_write, None))
            }
        });

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\reclaim-lab".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // 1. Start turn -> enters active turn + compaction + background subagent + pending approval.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "run active turn with compaction and approval".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut local_tid = String::new();
        let mut saw_approval = false;
        while !saw_approval {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
                CoreEvent::InteractionRequested { .. } => saw_approval = true,
                _ => {}
            }
        }
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

        // 2. Attempt manual reclaim while busy -> MUST be blocked with active turn, compaction,
        //    pending interactions, pending server requests, and active background task!
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Codex,
            })
            .unwrap();
        loop {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            {
                assert_eq!(report.phase, ReclaimPhase::Blocked);
                assert!(report.process_running);
                assert!(report.alive_child_processes >= 2);
                let kinds: Vec<ReclaimBlockerKind> =
                    report.blockers.iter().map(|b| b.kind).collect();
                assert!(kinds.contains(&ReclaimBlockerKind::ActiveTurn), "{kinds:?}");
                assert!(
                    kinds.contains(&ReclaimBlockerKind::CompactionInProgress),
                    "{kinds:?}"
                );
                assert!(
                    kinds.contains(&ReclaimBlockerKind::PendingInteractions),
                    "{kinds:?}"
                );
                assert!(
                    kinds.contains(&ReclaimBlockerKind::PendingServerRequests),
                    "{kinds:?}"
                );
                assert!(
                    kinds.contains(&ReclaimBlockerKind::ActiveBackgroundTasks),
                    "{kinds:?}"
                );
                break;
            }
        }

        // 3. StopTurn sends turn/interrupt (server holds turn/completed) -> InterruptSettling MUST block reclaim!
        handle
            .try_send(UiCommand::StopTurn {
                thread_id: local_tid.clone(),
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

        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Codex,
            })
            .unwrap();
        loop {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            {
                assert_eq!(report.phase, ReclaimPhase::Blocked);
                assert!(
                    report
                        .blockers
                        .iter()
                        .any(|b| b.kind == ReclaimBlockerKind::InterruptSettling),
                    "expected InterruptSettling blocker, got {:?}",
                    report.blockers
                );
                break;
            }
        }

        // 4. Release turn/completed(interrupted) so all 5 gates pass cleanly.
        release_turn1_tx.send(()).unwrap();
        loop {
            if let CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Idle,
                ..
            } = wait_event(&handle, &mut guard).event
            {
                break;
            }
        }

        let first_job = first_job_slot
            .lock()
            .unwrap()
            .clone()
            .expect("first Job Object captured");
        assert!(
            first_job.alive_pids().unwrap().len() >= 2,
            "Job Object must still have >= 2 live processes before valid reclaim"
        );

        // 5. Trigger valid manual idle reclaim -> enters Reclaiming!
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Codex,
            })
            .unwrap();
        loop {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            {
                assert_eq!(report.phase, ReclaimPhase::Reclaiming);
                break;
            }
        }
        // Wait until the teardown thread actually closed stdin on mock server #1 (mid-reclaim!).
        eof_reached_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("old mock server must observe stdin EOF during reclaim");

        // 6. Mid-reclaim prompt arrival! Must be buffered without error and without spawning a 2nd process yet.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(local_tid.clone()),
                content: "mid-reclaim keepalive prompt".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_buffered_report = false;
        while !saw_buffered_report {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.phase == ReclaimPhase::Reclaiming
                && report.queued_prompts == 1
            {
                saw_buffered_report = true;
            }
        }
        assert_eq!(
            spawn_count.load(Ordering::SeqCst),
            1,
            "must never spawn a second Codex process while old process is still reclaiming"
        );

        // 7. Release old mock server stdout -> Job Object terminates to 0 PIDs -> new process
        //    spawns, calls thread/resume with original native_session_id, records resume_latency_ms,
        //    and dispatches the buffered prompt's turn/start!
        release_eof_tx.send(()).unwrap();

        let mut saw_zero_memory_telemetry = false;
        let mut saw_reclaimed_phase = false;
        let mut recorded_resume_latency: Option<u64> = None;
        let mut saw_resumed_turn_completed = false;

        while !saw_resumed_turn_completed {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::MemoryTelemetryUpdated(tel) => {
                    if tel.alive_child_processes == 0 && tel.codex_private_ws_bytes == 0 {
                        saw_zero_memory_telemetry = true;
                    }
                }
                CoreEvent::ProcessReclaimUpdated(report) => {
                    if report.phase == ReclaimPhase::Reclaimed {
                        assert_eq!(report.alive_child_processes, 0);
                        saw_reclaimed_phase = true;
                    }
                    if let Some(ms) = report.last_resume_latency_ms {
                        recorded_resume_latency = Some(ms);
                        assert_eq!(
                            report.last_resumed_session_id.as_deref(),
                            Some("codex-m108-thr-1")
                        );
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => {
                    saw_resumed_turn_completed = true;
                }
                CoreEvent::Error { operation, message } => {
                    panic!("unexpected core error during reclaim/resume ({operation}): {message}");
                }
                _ => {}
            }
        }

        assert!(
            first_job.alive_pids().unwrap().is_empty(),
            "old Job Object must have zero surviving child processes after reclaim"
        );
        assert!(saw_zero_memory_telemetry, "expected post-reclaim 0-child telemetry");
        assert!(saw_reclaimed_phase, "expected Reclaimed report");
        assert!(
            recorded_resume_latency.is_some(),
            "expected resume_latency_ms to be recorded after cold thread/resume"
        );
        assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
        assert_eq!(
            resumed_calls.lock().unwrap().as_slice(),
            &["codex-m108-thr-1".to_string()]
        );
        assert_eq!(
            turn_inputs_after_resume.lock().unwrap().as_slice(),
            &["mid-reclaim keepalive prompt".to_string()]
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_r009_duplicate_and_empty_turn_diff_updated_does_not_rearm_unread_flag() {
        use std::io::{BufRead, BufReader, Write};

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-r009-diff-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");
        let (send_dup_tx, send_dup_rx) = flume::bounded::<()>(1);
        let (send_clear_tx, send_clear_rx) = flume::bounded::<()>(1);

        let sample_diff = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,1 +1,2 @@\n pub fn a() {}\n+pub fn b() {}\n";

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let dup_rx = send_dup_rx.clone();
            let clear_rx = send_clear_rx.clone();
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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-r009-1" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "turn/start" => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-r009-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-r009-1", "turn": { "id": "turn-r009-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            // 1. First confirmed diff
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/diff/updated",
                                    "params": {
                                        "threadId": "codex-r009-1",
                                        "turnId": "turn-r009-1",
                                        "diff": sample_diff
                                    }
                                }),
                            );
                            // 2. After test calls MarkChangesRead, emit IDENTICAL diff again!
                            let _ = dup_rx.recv_timeout(Duration::from_secs(5));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/diff/updated",
                                    "params": {
                                        "threadId": "codex-r009-1",
                                        "turnId": "turn-r009-1",
                                        "diff": sample_diff
                                    }
                                }),
                            );
                            // Send a reasoning marker so the test knows the duplicate diff was processed.
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/started",
                                    "params": {
                                        "threadId": "codex-r009-1",
                                        "turnId": "turn-r009-1",
                                        "item": { "id": "marker-1", "type": "webSearch", "query": "dup-processed" }
                                    }
                                }),
                            );
                            // 3. Emit explicit empty diff to clear confirmed changes.
                            let _ = clear_rx.recv_timeout(Duration::from_secs(5));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/diff/updated",
                                    "params": {
                                        "threadId": "codex-r009-1",
                                        "turnId": "turn-r009-1",
                                        "diff": ""
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-r009-1",
                                        "turn": { "id": "turn-r009-1", "status": "completed", "items": [], "durationMs": 50 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\r009-diff".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: None,
                content: "test duplicate diff unread guard".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut local_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
                CoreEvent::TurnChangesUpdated { changes, .. } => {
                    assert_eq!(changes.len(), 1);
                    break;
                }
                _ => {}
            }
        }

        // Mark changes read in SQLite, then trigger identical duplicate turn/diff/updated.
        handle
            .try_send(UiCommand::MarkChangesRead {
                thread_id: local_tid.clone(),
            })
            .unwrap();
        // Ensure MarkChangesRead is processed before triggering duplicate diff.
        handle
            .try_send(UiCommand::SelectThread {
                thread_id: local_tid.clone(),
                tail_limit: 20,
            })
            .unwrap();
        loop {
            if let CoreEvent::ThreadSelected { thread, .. } = wait_event(&handle, &mut guard).event
            {
                assert!(!thread.has_unread_changes);
                break;
            }
        }

        send_dup_tx.send(()).unwrap();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TurnChangesUpdated { .. } => {
                    panic!("duplicate identical turn/diff/updated must not emit TurnChangesUpdated");
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Running { action_summary },
                    ..
                } if action_summary.contains("dup-processed") => break,
                _ => {}
            }
        }

        // Verify SQLite has_unread_changes stayed false after duplicate identical diff!
        handle
            .try_send(UiCommand::SelectThread {
                thread_id: local_tid.clone(),
                tail_limit: 20,
            })
            .unwrap();
        loop {
            if let CoreEvent::ThreadSelected { thread, .. } = wait_event(&handle, &mut guard).event
            {
                assert!(
                    !thread.has_unread_changes,
                    "duplicate turn/diff/updated must not re-set SQLite has_unread_changes"
                );
                assert_eq!(thread.turn_changes.len(), 1);
                break;
            }
        }

        // Now trigger explicit empty diff -> clears SQLite turn_changes & has_unread_changes!
        send_clear_tx.send(()).unwrap();
        let mut saw_empty_clear = false;
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TurnChangesUpdated { changes, .. } => {
                    assert!(changes.is_empty());
                    saw_empty_clear = true;
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                _ => {}
            }
        }
        assert!(saw_empty_clear);

        handle.shutdown();

        let db = WorkbenchDb::open(&db_path).unwrap();
        let meta = db
            .get_thread_metadata(&local_tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert!(!meta.has_unread_changes);
        assert!(db.load_thread_turn_changes(&local_tid).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_m109_disconnect_thread_read_skips_resend_when_native_accepted() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m109-accepted-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let turn_starts_on_second = Arc::new(AtomicUsize::new(0));
        let thread_read_calls = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));

        let spawn_count_f = Arc::clone(&spawn_count);
        let turn_starts_2_f = Arc::clone(&turn_starts_on_second);
        let thread_read_f = Arc::clone(&thread_read_calls);

        let factory: CodexClientFactory = Arc::new(move || {
            let nth = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let turn_starts_2 = Arc::clone(&turn_starts_2_f);
            let read_log = Arc::clone(&thread_read_f);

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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-m109-thr-acc" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "turn/start" => {
                            if nth == 1 {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-acc-1", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": { "threadId": "codex-m109-thr-acc", "turn": { "id": "turn-acc-1", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                // Simulate abrupt process crash / stdout EOF mid-turn (no turn/completed!).
                                break;
                            } else {
                                turn_starts_2.fetch_add(1, Ordering::SeqCst);
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-dup-forbidden", "status": "inProgress", "items": [] } }
                                    }),
                                );
                            }
                        }
                        "thread/read" => {
                            let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                            let inc = msg["params"]["includeTurns"].as_bool().unwrap_or(false);
                            read_log.lock().unwrap().push((tid.clone(), inc));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "thread": {
                                            "id": tid,
                                            "turns": [
                                                {
                                                    "id": "turn-acc-1",
                                                    "status": "completed",
                                                    "durationMs": 320,
                                                    "items": [
                                                        {
                                                            "id": "u-acc-1",
                                                            "type": "userMessage",
                                                            "content": [{ "type": "text", "text": "验证断连后原生已受理防重发" }]
                                                        },
                                                        {
                                                            "id": "a-acc-1",
                                                            "type": "agentMessage",
                                                            "text": "原生会话已实际完成本次回答，同步补齐缺失内容。"
                                                        }
                                                    ]
                                                }
                                            ]
                                        }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\m109-accepted".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: None,
                content: "验证断连后原生已受理防重发".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut local_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
                CoreEvent::DisconnectCheckPending {
                    thread_id,
                    native_session_id,
                    prompt_text,
                    expected_turn_id,
                    ..
                } => {
                    assert_eq!(thread_id, local_tid);
                    assert_eq!(native_session_id, "codex-m109-thr-acc");
                    assert_eq!(prompt_text, "验证断连后原生已受理防重发");
                    assert_eq!(expected_turn_id.as_deref(), Some("turn-acc-1"));
                    break;
                }
                _ => {}
            }
        }

        // Crucial invariant: zero silent auto-resend / zero automatic second spawn!
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

        // User triggers "核对并恢复" -> calls `thread/read(includeTurns: true)`.
        handle
            .try_send(UiCommand::CheckDisconnectRecovery {
                thread_id: local_tid.clone(),
            })
            .unwrap();

        let mut synced_agent_text = None;
        let mut saw_skip_notice = false;
        let mut saw_resolved = false;
        while !saw_resolved {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::DisconnectRetryPrompt { .. } => {
                    panic!("must NOT prompt retry when native thread/read already accepted turn");
                }
                CoreEvent::TranscriptItemUpserted { item, .. } => {
                    if item.item.id() == "a-acc-1" {
                        synced_agent_text = item.item.copyable_message_text().map(str::to_string);
                    }
                }
                CoreEvent::TranscriptItemAppended { item, .. } => {
                    if let TranscriptItem::SystemNotice { content, .. } = item.item
                        && content.contains("原生记录已受理本次回合，已跳过重复发送")
                    {
                        saw_skip_notice = true;
                    }
                }
                CoreEvent::DisconnectRecoveryResolved {
                    thread_id,
                    accepted_by_native,
                    ..
                } => {
                    assert_eq!(thread_id, local_tid);
                    assert!(accepted_by_native);
                    saw_resolved = true;
                }
                _ => {}
            }
        }

        assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
        assert_eq!(
            turn_starts_on_second.load(Ordering::SeqCst),
            0,
            "must NEVER resend turn/start when native thread/read already contains the turn"
        );
        assert_eq!(
            thread_read_calls.lock().unwrap().as_slice(),
            &[("codex-m109-thr-acc".to_string(), true)]
        );
        assert_eq!(
            synced_agent_text.as_deref(),
            Some("原生会话已实际完成本次回答，同步补齐缺失内容。")
        );
        assert!(saw_skip_notice);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_m109_disconnect_not_found_prompts_retry_confirm_and_dismiss() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m109-retry-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let retry_turn_inputs = Arc::new(Mutex::new(Vec::<String>::new()));

        let spawn_count_f = Arc::clone(&spawn_count);
        let retry_inputs_f = Arc::clone(&retry_turn_inputs);

        let factory: CodexClientFactory = Arc::new(move || {
            let nth = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let retry_inputs = Arc::clone(&retry_inputs_f);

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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-m109-thr-retry" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "thread/resume" => {
                            let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "thread": { "id": tid }, "model": "gpt-6-luna" }
                                }),
                            );
                        }
                        "thread/read" => {
                            let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                            let turns = if nth == 2 {
                                serde_json::json!([])
                            } else {
                                // Only turn-retry-1 completed earlier; turn-dismiss-2 was NOT persisted!
                                serde_json::json!([
                                    {
                                        "id": "turn-retry-1",
                                        "status": "completed",
                                        "items": [
                                            {
                                                "id": "u-r1",
                                                "type": "userMessage",
                                                "content": [{ "type": "text", "text": "第一轮断连待重试消息" }]
                                            }
                                        ]
                                    }
                                ])
                            };
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "thread": { "id": tid, "turns": turns } }
                                }),
                            );
                        }
                        "turn/start" => {
                            let text = msg["params"]["input"][0]["text"]
                                .as_str()
                                .unwrap()
                                .to_string();
                            if nth == 1 {
                                // Crash right as turn/start arrives (never replies to turn/start!).
                                break;
                            } else if nth == 2 {
                                retry_inputs.lock().unwrap().push(text.clone());
                                if text == "第一轮断连待重试消息" {
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "id": id.unwrap(),
                                            "result": { "turn": { "id": "turn-retry-1", "status": "inProgress", "items": [] } }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "turn/started",
                                            "params": { "threadId": "codex-m109-thr-retry", "turn": { "id": "turn-retry-1", "status": "inProgress", "items": [] } }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "item/completed",
                                            "params": {
                                                "threadId": "codex-m109-thr-retry",
                                                "turnId": "turn-retry-1",
                                                "item": { "id": "a-retry-1", "type": "agentMessage", "text": "显式确认重试成功！" }
                                            }
                                        }),
                                    );
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "method": "turn/completed",
                                            "params": {
                                                "threadId": "codex-m109-thr-retry",
                                                "turn": { "id": "turn-retry-1", "status": "completed", "items": [], "durationMs": 55 }
                                            }
                                        }),
                                    );
                                } else {
                                    // Second prompt disconnects mid-turn for Dismiss branch verification.
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "id": id.unwrap(),
                                            "result": { "turn": { "id": "turn-dismiss-2", "status": "inProgress", "items": [] } }
                                        }),
                                    );
                                    break;
                                }
                            } else {
                                retry_inputs.lock().unwrap().push(text);
                            }
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\m109-retry".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // 1. Prompt disconnects while `turn/start` is in flight -> DisconnectCheckPending (expected_turn_id = None).
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "第一轮断连待重试消息".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut local_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
                CoreEvent::DisconnectCheckPending {
                    expected_turn_id, ..
                } => {
                    assert_eq!(expected_turn_id, None);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

        // 2. CheckDisconnectRecovery -> thread/read finds empty turns -> emits DisconnectRetryPrompt (NO resend yet!).
        handle
            .try_send(UiCommand::CheckDisconnectRecovery {
                thread_id: local_tid.clone(),
            })
            .unwrap();
        loop {
            if let CoreEvent::DisconnectRetryPrompt {
                thread_id,
                prompt_text,
                reason,
            } = wait_event(&handle, &mut guard).event
            {
                assert_eq!(thread_id, local_tid);
                assert_eq!(prompt_text, "第一轮断连待重试消息");
                assert!(!reason.is_empty());
                break;
            }
        }
        assert!(retry_turn_inputs.lock().unwrap().is_empty());

        // 3. Explicit user confirmation (`ConfirmDisconnectRetry`) -> resumes & sends original prompt once!
        handle
            .try_send(UiCommand::ConfirmDisconnectRetry {
                thread_id: local_tid.clone(),
            })
            .unwrap();
        loop {
            if let CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } = wait_event(&handle, &mut guard).event
            {
                break;
            }
        }
        assert_eq!(
            retry_turn_inputs.lock().unwrap().as_slice(),
            &["第一轮断连待重试消息".to_string()]
        );

        // 4. Trigger second disconnect and exercise explicit `DismissDisconnectRetry` (zero resend).
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(local_tid.clone()),
                content: "第二轮断连后用户选择放弃".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        loop {
            if matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::DisconnectCheckPending { .. }
            ) {
                break;
            }
        }
        handle
            .try_send(UiCommand::CheckDisconnectRecovery {
                thread_id: local_tid.clone(),
            })
            .unwrap();
        loop {
            if matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::DisconnectRetryPrompt { .. }
            ) {
                break;
            }
        }
        handle
            .try_send(UiCommand::DismissDisconnectRetry {
                thread_id: local_tid.clone(),
            })
            .unwrap();
        loop {
            if let CoreEvent::DisconnectRecoveryResolved {
                accepted_by_native, ..
            } = wait_event(&handle, &mut guard).event
            {
                assert!(!accepted_by_native);
                break;
            }
        }

        // Confirm no duplicate resend happened on dismiss, and SQLite has exactly 2 UserMessages total.
        assert_eq!(retry_turn_inputs.lock().unwrap().len(), 2);
        handle.shutdown();

        let db = WorkbenchDb::open(&db_path).unwrap();
        let tail = db.load_transcript_tail(&local_tid, 40).unwrap();
        let user_msgs: Vec<_> = tail
            .items
            .iter()
            .filter(|s| matches!(s.item, TranscriptItem::UserMessage { .. }))
            .collect();
        assert_eq!(
            user_msgs.len(),
            2,
            "ConfirmDisconnectRetry must not duplicate UserMessage rows in SQLite"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_m109_rejecting_command_and_file_approvals_allows_subsequent_turn_start() {
        use std::io::{BufRead, BufReader, Write};

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m109-reject-next-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let decisions_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let turns_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let decisions_f = Arc::clone(&decisions_seen);
        let turns_f = Arc::clone(&turns_seen);

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let decisions = Arc::clone(&decisions_f);
            let turns = Arc::clone(&turns_f);

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut turn_num = 0usize;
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
                    if msg.get("method").is_none() && msg.get("result").is_some() {
                        let req_id = msg["id"].as_i64().unwrap_or(0);
                        let decision = msg["result"]["decision"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        decisions.lock().unwrap().push(format!("{req_id}:{decision}"));
                        if req_id == 401 {
                            // After command approval rejected, ask for file change approval next.
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 402,
                                    "method": "item/fileChange/requestApproval",
                                    "params": {
                                        "threadId": "codex-m109-reject",
                                        "turnId": "turn-rej-1",
                                        "itemId": "edit-402",
                                        "reason": "write Cargo.toml"
                                    }
                                }),
                            );
                        } else if req_id == 402 {
                            // After file change approval rejected, finish turn 1 cleanly.
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-m109-reject",
                                        "turn": { "id": "turn-rej-1", "status": "completed", "items": [], "durationMs": 40 }
                                    }
                                }),
                            );
                        }
                        continue;
                    }

                    let method = msg["method"].as_str().unwrap_or("");
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-m109-reject" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "turn/start" => {
                            turn_num += 1;
                            let text = msg["params"]["input"][0]["text"]
                                .as_str()
                                .unwrap()
                                .to_string();
                            turns.lock().unwrap().push(text);
                            let turn_id = format!("turn-rej-{turn_num}");
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-m109-reject", "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                                }),
                            );
                            if turn_num == 1 {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": 401,
                                        "method": "item/commandExecution/requestApproval",
                                        "params": {
                                            "threadId": "codex-m109-reject",
                                            "turnId": "turn-rej-1",
                                            "itemId": "cmd-401",
                                            "command": "rm -rf build"
                                        }
                                    }),
                                );
                            } else {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": "codex-m109-reject",
                                            "turnId": turn_id,
                                            "item": { "id": "a-rej-2", "type": "agentMessage", "text": "拒绝审批后第二轮正常执行完成。" }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "codex-m109-reject",
                                            "turn": { "id": turn_id, "status": "completed", "items": [], "durationMs": 30 }
                                        }
                                    }),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\m109-reject".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "第一轮触发命令和文件审批".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut local_tid = String::new();
        let cmd_iid = loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
                CoreEvent::InteractionRequested { item, .. } => {
                    break item.item.interaction_id().unwrap().to_string();
                }
                _ => {}
            }
        };

        // Reject command approval -> wait for file change approval.
        handle
            .try_send(UiCommand::ResolveApproval {
                thread_id: local_tid.clone(),
                interaction_id: cmd_iid,
                approved: false,
                note: Some("拒绝危险命令".into()),
            })
            .unwrap();

        let file_iid = loop {
            if let CoreEvent::InteractionRequested { item, .. } =
                wait_event(&handle, &mut guard).event
            {
                break item.item.interaction_id().unwrap().to_string();
            }
        };

        // Reject file change approval -> wait for turn 1 completion.
        handle
            .try_send(UiCommand::ResolveApproval {
                thread_id: local_tid.clone(),
                interaction_id: file_iid,
                approved: false,
                note: Some("拒绝改文件".into()),
            })
            .unwrap();

        loop {
            if let CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } = wait_event(&handle, &mut guard).event
            {
                break;
            }
        }

        // Now send Turn 2 on the same thread -> must dispatch `turn/start` cleanly!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(local_tid.clone()),
                content: "拒绝后继续发出下一轮".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_turn2_answer = false;
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TranscriptItemUpserted { item, .. } if item.item.id() == "a-rej-2" => {
                    saw_turn2_answer = true;
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } if saw_turn2_answer => break,
                _ => {}
            }
        }

        assert_eq!(
            decisions_seen.lock().unwrap().as_slice(),
            &["401:decline".to_string(), "402:decline".to_string()]
        );
        assert_eq!(
            turns_seen.lock().unwrap().as_slice(),
            &[
                "第一轮触发命令和文件审批".to_string(),
                "拒绝后继续发出下一轮".to_string()
            ]
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_m109_stop_turn_interrupt_allows_subsequent_turn_start() {
        use std::io::{BufRead, BufReader, Write};

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m109-stop-next-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let interrupted_turns = Arc::new(Mutex::new(Vec::<String>::new()));
        let turns_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let interrupted_f = Arc::clone(&interrupted_turns);
        let turns_f = Arc::clone(&turns_seen);

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let interrupted = Arc::clone(&interrupted_f);
            let turns = Arc::clone(&turns_f);

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut turn_num = 0usize;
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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-m109-stop" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "turn/start" => {
                            turn_num += 1;
                            let text = msg["params"]["input"][0]["text"]
                                .as_str()
                                .unwrap()
                                .to_string();
                            turns.lock().unwrap().push(text);
                            let turn_id = format!("turn-stop-{turn_num}");
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-m109-stop", "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                                }),
                            );
                            if turn_num == 1 {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/agentMessage/delta",
                                        "params": { "threadId": "codex-m109-stop", "turnId": "turn-stop-1", "itemId": "a-stop-1", "delta": "正在输出…" }
                                    }),
                                );
                            } else {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": "codex-m109-stop",
                                            "turnId": turn_id,
                                            "item": { "id": "a-stop-2", "type": "agentMessage", "text": "停止中断后下一轮正常完成！" }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "codex-m109-stop",
                                            "turn": { "id": turn_id, "status": "completed", "items": [], "durationMs": 25 }
                                        }
                                    }),
                                );
                            }
                        }
                        "turn/interrupt" => {
                            let tid = msg["params"]["turnId"].as_str().unwrap().to_string();
                            interrupted.lock().unwrap().push(tid.clone());
                            send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-m109-stop",
                                        "turn": { "id": tid, "status": "interrupted", "items": [], "durationMs": 15 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\m109-stop".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "第一轮将被手动停止".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut local_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
                CoreEvent::StreamTextDelta { .. } => break,
                _ => {}
            }
        }

        handle
            .try_send(UiCommand::StopTurn {
                thread_id: local_tid.clone(),
            })
            .unwrap();
        let mut saw_stopped = false;
        let mut saw_idle = false;
        while !(saw_stopped && saw_idle) {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TurnStopped { .. } => saw_stopped = true,
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Idle,
                    ..
                } => saw_idle = true,
                _ => {}
            }
        }

        // Send Turn 2 immediately after StopTurn -> must work cleanly!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(local_tid),
                content: "停止后再发第二轮".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_turn2_answer = false;
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TranscriptItemUpserted { item, .. } if item.item.id() == "a-stop-2" => {
                    saw_turn2_answer = true;
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } if saw_turn2_answer => break,
                _ => {}
            }
        }

        assert_eq!(
            interrupted_turns.lock().unwrap().as_slice(),
            &["turn-stop-1".to_string()]
        );
        assert_eq!(
            turns_seen.lock().unwrap().as_slice(),
            &[
                "第一轮将被手动停止".to_string(),
                "停止后再发第二轮".to_string()
            ]
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_m109_restart_same_sqlite_resumes_original_native_session_id() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m109-restart-resume-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        // --- Session 1: Create thread, start native session "codex-restart-sess-99", complete turn 1, shutdown. ---
        let factory1: CodexClientFactory = Arc::new(|| {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-restart-sess-99" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "turn/start" => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-s1-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-restart-sess-99",
                                        "turnId": "turn-s1-1",
                                        "item": { "id": "a-s1-1", "type": "agentMessage", "text": "重启前第一轮回复。" }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-restart-sess-99",
                                        "turn": { "id": "turn-s1-1", "status": "completed", "items": [], "durationMs": 40 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle1 = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory1,
        );
        let mut guard1 = EventSeqGuard::new();
        handle1
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\m109-restart".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle1, &mut guard1).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };
        handle1
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "重启前第一轮提问".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut local_tid = String::new();
        loop {
            match wait_event(&handle1, &mut guard1).event {
                CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                _ => {}
            }
        }
        handle1.shutdown();

        // --- Session 2: Reopen exact same SQLite DB -> zero spawns on LoadInitialState / SelectThread,
        //     then SubmitPrompt resumes "codex-restart-sess-99" via `thread/resume` (never `thread/start`)! ---
        let spawns_s2 = Arc::new(AtomicUsize::new(0));
        let resumed_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let started_count_s2 = Arc::new(AtomicUsize::new(0));
        let spawns_s2_f = Arc::clone(&spawns_s2);
        let resumed_f = Arc::clone(&resumed_ids);
        let started_f = Arc::clone(&started_count_s2);

        let factory2: CodexClientFactory = Arc::new(move || {
            spawns_s2_f.fetch_add(1, Ordering::SeqCst);
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let resumed = Arc::clone(&resumed_f);
            let started = Arc::clone(&started_f);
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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => {
                            started.fetch_add(1, Ordering::SeqCst);
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "thread": { "id": "unexpected-new-thread" }, "model": "gpt-6-luna" }
                                }),
                            );
                        }
                        "thread/resume" => {
                            let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                            resumed.lock().unwrap().push(tid.clone());
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "thread": { "id": tid }, "model": "gpt-6-luna" }
                                }),
                            );
                        }
                        "turn/start" => {
                            let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                            assert_eq!(tid, "codex-restart-sess-99");
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-s2-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": tid,
                                        "turnId": "turn-s2-1",
                                        "item": { "id": "a-s2-1", "type": "agentMessage", "text": "重启后原会话续聊成功！" }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": tid,
                                        "turn": { "id": "turn-s2-1", "status": "completed", "items": [], "durationMs": 35 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle2 = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory2,
        );
        let mut guard2 = EventSeqGuard::new();

        handle2
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 20,
            })
            .unwrap();
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::InitialStateLoaded(snap) => {
                assert_eq!(snap.threads_page.threads.len(), 1);
                assert_eq!(snap.threads_page.threads[0].id, local_tid);
                assert_eq!(
                    snap.threads_page.threads[0].native_session_id.as_deref(),
                    Some("codex-restart-sess-99")
                );
            }
            other => panic!("expected InitialStateLoaded, got {other:?}"),
        }
        assert_eq!(spawns_s2.load(Ordering::SeqCst), 0);

        handle2
            .try_send(UiCommand::SelectThread {
                thread_id: local_tid.clone(),
                tail_limit: 40,
            })
            .unwrap();
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::ThreadSelected { tail_page, .. } => {
                assert!(tail_page.items.iter().any(|s| s.item.id() == "a-s1-1"));
            }
            other => panic!("expected ThreadSelected, got {other:?}"),
        }
        assert_eq!(spawns_s2.load(Ordering::SeqCst), 0);

        handle2
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(local_tid),
                content: "重启后继续聊原会话".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_s2_reply = false;
        loop {
            match wait_event(&handle2, &mut guard2).event {
                CoreEvent::TranscriptItemUpserted { item, .. } if item.item.id() == "a-s2-1" => {
                    saw_s2_reply = true;
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } if saw_s2_reply => break,
                _ => {}
            }
        }

        assert_eq!(spawns_s2.load(Ordering::SeqCst), 1);
        assert_eq!(started_count_s2.load(Ordering::SeqCst), 0);
        assert_eq!(
            resumed_ids.lock().unwrap().as_slice(),
            &["codex-restart-sess-99".to_string()]
        );

        handle2.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_runtime_r010_reclaim_guards_refresh_models_stop_turn_queued_failed_start_and_job_err() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::AtomicUsize;

        // 1. R-010: `alive_pids()` Err during reclaim teardown must fail explicitly, never silently become empty!
        let (ok, rem, err) = evaluate_reclaim_teardown_result(
            Ok(()),
            Some(Err(crate::process::JobError {
                message: "Win32 QueryInformationJobObject error 6".into(),
            })),
        );
        assert!(!ok);
        assert!(rem.is_empty());
        assert!(
            err.as_deref()
                .is_some_and(|m| m.contains("核对 Job Object 存活子进程失败")),
            "expected explicit JobError detail, got {err:?}"
        );

        // 2. Live CoreRuntime test covering:
        //    - Failed `thread/start` must NOT pollute `codex_hosted_threads` (subsequent reclaim succeeds)
        //    - During `Reclaiming`, `RefreshModels` is rejected without spawning a 2nd Codex process
        //    - During `Reclaiming`, `StopTurn` drops that thread's queued prompt so post-reclaim does NOT spawn!
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-r010-guards-test-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let db_path = dir.join("workbench.db");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let (eof_reached_tx, eof_reached_rx) = flume::bounded::<()>(1);
        let (release_eof_tx, release_eof_rx) = flume::bounded::<()>(1);
        let spawn_count_f = Arc::clone(&spawn_count);

        let factory: CodexClientFactory = Arc::new(move || {
            let nth = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let eof_tx = eof_reached_tx.clone();
            let rel_rx = release_eof_rx.clone();

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut thread_start_calls = 0usize;
                let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                    let s = serde_json::to_string(&val).unwrap();
                    let _ = w.write_all(s.as_bytes());
                    let _ = w.write_all(b"\n");
                    let _ = w.flush();
                };
                loop {
                    line.clear();
                    if br.read_line(&mut line).unwrap_or(0) == 0 {
                        if nth == 1 {
                            let _ = eof_tx.send(());
                            let _ = rel_rx.recv_timeout(Duration::from_secs(5));
                        }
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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => {
                            thread_start_calls += 1;
                            if thread_start_calls == 1 {
                                // First thread/start fails with RPC error -> must NOT stick in codex_hosted_threads!
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "error": { "code": -32000, "message": "simulated thread/start failure" }
                                    }),
                                );
                            } else {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "thread": { "id": "codex-r010-ok-1" }, "model": "gpt-6-luna" }
                                    }),
                                );
                            }
                        }
                        "turn/start" => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-r010-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-r010-ok-1",
                                        "turn": { "id": "turn-r010-1", "status": "completed", "items": [], "durationMs": 20 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\r010-guards".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // Step A: Submit prompt on thread 1 whose `thread/start` fails.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "首次建线程失败测试".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        loop {
            if let CoreEvent::Error { operation, .. } = wait_event(&handle, &mut guard).event
                && operation == "CodexSubmitPrompt"
            {
                break;
            }
        }

        // Step B: Submit prompt on thread 2 which succeeds & completes cleanly.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "第二个线程正常完成".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut ok_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => ok_tid = thread.id,
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                _ => {}
            }
        }

        // Step C: Trigger ReclaimIdleProcess -> MUST pass (not blocked by failed thread 1!).
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Codex,
            })
            .unwrap();
        loop {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            {
                assert_eq!(
                    report.phase,
                    ReclaimPhase::Reclaiming,
                    "failed thread/start must not block subsequent reclaim: {report:?}"
                );
                break;
            }
        }
        eof_reached_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("reclaim must close old server stdin");

        // Step D: During `Reclaiming`, `RefreshModels` MUST be rejected without spawning a 2nd Codex!
        handle
            .try_send(UiCommand::RefreshModels {
                harness: HarnessKind::Codex,
            })
            .unwrap();
        loop {
            if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
                && operation == "RefreshModels"
            {
                assert!(message.contains("回收"), "{message}");
                break;
            }
        }
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

        // Step E: Queue a prompt mid-reclaim, then immediately `StopTurn` on that thread ->
        //         MUST drop the queued prompt so completing reclaim does NOT spawn a 2nd Codex!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(ok_tid.clone()),
                content: "回收途中发送但随即被停止".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        loop {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.queued_prompts == 1
            {
                break;
            }
        }

        handle
            .try_send(UiCommand::StopTurn { thread_id: ok_tid })
            .unwrap();
        let mut saw_queue_dropped = false;
        let mut saw_turn_stopped = false;
        while !(saw_queue_dropped && saw_turn_stopped) {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ProcessReclaimUpdated(report) if report.queued_prompts == 0 => {
                    saw_queue_dropped = true;
                }
                CoreEvent::TurnStopped { .. } => saw_turn_stopped = true,
                _ => {}
            }
        }

        // Release old server teardown -> finishes cleanly with 0 queued prompts & ZERO 2nd spawn!
        release_eof_tx.send(()).unwrap();
        loop {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.phase == ReclaimPhase::Reclaimed
            {
                assert_eq!(report.queued_prompts, 0);
                break;
            }
        }
        assert_eq!(
            spawn_count.load(Ordering::SeqCst),
            1,
            "stopped queued prompt must never spawn a fresh Codex process after reclaim"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_core_runtime_4_extension_ui_types_single_reply_inbox_sync_and_cold_resume() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-pi-4ui-cold-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-pi");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");

        let pi_dir = dir.join("pi-state");
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let resumed_with_session_file = Arc::new(Mutex::new(Vec::<Option<PathBuf>>::new()));

        let make_pi_factory = |pi_dir: PathBuf,
                               ws: PathBuf,
                               spawns: Arc<AtomicUsize>,
                               seen_files: Arc<Mutex<Vec<Option<PathBuf>>>>|
         -> PiClientFactory {
            Arc::new(move |req: &PiSessionLaunchRequest| {
                spawns.fetch_add(1, Ordering::SeqCst);
                seen_files.lock().unwrap().push(req.session_file.clone());
                let (cfg, _) = create_fake_pi_launch_config(
                    &pi_dir,
                    req.cwd.as_deref().unwrap_or(&ws),
                    req.session_file.as_deref(),
                    false,
                );
                PiClient::spawn(&cfg)
            })
        };

        let pi_factory = make_pi_factory(
            pi_dir.clone(),
            workspace.clone(),
            Arc::clone(&spawn_count),
            Arc::clone(&resumed_with_session_file),
        );

        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(pi_factory),
        );
        let mut guard = EventSeqGuard::new();
        let mut store = WorkbenchStore::empty_for_persistence();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                let id = project.id.clone();
                store.apply_workspace_opened(project, projects);
                id
            }
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        store.set_new_thread_harness(HarnessKind::Pi);
        assert_eq!(store.active_harness(), HarnessKind::Pi);

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "ALL_FOUR_UI".into(),
                harness: HarnessKind::Pi,
                model_id: Some("anthropic/claude-sonnet-4".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut thread_id = String::new();
        let mut persisted_session_id = None;
        let mut persisted_session_file = None;
        let mut resolved_ui_count = 0usize;
        let mut saw_editor_multiline = false;
        let mut saw_final_text = String::new();

        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let ev = wait_event(&handle, &mut guard).event;
            match ev {
                CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin,
                } => {
                    thread_id = thread.id.clone();
                    store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                }
                CoreEvent::NativeSessionUpdated {
                    native_session_id, ..
                } => {
                    persisted_session_id = native_session_id;
                }
                CoreEvent::NativeSessionFileUpdated {
                    thread_id: tid,
                    native_session_file,
                } => {
                    persisted_session_file = native_session_file.clone();
                    store.apply_native_session_file_updated(&tid, native_session_file);
                }
                CoreEvent::ModelsLoaded { harness, models } => {
                    store.apply_models_loaded(harness, models);
                }
                CoreEvent::ThinkingLevelsLoaded { harness, levels } => {
                    store.apply_thinking_levels_loaded(harness, levels);
                }
                CoreEvent::InteractionRequested {
                    updated_thread,
                    item,
                } => {
                    let iid = item.item.interaction_id().unwrap().to_string();
                    store.apply_interaction_requested(updated_thread, item.clone());
                    assert_eq!(
                        store.pending_interaction_count(),
                        1,
                        "sidebar inbox badge must reflect active Pi extension_ui_request"
                    );

                    if let TranscriptItem::Interaction { card, .. } = &item.item {
                        match &card.payload {
                            crate::model::InteractionPayload::Approval(detail) => {
                                assert_eq!(detail.target, crate::model::ApprovalTargetKind::Confirm);
                                // Send twice to verify atomic single-consume write-back!
                                handle
                                    .try_send(UiCommand::ResolveApproval {
                                        thread_id: thread_id.clone(),
                                        interaction_id: iid.clone(),
                                        approved: true,
                                        note: None,
                                    })
                                    .unwrap();
                                handle
                                    .try_send(UiCommand::ResolveApproval {
                                        thread_id: thread_id.clone(),
                                        interaction_id: iid,
                                        approved: false,
                                        note: Some("duplicate must be ignored".into()),
                                    })
                                    .unwrap();
                            }
                            crate::model::InteractionPayload::Question(detail) => {
                                if !detail.options.is_empty() {
                                    handle
                                        .try_send(UiCommand::ResolveQuestion {
                                            thread_id: thread_id.clone(),
                                            interaction_id: iid.clone(),
                                            selected_options: vec!["opt-1".into()],
                                            free_text: None,
                                        })
                                        .unwrap();
                                    handle
                                        .try_send(UiCommand::ResolveQuestion {
                                            thread_id: thread_id.clone(),
                                            interaction_id: iid,
                                            selected_options: vec!["opt-0".into()],
                                            free_text: None,
                                        })
                                        .unwrap();
                                } else if detail.multiline {
                                    saw_editor_multiline = true;
                                    assert_eq!(detail.draft_free_text, "line1\nline2");
                                    handle
                                        .try_send(UiCommand::ResolveQuestion {
                                            thread_id: thread_id.clone(),
                                            interaction_id: iid,
                                            selected_options: Vec::new(),
                                            free_text: Some("line1\nline2\nfinal".into()),
                                        })
                                        .unwrap();
                                } else {
                                    handle
                                        .try_send(UiCommand::ResolveQuestion {
                                            thread_id: thread_id.clone(),
                                            interaction_id: iid,
                                            selected_options: Vec::new(),
                                            free_text: Some("012".into()),
                                        })
                                        .unwrap();
                                }
                            }
                        }
                    }
                }
                CoreEvent::InteractionResolved {
                    updated_thread,
                    interaction_id,
                    resolution,
                } => {
                    store.apply_interaction_resolved(updated_thread, &interaction_id, resolution);
                    assert_eq!(
                        store.pending_interaction_count(),
                        0,
                        "inbox badge must decrement immediately after Pi UI resolution"
                    );
                    resolved_ui_count += 1;
                }
                CoreEvent::TranscriptItemUpserted { item, .. } => {
                    if let TranscriptItem::AssistantMessage { content, .. } = &item.item {
                        saw_final_text = content.clone();
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                _ => {}
            }
        }

        assert_eq!(resolved_ui_count, 4);
        assert!(saw_editor_multiline);
        assert!(saw_final_text.contains("confirm=true"));
        assert!(saw_final_text.contains("select=stable"));
        assert!(saw_final_text.contains("input=012"));
        assert!(saw_final_text.contains(r#"editor="line1\nline2\nfinal""#));
        assert!(persisted_session_id.is_some());
        let sf = persisted_session_file.expect("native_session_file must be persisted");
        assert_eq!(store.native_session_file_for(&thread_id), Some(sf.as_str()));

        // Verify strictly 4 extension_ui_response wire frames (zero duplicates!).
        let log_content = std::fs::read_to_string(pi_dir.join("wire-log.jsonl")).unwrap();
        let ui_resp_count = log_content
            .lines()
            .filter(|l| l.contains(r#""type":"extension_ui_response""#))
            .count();
        assert_eq!(ui_resp_count, 4, "duplicate extension_ui_response written to Pi");

        handle.shutdown();

        // Cold restart: reopen the exact same SQLite DB and verify `--session <native_session_file>` resume!
        let pi_factory2 = make_pi_factory(
            pi_dir.clone(),
            workspace.clone(),
            Arc::clone(&spawn_count),
            Arc::clone(&resumed_with_session_file),
        );
        let handle2 = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(pi_factory2),
        );
        let mut guard2 = EventSeqGuard::new();
        handle2
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 20,
            })
            .unwrap();
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::InitialStateLoaded(snap) => {
                assert_eq!(
                    snap.native_session_files
                        .get(&thread_id)
                        .map(String::as_str),
                    Some(sf.as_str())
                );
            }
            other => panic!("expected InitialStateLoaded, got {other:?}"),
        }

        handle2
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "冷重启后继续追问".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        loop {
            if let CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } = wait_event(&handle2, &mut guard2).event
            {
                break;
            }
        }

        let seen = resumed_with_session_file.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], None);
        assert_eq!(seen[1], Some(PathBuf::from(&sf)));
        drop(seen);

        handle2.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_stop_turn_and_crash_auto_settle_pending_ui_without_affecting_coexisting_codex() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
        use std::io::{BufRead as _, BufReader, Write as _};

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-codex-pi-coexist-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("shared-ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");

        // Fake Codex in-memory stdio server
        let codex_factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut turn_n = 0usize;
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
                                "result": { "userAgent": "codex-coexist/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-coexist-1" }, "model": "gpt-5.3-codex" }
                            }),
                        ),
                        "turn/start" => {
                            turn_n += 1;
                            let turn_id = format!("codex-turn-{turn_n}");
                            let prompt = msg["params"]["input"][0]["text"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-coexist-1",
                                        "turnId": turn_id,
                                        "item": { "id": format!("codex-msg-{turn_n}"), "type": "agentMessage", "text": format!("Codex正常响应#{turn_n}: {prompt}") }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-coexist-1",
                                        "turn": { "id": turn_id, "status": "completed", "items": [], "durationMs": 15 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let pi_dir_clone = pi_dir.clone();
        let ws_clone = workspace.clone();
        let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let sub_dir = pi_dir_clone.join(&req.local_thread_id);
            let (cfg, _) = create_fake_pi_launch_config(
                &sub_dir,
                req.cwd.as_deref().unwrap_or(&ws_clone),
                req.session_file.as_deref(),
                false,
            );
            PiClient::spawn(&cfg)
        });

        let handle = CoreRuntime::spawn_file_with_factories(
            db_path,
            CoreRuntimeConfig::default(),
            Some(codex_factory),
            Some(pi_factory),
        );
        let mut guard = EventSeqGuard::new();
        let mut store = WorkbenchStore::empty_for_persistence();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                let id = project.id.clone();
                store.apply_workspace_opened(project, projects);
                id
            }
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // 1. Start a Codex thread in `shared-ws`.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "Codex 首轮探测".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut codex_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin,
                } => {
                    codex_tid = thread.id.clone();
                    store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: ThreadRunState::Completed,
                    turn_metrics,
                } if thread_id == codex_tid => {
                    store.apply_thread_state_updated(
                        &thread_id,
                        ThreadRunState::Completed,
                        turn_metrics,
                    );
                    break;
                }
                _ => {}
            }
        }

        // 2. Start Pi thread #1 in the SAME workspace with WAIT_ABORT_UI, then StopTurn -> auto-settle!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "WAIT_ABORT_UI".into(),
                harness: HarnessKind::Pi,
                model_id: Some("anthropic/claude-sonnet-4".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut pi_tid_1 = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin,
                } => {
                    pi_tid_1 = thread.id.clone();
                    store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                }
                CoreEvent::ModelsLoaded { harness, models } => {
                    store.apply_models_loaded(harness, models);
                }
                CoreEvent::ThinkingLevelsLoaded { harness, levels } => {
                    store.apply_thinking_levels_loaded(harness, levels);
                }
                CoreEvent::InteractionRequested {
                    updated_thread,
                    item,
                } => {
                    store.apply_interaction_requested(updated_thread, item);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(store.pending_interaction_count(), 1);

        handle
            .try_send(UiCommand::StopTurn {
                thread_id: pi_tid_1.clone(),
            })
            .unwrap();
        let mut saw_pi1_settled = false;
        let mut saw_pi1_stopped = false;
        while !(saw_pi1_settled && saw_pi1_stopped) {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InteractionResolved {
                    updated_thread,
                    interaction_id,
                    resolution,
                } if updated_thread.id == pi_tid_1 => {
                    assert!(matches!(resolution, InteractionResolution::Settled { .. }));
                    store.apply_interaction_resolved(updated_thread, &interaction_id, resolution);
                    saw_pi1_settled = true;
                }
                CoreEvent::TurnStopped {
                    updated_thread,
                    notice_item,
                    ..
                } if updated_thread.id == pi_tid_1 => {
                    store.apply_turn_stopped(updated_thread, notice_item);
                    saw_pi1_stopped = true;
                }
                _ => {}
            }
        }
        assert_eq!(store.pending_interaction_count(), 0);

        // 3. Start Pi thread #2 with CRASH_ON_UI -> process exits abnormally, auto-settles UI card
        //    with transcript notice and zero inbox leaks!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "CRASH_ON_UI".into(),
                harness: HarnessKind::Pi,
                model_id: Some("anthropic/claude-sonnet-4".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut pi_tid_2 = String::new();
        let mut saw_crash_settled = false;
        let mut saw_crash_notice = false;
        let crash_deadline = Instant::now() + Duration::from_secs(10);
        while !(saw_crash_settled && saw_crash_notice) && Instant::now() < crash_deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin,
                } => {
                    pi_tid_2 = thread.id.clone();
                    store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                }
                CoreEvent::InteractionRequested {
                    updated_thread,
                    item,
                } => {
                    store.apply_interaction_requested(updated_thread, item);
                    assert_eq!(store.pending_interaction_count(), 1);
                }
                CoreEvent::InteractionResolved {
                    updated_thread,
                    interaction_id,
                    resolution,
                } if updated_thread.id == pi_tid_2 => {
                    assert!(matches!(
                        resolution,
                        InteractionResolution::Settled { ref reason } if reason.contains("断开")
                    ));
                    store.apply_interaction_resolved(updated_thread, &interaction_id, resolution);
                    saw_crash_settled = true;
                }
                CoreEvent::TranscriptItemAppended { thread_id, item }
                    if thread_id == pi_tid_2 =>
                {
                    if let TranscriptItem::SystemNotice { content, .. } = &item.item
                        && content.contains("Pi RPC 进程已退出")
                        && content.contains("自动结清 1 项挂起交互")
                    {
                        saw_crash_notice = true;
                    }
                }
                _ => {}
            }
        }
        assert!(saw_crash_settled && saw_crash_notice);
        assert_eq!(store.pending_interaction_count(), 0);

        // 4. Coexisting Codex thread MUST stay completely unaffected after Pi crash!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(codex_tid.clone()),
                content: "Pi 崩溃后校验 Codex 零干扰".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut codex_reply_2 = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TranscriptItemUpserted { thread_id, item }
                    if thread_id == codex_tid =>
                {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        codex_reply_2 = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: ThreadRunState::Completed,
                    ..
                } if thread_id == codex_tid => break,
                _ => {}
            }
        }
        assert!(codex_reply_2.contains("Codex正常响应#2"));

        // 5. Verify Codex + Pi coexist under the SAME workspace and composer model lists switch dynamically.
        assert_eq!(store.thread_count_for_workspace(&store.active_workspace_id), 3);
        assert!(store.select_thread(&codex_tid, None));
        assert_eq!(store.active_harness(), HarnessKind::Codex);
        assert!(
            store
                .active_available_models()
                .iter()
                .all(|m| m.harness == HarnessKind::Codex)
        );
        assert!(store.select_thread(&pi_tid_1, None));
        assert_eq!(store.active_harness(), HarnessKind::Pi);
        assert!(
            store
                .active_available_models()
                .iter()
                .all(|m| m.harness == HarnessKind::Pi)
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_rejects_mismatched_cwd_jsonl_session_file_before_spawning_subprocess() {
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-pi-bad-cwd-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let ws_a = dir.join("ws-a");
        let ws_b = dir.join("ws-b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();

        let bad_session_file = dir.join("wrong-cwd.jsonl");
        std::fs::write(
            &bad_session_file,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-bad-1\",\"cwd\":\"{}\"}}\n",
                ws_b.to_string_lossy().replace('\\', "\\\\")
            ),
        )
        .unwrap();

        let db_path = dir.join("workbench.db");
        let thread_id = {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            let now = unix_epoch_ms();
            let ws = db
                .open_or_create_project(&ws_a.to_string_lossy(), now)
                .unwrap();
            let thr = db
                .create_thread(&ws.id, "损坏 cwd 的 Pi 会话", HarnessKind::Pi, None, None, None, now)
                .unwrap();
            db.update_thread_native_session_with_file(
                &thr.id,
                Some("pi-bad-1"),
                Some(&bad_session_file.to_string_lossy()),
                now,
            )
            .unwrap();
            (ws.id, thr.id)
        };

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let spawn_count_f = Arc::clone(&spawn_count);
        let pi_factory: PiClientFactory = Arc::new(move |_| {
            spawn_count_f.fetch_add(1, Ordering::SeqCst);
            Err(HarnessError::new("should never spawn when header validation fails"))
        });

        let handle = CoreRuntime::spawn_file_with_factories(
            db_path,
            CoreRuntimeConfig::default(),
            None,
            Some(pi_factory),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: thread_id.0,
                thread_id: Some(thread_id.1),
                content: "尝试冷续不一致 cwd 的会话".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        loop {
            if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
                && operation == "PiSubmitPrompt"
            {
                assert!(message.contains("JSONL v3") || message.contains("cwd"), "{message}");
                break;
            }
        }
        assert_eq!(
            spawn_count.load(Ordering::SeqCst),
            0,
            "invalid JSONL v3 header must fail fast BEFORE spawning Pi subprocess"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r012_pi_cold_restart_missing_message_id_preserves_prior_assistant_and_thinking_cards() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-r012-missing-msgid-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-r012");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");

        let make_factory = |pi_dir: PathBuf, ws: PathBuf| -> PiClientFactory {
            Arc::new(move |req: &PiSessionLaunchRequest| {
                let (cfg, _) = create_fake_pi_launch_config(
                    &pi_dir,
                    req.cwd.as_deref().unwrap_or(&ws),
                    req.session_file.as_deref(),
                    false,
                );
                PiClient::spawn(&cfg)
            })
        };

        // Turn 1: `message_start` omits `id`/`responseId`, producing fallback assistant & thinking IDs.
        let (ws_id, thread_id) = {
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default(),
                None,
                Some(make_factory(pi_dir.clone(), workspace.clone())),
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: workspace.to_string_lossy().into_owned(),
                })
                .unwrap();
            let ws_id = match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, .. } => project.id,
                other => panic!("expected WorkspaceOpened, got {other:?}"),
            };

            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id.clone(),
                    thread_id: None,
                    content: "NO_MSG_ID 第1轮消息".into(),
                    harness: HarnessKind::Pi,
                    model_id: Some("anthropic/claude-sonnet-4".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();

            let mut tid = String::new();
            loop {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
                    CoreEvent::ThreadStateUpdated {
                        state: ThreadRunState::Completed,
                        ..
                    } => break,
                    _ => {}
                }
            }
            handle.shutdown();
            (ws_id, tid)
        };

        // Turn 2 after full cold restart: `message_start` again omits `id`/`responseId`;
        // SQLite MUST preserve BOTH turn 1 and turn 2 assistant replies & thinking cards.
        {
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default(),
                None,
                Some(make_factory(pi_dir.clone(), workspace.clone())),
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id,
                    thread_id: Some(thread_id.clone()),
                    content: "NO_MSG_ID 第2轮消息".into(),
                    harness: HarnessKind::Pi,
                    model_id: None,
                    thinking_level: None,
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();

            loop {
                if let CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } = wait_event(&handle, &mut guard).event
                {
                    break;
                }
            }
            handle.shutdown();
        }

        let db = WorkbenchDb::open(&db_path).expect("reopen sqlite db");
        let tail = db.load_transcript_tail(&thread_id, 40).expect("load tail");

        let assistant_msgs: Vec<(String, String)> = tail
            .items
            .iter()
            .filter_map(|s| match &s.item {
                TranscriptItem::AssistantMessage { id, content, .. } => {
                    Some((id.clone(), content.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            assistant_msgs.len(),
            2,
            "turn 2 must not overwrite turn 1 assistant message in SQLite: {assistant_msgs:?}"
        );
        assert_ne!(assistant_msgs[0].0, assistant_msgs[1].0);
        assert!(assistant_msgs.iter().any(|(_, c)| c.contains("回复:NO_MSG_ID 第1轮消息")));
        assert!(assistant_msgs.iter().any(|(_, c)| c.contains("回复:NO_MSG_ID 第2轮消息")));

        let thinking_cards: Vec<(String, String)> = tail
            .items
            .iter()
            .filter_map(|s| match &s.item {
                TranscriptItem::ToolCall(rec) if rec.tool_name == "reasoning" => {
                    let detail = match &rec.payload {
                        ToolPayload::Text { detail } => detail.clone(),
                        _ => String::new(),
                    };
                    Some((rec.id.clone(), detail))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            thinking_cards.len(),
            2,
            "turn 2 must not overwrite turn 1 thinking card in SQLite: {thinking_cards:?}"
        );
        assert_ne!(thinking_cards[0].0, thinking_cards[1].0);
        assert!(thinking_cards.iter().any(|(_, d)| d.contains("思考:NO_MSG_ID 第1轮消息")));
        assert!(thinking_cards.iter().any(|(_, d)| d.contains("思考:NO_MSG_ID 第2轮消息")));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r012_pi_reused_peer_extension_ui_request_id_survives_multi_turn_and_cold_restart() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-r012-reuse-uiid-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-r012-ui");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");

        let make_factory = |pi_dir: PathBuf, ws: PathBuf| -> PiClientFactory {
            Arc::new(move |req: &PiSessionLaunchRequest| {
                let (cfg, _) = create_fake_pi_launch_config(
                    &pi_dir,
                    req.cwd.as_deref().unwrap_or(&ws),
                    req.session_file.as_deref(),
                    false,
                );
                PiClient::spawn(&cfg)
            })
        };

        let mut seen_local_iids = Vec::new();
        let (ws_id, thread_id) = {
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default(),
                None,
                Some(make_factory(pi_dir.clone(), workspace.clone())),
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: workspace.to_string_lossy().into_owned(),
                })
                .unwrap();
            let ws_id = match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, .. } => project.id,
                other => panic!("expected WorkspaceOpened, got {other:?}"),
            };

            let mut tid = String::new();
            for (turn_label, approve) in [("REPEAT_UI_ID turn1", true), ("REPEAT_UI_ID turn2", false)]
            {
                handle
                    .try_send(UiCommand::SubmitPrompt {
                        workspace_id: ws_id.clone(),
                        thread_id: (!tid.is_empty()).then(|| tid.clone()),
                        content: turn_label.into(),
                        harness: HarnessKind::Pi,
                        model_id: Some("anthropic/claude-sonnet-4".into()),
                        thinking_level: Some(ThinkingLevel::High),
                        origin: SubmitOrigin::default(),
                        references: Vec::new(),
                    })
                    .unwrap();

                let mut reply = String::new();
                loop {
                    match wait_event(&handle, &mut guard).event {
                        CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
                        CoreEvent::InteractionRequested { item, .. } => {
                            let iid = item.item.interaction_id().unwrap().to_string();
                            seen_local_iids.push(iid.clone());
                            handle
                                .try_send(UiCommand::ResolveApproval {
                                    thread_id: tid.clone(),
                                    interaction_id: iid,
                                    approved: approve,
                                    note: None,
                                })
                                .unwrap();
                        }
                        CoreEvent::TranscriptItemUpserted { item, .. } => {
                            if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                                reply = content;
                            }
                        }
                        CoreEvent::Error { operation, message } => {
                            panic!("unexpected CoreEvent::Error({operation}): {message}");
                        }
                        CoreEvent::ThreadStateUpdated {
                            state: ThreadRunState::Completed,
                            ..
                        } => break,
                        _ => {}
                    }
                }
                assert!(
                    reply.contains(&format!("confirmed={approve}")),
                    "expected confirmed={approve} for {turn_label}, got: {reply}"
                );
            }

            handle.shutdown();
            (ws_id, tid)
        };

        // Turn 3 after cold restart on SAME SQLite DB, again reusing peer `req.id == "ui-1"`.
        {
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default(),
                None,
                Some(make_factory(pi_dir.clone(), workspace.clone())),
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id,
                    thread_id: Some(thread_id.clone()),
                    content: "REPEAT_UI_ID turn3".into(),
                    harness: HarnessKind::Pi,
                    model_id: None,
                    thinking_level: None,
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();

            let mut reply = String::new();
            loop {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::InteractionRequested { item, .. } => {
                        let iid = item.item.interaction_id().unwrap().to_string();
                        seen_local_iids.push(iid.clone());
                        handle
                            .try_send(UiCommand::ResolveApproval {
                                thread_id: thread_id.clone(),
                                interaction_id: iid,
                                approved: true,
                                note: None,
                            })
                            .unwrap();
                    }
                    CoreEvent::TranscriptItemUpserted { item, .. } => {
                        if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                            reply = content;
                        }
                    }
                    CoreEvent::Error { operation, message } => {
                        panic!("unexpected CoreEvent::Error({operation}): {message}");
                    }
                    CoreEvent::ThreadStateUpdated {
                        state: ThreadRunState::Completed,
                        ..
                    } => break,
                    _ => {}
                }
            }
            assert!(reply.contains("confirmed=true"), "got: {reply}");
            handle.shutdown();
        }

        // Verify all 3 local interaction IDs are unique, persisted in SQLite, and wire responses
        // echoed the original peer id `"ui-1"` with decisions [true, false, true].
        let unique_iids: HashSet<&String> = seen_local_iids.iter().collect();
        assert_eq!(seen_local_iids.len(), 3);
        assert_eq!(unique_iids.len(), 3);

        let db = WorkbenchDb::open(&db_path).expect("reopen sqlite db");
        let tail = db.load_transcript_tail(&thread_id, 40).expect("load tail");
        let persisted_interactions: Vec<String> = tail
            .items
            .iter()
            .filter_map(|s| match &s.item {
                TranscriptItem::Interaction { card, .. } => Some(card.id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(persisted_interactions, seen_local_iids);

        let wire_log = std::fs::read_to_string(pi_dir.join("wire-log.jsonl")).unwrap();
        let responses: Vec<serde_json::Value> = wire_log
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"].as_str() == Some("extension_ui_response"))
            .collect();
        assert_eq!(responses.len(), 3);
        assert!(responses.iter().all(|v| v["id"].as_str() == Some("ui-1")));
        let confirmed_flags: Vec<Option<bool>> = responses
            .iter()
            .map(|v| v["confirmed"].as_bool())
            .collect();
        assert_eq!(confirmed_flags, vec![Some(true), Some(false), Some(true)]);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m2_03_pi_cold_resume_strictly_asserts_native_session_id_and_rejects_mismatch() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
        use crate::process::ProcessJob;
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m203-sid-assert-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-sid");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");

        // 1. Create a normal Pi session and complete turn 1 to persist native_session_id + JSONL v3 file.
        let (ws_id, thread_id, orig_sid, orig_file) = {
            let pi_dir_c = pi_dir.clone();
            let ws_c = workspace.clone();
            let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
                let (cfg, _) = create_fake_pi_launch_config(
                    &pi_dir_c,
                    req.cwd.as_deref().unwrap_or(&ws_c),
                    req.session_file.as_deref(),
                    false,
                );
                PiClient::spawn(&cfg)
            });
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
                None,
                Some(factory),
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: workspace.to_string_lossy().into_owned(),
                })
                .unwrap();
            let ws_id = match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, .. } => project.id,
                other => panic!("expected WorkspaceOpened, got {other:?}"),
            };

            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id.clone(),
                    thread_id: None,
                    content: "M2-03 首轮建立原会话".into(),
                    harness: HarnessKind::Pi,
                    model_id: Some("anthropic/claude-sonnet-4".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();

            let mut tid = String::new();
            let mut sid = String::new();
            let mut sfile = String::new();
            loop {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
                    CoreEvent::NativeSessionUpdated {
                        native_session_id: Some(id),
                        ..
                    } => sid = id,
                    CoreEvent::NativeSessionFileUpdated {
                        native_session_file: Some(f),
                        ..
                    } => sfile = f,
                    CoreEvent::ThreadStateUpdated {
                        state: ThreadRunState::Completed,
                        ..
                    } => break,
                    _ => {}
                }
            }
            assert!(!sid.is_empty());
            assert!(PathBuf::from(&sfile).is_file());
            handle.shutdown();
            (ws_id, tid, sid, sfile)
        };

        // 2a. Tamper JSONL header `id` -> must fail fast BEFORE spawning Pi subprocess.
        let original_jsonl = std::fs::read_to_string(&orig_file).unwrap();
        let tampered_jsonl = original_jsonl.replacen(&orig_sid, "pi-tampered-header-id", 1);
        std::fs::write(&orig_file, &tampered_jsonl).unwrap();
        {
            let spawns = Arc::new(AtomicUsize::new(0));
            let spawns_f = Arc::clone(&spawns);
            let factory: PiClientFactory = Arc::new(move |_| {
                spawns_f.fetch_add(1, Ordering::SeqCst);
                Err(HarnessError::new("must not spawn on header sessionId mismatch"))
            });
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
                None,
                Some(factory),
            );
            let mut guard = EventSeqGuard::new();
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id.clone(),
                    thread_id: Some(thread_id.clone()),
                    content: "尝试冷续被篡改文件头的会话".into(),
                    harness: HarnessKind::Pi,
                    model_id: None,
                    thinking_level: None,
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();
            loop {
                if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
                    && operation == "PiSubmitPrompt"
                {
                    assert!(
                        message.contains("不一致") || message.contains(&orig_sid),
                        "expected sessionId mismatch error, got: {message}"
                    );
                    break;
                }
            }
            assert_eq!(spawns.load(Ordering::SeqCst), 0);
            handle.shutdown();
        }
        // Restore authentic JSONL v3 file.
        std::fs::write(&orig_file, &original_jsonl).unwrap();

        // 2b. Live Pi subprocess returns a mismatched `sessionId` from `get_state` -> CoreWorker
        //     must immediately terminate the Job Object (0 survivors), emit error, and preserve SQLite id.
        {
            let spawned_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
            let spawned_job_f = Arc::clone(&spawned_job);
            let pi_dir_c = pi_dir.clone();
            let ws_c = workspace.clone();
            let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
                let (mut cfg, _) = create_fake_pi_launch_config(
                    &pi_dir_c,
                    req.cwd.as_deref().unwrap_or(&ws_c),
                    req.session_file.as_deref(),
                    false,
                );
                cfg.env.push((
                    "FAKE_PI_OVERRIDE_SESSION_ID".to_string(),
                    "pi-wrong-server-id".to_string(),
                ));
                let client = PiClient::spawn(&cfg)?;
                *spawned_job_f.lock().unwrap() = client.job();
                Ok(client)
            });
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
                None,
                Some(factory),
            );
            let mut guard = EventSeqGuard::new();
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id.clone(),
                    thread_id: Some(thread_id.clone()),
                    content: "校验服务端 get_state sessionId 不一致即终止".into(),
                    harness: HarnessKind::Pi,
                    model_id: None,
                    thinking_level: None,
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();
            loop {
                if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
                    && operation == "PiSubmitPrompt"
                {
                    assert!(
                        message.contains(&orig_sid) && message.contains("pi-wrong-server-id"),
                        "expected explicit mismatch error naming expected & actual ids, got: {message}"
                    );
                    break;
                }
            }
            let job = spawned_job
                .lock()
                .unwrap()
                .clone()
                .expect("subprocess job captured");
            assert!(
                job.alive_pids().expect("query job").is_empty(),
                "mismatched Pi subprocess must be terminated immediately with 0 Job survivors"
            );
            handle.shutdown();

            // SQLite MUST still hold the original native_session_id (never silently overwritten).
            let db = WorkbenchDb::open(&db_path).unwrap();
            let meta = db
                .get_thread_metadata(&thread_id, unix_epoch_ms())
                .unwrap()
                .unwrap();
            assert_eq!(meta.native_session_id.as_deref(), Some(orig_sid.as_str()));
        }

        // 2c. Authentic cold resume succeeds with strict sessionId match and records resume latency.
        {
            let pi_dir_c = pi_dir.clone();
            let ws_c = workspace.clone();
            let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
                assert_eq!(
                    req.session_file.as_deref(),
                    Some(PathBuf::from(&orig_file).as_path())
                );
                let (cfg, _) = create_fake_pi_launch_config(
                    &pi_dir_c,
                    req.cwd.as_deref().unwrap_or(&ws_c),
                    req.session_file.as_deref(),
                    false,
                );
                PiClient::spawn(&cfg)
            });
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
                None,
                Some(factory),
            );
            let mut guard = EventSeqGuard::new();
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id,
                    thread_id: Some(thread_id.clone()),
                    content: "M2-03 正常冷续原会话".into(),
                    harness: HarnessKind::Pi,
                    model_id: None,
                    thinking_level: None,
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();
            let mut saw_resume_report = false;
            loop {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::ProcessReclaimUpdated(report)
                        if report.harness == HarnessKind::Pi
                            && report.last_resume_latency_ms.is_some() =>
                    {
                        assert_eq!(
                            report.last_resumed_session_id.as_deref(),
                            Some(orig_sid.as_str())
                        );
                        saw_resume_report = true;
                    }
                    CoreEvent::ThreadStateUpdated {
                        thread_id: tid,
                        state: ThreadRunState::Completed,
                        ..
                    } if tid == thread_id => break,
                    _ => {}
                }
            }
            assert!(saw_resume_report, "cold resume must emit Pi resume latency report");
            handle.shutdown();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m2_03_pi_empty_session_preserves_and_restores_model_and_thinking_across_cold_restart() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m203-empty-cfg-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-empty-cfg");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");

        let make_factory = |pi_dir: PathBuf, ws: PathBuf| -> PiClientFactory {
            Arc::new(move |req: &PiSessionLaunchRequest| {
                let (cfg, _) = create_fake_pi_launch_config(
                    &pi_dir,
                    req.cwd.as_deref().unwrap_or(&ws),
                    req.session_file.as_deref(),
                    false,
                );
                PiClient::spawn(&cfg)
            })
        };

        // 1. Create an empty Pi session, switch to custom model + Max(xhigh) thinking, send ZERO messages.
        let (ws_id, thread_id, orig_sid, orig_file) = {
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
                None,
                Some(make_factory(pi_dir.clone(), workspace.clone())),
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::OpenWorkspace {
                    path: workspace.to_string_lossy().into_owned(),
                })
                .unwrap();
            let ws_id = match wait_event(&handle, &mut guard).event {
                CoreEvent::WorkspaceOpened { project, .. } => project.id,
                other => panic!("expected WorkspaceOpened, got {other:?}"),
            };

            handle
                .try_send(UiCommand::CreateThread {
                    workspace_id: ws_id.clone(),
                    title: "空 Pi 会话配置保留".into(),
                    harness: HarnessKind::Pi,
                    model_id: Some("anthropic/claude-sonnet-4".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    native_session_id: None,
                })
                .unwrap();
            let tid = match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadCreated { thread, .. } => thread.id,
                other => panic!("expected ThreadCreated, got {other:?}"),
            };

            handle
                .try_send(UiCommand::PreparePiSession {
                    thread_id: tid.clone(),
                })
                .unwrap();
            let mut sid = String::new();
            let mut sfile = String::new();
            while sid.is_empty() || sfile.is_empty() {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::NativeSessionUpdated {
                        native_session_id: Some(id),
                        ..
                    } => sid = id,
                    CoreEvent::NativeSessionFileUpdated {
                        native_session_file: Some(f),
                        ..
                    } => sfile = f,
                    _ => {}
                }
            }

            // Switch custom model & thinking level on the empty Pi session (still 0 messages).
            handle
                .try_send(UiCommand::UpdateThreadConfig {
                    thread_id: tid.clone(),
                    model_id: Some("openai/gpt-5.3-codex".into()),
                    thinking_level: Some(ThinkingLevel::Max),
                })
                .unwrap();
            loop {
                if let CoreEvent::ThreadConfigUpdated {
                    thread_id: t,
                    model_id,
                    thinking_level,
                } = wait_event(&handle, &mut guard).event
                    && t == tid
                {
                    assert_eq!(model_id.as_deref(), Some("openai/gpt-5.3-codex"));
                    assert_eq!(thinking_level, Some(ThinkingLevel::Max));
                    break;
                }
            }

            handle.shutdown();
            (ws_id, tid, sid, sfile)
        };

        // Verify the JSONL v3 file on disk is empty (0 message entries) and recorded the custom config.
        let inspected = inspect_pi_session_file(
            PathBuf::from(&orig_file).as_path(),
            Some(&orig_sid),
            Some(&workspace.to_string_lossy()),
        )
        .expect("empty JSONL v3 file validates");
        assert!(inspected.is_empty_session);
        assert_eq!(inspected.message_entry_count, 0);
        let empty_cfg = inspected
            .empty_config
            .expect("empty_config extracted from JSONL v3");
        assert_eq!(empty_cfg.model_ref().as_deref(), Some("openai/gpt-5.3-codex"));
        assert_eq!(empty_cfg.thinking_level.as_deref(), Some("xhigh"));

        // Clear SQLite model/thinking to prove JSONL v3 alone can restore & resync SQLite on cold resume!
        {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            db.update_thread_config(&thread_id, None, None, unix_epoch_ms())
                .unwrap();
        }

        // Clear wire log before cold restart so we can inspect exact cold-resume RPC calls.
        let wire_log_path = pi_dir.join("wire-log.jsonl");
        let _ = std::fs::remove_file(&wire_log_path);

        // 2. Cold restart: PreparePiSession resumes the empty session, restores model/thinking via
        //    set_model/set_thinking_level, resyncs SQLite, and subsequent first prompt runs with
        //    `openai/gpt-5.3-codex|xhigh` on the EXACT same native session ID!
        {
            let handle = CoreRuntime::spawn_file_with_factories(
                db_path.clone(),
                CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
                None,
                Some(make_factory(pi_dir.clone(), workspace.clone())),
            );
            let mut guard = EventSeqGuard::new();

            handle
                .try_send(UiCommand::PreparePiSession {
                    thread_id: thread_id.clone(),
                })
                .unwrap();
            let mut saw_config_resynced = false;
            let mut saw_resumed_report = false;
            while !(saw_config_resynced && saw_resumed_report) {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::ThreadConfigUpdated {
                        thread_id: t,
                        model_id,
                        thinking_level,
                    } if t == thread_id => {
                        assert_eq!(model_id.as_deref(), Some("openai/gpt-5.3-codex"));
                        assert_eq!(thinking_level, Some(ThinkingLevel::Max));
                        saw_config_resynced = true;
                    }
                    CoreEvent::ProcessReclaimUpdated(report)
                        if report.harness == HarnessKind::Pi
                            && report.last_resumed_session_id.as_deref()
                                == Some(orig_sid.as_str()) =>
                    {
                        assert!(report.message.contains("空会话"));
                        saw_resumed_report = true;
                    }
                    CoreEvent::Error { operation, message } => {
                        panic!("unexpected error in {operation}: {message}");
                    }
                    _ => {}
                }
            }

            // Verify set_model & set_thinking_level were explicitly issued to restore empty-session state.
            let log = std::fs::read_to_string(&wire_log_path).unwrap();
            assert!(
                log.contains(r#""type":"set_model""#)
                    && log.contains(r#""modelId":"gpt-5.3-codex""#),
                "expected set_model restoration on empty session cold resume, log: {log}"
            );
            assert!(
                log.contains(r#""type":"set_thinking_level""#)
                    && log.contains(r#""level":"xhigh""#),
                "expected set_thinking_level restoration on empty session cold resume, log: {log}"
            );

            // Now send first prompt without explicit model/thinking override -> must keep custom config!
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id,
                    thread_id: Some(thread_id.clone()),
                    content: "空会话冷续后首条消息".into(),
                    harness: HarnessKind::Pi,
                    model_id: None,
                    thinking_level: None,
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();
            let mut reply = String::new();
            loop {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::TranscriptItemUpserted {
                        thread_id: t,
                        item,
                    } if t == thread_id => {
                        if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                            reply = content;
                        }
                    }
                    CoreEvent::ThreadStateUpdated {
                        thread_id: t,
                        state: ThreadRunState::Completed,
                        ..
                    } if t == thread_id => break,
                    _ => {}
                }
            }
            assert!(
                reply.contains("Pi(openai/gpt-5.3-codex|xhigh)"),
                "empty session must retain custom model & thinking after cold resume, got: {reply}"
            );

            handle.shutdown();
        }

        let db = WorkbenchDb::open(&db_path).unwrap();
        let meta = db
            .get_thread_metadata(&thread_id, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.native_session_id.as_deref(), Some(orig_sid.as_str()));
        assert_eq!(meta.model_id.as_deref(), Some("openai/gpt-5.3-codex"));
        assert_eq!(meta.thinking_level, Some(ThinkingLevel::Max));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m2_04_pi_auto_idle_reclaim_empty_session_zero_job_survivors_and_cold_resume() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
        use crate::process::ProcessJob;
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m204-empty-auto-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-auto-empty");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let spawn_count_f = Arc::clone(&spawn_count);
        let first_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
        let first_job_f = Arc::clone(&first_job);
        let pi_dir_c = pi_dir.clone();
        let ws_c = workspace.clone();

        let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let n = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
            let (mut cfg, _) = create_fake_pi_launch_config(
                &pi_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                req.session_file.as_deref(),
                false,
            );
            if n == 1 {
                // Spawn a real grandchild inside the same Windows Job Object to prove full-tree drain.
                cfg.env
                    .push(("FAKE_PI_SPAWN_GRANDCHILD".to_string(), "1".to_string()));
            }
            let client = PiClient::spawn(&cfg)?;
            if n == 1 {
                let job = client.job().expect("Job Object attached");
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if job.alive_pids().map(|p| p.len()).unwrap_or(0) >= 2 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                *first_job_f.lock().unwrap() = Some(job);
            }
            Ok(client)
        });

        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default()
                .with_pi_idle_reclaim_timeout(Some(Duration::from_millis(160))),
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id.clone(),
                title: "边界1：空 Pi 会话自动空闲回收".into(),
                harness: HarnessKind::Pi,
                model_id: Some("openai/gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::Max),
                native_session_id: None,
            })
            .unwrap();
        let thread_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadCreated { thread, .. } => thread.id,
            other => panic!("expected ThreadCreated, got {other:?}"),
        };

        handle
            .try_send(UiCommand::PreparePiSession {
                thread_id: thread_id.clone(),
            })
            .unwrap();

        let mut orig_sid = String::new();
        let mut saw_auto_reclaimed = false;
        let auto_deadline = Instant::now() + Duration::from_secs(8);
        while !saw_auto_reclaimed && Instant::now() < auto_deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::NativeSessionUpdated {
                    native_session_id: Some(sid),
                    ..
                } => orig_sid = sid,
                CoreEvent::ProcessReclaimUpdated(report)
                    if report.harness == HarnessKind::Pi
                        && report.phase == ReclaimPhase::Reclaimed =>
                {
                    assert!(report.auto_triggered, "must be triggered automatically by idle timer");
                    assert_eq!(report.alive_child_processes, 0);
                    assert!(!report.process_running);
                    saw_auto_reclaimed = true;
                }
                _ => {}
            }
        }
        assert!(!orig_sid.is_empty());
        assert!(
            saw_auto_reclaimed,
            "empty Pi session must be automatically reclaimed after idle threshold"
        );
        let job1 = first_job.lock().unwrap().clone().expect("job1 captured");
        assert!(
            job1.alive_pids().expect("query job1").is_empty(),
            "Job Object (root + grandchild) must have 0 survivors after auto idle reclaim"
        );
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

        // Now submit the first message -> cold-resumes the exact same native_session_id and
        // preserves custom model & thinking level!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "自动回收后冷续首条消息".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut reply = String::new();
        let mut resumed_sid = None;
        let mut resume_latency = None;
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ProcessReclaimUpdated(report)
                    if report.harness == HarnessKind::Pi
                        && report.last_resume_latency_ms.is_some() =>
                {
                    resumed_sid = report.last_resumed_session_id;
                    resume_latency = report.last_resume_latency_ms;
                }
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => break,
                _ => {}
            }
        }
        assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
        assert_eq!(resumed_sid.as_deref(), Some(orig_sid.as_str()));
        assert!(resume_latency.is_some());
        assert!(
            reply.contains("Pi(openai/gpt-5.3-codex|xhigh)"),
            "expected preserved empty-session config after auto reclaim + cold resume, got: {reply}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m2_04_pi_pending_extension_ui_request_blocks_auto_and_manual_reclaim_until_resolved() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
        use crate::process::ProcessJob;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m204-ui-block-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-ui-block");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");

        type PidJobSlot = Arc<Mutex<Option<(u32, Arc<ProcessJob>)>>>;
        let captured_job: PidJobSlot = Arc::new(Mutex::new(None));
        let captured_job_f = Arc::clone(&captured_job);
        let pi_dir_c = pi_dir.clone();
        let ws_c = workspace.clone();

        let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let (cfg, _) = create_fake_pi_launch_config(
                &pi_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                req.session_file.as_deref(),
                false,
            );
            let client = PiClient::spawn(&cfg)?;
            let pid = client.root_pid().expect("root pid");
            let job = client.job().expect("job handle");
            *captured_job_f.lock().unwrap() = Some((pid, job));
            Ok(client)
        });

        let handle = CoreRuntime::spawn_file_with_factories(
            db_path,
            CoreRuntimeConfig::default()
                .with_pi_idle_reclaim_timeout(Some(Duration::from_millis(150))),
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: None,
                content: "WAIT_UI_RECLAIM_BLOCK".into(),
                harness: HarnessKind::Pi,
                model_id: Some("anthropic/claude-sonnet-4".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut thread_id = String::new();
        let mut interaction_id = String::new();
        while interaction_id.is_empty() {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
                CoreEvent::InteractionRequested { item, .. } => {
                    interaction_id = item.item.interaction_id().unwrap().to_string();
                }
                _ => {}
            }
        }
        let (root_pid, job) = captured_job.lock().unwrap().clone().expect("job captured");
        assert!(job.alive_pids().unwrap().contains(&root_pid));

        // 1. Wait for automatic idle-reclaim timer -> MUST be hard-blocked by PendingInteractions!
        let mut saw_auto_blocked = false;
        let auto_block_deadline = Instant::now() + Duration::from_secs(5);
        while !saw_auto_blocked && Instant::now() < auto_block_deadline {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Pi
                && report.phase == ReclaimPhase::Blocked
                && report.auto_triggered
            {
                let kinds: Vec<ReclaimBlockerKind> =
                    report.blockers.iter().map(|b| b.kind).collect();
                assert!(
                    kinds.contains(&ReclaimBlockerKind::PendingInteractions),
                    "auto reclaim must report PendingInteractions blocker, got: {kinds:?}"
                );
                assert!(report.process_running);
                saw_auto_blocked = true;
            }
        }
        assert!(saw_auto_blocked, "auto idle reclaim must be blocked while extension_ui_request is pending");
        assert!(
            job.alive_pids().unwrap().contains(&root_pid),
            "Pi process MUST stay alive after auto reclaim block"
        );

        // 2. Manual reclaim while interaction is pending -> MUST ALSO be hard-blocked!
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Pi,
            })
            .unwrap();
        let mut saw_manual_blocked = false;
        let manual_deadline = Instant::now() + Duration::from_secs(5);
        while !saw_manual_blocked && Instant::now() < manual_deadline {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Pi
                && report.phase == ReclaimPhase::Blocked
                && !report.auto_triggered
            {
                let kinds: Vec<ReclaimBlockerKind> =
                    report.blockers.iter().map(|b| b.kind).collect();
                assert!(
                    kinds.contains(&ReclaimBlockerKind::PendingInteractions),
                    "manual reclaim must report PendingInteractions blocker, got: {kinds:?}"
                );
                assert!(report.process_running);
                saw_manual_blocked = true;
            }
        }
        assert!(saw_manual_blocked);
        assert!(
            job.alive_pids().unwrap().contains(&root_pid),
            "Pi process MUST stay alive after manual reclaim block"
        );

        // 3. Resolve the pending extension_ui_request -> turn finishes -> auto idle reclaim succeeds!
        handle
            .try_send(UiCommand::ResolveApproval {
                thread_id: thread_id.clone(),
                interaction_id,
                approved: true,
                note: None,
            })
            .unwrap();

        let mut saw_completed = false;
        let mut saw_auto_reclaimed = false;
        let settle_deadline = Instant::now() + Duration::from_secs(8);
        while !(saw_completed && saw_auto_reclaimed) && Instant::now() < settle_deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => saw_completed = true,
                CoreEvent::ProcessReclaimUpdated(report)
                    if report.harness == HarnessKind::Pi
                        && report.phase == ReclaimPhase::Reclaimed =>
                {
                    assert!(report.auto_triggered);
                    assert_eq!(report.alive_child_processes, 0);
                    saw_auto_reclaimed = true;
                }
                _ => {}
            }
        }
        assert!(saw_completed && saw_auto_reclaimed);
        assert!(
            job.alive_pids().unwrap().is_empty(),
            "Job Object must drain to 0 survivors once interaction settles and idle timeout fires"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m2_04_pi_mid_reclaim_prompt_buffers_drains_job_to_zero_resumes_and_records_latency() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
        use crate::process::ProcessJob;
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m204-mid-reclaim-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-mid-reclaim");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let spawn_count_f = Arc::clone(&spawn_count);
        let first_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
        let first_job_f = Arc::clone(&first_job);
        let seen_session_files: Arc<Mutex<Vec<Option<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_sf_f = Arc::clone(&seen_session_files);
        let pi_dir_c = pi_dir.clone();
        let ws_c = workspace.clone();

        let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let n = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
            seen_sf_f.lock().unwrap().push(req.session_file.clone());
            let (mut cfg, _) = create_fake_pi_launch_config(
                &pi_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                req.session_file.as_deref(),
                false,
            );
            if n == 1 {
                // Keep a measurable 280ms graceful-shutdown window + real grandchild in Job Object
                // so SubmitPrompt arrives strictly mid-Reclaiming!
                cfg.env
                    .push(("FAKE_PI_EXIT_DELAY_MS".to_string(), "280".to_string()));
                cfg.env
                    .push(("FAKE_PI_SPAWN_GRANDCHILD".to_string(), "1".to_string()));
            }
            let client = PiClient::spawn(&cfg)?;
            if n == 1 {
                let job = client.job().expect("job1 handle");
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if job.alive_pids().map(|p| p.len()).unwrap_or(0) >= 2 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                *first_job_f.lock().unwrap() = Some(job);
            }
            Ok(client)
        });

        let handle = CoreRuntime::spawn_file_with_factories(
            db_path,
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();
        let mut store = WorkbenchStore::empty_for_persistence();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                let id = project.id.clone();
                store.apply_workspace_opened(project, projects);
                id
            }
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // 1. Run turn 1 to establish native Pi session & JSONL v3 file.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "回收前首轮建立会话".into(),
                harness: HarnessKind::Pi,
                model_id: Some("anthropic/claude-sonnet-4".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut thread_id = String::new();
        let mut orig_sid = String::new();
        let mut orig_file = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin,
                } => {
                    thread_id = thread.id.clone();
                    store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                }
                CoreEvent::NativeSessionUpdated {
                    thread_id: t,
                    native_session_id,
                } => {
                    if let Some(ref id) = native_session_id {
                        orig_sid = id.clone();
                    }
                    store.apply_native_session_updated(&t, native_session_id);
                }
                CoreEvent::NativeSessionFileUpdated {
                    thread_id: t,
                    native_session_file,
                } => {
                    if let Some(ref f) = native_session_file {
                        orig_file = f.clone();
                    }
                    store.apply_native_session_file_updated(&t, native_session_file);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    turn_metrics,
                } if t == thread_id => {
                    store.apply_thread_state_updated(
                        &t,
                        ThreadRunState::Completed,
                        turn_metrics,
                    );
                    break;
                }
                _ => {}
            }
        }
        assert!(!orig_sid.is_empty());
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
        let job1 = first_job.lock().unwrap().clone().expect("job1 captured");
        assert!(job1.alive_pids().unwrap().len() >= 2);

        // 2. Begin Pi reclaim; as soon as `Reclaiming` report arrives, immediately send a new prompt!
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Pi,
            })
            .unwrap();

        loop {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Pi
                && report.phase == ReclaimPhase::Reclaiming
            {
                store.apply_process_reclaim_updated(report);
                break;
            }
        }

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "回收途中暂存恢复验证消息".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_queued_during_reclaim = false;
        let mut saw_reclaimed_zero = false;
        let mut saw_resumed_with_latency = false;
        let mut final_reply = String::new();
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ProcessReclaimUpdated(report) if report.harness == HarnessKind::Pi => {
                    if report.phase == ReclaimPhase::Reclaiming && report.queued_prompts == 1 {
                        // Must still be single process while buffering mid-reclaim!
                        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
                        saw_queued_during_reclaim = true;
                    } else if report.phase == ReclaimPhase::Reclaimed {
                        assert_eq!(report.alive_child_processes, 0);
                        assert!(
                            job1.alive_pids().unwrap().is_empty(),
                            "old Job Object must have 0 survivors before cold-resuming queued prompt"
                        );
                        saw_reclaimed_zero = true;
                    } else if report.phase == ReclaimPhase::Idle
                        && let Some(latency_ms) = report.last_resume_latency_ms
                    {
                        assert_eq!(
                            report.last_resumed_session_id.as_deref(),
                            Some(orig_sid.as_str())
                        );
                        assert!(
                            latency_ms >= 10,
                            "resume_latency_ms should measure real mid-reclaim wait + cold restart, got {latency_ms}"
                        );
                        saw_resumed_with_latency = true;
                    }
                    store.apply_process_reclaim_updated(report);
                }
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        final_reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id && saw_reclaimed_zero => break,
                _ => {}
            }
        }

        assert!(saw_queued_during_reclaim, "prompt must be buffered while Pi is Reclaiming");
        assert!(saw_reclaimed_zero, "old Pi Job Object must drain to zero PIDs");
        assert!(saw_resumed_with_latency, "cold resume must emit resume_latency_ms");
        assert!(
            final_reply.contains("回收途中暂存恢复验证消息"),
            "buffered prompt must execute on resumed native Pi session, got: {final_reply}"
        );
        assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
        let seen = seen_session_files.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], None);
        assert_eq!(seen[1], Some(PathBuf::from(&orig_file)));
        drop(seen);

        // Verify right-panel Info store reflects Pi's cold-resume latency and original native session ID!
        let pi_card_report = store.process_reclaim_for(HarnessKind::Pi);
        assert!(pi_card_report.last_resume_latency_ms.is_some());
        assert_eq!(
            pi_card_report.last_resumed_session_id.as_deref(),
            Some(orig_sid.as_str())
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r012_pi_stop_turn_then_immediate_submit_ignores_late_old_agent_end() {
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-r012-late-end-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-r012-turn-token");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");

        let pi_dir_c = pi_dir.clone();
        let ws_c = workspace.clone();
        let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let (cfg, _) = create_fake_pi_launch_config(
                &pi_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                req.session_file.as_deref(),
                false,
            );
            PiClient::spawn(&cfg)
        });

        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // 1. Start turn 1 (`SLOW_ABORT_LATE_END`) which emits its aborted `agent_end` 120ms AFTER `abort`.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "SLOW_ABORT_LATE_END".into(),
                harness: HarnessKind::Pi,
                model_id: Some("anthropic/claude-sonnet-4".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut thread_id = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
                CoreEvent::StreamTextDelta { thread_id: t, .. } if t == thread_id => break,
                _ => {}
            }
        }

        // 2. StopTurn immediately followed by a brand-new SubmitPrompt BEFORE the stale `agent_end` arrives!
        handle
            .try_send(UiCommand::StopTurn {
                thread_id: thread_id.clone(),
            })
            .unwrap();
        loop {
            if let CoreEvent::TurnStopped { updated_thread, .. } = wait_event(&handle, &mut guard).event
                && updated_thread.id == thread_id
            {
                break;
            }
        }

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "DELAYED_FOLLOWUP 新回合防旧AgentEnd串扰验证".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        // Wait for the new turn to finish and assert NO premature Idle transition occurred from
        // the stale aborted turn's late `agent_end`, and the new turn's real reply persisted!
        let mut saw_new_turn_running = false;
        let mut saw_premature_idle = false;
        let mut new_turn_reply = String::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state,
                    ..
                } if t == thread_id => match state {
                    ThreadRunState::Running { .. } => saw_new_turn_running = true,
                    ThreadRunState::Idle if saw_new_turn_running => {
                        saw_premature_idle = true;
                    }
                    ThreadRunState::Completed if saw_new_turn_running => break,
                    _ => {}
                },
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        new_turn_reply = content;
                    }
                }
                _ => {}
            }
        }

        assert!(saw_new_turn_running);
        assert!(
            !saw_premature_idle,
            "late AgentEnd from stopped turn 1 must be ignored and must not reset turn 2 to Idle"
        );
        assert!(
            new_turn_reply.contains("新回合防旧AgentEnd串扰验证"),
            "turn 2 must complete cleanly with its own assistant message, got: {new_turn_reply}"
        );

        handle.shutdown();

        // Ensure stale aborted turn text did not leak into SQLite transcript.
        let db = WorkbenchDb::open(&db_path).unwrap();
        let tail = db.load_transcript_tail(&thread_id, 40).unwrap();
        let stale_leaked = tail.items.iter().any(|s| match &s.item {
            TranscriptItem::AssistantMessage { content, .. } => {
                content.contains("旧回合迟到的中止收尾")
            }
            _ => false,
        });
        assert!(!stale_leaked, "stale aborted turn content must not pollute transcript");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m3_01_agy_acp_full_projection_steer_mode_config_and_session_load_cold_resume() {
        use crate::harness::agy::test_fixture::create_fake_agy_launch_config;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m3-01-agy-e2e-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-agy-m3-01");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let agy_dir = dir.join("agy-state");
        let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, true);

        let spawned_jobs: Arc<Mutex<Vec<Arc<crate::process::ProcessJob>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let make_agy_factory = |agy_dir: PathBuf,
                                workspace: PathBuf,
                                jobs: Arc<Mutex<Vec<Arc<crate::process::ProcessJob>>>>|
         -> AgyClientFactory {
            Arc::new(move |req: &AgySessionLaunchRequest| {
                let (cfg, _) = create_fake_agy_launch_config(
                    &agy_dir,
                    req.cwd.as_deref().unwrap_or(&workspace),
                    true,
                );
                let client = AgyClient::spawn(&cfg)?;
                if let Some(job) = client.job() {
                    jobs.lock().unwrap().push(job);
                }
                Ok(client)
            })
        };

        // Session 1: full projection, mode switch, config option update, mid-turn concurrent steer.
        let handle = CoreRuntime::spawn_file_with_all_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            None,
            Some(make_agy_factory(
                agy_dir.clone(),
                workspace.clone(),
                Arc::clone(&spawned_jobs),
            )),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "FULL_PROJECTION".into(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-4-hydrogen".into()),
                thinking_level: Some(ThinkingLevel::Max),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut thread_id = String::new();
        let mut native_sid = String::new();
        let mut saw_models = false;
        let mut saw_levels = false;
        let mut saw_title = None;
        let mut saw_mode = None;
        let mut saw_reasoning_delta = String::new();
        let mut saw_text_delta = String::new();
        let mut saw_confirmed_diff = Vec::new();
        let mut saw_usage_metrics = TurnMetrics::empty();

        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => {
                    assert_eq!(thread.harness, HarnessKind::Agy);
                    thread_id = thread.id;
                }
                CoreEvent::NativeSessionUpdated {
                    thread_id: t,
                    native_session_id: Some(sid),
                } if t == thread_id => {
                    native_sid = sid;
                }
                CoreEvent::ModelsLoaded {
                    harness: HarnessKind::Agy,
                    models,
                } => {
                    if models.iter().any(|m| m.id == "gemini-4-neon")
                        && models.iter().any(|m| m.id == "gemini-4-hydrogen")
                    {
                        saw_models = true;
                    }
                }
                CoreEvent::ThinkingLevelsLoaded {
                    harness: HarnessKind::Agy,
                    levels,
                } => {
                    if levels.contains(&ThinkingLevel::High) && levels.contains(&ThinkingLevel::Max)
                    {
                        saw_levels = true;
                    }
                }
                CoreEvent::ThreadTitleUpdated {
                    thread_id: t,
                    title,
                } if t == thread_id => {
                    saw_title = Some(title);
                }
                CoreEvent::SessionModeUpdated {
                    thread_id: t,
                    mode_id,
                } if t == thread_id => {
                    saw_mode = Some(mode_id);
                }
                CoreEvent::ReasoningDelta {
                    thread_id: t,
                    delta,
                    ..
                } if t == thread_id => {
                    saw_reasoning_delta.push_str(&delta);
                }
                CoreEvent::StreamTextDelta {
                    thread_id: t,
                    delta,
                    ..
                } if t == thread_id => {
                    saw_text_delta.push_str(&delta);
                }
                CoreEvent::TurnChangesUpdated {
                    thread_id: t,
                    changes,
                } if t == thread_id => {
                    saw_confirmed_diff = changes;
                }
                CoreEvent::TurnMetricsUpdated {
                    thread_id: t,
                    turn_metrics,
                } if t == thread_id => {
                    if turn_metrics.context_used_tokens.is_some() {
                        saw_usage_metrics = turn_metrics;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => break,
                _ => {}
            }
        }

        assert!(!thread_id.is_empty());
        assert!(native_sid.starts_with("agy-sess-"), "got {native_sid}");
        assert!(saw_models, "agy model catalog must be projected");
        assert!(saw_levels, "agy thought_level options must be projected");
        assert_eq!(saw_title.as_deref(), Some("ACP 投影验证会话"));
        assert_eq!(saw_mode.as_deref(), Some("plan"));
        assert!(saw_reasoning_delta.contains("Step 1: inspect files."));
        assert!(
            saw_text_delta.contains("Hello from agy (gemini-4-hydrogen/xhigh)!"),
            "got text: {saw_text_delta}"
        );
        assert_eq!(saw_confirmed_diff.len(), 1);
        assert_eq!(saw_confirmed_diff[0].path, "src/main.rs");
        assert!(saw_confirmed_diff[0].confirmed);
        assert_eq!(saw_usage_metrics.context_used_tokens, Some(12800));
        assert_eq!(saw_usage_metrics.context_window_tokens, Some(1_000_000));

        // Switch session mode via `session/set_mode` and config via `UpdateThreadConfig`.
        handle
            .try_send(UiCommand::SetAgySessionMode {
                thread_id: thread_id.clone(),
                mode_id: "auto".into(),
            })
            .unwrap();
        let mut switched_auto = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !switched_auto {
            if let CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
                && mode_id == "auto"
            {
                switched_auto = true;
            }
        }
        assert!(switched_auto, "session/set_mode must emit SessionModeUpdated");

        handle
            .try_send(UiCommand::UpdateThreadConfig {
                thread_id: thread_id.clone(),
                model_id: Some("gemini-4-neon".into()),
                thinking_level: Some(ThinkingLevel::High),
            })
            .unwrap();
        loop {
            if let CoreEvent::ThreadConfigUpdated {
                thread_id: t,
                model_id,
                ..
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
                && model_id.as_deref() == Some("gemini-4-neon")
            {
                break;
            }
        }

        // Mid-turn concurrent steering (`WAIT_FOR_STEER` + `STEER:focus-now`).
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(thread_id.clone()),
                content: "WAIT_FOR_STEER".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_initial_partial = false;
        while Instant::now() < deadline && !saw_initial_partial {
            if let CoreEvent::StreamTextDelta {
                thread_id: t,
                delta,
                ..
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
                && delta.contains("Initial partial")
            {
                saw_initial_partial = true;
            }
        }
        assert!(saw_initial_partial);

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(thread_id.clone()),
                content: "STEER:focus-now".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut steered_reply = String::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        steered_reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => break,
                _ => {}
            }
        }
        assert!(
            steered_reply.contains("[steered:focus-now]"),
            "concurrent steer must complete in-flight turn, got: {steered_reply}"
        );

        handle.shutdown();

        // Verify Job Object 1 drained completely to zero surviving PIDs (including grandchild).
        {
            let jobs = spawned_jobs.lock().unwrap();
            assert_eq!(jobs.len(), 1);
            assert!(
                jobs[0].alive_pids().unwrap().is_empty(),
                "first agy Job Object must have 0 survivors after shutdown"
            );
        }

        // Session 2: cold restart on the same SQLite DB -> `session/load` with original native_sid.
        let handle2 = CoreRuntime::spawn_file_with_all_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            None,
            Some(make_agy_factory(
                agy_dir.clone(),
                workspace.clone(),
                Arc::clone(&spawned_jobs),
            )),
        );
        let mut guard2 = EventSeqGuard::new();
        handle2
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "冷续原会话校验".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut resumed_reply = String::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match wait_event(&handle2, &mut guard2).event {
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        resumed_reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => break,
                _ => {}
            }
        }
        assert!(
            resumed_reply.contains(&format!("AGY_ECHO({native_sid}): 冷续原会话校验")),
            "cold resume must load exact original native_session_id, got: {resumed_reply}"
        );

        handle2.shutdown();
        {
            let jobs = spawned_jobs.lock().unwrap();
            assert_eq!(jobs.len(), 2);
            assert!(jobs[1].alive_pids().unwrap().is_empty());
        }

        // Verify wire log recorded `session/new` once and `session/load` once with original sid.
        let wire_log = std::fs::read_to_string(&log_path).expect("read agy wire log");
        let new_count = wire_log
            .lines()
            .filter(|l| l.contains("\"method\":\"session/new\""))
            .count();
        let load_count = wire_log
            .lines()
            .filter(|l| l.contains("\"method\":\"session/load\"") && l.contains(&native_sid))
            .count();
        assert_eq!(new_count, 1, "session/new should run only on initial turn");
        assert_eq!(
            load_count, 1,
            "cold restart must call session/load with original native_session_id"
        );

        // Verify SQLite persisted title, no duplicated `[replayed history]`, and all distinct items.
        let db = WorkbenchDb::open(&db_path).unwrap();
        let meta = db
            .get_thread_metadata(&thread_id, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.title, "ACP 投影验证会话");
        assert_eq!(meta.native_session_id.as_deref(), Some(native_sid.as_str()));
        let tail = db.load_transcript_tail(&thread_id, 60).unwrap();
        let leaked_replay = tail.items.iter().any(|s| match &s.item {
            TranscriptItem::AssistantMessage { content, .. } => {
                content.contains("[replayed history]")
            }
            _ => false,
        });
        assert!(
            !leaked_replay,
            "session/load history replay must be drained and never duplicated in SQLite"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m3_02_agy_permission_elicitation_single_reply_unknown_32601_and_reused_peer_id_cold_restart()
    {
        use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
        use crate::model::InteractionPayload;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m3-02-agy-bidir-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-agy-m3-02");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let agy_dir = dir.join("agy-state");
        let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, false);

        let make_agy_factory = |agy_dir: PathBuf, workspace: PathBuf| -> AgyClientFactory {
            Arc::new(move |req: &AgySessionLaunchRequest| {
                let (cfg, _) = create_fake_agy_launch_config(
                    &agy_dir,
                    req.cwd.as_deref().unwrap_or(&workspace),
                    false,
                );
                AgyClient::spawn(&cfg)
            })
        };

        let handle = CoreRuntime::spawn_file_with_all_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            None,
            Some(make_agy_factory(agy_dir.clone(), workspace.clone())),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "PERMISSION_AND_ELICIT_AND_UNKNOWN".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut thread_id = String::new();
        let mut saw_unknown_notice = false;
        let mut first_perm_interaction_id = String::new();
        let mut resolved_interactions = 0usize;
        let mut final_reply = String::new();

        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
                CoreEvent::TranscriptItemAppended {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::SystemNotice { content, .. } = item.item
                        && content.contains("custom/unsupported_probe")
                        && content.contains("-32601")
                    {
                        saw_unknown_notice = true;
                    }
                }
                CoreEvent::InteractionRequested {
                    updated_thread,
                    item,
                } if updated_thread.id == thread_id => {
                    assert_eq!(updated_thread.state, ThreadRunState::NeedsAttention);
                    assert_eq!(updated_thread.pending_interactions.len(), 1);
                    if let TranscriptItem::Interaction { card, .. } = item.item {
                        assert!(
                            card.id.starts_with("agy-ui-"),
                            "interaction_id must use globally unique agy-ui prefix, got {}",
                            card.id
                        );
                        match card.payload {
                            InteractionPayload::Approval(ref detail) => {
                                assert_eq!(detail.command.as_deref(), Some("cargo check"));
                                assert!(
                                    detail
                                        .reason
                                        .as_deref()
                                        .unwrap_or("")
                                        .contains("Allow session (allow_session)"),
                                    "permission card must preserve advertised options"
                                );
                                first_perm_interaction_id = card.id.clone();
                                // Intentionally send DUPLICATE approval commands to prove atomic single reply!
                                handle
                                    .try_send(UiCommand::ResolveApproval {
                                        thread_id: thread_id.clone(),
                                        interaction_id: card.id.clone(),
                                        approved: true,
                                        note: None,
                                    })
                                    .unwrap();
                                handle
                                    .try_send(UiCommand::ResolveApproval {
                                        thread_id: thread_id.clone(),
                                        interaction_id: card.id,
                                        approved: true,
                                        note: None,
                                    })
                                    .unwrap();
                            }
                            InteractionPayload::Question(ref detail) => {
                                if detail.multi_select {
                                    handle
                                        .try_send(UiCommand::ResolveQuestion {
                                            thread_id: thread_id.clone(),
                                            interaction_id: card.id,
                                            selected_options: vec![
                                                "opt-0".into(),
                                                "opt-1".into(),
                                            ],
                                            free_text: None,
                                        })
                                        .unwrap();
                                } else if !detail.options.is_empty() {
                                    handle
                                        .try_send(UiCommand::ResolveQuestion {
                                            thread_id: thread_id.clone(),
                                            interaction_id: card.id,
                                            selected_options: vec!["opt-1".into()],
                                            free_text: Some("custom-note".into()),
                                        })
                                        .unwrap();
                                } else {
                                    handle
                                        .try_send(UiCommand::ResolveQuestion {
                                            thread_id: thread_id.clone(),
                                            interaction_id: card.id,
                                            selected_options: Vec::new(),
                                            free_text: Some("v1.5.30".into()),
                                        })
                                        .unwrap();
                                }
                            }
                        }
                    }
                }
                CoreEvent::InteractionResolved { updated_thread, .. }
                    if updated_thread.id == thread_id =>
                {
                    resolved_interactions += 1;
                    assert_eq!(updated_thread.pending_interactions.len(), 0);
                }
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        final_reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => break,
                _ => {}
            }
        }

        assert!(saw_unknown_notice, "unknown ACP request must leave transcript notice");
        assert_eq!(
            resolved_interactions, 4,
            "permission + 3 elicitations must each resolve strictly once"
        );
        assert!(final_reply.contains("\"unknownCode\":-32601"), "got: {final_reply}");
        assert!(final_reply.contains("\"optionId\":\"allow-once\""), "got: {final_reply}");
        assert!(final_reply.contains("\"profile\":\"release\""), "got: {final_reply}");
        assert!(
            final_reply.contains("\"profile_other\":\"custom-note\""),
            "got: {final_reply}"
        );
        assert!(
            final_reply.contains("\"features\":[\"telemetry\",\"cache\"]"),
            "got: {final_reply}"
        );
        assert!(final_reply.contains("\"tag\":\"v1.5.30\""), "got: {final_reply}");

        // Verify wire log proves duplicate ResolveApproval produced strictly 1 reply for peer id 101!
        let wire_log = std::fs::read_to_string(&log_path).expect("read wire log");
        let id_101_replies: Vec<&str> = wire_log
            .lines()
            .filter(|l| l.contains("\"event\":\"client_reply_count\"") && l.contains("\"id\":101"))
            .collect();
        assert_eq!(
            id_101_replies.len(),
            1,
            "peer request id 101 must receive strictly ONE wire reply despite duplicate clicks: {id_101_replies:?}"
        );
        assert!(id_101_replies[0].contains("\"count\":1"));

        handle.shutdown();

        // Cold restart on SAME SQLite DB and trigger `REUSED_PEER_ID_PERM` (reuses peer request id 101 & toolCallId call-1!).
        let handle2 = CoreRuntime::spawn_file_with_all_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            None,
            Some(make_agy_factory(agy_dir, workspace)),
        );
        let mut guard2 = EventSeqGuard::new();
        handle2
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "REUSED_PEER_ID_PERM".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut second_perm_interaction_id = String::new();
        let mut reused_reply = String::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match wait_event(&handle2, &mut guard2).event {
                CoreEvent::InteractionRequested {
                    updated_thread,
                    item,
                } if updated_thread.id == thread_id => {
                    if let TranscriptItem::Interaction { card, .. } = item.item {
                        second_perm_interaction_id = card.id.clone();
                        handle2
                            .try_send(UiCommand::ResolveApproval {
                                thread_id: thread_id.clone(),
                                interaction_id: card.id,
                                approved: false,
                                note: Some("deny on restart".into()),
                            })
                            .unwrap();
                    }
                }
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        reused_reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => break,
                _ => {}
            }
        }

        assert!(!second_perm_interaction_id.is_empty());
        assert_ne!(
            first_perm_interaction_id, second_perm_interaction_id,
            "cold restart with reused peer request ID 101 must allocate a distinct global interaction_id"
        );
        assert!(
            reused_reply.contains("\"optionId\":\"reject-once\""),
            "rejected permission must write back reject_once optionId, got: {reused_reply}"
        );

        handle2.shutdown();

        // Verify ALL 5 interaction cards coexist cleanly in SQLite without UNIQUE conflicts.
        let db = WorkbenchDb::open(&db_path).unwrap();
        let tail = db.load_transcript_tail(&thread_id, 60).unwrap();
        let interaction_ids: Vec<&str> = tail
            .items
            .iter()
            .filter_map(|s| match &s.item {
                TranscriptItem::Interaction { card, .. } => Some(card.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(interaction_ids.len(), 5, "all 5 interaction cards must survive cold restart");
        assert!(interaction_ids.contains(&first_perm_interaction_id.as_str()));
        assert!(interaction_ids.contains(&second_perm_interaction_id.as_str()));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m3_02_agy_stop_turn_and_crash_auto_settle_pending_ui_with_codex_pi_agy_coexistence() {
        use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
        use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m3-coexist-settle-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-three-harness");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");
        let pi_dir = dir.join("pi-state");
        let agy_dir = dir.join("agy-state");
        let (_, agy_log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, false);

        // Codex mock factory (in-memory std::io::pipe)
        let codex_factory: CodexClientFactory = Arc::new(move || {
            use std::io::{BufRead as _, BufReader, Write as _};
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            thread::spawn(move || {
                let mut reader = BufReader::new(c2s_read);
                let mut writer = s2c_write;
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let v: serde_json::Value = match serde_json::from_str(line.trim()) {
                        Ok(v) => v,
                        Err(_) => {
                            line.clear();
                            continue;
                        }
                    };
                    let id = v.get("id").cloned();
                    let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");
                    match method {
                        "initialize" => {
                            let resp = serde_json::json!({"id": id, "result": {"userAgent": "codex-mock"}});
                            let _ = writeln!(writer, "{resp}");
                        }
                        "thread/start" => {
                            let resp = serde_json::json!({"id": id, "result": {"thread": {"id": "codex-coexist-1"}}});
                            let _ = writeln!(writer, "{resp}");
                        }
                        "turn/start" => {
                            let resp = serde_json::json!({"id": id, "result": {"turn": {"id": "turn-c1", "status": "inProgress"}}});
                            let _ = writeln!(writer, "{resp}");
                            let _ = writeln!(
                                writer,
                                "{}",
                                serde_json::json!({"method": "turn/started", "params": {"threadId": "codex-coexist-1", "turn": {"id": "turn-c1"}}})
                            );
                            let _ = writeln!(
                                writer,
                                "{}",
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-coexist-1",
                                        "turnId": "turn-c1",
                                        "item": {"id": "msg-c1", "type": "agentMessage", "text": "CODEX_COEXIST_OK"}
                                    }
                                })
                            );
                            let _ = writeln!(
                                writer,
                                "{}",
                                serde_json::json!({"method": "turn/completed", "params": {"threadId": "codex-coexist-1", "turn": {"id": "turn-c1", "status": "completed"}}})
                            );
                        }
                        _ => {}
                    }
                    let _ = writer.flush();
                    line.clear();
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let pi_dir_c = pi_dir.clone();
        let ws_pi = workspace.clone();
        let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let (cfg, _) = create_fake_pi_launch_config(
                &pi_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_pi),
                req.session_file.as_deref(),
                false,
            );
            PiClient::spawn(&cfg)
        });

        let agy_dir_c = agy_dir.clone();
        let ws_agy = workspace.clone();
        let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
            let (cfg, _) = create_fake_agy_launch_config(
                &agy_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_agy),
                false,
            );
            AgyClient::spawn(&cfg)
        });

        let handle = CoreRuntime::spawn_file_with_all_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            Some(codex_factory),
            Some(pi_factory),
            Some(agy_factory),
        );
        let mut guard = EventSeqGuard::new();
        let mut store = WorkbenchStore::empty_for_persistence();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                let id = project.id.clone();
                store.apply_workspace_opened(project, projects);
                id
            }
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // 1. Verify Codex + Pi + agy coexistence in one runtime & store!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "codex ping".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut codex_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } if thread.harness == HarnessKind::Codex => {
                    codex_tid = thread.id;
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: ThreadRunState::Completed,
                    ..
                } if thread_id == codex_tid => break,
                _ => {}
            }
        }

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "pi ping".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut pi_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } if thread.harness == HarnessKind::Pi => {
                    pi_tid = thread.id;
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: ThreadRunState::Completed,
                    ..
                } if thread_id == pi_tid => break,
                _ => {}
            }
        }

        // Verify store switches cleanly between all 3 Harnesses and exposes each Harness's model scope.
        store.set_new_thread_harness(HarnessKind::Agy);
        assert_eq!(store.active_harness(), HarnessKind::Agy);
        assert!(
            store
                .active_available_models()
                .iter()
                .all(|m| m.harness == HarnessKind::Agy)
        );
        store.set_new_thread_harness(HarnessKind::Pi);
        assert_eq!(store.active_harness(), HarnessKind::Pi);
        store.set_new_thread_harness(HarnessKind::Codex);
        assert_eq!(store.active_harness(), HarnessKind::Codex);

        // 2. agy `HOLD_PENDING_FOR_CANCEL` -> `StopTurn` must send `session/cancel`, settle card,
        //    zero inbox count, and allow an immediate follow-up turn to complete cleanly.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "HOLD_PENDING_FOR_CANCEL".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut agy_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } if thread.harness == HarnessKind::Agy => {
                    agy_tid = thread.id;
                }
                CoreEvent::InteractionRequested { updated_thread, .. }
                    if updated_thread.id == agy_tid =>
                {
                    assert_eq!(updated_thread.pending_interactions.len(), 1);
                    break;
                }
                _ => {}
            }
        }

        handle
            .try_send(UiCommand::StopTurn {
                thread_id: agy_tid.clone(),
            })
            .unwrap();
        let mut saw_settled_on_stop = false;
        let mut saw_turn_stopped = false;
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && !(saw_settled_on_stop && saw_turn_stopped) {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InteractionResolved {
                    updated_thread,
                    resolution,
                    ..
                } if updated_thread.id == agy_tid => {
                    assert!(matches!(resolution, InteractionResolution::Settled { .. }));
                    assert_eq!(updated_thread.pending_interactions.len(), 0);
                    saw_settled_on_stop = true;
                }
                CoreEvent::TurnStopped { updated_thread, .. } if updated_thread.id == agy_tid => {
                    assert_eq!(updated_thread.state, ThreadRunState::Idle);
                    assert_eq!(updated_thread.pending_interactions.len(), 0);
                    saw_turn_stopped = true;
                }
                _ => {}
            }
        }
        assert!(saw_settled_on_stop && saw_turn_stopped);

        // Follow-up turn on the same agy thread after StopTurn must succeed cleanly!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(agy_tid.clone()),
                content: "取消后新回合验证".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut followup_reply = String::new();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == agy_tid => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        followup_reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == agy_tid => break,
                _ => {}
            }
        }
        assert!(
            followup_reply.contains("取消后新回合验证"),
            "follow-up turn after StopTurn must succeed, got: {followup_reply}"
        );

        // 3. agy `CRASH_WHILE_PENDING` -> unexpected process exit must auto-settle pending
        //    permission card, zero inbox count, write audit notice, and leave Codex & Pi untouched!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(agy_tid.clone()),
                content: "CRASH_WHILE_PENDING".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_crash_pending = false;
        let mut saw_crash_settled = false;
        let mut saw_crash_notice = false;
        let mut saw_crash_idle = false;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline
            && !(saw_crash_pending && saw_crash_settled && saw_crash_notice && saw_crash_idle)
        {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InteractionRequested { updated_thread, .. }
                    if updated_thread.id == agy_tid =>
                {
                    assert_eq!(updated_thread.pending_interactions.len(), 1);
                    saw_crash_pending = true;
                }
                CoreEvent::InteractionResolved {
                    updated_thread,
                    resolution,
                    ..
                } if updated_thread.id == agy_tid => {
                    assert!(matches!(resolution, InteractionResolution::Settled { .. }));
                    assert_eq!(updated_thread.pending_interactions.len(), 0);
                    saw_crash_settled = true;
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Idle,
                    ..
                } if t == agy_tid && saw_crash_pending => {
                    saw_crash_idle = true;
                }
                CoreEvent::TranscriptItemAppended {
                    thread_id: t,
                    item,
                } if t == agy_tid => {
                    if let TranscriptItem::SystemNotice { content, .. } = item.item
                        && content.contains("agy ACP 进程已退出")
                        && content.contains("自动结清")
                    {
                        saw_crash_notice = true;
                    }
                }
                _ => {}
            }
        }
        assert!(
            saw_crash_pending && saw_crash_settled && saw_crash_notice && saw_crash_idle,
            "crash auto-settle incomplete: pending={saw_crash_pending} settled={saw_crash_settled} notice={saw_crash_notice} idle={saw_crash_idle}"
        );

        // Prove coexisting Codex and Pi threads remain healthy & unaffected after agy crash!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(pi_tid.clone()),
                content: "pi still alive after agy crash".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut pi_after_crash_ok = false;
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && !pi_after_crash_ok {
            if let CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } = wait_event(&handle, &mut guard).event
                && t == pi_tid
            {
                pi_after_crash_ok = true;
            }
        }
        assert!(
            pi_after_crash_ok,
            "coexisting Pi thread must stay alive after agy crash"
        );

        // Verify `session/cancel` hit wire log during StopTurn.
        let wire_log = std::fs::read_to_string(&agy_log_path).expect("read agy wire log");
        assert!(
            wire_log.contains("\"event\":\"session_cancel\""),
            "StopTurn must send ACP session/cancel notification on wire"
        );

        handle.shutdown();

        // Confirm SQLite inbox pending count is strictly 0 across all threads.
        let db = WorkbenchDb::open(&db_path).unwrap();
        let inbox = db.search_threads("", true, 0, 50, unix_epoch_ms()).unwrap();
        assert_eq!(
            inbox.total_matches, 0,
            "all pending interactions must be settled after StopTurn and agy crash"
        );
        let codex_meta = db
            .get_thread_metadata(&codex_tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(codex_meta.state, ThreadRunState::Completed);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_native_agy_summary_status(
        native_home: &std::path::Path,
        conversation_id: &str,
        status: &str,
        parent_conversation_id: &str,
    ) {
        let reader = FsAgyNativeStateReader::with_home(native_home);
        let db_path = reader.conversation_summaries_db_path();
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                status TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT ''
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries (conversation_id, status, parent_conversation_id)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(conversation_id) DO UPDATE SET
                status = excluded.status,
                parent_conversation_id = excluded.parent_conversation_id",
            rusqlite::params![conversation_id, status, parent_conversation_id],
        )
        .unwrap();
    }

    fn append_native_agy_transcript_line(
        native_home: &std::path::Path,
        native_sid: &str,
        entry: &serde_json::Value,
    ) {
        use std::io::Write as _;
        let reader = FsAgyNativeStateReader::with_home(native_home);
        let path = reader.transcript_jsonl_path(native_sid);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(f, "{}", serde_json::to_string(entry).unwrap()).unwrap();
        f.sync_all().unwrap();
    }

    #[test]
    fn m3_03_agy_detached_tasks_daemon_cron_exclusion_kill_subagents_and_idempotent_wake_sync() {
        use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
        use crate::process::ProcessJob;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m3-03-bg-wake-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-m3-03");
        let native_home = dir.join("agy-home");
        let agy_dir = dir.join("agy-state");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&native_home).unwrap();
        let db_path = dir.join("workbench.db");

        let captured_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
        let captured_job_f = Arc::clone(&captured_job);
        let agy_dir_c = agy_dir.clone();
        let ws_c = workspace.clone();

        let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
            let (cfg, _) = create_fake_agy_launch_config(
                &agy_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                false,
            );
            let client = AgyClient::spawn(&cfg)?;
            *captured_job_f.lock().unwrap() = client.job();
            Ok(client)
        });

        let handle = CoreRuntime::spawn_file_with_all_factories(
            db_path.clone(),
            CoreRuntimeConfig::default()
                .with_agy_native_home(Some(native_home.clone()))
                .with_agy_idle_reclaim_timeout(None)
                .with_agy_wake_poll_interval(Duration::from_millis(40))
                .with_agy_wake_expect_timeout(Duration::from_secs(10)),
            None,
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();
        let mut store = WorkbenchStore::empty_for_persistence();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                let id = project.id.clone();
                store.apply_workspace_opened(project, projects);
                id
            }
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // 1. Spawn finite run_command (task-1), daemon run_command (task-2, excluded),
        //    one-shot schedule (task-3), and recurring cron (task-4, excluded).
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "SPAWN_BG_AND_DAEMON_AND_CRON".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut thread_id = String::new();
        let mut native_sid = String::new();
        let mut saw_listening_state = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !saw_listening_state {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin,
                } => {
                    thread_id = thread.id.clone();
                    store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                }
                CoreEvent::NativeSessionUpdated {
                    thread_id: t,
                    native_session_id: Some(sid),
                } if t == thread_id => {
                    native_sid = sid.clone();
                    store.apply_native_session_updated(&t, Some(sid));
                }
                CoreEvent::AgyBackgroundStatusUpdated {
                    thread_id: t,
                    status,
                } if t == thread_id => {
                    store.apply_agy_background_status_updated(t, status);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state,
                    turn_metrics,
                } if t == thread_id => {
                    if let ThreadRunState::Running { ref action_summary } = state
                        && action_summary.starts_with("后台监听中")
                    {
                        saw_listening_state = true;
                    }
                    store.apply_thread_state_updated(&t, state, turn_metrics);
                }
                _ => {}
            }
        }
        assert!(!native_sid.is_empty());
        assert!(
            saw_listening_state,
            "foreground PromptCompleted must keep thread in '后台监听中' while finite detached tasks run"
        );
        let bg = store
            .agy_background_status_for(&thread_id)
            .expect("agy background status emitted");
        assert_eq!(
            bg.detached_task_count, 2,
            "must track ONLY finite run_command (task-1) + one-shot schedule (task-3), excluding IsDaemon (task-2) and CronExpression (task-4)"
        );
        assert!(bg.keepalive_active);
        let job = captured_job.lock().unwrap().clone().expect("job captured");
        assert!(
            !job.alive_pids().unwrap().is_empty(),
            "agy ACP process must remain alive after foreground prompt finishes with active background tasks"
        );

        // 2. Write incremental output into `.system_generated/tasks/task-1.log` -> verify ToolOutputDelta streams.
        let reader = FsAgyNativeStateReader::with_home(&native_home);
        let log_file = reader.task_log_path(&native_sid, "1");
        std::fs::create_dir_all(log_file.parent().unwrap()).unwrap();
        std::fs::write(&log_file, "running integration suite...\n").unwrap();

        let mut saw_log_delta = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_log_delta {
            if let CoreEvent::ToolOutputDelta {
                thread_id: t,
                delta,
                ..
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
                && delta.contains("running integration suite")
            {
                saw_log_delta = true;
            }
        }
        assert!(saw_log_delta, "task-1.log delta must stream via ToolOutputDelta");

        // 3. Cancel task-3 via `manage_task(Action=kill)` -> detached count drops 2 -> 1.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(thread_id.clone()),
                content: format!("KILL_BG_TASK:{native_sid}/task-3"),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_killed_count_1 = false;
        while Instant::now() < deadline && !saw_killed_count_1 {
            if let CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: t,
                status,
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
            {
                if status.detached_task_count == 1 {
                    saw_killed_count_1 = true;
                }
                store.apply_agy_background_status_updated(t, status);
            }
        }
        assert!(
            saw_killed_count_1,
            "manage_task(kill) must immediately drop detached_task_count from 2 to 1"
        );

        // 4. Spawn subagent `sub-audit-1` -> running_subagent_count becomes 1.
        write_native_agy_summary_status(&native_home, &native_sid, "CASCADE_RUN_STATUS_RUNNING", "");
        write_native_agy_summary_status(
            &native_home,
            "sub-audit-1",
            "CASCADE_RUN_STATUS_RUNNING",
            &native_sid,
        );
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "SPAWN_SUBAGENT:sub-audit-1".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_subagent_tracked = false;
        while Instant::now() < deadline && !saw_subagent_tracked {
            if let CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: t,
                status,
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
            {
                if status.detached_task_count == 1 && status.running_subagent_count == 1 {
                    saw_subagent_tracked = true;
                }
                store.apply_agy_background_status_updated(t, status);
            }
        }
        assert!(
            saw_subagent_tracked,
            "invoke_subagent must track running_subagent_count=1 alongside task-1"
        );

        // 5. Settle subagent `sub-audit-1` to IDLE in native SQLite -> subagent settles and wake_observing arms.
        write_native_agy_summary_status(
            &native_home,
            "sub-audit-1",
            "CASCADE_RUN_STATUS_IDLE",
            &native_sid,
        );
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_subagent_settled = false;
        while Instant::now() < deadline && !saw_subagent_settled {
            if let CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: t,
                status,
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
            {
                if status.running_subagent_count == 0 && status.wake_observing {
                    saw_subagent_settled = true;
                }
                store.apply_agy_background_status_updated(t, status);
            }
        }
        assert!(
            saw_subagent_settled,
            "settling native subagent to IDLE must decrement running_subagent_count and arm wake_observing"
        );

        // 6. Write background task-1 settlement (`SYSTEM_MESSAGE`) + autonomous wake reply (`PLANNER_RESPONSE`)
        //    to native `transcript.jsonl` and mark parent session `CASCADE_RUN_STATUS_IDLE`.
        append_native_agy_transcript_line(
            &native_home,
            &native_sid,
            &serde_json::json!({
                "step_index": 5,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("[Message] sender={native_sid}/task-1\nTask id \"{native_sid}/task-1\" finished with result: Command exited with code 0\n24 tests passed\n</SYSTEM_MESSAGE>")
            }),
        );
        append_native_agy_transcript_line(
            &native_home,
            &native_sid,
            &serde_json::json!({
                "step_index": 6,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "thinking": "Summarize settled background task and subagent results.",
                "content": "自主唤醒总结：后台任务 task-1 已成功结清（24 tests passed），子代理审计完成。"
            }),
        );
        write_native_agy_summary_status(&native_home, &native_sid, "CASCADE_RUN_STATUS_IDLE", "");

        let mut saw_wake_reply = false;
        let mut saw_settlement_notice = false;
        let mut saw_completed_after_wake = false;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && !(saw_wake_reply && saw_settlement_notice && saw_completed_after_wake)
        {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => match &item.item {
                    TranscriptItem::AssistantMessage { content, .. }
                        if content.contains("自主唤醒总结：后台任务 task-1 已成功结清") =>
                    {
                        saw_wake_reply = true;
                    }
                    TranscriptItem::SystemNotice { content, .. }
                        if content.contains("task-1") && content.contains("finished") =>
                    {
                        saw_settlement_notice = true;
                    }
                    _ => {}
                },
                CoreEvent::AgyBackgroundStatusUpdated {
                    thread_id: t,
                    status,
                } if t == thread_id => {
                    store.apply_agy_background_status_updated(t, status);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => {
                    saw_completed_after_wake = true;
                }
                _ => {}
            }
        }
        assert!(saw_settlement_notice, "background task settlement notice must sync to transcript");
        assert!(saw_wake_reply, "autonomous wake reply must sync to transcript");
        assert!(
            saw_completed_after_wake,
            "thread state must transition from '后台监听中' to Completed after wake settles"
        );
        let final_bg = store.agy_background_status_for(&thread_id).unwrap();
        assert_eq!(final_bg.detached_task_count, 0);
        assert_eq!(final_bg.running_subagent_count, 0);
        assert!(!final_bg.wake_observing);
        assert!(!final_bg.keepalive_active);

        // Wait several extra poll intervals and verify strict idempotency (zero duplicate rows in SQLite).
        thread::sleep(Duration::from_millis(200));
        handle.shutdown();

        let db = WorkbenchDb::open(&db_path).unwrap();
        let tail = db.load_transcript_tail(&thread_id, 100).unwrap();
        let wake_count = tail
            .items
            .iter()
            .filter(|s| match &s.item {
                TranscriptItem::AssistantMessage { content, .. } => {
                    content.contains("自主唤醒总结：后台任务 task-1 已成功结清")
                }
                _ => false,
            })
            .count();
        let settle_notice_count = tail
            .items
            .iter()
            .filter(|s| match &s.item {
                TranscriptItem::SystemNotice { content, .. } => {
                    content.contains("task-1") && content.contains("finished")
                }
                _ => false,
            })
            .count();
        assert_eq!(wake_count, 1, "autonomous wake reply must be persisted strictly once");
        assert_eq!(
            settle_notice_count, 1,
            "background settlement notice must be persisted strictly once"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m3_04_agy_unknown_and_active_background_block_auto_and_manual_reclaim_then_idle_reclaims_to_zero_and_cold_resumes()
    {
        use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
        use crate::process::ProcessJob;
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m3-04-keepalive-reclaim-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-m3-04");
        let native_home = dir.join("agy-home");
        let agy_dir = dir.join("agy-state");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&native_home).unwrap();
        let db_path = dir.join("workbench.db");
        let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, true);

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let spawn_count_f = Arc::clone(&spawn_count);
        let first_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
        let first_job_f = Arc::clone(&first_job);
        let agy_dir_c = agy_dir.clone();
        let ws_c = workspace.clone();

        let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
            let n = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
            let (cfg, _) = create_fake_agy_launch_config(
                &agy_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                n == 1,
            );
            let client = AgyClient::spawn(&cfg)?;
            if n == 1 {
                let job = client.job().expect("Job Object attached");
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if job.alive_pids().map(|p| p.len()).unwrap_or(0) >= 2 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                *first_job_f.lock().unwrap() = Some(job);
            }
            Ok(client)
        });

        let handle = CoreRuntime::spawn_file_with_all_factories(
            db_path.clone(),
            CoreRuntimeConfig::default()
                .with_agy_native_home(Some(native_home.clone()))
                .with_agy_idle_reclaim_timeout(Some(Duration::from_millis(180)))
                .with_agy_wake_poll_interval(Duration::from_millis(40))
                .with_agy_wake_expect_timeout(Duration::from_secs(10)),
            None,
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();
        let mut store = WorkbenchStore::empty_for_persistence();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                let id = project.id.clone();
                store.apply_workspace_opened(project, projects);
                id
            }
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // 1. Start turn 1 with NO `conversation_summaries.db` -> native status is strictly `Unknown`!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "建立原生会话但无状态库".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut thread_id = String::new();
        let mut orig_sid = String::new();
        let mut saw_completed = false;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && !saw_completed {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin,
                } => {
                    thread_id = thread.id.clone();
                    store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                }
                CoreEvent::NativeSessionUpdated {
                    thread_id: t,
                    native_session_id: Some(sid),
                } if t == thread_id => {
                    orig_sid = sid.clone();
                    store.apply_native_session_updated(&t, Some(sid));
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    turn_metrics,
                } if t == thread_id => {
                    store.apply_thread_state_updated(&t, ThreadRunState::Completed, turn_metrics);
                    saw_completed = true;
                }
                _ => {}
            }
        }
        assert!(saw_completed && !orig_sid.is_empty());
        let job1 = first_job.lock().unwrap().clone().expect("job1 captured");
        assert!(job1.alive_pids().unwrap().len() >= 2);

        // 2. Auto idle reclaim fires -> MUST be hard-blocked by `UnknownBackgroundTasks`!
        let mut saw_auto_unknown_block = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_auto_unknown_block {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Agy
                && report.phase == ReclaimPhase::Blocked
                && report.auto_triggered
            {
                let kinds: Vec<ReclaimBlockerKind> =
                    report.blockers.iter().map(|b| b.kind).collect();
                assert!(
                    kinds.contains(&ReclaimBlockerKind::UnknownBackgroundTasks),
                    "missing DB must trigger UnknownBackgroundTasks keepalive block, got {kinds:?}"
                );
                assert!(report.process_running);
                store.apply_process_reclaim_updated(report);
                saw_auto_unknown_block = true;
            }
        }
        assert!(saw_auto_unknown_block, "auto idle reclaim must be blocked when native status is Unknown");
        assert!(
            job1.alive_pids().unwrap().len() >= 2,
            "agy process tree MUST stay alive when native status is Unknown"
        );

        // 3. Manual reclaim with unrecognized DB status `""` -> STILL blocked by `UnknownBackgroundTasks`!
        write_native_agy_summary_status(&native_home, &orig_sid, "", "");
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Agy,
            })
            .unwrap();
        let mut saw_manual_unknown_block = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_manual_unknown_block {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Agy
                && report.phase == ReclaimPhase::Blocked
                && !report.auto_triggered
            {
                assert!(
                    report
                        .blockers
                        .iter()
                        .any(|b| b.kind == ReclaimBlockerKind::UnknownBackgroundTasks)
                );
                saw_manual_unknown_block = true;
            }
        }
        assert!(saw_manual_unknown_block);

        // 4. Native status `RUNNING` -> blocked by `ActiveBackgroundTasks`!
        write_native_agy_summary_status(&native_home, &orig_sid, "CASCADE_RUN_STATUS_RUNNING", "");
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Agy,
            })
            .unwrap();
        let mut saw_running_block = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_running_block {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Agy
                && report.phase == ReclaimPhase::Blocked
                && !report.auto_triggered
            {
                assert!(
                    report
                        .blockers
                        .iter()
                        .any(|b| b.kind == ReclaimBlockerKind::ActiveBackgroundTasks)
                );
                saw_running_block = true;
            }
        }
        assert!(saw_running_block);

        // 5. Detached task + wake observation window BOTH block reclaim even if DB flips to IDLE prematurely!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(thread_id.clone()),
                content: "SPAWN_BG_AND_DAEMON_AND_CRON".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if let CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Running { action_summary },
                ..
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
                && action_summary.starts_with("后台监听中")
            {
                break;
            }
        }
        // Kill task-3 so only task-1 remains; flip DB to IDLE -> local detached task-1 STILL blocks!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(thread_id.clone()),
                content: format!("KILL_BG_TASK:{orig_sid}/task-3"),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if let CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: t,
                status,
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
                && status.detached_task_count == 1
            {
                break;
            }
        }
        write_native_agy_summary_status(&native_home, &orig_sid, "CASCADE_RUN_STATUS_IDLE", "");
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Agy,
            })
            .unwrap();
        let mut saw_detached_block = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_detached_block {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Agy
                && report.phase == ReclaimPhase::Blocked
                && !report.auto_triggered
            {
                assert!(
                    report
                        .blockers
                        .iter()
                        .any(|b| b.kind == ReclaimBlockerKind::ActiveBackgroundTasks
                            && b.detail.contains("脱离后台任务"))
                );
                saw_detached_block = true;
            }
        }
        assert!(saw_detached_block);

        // Settle task-1 WITHOUT wake reply yet -> wake_observing MUST still block reclaim!
        append_native_agy_transcript_line(
            &native_home,
            &orig_sid,
            &serde_json::json!({
                "step_index": 10,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("[Message] sender={orig_sid}/task-1\nTask id \"{orig_sid}/task-1\" finished with result: Command exited with code 0\nok\n</SYSTEM_MESSAGE>")
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: t,
                status,
            } = wait_event(&handle, &mut guard).event
                && t == thread_id
                && status.detached_task_count == 0
                && status.wake_observing
            {
                break;
            }
        }
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Agy,
            })
            .unwrap();
        let mut saw_wake_block = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_wake_block {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Agy
                && report.phase == ReclaimPhase::Blocked
                && !report.auto_triggered
            {
                assert!(
                    report
                        .blockers
                        .iter()
                        .any(|b| b.kind == ReclaimBlockerKind::ActiveBackgroundTasks
                            && b.detail.contains("自主唤醒"))
                );
                saw_wake_block = true;
            }
        }
        assert!(saw_wake_block);

        // 6. Publish wake reply with native IDLE -> wake clears -> auto idle reclaim drains Job Object to 0!
        append_native_agy_transcript_line(
            &native_home,
            &orig_sid,
            &serde_json::json!({
                "step_index": 11,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "后台任务结清完毕，现可安全空闲回收。"
            }),
        );

        let mut saw_auto_reclaimed = false;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && !saw_auto_reclaimed {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Agy
                && report.phase == ReclaimPhase::Reclaimed
            {
                assert!(report.auto_triggered);
                assert_eq!(report.alive_child_processes, 0);
                assert!(!report.process_running);
                store.apply_process_reclaim_updated(report);
                saw_auto_reclaimed = true;
            }
        }
        assert!(
            saw_auto_reclaimed,
            "once background task + wake window settle and native is IDLE, agy must auto-reclaim"
        );
        assert!(
            job1.alive_pids().unwrap().is_empty(),
            "Job Object (root + grandchild) MUST drain to 0 survivors after agy idle reclaim"
        );
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

        // 7. Send next prompt -> cold-resumes exact `orig_sid` via `session/load` and records `resume_latency_ms`!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "冷续原会话并核对耗时".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut resumed_sid = None;
        let mut resume_latency = None;
        let mut final_reply = String::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ProcessReclaimUpdated(report)
                    if report.harness == HarnessKind::Agy =>
                {
                    if report.last_resume_latency_ms.is_some() {
                        resumed_sid = report.last_resumed_session_id.clone();
                        resume_latency = report.last_resume_latency_ms;
                    }
                    store.apply_process_reclaim_updated(report);
                }
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        final_reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => break,
                _ => {}
            }
        }
        assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
        assert_eq!(resumed_sid.as_deref(), Some(orig_sid.as_str()));
        assert!(resume_latency.is_some(), "cold resume must report resume_latency_ms");
        assert!(
            final_reply.contains(&format!("AGY_ECHO({orig_sid}): 冷续原会话并核对耗时")),
            "cold resume reply must come from original native session, got: {final_reply}"
        );
        let agy_card = store.process_reclaim_for(HarnessKind::Agy);
        assert_eq!(agy_card.last_resumed_session_id.as_deref(), Some(orig_sid.as_str()));
        assert!(agy_card.last_resume_latency_ms.is_some());

        handle.shutdown();

        let wire_log = std::fs::read_to_string(&log_path).expect("read agy wire log");
        assert_eq!(
            wire_log
                .lines()
                .filter(|l| l.contains("\"method\":\"session/new\""))
                .count(),
            1
        );
        assert_eq!(
            wire_log
                .lines()
                .filter(|l| l.contains("\"method\":\"session/load\"") && l.contains(&orig_sid))
                .count(),
            1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m3_04_agy_mid_reclaim_prompt_buffers_drains_job_to_zero_session_load_resumes_and_records_latency()
    {
        use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
        use crate::process::ProcessJob;
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-m3-04-mid-reclaim-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-m3-04-mid");
        let native_home = dir.join("agy-home");
        let agy_dir = dir.join("agy-state");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&native_home).unwrap();
        let db_path = dir.join("workbench.db");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let spawn_count_f = Arc::clone(&spawn_count);
        let first_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
        let first_job_f = Arc::clone(&first_job);
        let agy_dir_c = agy_dir.clone();
        let ws_c = workspace.clone();

        let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
            let n = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
            let (mut cfg, _) = create_fake_agy_launch_config(
                &agy_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                n == 1,
            );
            if n == 1 {
                cfg.env
                    .push(("FAKE_AGY_EXIT_DELAY_MS".to_string(), "280".to_string()));
            }
            let client = AgyClient::spawn(&cfg)?;
            if n == 1 {
                let job = client.job().expect("job1");
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if job.alive_pids().map(|p| p.len()).unwrap_or(0) >= 2 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                *first_job_f.lock().unwrap() = Some(job);
            }
            Ok(client)
        });

        let handle = CoreRuntime::spawn_file_with_all_factories(
            db_path,
            CoreRuntimeConfig::default()
                .with_agy_native_home(Some(native_home.clone()))
                .with_agy_idle_reclaim_timeout(None),
            None,
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();
        let mut store = WorkbenchStore::empty_for_persistence();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                let id = project.id.clone();
                store.apply_workspace_opened(project, projects);
                id
            }
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "建立 agy 会话以测回收途中暂存".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut thread_id = String::new();
        let mut orig_sid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
                CoreEvent::NativeSessionUpdated {
                    thread_id: t,
                    native_session_id: Some(sid),
                } if t == thread_id => orig_sid = sid,
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => break,
                _ => {}
            }
        }
        assert!(!orig_sid.is_empty());
        write_native_agy_summary_status(&native_home, &orig_sid, "CASCADE_RUN_STATUS_IDLE", "");
        let job1 = first_job.lock().unwrap().clone().expect("job1 captured");
        assert!(job1.alive_pids().unwrap().len() >= 2);

        // Trigger manual agy reclaim; as soon as `Reclaiming` arrives, send a new prompt!
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Agy,
            })
            .unwrap();
        loop {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.harness == HarnessKind::Agy
                && report.phase == ReclaimPhase::Reclaiming
            {
                store.apply_process_reclaim_updated(report);
                break;
            }
        }

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "agy 回收途中暂存消息".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_queued_during_reclaim = false;
        let mut saw_reclaimed_zero = false;
        let mut saw_resumed_with_latency = false;
        let mut final_reply = String::new();
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ProcessReclaimUpdated(report) if report.harness == HarnessKind::Agy => {
                    if report.phase == ReclaimPhase::Reclaiming && report.queued_prompts == 1 {
                        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
                        saw_queued_during_reclaim = true;
                    } else if report.phase == ReclaimPhase::Reclaimed {
                        assert_eq!(report.alive_child_processes, 0);
                        assert!(job1.alive_pids().unwrap().is_empty());
                        saw_reclaimed_zero = true;
                    } else if report.phase == ReclaimPhase::Idle
                        && let Some(latency_ms) = report.last_resume_latency_ms
                    {
                        assert_eq!(
                            report.last_resumed_session_id.as_deref(),
                            Some(orig_sid.as_str())
                        );
                        assert!(latency_ms >= 10, "expected measurable wait+cold-resume latency, got {latency_ms}");
                        saw_resumed_with_latency = true;
                    }
                    store.apply_process_reclaim_updated(report);
                }
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        final_reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id && saw_reclaimed_zero => break,
                _ => {}
            }
        }

        assert!(saw_queued_during_reclaim, "prompt must queue serially during agy Reclaiming");
        assert!(saw_reclaimed_zero, "old agy Job Object must drain to 0 survivors");
        assert!(saw_resumed_with_latency, "cold resume must emit resume_latency_ms");
        assert!(
            final_reply.contains(&format!("AGY_ECHO({orig_sid}): agy 回收途中暂存消息")),
            "queued prompt must run on resumed original session, got: {final_reply}"
        );
        assert_eq!(spawn_count.load(Ordering::SeqCst), 2);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r014_agy_stop_turn_flushes_in_flight_thought_and_text_to_sqlite() {
        use crate::harness::agy::test_fixture::create_fake_agy_launch_config;

        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-r014-stop-flush-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws-r014-flush");
        let agy_dir = dir.join("agy-state");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");

        let agy_dir_c = agy_dir.clone();
        let ws_c = workspace.clone();
        let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
            let (cfg, _) = create_fake_agy_launch_config(
                &agy_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                false,
            );
            AgyClient::spawn(&cfg)
        });

        let handle = CoreRuntime::spawn_file_with_all_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_agy_idle_reclaim_timeout(None),
            None,
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: None,
                content: "STREAM_HOLD_FOR_STOP".into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut thread_id = String::new();
        let mut saw_stream_delta = false;
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && !saw_stream_delta {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
                CoreEvent::StreamTextDelta {
                    thread_id: t,
                    delta,
                    ..
                } if t == thread_id && delta.contains("Partial agy streamed reply before StopTurn") =>
                {
                    saw_stream_delta = true;
                }
                _ => {}
            }
        }
        assert!(saw_stream_delta, "must observe in-flight streamed agy text before StopTurn");

        // Trigger StopTurn while partial text is still purely in-flight (not yet completed).
        handle
            .try_send(UiCommand::StopTurn {
                thread_id: thread_id.clone(),
            })
            .unwrap();

        let mut saw_flushed_upsert = false;
        let mut saw_turn_stopped = false;
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && !saw_turn_stopped {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage {
                        content,
                        is_streaming,
                        ..
                    } = item.item
                        && content.contains("Partial agy streamed reply before StopTurn")
                        && !is_streaming
                    {
                        saw_flushed_upsert = true;
                    }
                }
                CoreEvent::TurnStopped { updated_thread, .. } if updated_thread.id == thread_id => {
                    saw_turn_stopped = true;
                }
                _ => {}
            }
        }
        assert!(saw_flushed_upsert, "StopTurn must flush in-flight agy text before removing active turn");
        assert!(saw_turn_stopped);

        handle.shutdown();

        // Re-open SQLite directly and assert BOTH thought & partial text survived StopTurn!
        let db = WorkbenchDb::open(&db_path).unwrap();
        let tail = db.load_transcript_tail(&thread_id, 40).unwrap();
        let has_persisted_thought = tail.items.iter().any(|s| match &s.item {
            TranscriptItem::ToolCall(rec) if rec.tool_name == "reasoning" => {
                matches!(&rec.payload, ToolPayload::Text { detail } if detail.contains("Inspecting reclaim state before stop."))
            }
            _ => false,
        });
        let has_persisted_partial_text = tail.items.iter().any(|s| match &s.item {
            TranscriptItem::AssistantMessage {
                content,
                is_streaming,
                ..
            } => content.contains("Partial agy streamed reply before StopTurn") && !is_streaming,
            _ => false,
        });
        assert!(
            has_persisted_thought,
            "SQLite must preserve agy thought block flushed before StopTurn"
        );
        assert!(
            has_persisted_partial_text,
            "SQLite must preserve agy partial streamed text flushed before StopTurn"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m4_01_explicit_event_subscriptions_isolate_consumers_and_resync_after_lag() {
        let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
        let fast_sub = handle.subscribe_events(64);
        let slow_sub = handle.subscribe_events(2);

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\m4-sub-demo".into(),
            })
            .unwrap();
        let ws_id = loop {
            match fast_sub
                .recv_timeout(Duration::from_secs(2))
                .expect("fast_sub WorkspaceOpened")
            {
                SubscriberFrame::Event(SequencedEvent {
                    event: CoreEvent::WorkspaceOpened { project, .. },
                    ..
                }) => break project.id,
                _ => continue,
            }
        };

        // Emit 5 more events without draining `slow_sub` (capacity = 2) -> forces Lagged on slow_sub.
        for idx in 0..5 {
            handle
                .try_send(UiCommand::CreateThread {
                    workspace_id: ws_id.clone(),
                    title: format!("Sub Thread {idx}"),
                    harness: HarnessKind::Codex,
                    model_id: None,
                    thinking_level: None,
                    native_session_id: None,
                })
                .unwrap();
        }

        // Fast subscriber receives all 5 ThreadCreated events without competition from primary or slow_sub.
        let mut fast_created = 0usize;
        let deadline = Instant::now() + Duration::from_secs(2);
        while fast_created < 5 && Instant::now() < deadline {
            if let Some(SubscriberFrame::Event(SequencedEvent {
                event: CoreEvent::ThreadCreated { .. },
                ..
            })) = fast_sub.recv_timeout(Duration::from_millis(200))
            {
                fast_created += 1;
            }
        }
        assert_eq!(fast_created, 5);
        assert_eq!(fast_sub.lagged_from_seq(), None);

        // Primary receiver ALSO receives its own isolated copy (not stolen by fast_sub).
        let mut primary_created = 0usize;
        let deadline = Instant::now() + Duration::from_secs(2);
        while primary_created < 5 && Instant::now() < deadline {
            if let Some(SequencedEvent {
                event: CoreEvent::ThreadCreated { .. },
                ..
            }) = handle.recv_event_timeout(Duration::from_millis(200))
            {
                primary_created += 1;
            }
        }
        assert_eq!(primary_created, 5);

        // Slow subscriber observed Lagged marker and recovers cleanly after snapshot resync (`ack_resync`).
        let slow_frames = slow_sub.drain_ready();
        let missed_from_seq = slow_frames
            .iter()
            .find_map(|f| match f {
                SubscriberFrame::Lagged { missed_from_seq } => Some(*missed_from_seq),
                _ => None,
            })
            .expect("slow subscriber must receive SubscriberFrame::Lagged");
        assert!(missed_from_seq >= 3);
        assert_eq!(slow_sub.lagged_from_seq(), Some(missed_from_seq));

        slow_sub.ack_resync();
        assert_eq!(slow_sub.lagged_from_seq(), None);

        handle
            .try_send(UiCommand::SaveDraft {
                payload: DraftPayload {
                    draft_key: String::new(),
                    text: "after-resync".into(),
                    references: Vec::new(),
                    version: 1,
                },
            })
            .unwrap();
        let recovered = slow_sub
            .recv_timeout(Duration::from_secs(2))
            .expect("slow subscriber must resume events after ack_resync");
        assert!(matches!(
            recovered,
            SubscriberFrame::Event(SequencedEvent {
                event: CoreEvent::DraftSaved { .. },
                ..
            })
        ));

        handle.shutdown();
    }

    #[test]
    fn m4_01_concurrent_codex_dispatch_and_item_tool_call_callback_zero_deadlock() {
        use std::io::{BufRead, BufReader, Write};
        use crate::delegation::{
            DelegationPhase, NativeAcceptanceEvidence, RegisterDelegationRequest,
            compute_payload_hash,
        };
        use crate::harness::{ServerRequestHandler, ServerRequestResponse};

        // Shared slot holding the `ControlClient` so the `item/tool/call` callback fired
        // while `CoreWorker` has a `turn/start` in flight can invoke `CoreWorker` over `oneshot`.
        let control_slot: Arc<Mutex<Option<ControlClient>>> = Arc::new(Mutex::new(None));
        let control_for_handler = Arc::clone(&control_slot);
        let server_saw_tool_reply = Arc::new(AtomicBool::new(false));
        let server_saw_tool_reply_srv = Arc::clone(&server_saw_tool_reply);

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
            let (s2c_read, s2c_write) = std::io::pipe().expect("s2c pipe");
            let control_in_cb = Arc::clone(&control_for_handler);
            let saw_reply_flag = Arc::clone(&server_saw_tool_reply_srv);

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut held_turn_start_id: Option<serde_json::Value> = None;
                let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                    let s = serde_json::to_string(&val).unwrap();
                    w.write_all(s.as_bytes()).unwrap();
                    w.write_all(b"\n").unwrap();
                    w.flush().unwrap();
                };

                loop {
                    line.clear();
                    if br.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                    let method = msg.get("method").and_then(|v| v.as_str());

                    match method {
                        Some("initialize") => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": {
                                        "userAgent": "mock-codex/0.167.0",
                                        "codexHome": "C:\\mock",
                                        "platformFamily": "windows",
                                        "platformOs": "windows"
                                    }
                                }),
                            );
                        }
                        Some("thread/start") => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": {
                                        "thread": { "id": "codex-native-A" },
                                        "model": "gpt-6",
                                        "cwd": msg["params"]["cwd"]
                                    }
                                }),
                            );
                        }
                        Some("turn/start") => {
                            // Deliberately HOLD the `turn/start` reply until the client answers our
                            // concurrent `item/tool/call` (which calls back into CoreWorker via oneshot!).
                            // In a synchronous CoreWorker this would 100% deadlock.
                            held_turn_start_id = Some(msg["id"].clone());
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": "tool-call-deadlock-probe",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "codex-native-B",
                                        "turnId": "turn-B-1",
                                        "callId": "call-B-1",
                                        "tool": "delegate_register",
                                        "arguments": { "request_id": "req-from-tool-cb" }
                                    }
                                }),
                            );
                        }
                        None if msg.get("id").and_then(|v| v.as_str())
                            == Some("tool-call-deadlock-probe") =>
                        {
                            assert_eq!(msg["result"]["status"], serde_json::json!("accepted"));
                            saw_reply_flag.store(true, Ordering::Release);
                            if let Some(turn_req_id) = held_turn_start_id.take() {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": turn_req_id,
                                        "result": {
                                            "turn": { "id": "turn-A-1", "status": "inProgress", "items": [] }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": {
                                            "threadId": "codex-native-A",
                                            "turn": { "id": "turn-A-1", "status": "inProgress", "items": [] }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "codex-native-A",
                                            "turn": { "id": "turn-A-1", "status": "completed", "items": [] },
                                            "durationMs": 50
                                        }
                                    }),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            });

            let handler: ServerRequestHandler = Arc::new(move |_id, method, params| {
                if method == "item/tool/call" {
                    let control = control_in_cb
                        .lock()
                        .unwrap()
                        .clone()
                        .expect("control client installed");
                    let req_id = params["arguments"]["request_id"]
                        .as_str()
                        .unwrap_or("req-cb")
                        .to_string();
                    let reg = control
                        .register_delegation(RegisterDelegationRequest {
                            caller_principal: "codex:codex-native-B".into(),
                            request_id: req_id,
                            payload_hash: compute_payload_hash("subtask-from-tool-call"),
                            parent_thread_id: None,
                            target_host_id: None,
                            workspace_id: "ws-cb".into(),
                            harness: HarnessKind::Codex,
                        })
                        .expect("register delegation via oneshot while turn/start is in flight");
                    let del_id = reg.record().id.clone();
                    control
                        .mark_delegation_dispatching(&del_id, None)
                        .expect("mark dispatching");
                    control
                        .mark_delegation_accepted(
                            &del_id,
                            None,
                            NativeAcceptanceEvidence::Codex {
                                native_thread_id: "codex-native-child".into(),
                                turn_id: "turn-child-1".into(),
                                connection_generation: Some(1),
                            },
                        )
                        .expect("mark accepted");
                    ServerRequestResponse::Result(serde_json::json!({
                        "status": "accepted",
                        "delegationId": del_id
                    }))
                } else {
                    ServerRequestResponse::Error {
                        code: -32601,
                        message: "unsupported".into(),
                        data: None,
                    }
                }
            });

            Ok(CodexClient::from_io(s2c_read, c2s_write, Some(handler)))
        });

        let handle = CoreRuntime::spawn_in_memory_with_factories(
            CoreRuntimeConfig::default(),
            Some(factory),
            None,
        );
        *control_slot.lock().unwrap() = Some(handle.control().clone());

        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\m4-deadlock-test".into(),
            })
            .unwrap();
        let ws_id = loop {
            if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
            {
                break project.id;
            }
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: None,
                content: "trigger concurrent turn/start + item/tool/call".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_completed = false;
        while Instant::now() < deadline {
            if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
                assert!(guard.accept_seq(ev.seq));
                if matches!(
                    ev.event,
                    CoreEvent::ThreadStateUpdated {
                        state: ThreadRunState::Completed,
                        ..
                    }
                ) {
                    saw_completed = true;
                    break;
                }
            }
        }
        assert!(
            saw_completed,
            "turn/start must complete without deadlock while item/tool/call executes CoreWorker oneshot RPC"
        );
        assert!(server_saw_tool_reply.load(Ordering::Acquire));

        let persisted = handle
            .control()
            .get_delegation_by_key("codex:codex-native-B", "req-from-tool-cb")
            .unwrap()
            .expect("delegation registered during tool callback must be persisted");
        assert_eq!(persisted.phase, DelegationPhase::Accepted);

        handle.shutdown();
    }

    #[test]
    fn m4_01_pending_turn_launch_guard_blocks_concurrent_relaunch_and_cancels_late_turn_on_stop() {
        use std::io::{BufRead, BufReader, Write};

        let turn_start_count = Arc::new(AtomicU64::new(0));
        let turn_interrupt_count = Arc::new(AtomicU64::new(0));
        let (release_tx, release_rx) = flume::bounded::<()>(1);
        let (turn_start_seen_tx, turn_start_seen_rx) = flume::bounded::<()>(1);

        let ts_count_srv = Arc::clone(&turn_start_count);
        let ti_count_srv = Arc::clone(&turn_interrupt_count);

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
            let (s2c_read, s2c_write) = std::io::pipe().expect("s2c pipe");
            let ts_count = Arc::clone(&ts_count_srv);
            let ti_count = Arc::clone(&ti_count_srv);
            let release_rx = release_rx.clone();
            let seen_tx = turn_start_seen_tx.clone();

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                    let s = serde_json::to_string(&val).unwrap();
                    w.write_all(s.as_bytes()).unwrap();
                    w.write_all(b"\n").unwrap();
                    w.flush().unwrap();
                };

                loop {
                    line.clear();
                    if br.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                    match msg.get("method").and_then(|v| v.as_str()) {
                        Some("initialize") => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": {
                                        "userAgent": "mock-codex/0.167.0",
                                        "codexHome": "C:\\mock",
                                        "platformFamily": "windows",
                                        "platformOs": "windows"
                                    }
                                }),
                            );
                        }
                        Some("thread/start") => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": {
                                        "thread": { "id": "codex-guard-native" },
                                        "model": "gpt-6",
                                        "cwd": msg["params"]["cwd"]
                                    }
                                }),
                            );
                        }
                        Some("turn/start") => {
                            ts_count.fetch_add(1, Ordering::SeqCst);
                            let _ = seen_tx.try_send(());
                            // Wait until the test sends duplicate SubmitPrompt + StopTurn.
                            let _ = release_rx.recv_timeout(Duration::from_secs(5));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": {
                                        "turn": { "id": "late-turn-1", "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                        }
                        Some("turn/interrupt") => {
                            ti_count.fetch_add(1, Ordering::SeqCst);
                            send(&mut w, serde_json::json!({ "id": msg["id"], "result": {} }));
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_in_memory_with_factories(
            CoreRuntimeConfig::default(),
            Some(factory),
            None,
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\m4-guard-test".into(),
            })
            .unwrap();
        let ws_id = loop {
            if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
            {
                break project.id;
            }
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "first prompt".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let thread_id = loop {
            if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&handle, &mut guard).event
            {
                break thread.id;
            }
        };

        // Wait until the first `turn/start` is genuinely in flight on the mock server.
        turn_start_seen_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("first turn/start must reach mock server");

        // Second concurrent SubmitPrompt on the SAME thread must be blocked by PendingTurnLaunchGuard.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "concurrent duplicate prompt".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_guard_notice = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
                assert!(guard.accept_seq(ev.seq));
                if let CoreEvent::TranscriptItemAppended { item, .. } = ev.event
                    && let TranscriptItem::SystemNotice { content, .. } = item.item
                    && content.contains("防串轮")
                {
                    saw_guard_notice = true;
                    break;
                }
            }
        }
        assert!(saw_guard_notice, "PendingTurnLaunchGuard must reject concurrent second turn launch");
        assert_eq!(
            turn_start_count.load(Ordering::SeqCst),
            1,
            "mock Codex must only receive 1 turn/start"
        );

        // Cancel via StopTurn before releasing the late `turn/start` reply -> orphan interrupt sent.
        handle
            .try_send(UiCommand::StopTurn {
                thread_id: thread_id.clone(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
                assert!(guard.accept_seq(ev.seq));
                if matches!(ev.event, CoreEvent::TurnStopped { .. }) {
                    break;
                }
            }
        }
        let _ = release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(3);
        while turn_interrupt_count.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            turn_interrupt_count.load(Ordering::SeqCst),
            1,
            "cancelled late turn/start must trigger orphan turn/interrupt"
        );

        handle.shutdown();
    }

    #[test]
    fn m4_02_control_oneshot_delegation_lifecycle_and_restart_unknown_dispatch_reconciliation() {
        use crate::delegation::{
            DelegationError, DelegationListFilter, DelegationPhase, ManualRetryRequest,
            RegisterDelegationRequest, compute_payload_hash,
        };

        let dir = std::env::temp_dir().join(format!(
            "gpui_workbench_m4_02_ctrl_{}",
            WORKER_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let db_path = dir.join("workbench.sqlite");

        // Session 1: register via oneshot ControlClient, verify 409 conflict, leave in Dispatching.
        let dispatching_id = {
            let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
            let ctrl = handle.control();

            let req = RegisterDelegationRequest {
                caller_principal: "agy:thr-root".into(),
                request_id: "req-restart-01".into(),
                payload_hash: compute_payload_hash("verify-crash-recovery"),
                parent_thread_id: None,
                target_host_id: None,
                workspace_id: "ws-local".into(),
                harness: HarnessKind::Agy,
            };
            let first = ctrl.register_delegation(req.clone()).expect("register ok");
            assert!(!first.is_deduplicated());
            let dup = ctrl.register_delegation(req).expect("dedup ok");
            assert!(dup.is_deduplicated());
            assert_eq!(dup.record().id, first.record().id);

            let conflict = ctrl
                .register_delegation(RegisterDelegationRequest {
                    caller_principal: "agy:thr-root".into(),
                    request_id: "req-restart-01".into(),
                    payload_hash: compute_payload_hash("mutated-payload"),
                    parent_thread_id: None,
                    target_host_id: None,
                    workspace_id: "ws-local".into(),
                    harness: HarnessKind::Agy,
                })
                .expect_err("payload mismatch must return 409");
            assert_eq!(conflict.status_code(), 409);
            assert!(matches!(
                conflict,
                ControlError::Delegation(DelegationError::IdempotencyConflict { .. })
            ));

            let del_id = first.record().id.clone();
            let disp = ctrl
                .mark_delegation_dispatching(&del_id, None)
                .expect("mark dispatching");
            assert_eq!(disp.phase, DelegationPhase::Dispatching);

            // Simulate process exit / crash while stuck in Dispatching without native acceptance evidence.
            handle.shutdown();
            del_id
        };

        // Session 2: cold restart must automatically reconcile in-flight Dispatching -> UnknownDispatch
        // and NEVER auto-retry; only explicit operator-confirmed manual retry creates a new attempt.
        {
            let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
            let ctrl = handle.control();

            let rec = ctrl
                .get_delegation(&dispatching_id)
                .unwrap()
                .expect("record exists after restart");
            assert_eq!(rec.phase, DelegationPhase::UnknownDispatch);

            // Attempt to re-dispatch UnknownDispatch directly must be rejected (409).
            let err = ctrl
                .mark_delegation_dispatching(&dispatching_id, None)
                .expect_err("UnknownDispatch must never auto-redispatch");
            assert_eq!(err.status_code(), 409);

            // Explicit operator-confirmed manual retry with a new request_id creates a fresh attempt.
            let retry = ctrl
                .create_manual_retry_attempt(ManualRetryRequest {
                    source_delegation_id: dispatching_id.clone(),
                    new_request_id: "req-restart-01-manual-2".into(),
                    confirmed_by_operator: true,
                    override_payload_hash: None,
                })
                .expect("explicit manual retry succeeds");
            assert!(!retry.is_deduplicated());
            assert_eq!(retry.record().phase, DelegationPhase::Registered);

            let cancelled = ctrl
                .cancel_delegation(&retry.record().id, Some("operator aborted retry".into()))
                .expect("cancel retry ok");
            assert_eq!(cancelled.phase, DelegationPhase::Cancelled);

            let listed = ctrl
                .list_delegations(DelegationListFilter::default())
                .expect("list delegations");
            assert_eq!(listed.len(), 2);

            handle.shutdown();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m4_03_concurrent_dual_threads_dynamic_tools_unforgeable_caller_and_thread_read() {
        use std::io::{BufRead, BufReader, Write};

        use crate::delegation::{DelegationListFilter, DelegationPhase};

        let dir = std::env::temp_dir().join(format!(
            "gpui_workbench_m4_03_dual_{}_{}",
            std::process::id(),
            WORKER_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("workbench.sqlite");

        // Pre-seed a finished reference thread in SQLite for `thread_read` verification.
        let seeded_ref_thread_id = {
            let mut db = WorkbenchDb::open(&db_path).expect("open db");
            let now = unix_epoch_ms();
            let ws = db
                .open_or_create_project(r"D:\m4-03-dual", now)
                .expect("project");
            let ref_thread = db
                .create_thread(
                    &ws.id,
                    "参考历史会话",
                    HarnessKind::Codex,
                    None,
                    None,
                    None,
                    now,
                )
                .expect("create ref thread");
            db.append_transcript_item(
                &ref_thread.id,
                &TranscriptItem::user("u-ref-1", "请总结当前构建状态", "刚刚"),
                now,
            )
            .expect("append user");
            db.append_transcript_item(
                &ref_thread.id,
                &TranscriptItem::assistant(
                    "a-ref-final",
                    "构建全绿，137 项单测通过。",
                    "刚刚",
                    false,
                ),
                now + 1,
            )
            .expect("append final assistant");
            db.append_transcript_item(
                &ref_thread.id,
                &TranscriptItem::assistant(
                    "a-ref-streaming",
                    "未提交的流式半截文本不应被 result 视图返回",
                    "刚刚",
                    true,
                ),
                now + 2,
            )
            .expect("append streaming assistant");
            ref_thread.id
        };

        let dynamic_tools_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let replies_by_id = Arc::new(Mutex::new(HashMap::<String, serde_json::Value>::new()));
        let (all_replied_tx, all_replied_rx) = flume::bounded::<()>(1);
        let (both_turns_tx, both_turns_rx) = flume::bounded::<()>(1);
        let (trigger_calls_tx, trigger_calls_rx) = flume::bounded::<(String, String)>(1);

        let tools_srv = Arc::clone(&dynamic_tools_seen);
        let replies_srv = Arc::clone(&replies_by_id);
        let ref_tid_srv = seeded_ref_thread_id.clone();

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let tools = Arc::clone(&tools_srv);
            let replies = Arc::clone(&replies_srv);
            let all_tx = all_replied_tx.clone();
            let both_tx = both_turns_tx.clone();
            let trigger_rx = trigger_calls_rx.clone();
            let ref_tid = ref_tid_srv.clone();

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut thread_seq = 0usize;
                let mut turns_started = 0usize;
                let mut a_delegation_id: Option<String> = None;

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
                    match msg.get("method").and_then(|v| v.as_str()) {
                        Some("initialize") => {
                            assert_eq!(
                                msg["params"]["capabilities"]["experimentalApi"],
                                serde_json::json!(true),
                                "initialize must enable experimentalApi=true"
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": {
                                        "userAgent": "mock-codex/0.167.0",
                                        "codexHome": "C:\\mock",
                                        "platformFamily": "windows",
                                        "platformOs": "windows"
                                    }
                                }),
                            );
                        }
                        Some("initialized") => {}
                        Some("thread/start") => {
                            thread_seq += 1;
                            if let Some(arr) = msg["params"]["dynamicTools"].as_array() {
                                let mut guard = tools.lock().unwrap();
                                if guard.is_empty() {
                                    for item in arr {
                                        if let Some(name) = item["name"].as_str() {
                                            guard.push(name.to_string());
                                        }
                                    }
                                }
                            }
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": {
                                        "thread": { "id": format!("native-dual-{thread_seq}") },
                                        "model": "gpt-6"
                                    }
                                }),
                            );
                        }
                        Some("turn/start") => {
                            turns_started += 1;
                            let ntid = msg["params"]["threadId"].as_str().unwrap().to_string();
                            let turn_id = if ntid == "native-dual-1" {
                                "turn-dual-a"
                            } else {
                                "turn-dual-b"
                            };
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": {
                                        "turn": { "id": turn_id, "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": ntid,
                                        "turn": { "id": turn_id, "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            if turns_started == 2 {
                                let _ = both_tx.try_send(());
                                if let Ok((tid_a, tid_b)) =
                                    trigger_rx.recv_timeout(Duration::from_secs(5))
                                {
                                    // Fire concurrent item/tool/call requests across BOTH threads.
                                    // Thread A attempts to spoof Thread B's caller identity in `arguments`.
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "id": "dual-call-a-start",
                                            "method": "item/tool/call",
                                            "params": {
                                                "threadId": "native-dual-1",
                                                "turnId": "turn-dual-a",
                                                "callId": "call-a-1",
                                                "tool": "delegate_start",
                                                "arguments": {
                                                    "request_id": "shared-req-01",
                                                    "prompt": "thread A task",
                                                    "harness": "codex",
                                                    "caller_thread_id": tid_b,
                                                    "caller_principal": format!("codex:{tid_b}"),
                                                    "parent_thread_id": tid_b
                                                }
                                            }
                                        }),
                                    );
                                    // Thread B uses the EXACT SAME `request_id` with a different payload:
                                    // must isolate cleanly under Thread B's caller_principal (zero collision!).
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "id": "dual-call-b-start",
                                            "method": "item/tool/call",
                                            "params": {
                                                "threadId": "native-dual-2",
                                                "turnId": "turn-dual-b",
                                                "callId": "call-b-1",
                                                "tool": "delegate_start",
                                                "arguments": {
                                                    "request_id": "shared-req-01",
                                                    "prompt": "thread B completely different task",
                                                    "harness": "pi",
                                                    "caller_thread_id": tid_a
                                                }
                                            }
                                        }),
                                    );
                                    // Thread B reads the seeded reference thread's finalized result.
                                    send(
                                        &mut w,
                                        serde_json::json!({
                                            "id": "dual-call-b-read",
                                            "method": "item/tool/call",
                                            "params": {
                                                "threadId": "native-dual-2",
                                                "turnId": "turn-dual-b",
                                                "callId": "call-b-2",
                                                "tool": "thread_read",
                                                "arguments": {
                                                    "thread_id": ref_tid,
                                                    "view": "result"
                                                }
                                            }
                                        }),
                                    );
                                }
                            }
                        }
                        None if msg.get("id").is_some() => {
                            let key = msg["id"].as_str().unwrap_or("").to_string();
                            if key == "dual-call-a-start"
                                && let Some(txt) =
                                    msg["result"]["contentItems"][0]["text"].as_str()
                                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(txt)
                                && let Some(del_id) = parsed["delegation"]["id"].as_str()
                            {
                                a_delegation_id = Some(del_id.to_string());
                                // Thread B tries to snoop Thread A's delegation_id -> must get 403!
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": "dual-call-b-snoop",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-dual-2",
                                            "turnId": "turn-dual-b",
                                            "callId": "call-b-3",
                                            "tool": "delegate_status",
                                            "arguments": { "delegation_id": del_id }
                                        }
                                    }),
                                );
                            }
                            let mut map = replies.lock().unwrap();
                            map.insert(key, msg);
                            if map.len() >= 4 && a_delegation_id.is_some() {
                                let _ = all_tx.try_send(());
                            }
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\m4-03-dual".into(),
            })
            .unwrap();
        let ws_id = loop {
            if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
            {
                break project.id;
            }
        };

        // Start Thread A and Thread B concurrently on the single shared Codex process.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "run thread A".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let tid_a = loop {
            if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&handle, &mut guard).event
            {
                break thread.id;
            }
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: None,
                content: "run thread B".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let tid_b = loop {
            if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&handle, &mut guard).event
            {
                break thread.id;
            }
        };
        assert_ne!(tid_a, tid_b);

        both_turns_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("both concurrent turns started");
        // Wait until both threads record their actual `native_session_id` mapping and reach Running.
        let mut running_seen = HashSet::new();
        let mut native_to_local = HashMap::<String, String>::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while (running_seen.len() < 2 || native_to_local.len() < 2) && Instant::now() < deadline {
            if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
                assert!(guard.accept_seq(ev.seq));
                match ev.event {
                    CoreEvent::NativeSessionUpdated {
                        thread_id,
                        native_session_id: Some(native_id),
                    } => {
                        native_to_local.insert(native_id, thread_id);
                    }
                    CoreEvent::ThreadStateUpdated {
                        thread_id,
                        state: ThreadRunState::Running { .. },
                        ..
                    } => {
                        running_seen.insert(thread_id);
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(running_seen.len(), 2, "both threads must reach Running");
        let owner_of_native_1 = native_to_local
            .get("native-dual-1")
            .cloned()
            .expect("native-dual-1 mapped");
        let owner_of_native_2 = native_to_local
            .get("native-dual-2")
            .cloned()
            .expect("native-dual-2 mapped");
        assert_ne!(owner_of_native_1, owner_of_native_2);

        trigger_calls_tx
            .send((owner_of_native_1.clone(), owner_of_native_2.clone()))
            .expect("trigger concurrent tool calls");
        all_replied_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("all 4 dynamic tool calls must complete without deadlock");

        assert_eq!(
            *dynamic_tools_seen.lock().unwrap(),
            vec![
                "delegate_start",
                "delegate_status",
                "thread_read",
                "thread_watch",
                "thread_watches"
            ]
        );

        let replies = replies_by_id.lock().unwrap();
        let parse_body = |id: &str| -> (bool, serde_json::Value) {
            let reply = replies.get(id).expect("missing reply");
            let success = reply["result"]["success"].as_bool().unwrap();
            let text = reply["result"]["contentItems"][0]["text"].as_str().unwrap();
            (success, serde_json::from_str(text).unwrap())
        };

        // 1. native-dual-1's spoofed caller_thread_id=owner_of_native_2 MUST be ignored; bound strictly to owner_of_native_1!
        let (ok_a, body_a) = parse_body("dual-call-a-start");
        assert!(ok_a, "thread A delegate_start must succeed: {body_a}");
        assert_eq!(
            body_a["caller_thread_id"],
            serde_json::json!(owner_of_native_1)
        );
        assert_eq!(
            body_a["caller_principal"],
            serde_json::json!(format!("codex:{owner_of_native_1}"))
        );
        assert_eq!(
            body_a["delegation"]["parent_thread_id"],
            serde_json::json!(owner_of_native_1)
        );
        assert_eq!(
            body_a["delegation"]["caller_principal"],
            serde_json::json!(format!("codex:{owner_of_native_1}"))
        );

        // 2. native-dual-2's identical request_id isolates cleanly under owner_of_native_2 with zero cross-talk!
        let (ok_b, body_b) = parse_body("dual-call-b-start");
        assert!(ok_b, "thread B delegate_start must succeed: {body_b}");
        assert_eq!(
            body_b["caller_thread_id"],
            serde_json::json!(owner_of_native_2)
        );
        assert_eq!(
            body_b["delegation"]["caller_principal"],
            serde_json::json!(format!("codex:{owner_of_native_2}"))
        );
        assert_ne!(body_a["delegation"]["id"], body_b["delegation"]["id"]);

        // 3. Thread B's `thread_read` returns the finalized assistant result, excluding streaming draft.
        let (ok_read, body_read) = parse_body("dual-call-b-read");
        assert!(ok_read, "thread_read must succeed: {body_read}");
        assert_eq!(body_read["thread_id"], serde_json::json!(seeded_ref_thread_id));
        assert_eq!(
            body_read["result"]["content"],
            serde_json::json!("构建全绿，137 项单测通过。")
        );

        // 4. Thread B snooping Thread A's delegation_id is rejected with 403.
        let (ok_snoop, body_snoop) = parse_body("dual-call-b-snoop");
        assert!(!ok_snoop, "cross-thread delegation snoop must fail");
        assert_eq!(body_snoop["status_code"], serde_json::json!(403));

        // Verify persisted SQLite state via dedicated oneshot ControlClient:
        // Thread A's Codex delegation auto-dispatched a child thread (Dispatching/Accepted),
        // while Thread B's Pi delegation (pi_factory disabled here) remains Registered.
        let listed = handle
            .control()
            .list_delegations(DelegationListFilter::default())
            .expect("list delegations");
        assert_eq!(listed.len(), 2);
        let del_a = listed
            .iter()
            .find(|d| d.harness == HarnessKind::Codex)
            .expect("codex delegation");
        assert!(
            matches!(
                del_a.phase,
                DelegationPhase::Dispatching | DelegationPhase::Accepted
            ),
            "codex delegation should auto-dispatch child thread, got {:?}",
            del_a.phase
        );
        assert!(
            del_a.child_thread_id.is_some(),
            "codex delegation must bind spawned child_thread_id"
        );
        let del_b = listed
            .iter()
            .find(|d| d.harness == HarnessKind::Pi)
            .expect("pi delegation");
        assert_eq!(del_b.phase, DelegationPhase::Registered);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m4_03_stale_generation_cancelled_turn_and_r018_resend_race_guards() {
        use std::io::{BufRead, BufReader, Read, Write};

        use crate::delegation::DelegationListFilter;

        let (turn1_inflight_tx, turn1_inflight_rx) = flume::bounded::<()>(1);
        let (turn2_inflight_tx, turn2_inflight_rx) = flume::bounded::<()>(1);
        let (release_race_tx, release_race_rx) = flume::bounded::<()>(1);
        let (tool_replies_done_tx, tool_replies_done_rx) = flume::bounded::<()>(1);
        let replies_by_id = Arc::new(Mutex::new(HashMap::<String, serde_json::Value>::new()));
        let replies_srv = Arc::clone(&replies_by_id);

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let t1_tx = turn1_inflight_tx.clone();
            let t2_tx = turn2_inflight_tx.clone();
            let rel_rx = release_race_rx.clone();
            let done_tx = tool_replies_done_tx.clone();
            let replies = Arc::clone(&replies_srv);

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut turn_count = 0usize;
                let mut turn1_rpc_id: Option<serde_json::Value> = None;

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
                    match msg.get("method").and_then(|v| v.as_str()) {
                        Some("initialize") => send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "userAgent": "mock-codex/0.167.0",
                                    "codexHome": "C:\\mock",
                                    "platformFamily": "windows",
                                    "platformOs": "windows"
                                }
                            }),
                        ),
                        Some("initialized") => {}
                        Some("thread/start") => send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "thread": { "id": "native-race-1" },
                                    "model": "gpt-6"
                                }
                            }),
                        ),
                        Some("turn/start") => {
                            turn_count += 1;
                            if turn_count == 1 {
                                // Hold turn 1 RPC reply so StopTurn + immediate resend happens mid-flight!
                                turn1_rpc_id = Some(msg["id"].clone());
                                let _ = t1_tx.try_send(());
                            } else {
                                let turn2_rpc_id = msg["id"].clone();
                                let _ = t2_tx.try_send(());
                                let _ = rel_rx.recv_timeout(Duration::from_secs(5));

                                // R-018 narrow race: emit late `turn/started` AND late `item/tool/call`
                                // for the cancelled old turn BEFORE releasing turn 1 & turn 2 RPC replies!
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": {
                                            "threadId": "native-race-1",
                                            "turn": { "id": "turn-cancelled-1", "status": "inProgress", "items": [] }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": "stale-tool-before-confirm",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-race-1",
                                            "turnId": "turn-cancelled-1",
                                            "callId": "call-old-1",
                                            "tool": "delegate_start",
                                            "arguments": { "request_id": "should-never-exist-1", "prompt": "stale" }
                                        }
                                    }),
                                );

                                // Now reply to old turn 1 (cancelled) and new turn 2 (live).
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": turn1_rpc_id.take().unwrap(),
                                        "result": {
                                            "turn": { "id": "turn-cancelled-1", "status": "inProgress", "items": [] }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": turn2_rpc_id,
                                        "result": {
                                            "turn": { "id": "turn-live-2", "status": "inProgress", "items": [] }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": {
                                            "threadId": "native-race-1",
                                            "turn": { "id": "turn-live-2", "status": "inProgress", "items": [] }
                                        }
                                    }),
                                );
                                // Also emit late `turn/completed` for cancelled turn 1 -> must NOT kill turn-live-2!
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "native-race-1",
                                            "turn": { "id": "turn-cancelled-1", "status": "interrupted", "items": [], "durationMs": 5 }
                                        }
                                    }),
                                );
                                // Emit a second late tool call from cancelled turn 1 AND a legitimate tool call from live turn 2.
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": "stale-tool-after-confirm",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-race-1",
                                            "turnId": "turn-cancelled-1",
                                            "callId": "call-old-2",
                                            "tool": "delegate_start",
                                            "arguments": { "request_id": "should-never-exist-2", "prompt": "stale 2" }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": "live-tool-turn-2",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-race-1",
                                            "turnId": "turn-live-2",
                                            "callId": "call-live-2",
                                            "tool": "delegate_start",
                                            "arguments": { "request_id": "valid-turn-2", "prompt": "live task", "harness": "pi" }
                                        }
                                    }),
                                );
                            }
                        }
                        Some("turn/interrupt") => {
                            send(&mut w, serde_json::json!({ "id": msg["id"], "result": {} }));
                        }
                        None if msg.get("id").is_some() => {
                            let key = msg["id"].as_str().unwrap_or("").to_string();
                            let mut map = replies.lock().unwrap();
                            map.insert(key, msg);
                            if map.len() >= 3 {
                                let _ = done_tx.try_send(());
                            }
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_in_memory_with_factories(
            CoreRuntimeConfig::default(),
            Some(factory),
            None,
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\m4-03-race".into(),
            })
            .unwrap();
        let ws_id = loop {
            if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
            {
                break project.id;
            }
        };

        // 1. Submit Turn 1 and wait until `turn/start` is in flight (unconfirmed).
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "turn 1 to be stopped mid-flight".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let thread_id = loop {
            if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&handle, &mut guard).event
            {
                break thread.id;
            }
        };
        turn1_inflight_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn 1 in flight");

        // 2. StopTurn while turn 1 is still unconfirmed, then immediately resend Turn 2!
        handle
            .try_send(UiCommand::StopTurn {
                thread_id: thread_id.clone(),
            })
            .unwrap();
        loop {
            if matches!(wait_event(&handle, &mut guard).event, CoreEvent::TurnStopped { .. }) {
                break;
            }
        }
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id),
                content: "turn 2 immediate resend".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        turn2_inflight_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn 2 in flight");

        // 3. Release the R-018 race sequence and verify all 3 tool call outcomes.
        release_race_tx.send(()).unwrap();
        tool_replies_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("all 3 tool calls answered");

        let replies = replies_by_id.lock().unwrap();
        let stale1 = &replies["stale-tool-before-confirm"];
        let stale2 = &replies["stale-tool-after-confirm"];
        let live2 = &replies["live-tool-turn-2"];

        assert_eq!(stale1["result"]["success"], serde_json::json!(false));
        assert!(
            stale1["result"]["contentItems"][0]["text"]
                .as_str()
                .unwrap()
                .contains("stale_turn_binding"),
            "late pre-confirm tool call from cancelled turn must be rejected"
        );
        assert_eq!(stale2["result"]["success"], serde_json::json!(false));
        assert!(
            stale2["result"]["contentItems"][0]["text"]
                .as_str()
                .unwrap()
                .contains("stale_turn_binding"),
            "late post-confirm tool call from cancelled turn must be rejected"
        );
        assert_eq!(
            live2["result"]["success"],
            serde_json::json!(true),
            "legitimate tool call on turn-live-2 must succeed"
        );

        // SQLite must contain ONLY the legitimate `valid-turn-2` delegation (zero stale side effects).
        let delegations = handle
            .control()
            .list_delegations(DelegationListFilter::default())
            .expect("list delegations");
        assert_eq!(delegations.len(), 1);
        assert_eq!(delegations[0].request_id, "valid-turn-2");

        handle.shutdown();

        // Direct unit check for stale `connection_generation` rejection in `CoreWorker::handle_codex_dynamic_tool_call`.
        let (c2s_r, c2s_w) = std::io::pipe().unwrap();
        let (_s2c_r, s2c_w) = std::io::pipe().unwrap();
        let client_live = CodexClient::from_io(_s2c_r, c2s_w, None);
        let live_gen = client_live.connection_generation();
        let stale_gen = live_gen.saturating_sub(1);
        assert_ne!(stale_gen, live_gen);

        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let now = unix_epoch_ms();
        let ws = db.open_or_create_project(r"D:\stale-gen", now).unwrap();
        let thr = db
            .create_thread(&ws.id, "gen-test", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        db.update_thread_native_session(&thr.id, Some("native-gen-1"), now)
            .unwrap();

        let (async_tx, async_rx) = flume::bounded(8);
        let mut worker = CoreWorker {
            db,
            seq_gen: SeqGenerator::new(),
            subscriptions: EventSubscriptionRegistry::new(),
            shared: Arc::new(SharedChannelState::default()),
            async_result_tx: async_tx,
            async_result_rx: async_rx,
            pending_turn_launches: PendingTurnLaunchGuard::new(),
            codex_dispatch_workers: Vec::new(),
            codex_factory: None,
            codex_client: Some(client_live),
            pi_factory: None,
            agy_factory: None,
            agy_native_reader: Arc::new(FsAgyNativeStateReader::new(None)),
            agy_idle_reclaim_timeout: None,
            agy_wake_poll_interval: DEFAULT_AGY_WAKE_POLL_INTERVAL,
            agy_wake_expect_timeout: DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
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
            pi_idle_reclaim_timeout: None,
            pi_clients: HashMap::new(),
            pi_catalog: Vec::new(),
            active_pi_turns: HashMap::new(),
            next_pi_turn_token: 1,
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
            native_to_local_thread: HashMap::from([("native-gen-1".into(), thr.id.clone())]),
            attached_native_threads: HashSet::new(),
            active_turns: HashMap::from([(
                thr.id.clone(),
                ActiveCodexTurn {
                    connection_generation: live_gen,
                    launch_id: 1,
                    native_thread_id: "native-gen-1".into(),
                    turn_id: "turn-1".into(),
                    prompt_text: "hi".into(),
                    model_id: None,
                    thinking_level: None,
                    started_at: Instant::now(),
                    last_elapsed_secs: 0,
                    last_action_summary: String::new(),
                    turn_metrics: TurnMetrics::empty(),
                    in_flight_text: HashMap::new(),
                    in_flight_reasoning: HashMap::new(),
                    in_flight_tool_output: HashMap::new(),
                    pending_file_previews: HashMap::new(),
                    confirmed_file_changes: Vec::new(),
                },
            )]),
            cancelled_codex_turns: HashMap::new(),
            codex_cancelled_unconfirmed_launches: HashMap::new(),
            pending_server_requests: HashMap::new(),
            pending_disconnect_checks: HashMap::new(),
            pending_disconnect_retries: HashMap::new(),
            last_completed_turn_ids: HashMap::new(),
            memory_sampler: ProcessTreeSampler::new(),
            last_memory_sample_at: Instant::now(),
            notice_seq: 0,
            control_pipe_name: None,
            session_credentials: SessionCredentialRegistry::new(),
            active_delegations_by_child: HashMap::new(),
            in_flight_watch_wakes: HashMap::new(),
        };

        worker.handle_codex_event(CodexEvent::DynamicToolCallRequested(Box::new(
            CodexDynamicToolCallRequest {
                connection_generation: stale_gen,
                request_id: serde_json::json!("old-gen-call"),
                request_key: "s:old-gen-call".into(),
                thread_id: "native-gen-1".into(),
                turn_id: "turn-1".into(),
                call_id: "call-old-gen".into(),
                namespace: None,
                tool: "delegate_start".into(),
                arguments: serde_json::json!({
                    "request_id": "stale-gen-should-drop",
                    "prompt": "must not persist"
                }),
            },
        )));

        let persisted = list_delegations(&worker.db, &DelegationListFilter::default()).unwrap();
        assert!(
            persisted.is_empty(),
            "stale connection_generation tool call must be dropped with zero DB side effects"
        );

        drop(s2c_w);
        worker.shutdown_codex();
        let mut written = String::new();
        let mut br = BufReader::new(c2s_r);
        let _ = br.read_to_string(&mut written);
        assert!(
            written.is_empty(),
            "stale connection_generation callback must not write anything to live connection pipe: {written}"
        );
    }

    #[test]
    fn m4_03_codex_cold_resume_preserves_dynamic_tools_without_resending_specs() {
        use std::io::{BufRead, BufReader, Write};

        let spawn_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resume_had_dynamic_tools = Arc::new(Mutex::new(false));
        let post_resume_reply = Arc::new(Mutex::new(None::<serde_json::Value>));
        let (done_tx, done_rx) = flume::bounded::<()>(1);

        let spawn_f = Arc::clone(&spawn_count);
        let resume_tools_f = Arc::clone(&resume_had_dynamic_tools);
        let reply_f = Arc::clone(&post_resume_reply);

        let factory: CodexClientFactory = Arc::new(move || {
            let instance = spawn_f.fetch_add(1, Ordering::SeqCst) + 1;
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let resume_tools = Arc::clone(&resume_tools_f);
            let reply_slot = Arc::clone(&reply_f);
            let done = done_tx.clone();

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
                    match msg.get("method").and_then(|v| v.as_str()) {
                        Some("initialize") => send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "userAgent": "mock-codex/0.167.0",
                                    "codexHome": "C:\\mock",
                                    "platformFamily": "windows",
                                    "platformOs": "windows"
                                }
                            }),
                        ),
                        Some("initialized") => {}
                        Some("thread/start") => {
                            assert_eq!(instance, 1, "only instance 1 should call thread/start");
                            assert!(
                                msg["params"]["dynamicTools"]
                                    .as_array()
                                    .is_some_and(|a| a.len() == default_workbench_dynamic_tools().len()),
                                "initial thread/start must register default dynamicTools"
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": { "thread": { "id": "native-cold-1" }, "model": "gpt-6" }
                                }),
                            );
                        }
                        Some("thread/resume") => {
                            assert_eq!(instance, 2, "instance 2 must cold-resume existing native session");
                            *resume_tools.lock().unwrap() =
                                msg["params"].get("dynamicTools").is_some();
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": { "thread": { "id": "native-cold-1" }, "model": "gpt-6" }
                                }),
                            );
                        }
                        Some("turn/start") => {
                            let turn_id = format!("turn-inst-{instance}");
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": msg["id"],
                                    "result": { "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": "native-cold-1",
                                        "turn": { "id": turn_id, "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            if instance == 1 {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": "call-inst-1",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-cold-1",
                                            "turnId": "turn-inst-1",
                                            "callId": "c-inst-1",
                                            "tool": "delegate_start",
                                            "arguments": {
                                                "request_id": "cold-survive-01",
                                                "prompt": "persisted before restart",
                                                "harness": "pi"
                                            }
                                        }
                                    }),
                                );
                            } else {
                                // After cold resume, model invokes `delegate_status` to read back the delegation!
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": "call-inst-2",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-cold-1",
                                            "turnId": "turn-inst-2",
                                            "callId": "c-inst-2",
                                            "tool": "delegate_status",
                                            "arguments": { "request_id": "cold-survive-01" }
                                        }
                                    }),
                                );
                            }
                        }
                        None if msg.get("id") == Some(&serde_json::json!("call-inst-1")) => {
                            assert_eq!(msg["result"]["success"], serde_json::json!(true));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "native-cold-1",
                                        "turn": { "id": "turn-inst-1", "status": "completed", "items": [], "durationMs": 20 }
                                    }
                                }),
                            );
                        }
                        None if msg.get("id") == Some(&serde_json::json!("call-inst-2")) => {
                            *reply_slot.lock().unwrap() = Some(msg);
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "native-cold-1",
                                        "turn": { "id": "turn-inst-2", "status": "completed", "items": [], "durationMs": 20 }
                                    }
                                }),
                            );
                            let _ = done.try_send(());
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        });

        let handle = CoreRuntime::spawn_in_memory_with_factories(
            CoreRuntimeConfig::default(),
            Some(factory),
            None,
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\m4-03-cold".into(),
            })
            .unwrap();
        let ws_id = loop {
            if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
            {
                break project.id;
            }
        };

        // Turn 1 on Codex process generation 1: registers tools and runs `delegate_start`.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "turn 1".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut local_tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                _ => {}
            }
        }

        // Reclaim idle Codex process (simulates full process restart).
        handle
            .try_send(UiCommand::ReclaimIdleProcess {
                harness: HarnessKind::Codex,
            })
            .unwrap();
        loop {
            if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
                && report.phase == ReclaimPhase::Reclaimed
            {
                break;
            }
        }

        // Turn 2 on Codex process generation 2: cold-resumes without re-sending dynamicTools,
        // and still handles `item/tool/call` (`delegate_status`) cleanly.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(local_tid),
                content: "turn 2 after cold resume".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("post-resume dynamic tool call must complete");

        assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
        assert!(
            !*resume_had_dynamic_tools.lock().unwrap(),
            "thread/resume must not re-send dynamicTools"
        );
        let reply = post_resume_reply
            .lock()
            .unwrap()
            .clone()
            .expect("post-resume reply captured");
        assert_eq!(reply["result"]["success"], serde_json::json!(true));
        let body: serde_json::Value =
            serde_json::from_str(reply["result"]["contentItems"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            body["delegation"]["request_id"],
            serde_json::json!("cold-survive-01")
        );

        handle.shutdown();
    }

    #[test]
    fn m4_06_core_runtime_versioned_drafts_and_non_user_submit_origins_end_to_end() {
        let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\m4-06-runtime".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id.clone(),
                title: "主会话".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                native_session_id: None,
            })
            .unwrap();
        let parent_tid = match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadCreated { thread, .. } => thread.id,
            other => panic!("expected ThreadCreated, got {other:?}"),
        };

        let ref_chip = ThreadReference::local(&parent_tid, "主会话", HarnessKind::Codex);

        // Save v2 draft with reference chip, then verify stale v1 SaveDraft is rejected (`applied: false`).
        let v2_payload = DraftPayload {
            draft_key: parent_tid.clone(),
            text: "用户草稿 v2".into(),
            references: vec![ref_chip.clone()],
            version: 2,
        };
        handle
            .try_send(UiCommand::SaveDraft {
                payload: v2_payload.clone(),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::DraftSaved {
                draft_key,
                version,
                applied,
                ..
            } => {
                assert_eq!(draft_key, parent_tid);
                assert_eq!(version, 2);
                assert!(applied);
            }
            other => panic!("expected DraftSaved v2, got {other:?}"),
        }

        handle
            .try_send(UiCommand::SaveDraft {
                payload: DraftPayload {
                    draft_key: parent_tid.clone(),
                    text: "旧草稿 v1".into(),
                    references: Vec::new(),
                    version: 1,
                },
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::DraftSaved {
                version, applied, ..
            } => {
                assert_eq!(version, 1);
                assert!(!applied, "stale SaveDraft must not overwrite newer draft");
            }
            other => panic!("expected DraftSaved v1 rejection, got {other:?}"),
        }

        // Background Delegation creates child thread -> carries SubmitOrigin::Delegation,
        // records parent_thread_id, and leaves parent_tid's v2 draft untouched.
        let bg_origin = SubmitOrigin::Delegation {
            request_id: "req-rt-child-1".into(),
            parent_thread_id: parent_tid.clone(),
        };
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "委派子会话执行检查".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: bg_origin.clone(),
                references: Vec::new(),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread,
                created_new_thread,
                origin,
                ..
            } => {
                assert!(created_new_thread);
                assert_eq!(origin, bg_origin);
                assert_eq!(thread.parent_thread_id.as_deref(), Some(parent_tid.as_str()));
                assert_eq!(
                    thread.delegation_request_id.as_deref(),
                    Some("req-rt-child-1")
                );
            }
            other => panic!("expected background PromptSubmitted, got {other:?}"),
        }

        // Select parent thread and verify its versioned DraftPayload (text + chips + version=2) survived intact.
        handle
            .try_send(UiCommand::SelectThread {
                thread_id: parent_tid.clone(),
                tail_limit: 20,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadSelected { draft, .. } => {
                assert_eq!(draft, Some(v2_payload));
            }
            other => panic!("expected ThreadSelected, got {other:?}"),
        }

        // WatchWake submission to parent thread also preserves draft.
        let watch_origin = SubmitOrigin::WatchWake {
            watch_ids: vec!["w-1".into()],
        };
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(parent_tid.clone()),
                content: "子任务已完成汇报".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: watch_origin.clone(),
                references: Vec::new(),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { origin, .. } => assert_eq!(origin, watch_origin),
            other => panic!("expected WatchWake PromptSubmitted, got {other:?}"),
        }

        handle
            .try_send(UiCommand::SelectThread {
                thread_id: parent_tid,
                tail_limit: 20,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadSelected { draft, .. } => {
                assert_eq!(draft.as_ref().map(|d| d.text.as_str()), Some("用户草稿 v2"));
                assert_eq!(draft.as_ref().map(|d| d.references.len()), Some(1));
                assert_eq!(draft.as_ref().map(|d| d.version), Some(2));
            }
            other => panic!("expected ThreadSelected after WatchWake, got {other:?}"),
        }

        handle.shutdown();
    }
}
