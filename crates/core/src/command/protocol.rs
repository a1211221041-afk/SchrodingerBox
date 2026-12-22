//! Typed command/event protocol, launch factories, runtime config, and sequence guard
//! for [`super::CoreRuntime`].

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{DEFAULT_COMMAND_CHANNEL_CAPACITY, DEFAULT_EVENT_CHANNEL_CAPACITY};
use crate::delegation::DelegationRecord;
use crate::harness::HarnessError;
use crate::harness::agy::{AgyClient, AgyLaunchConfig};
use crate::harness::agy_background::{
    DEFAULT_AGY_WAKE_EXPECT_TIMEOUT, DEFAULT_AGY_WAKE_POLL_INTERVAL,
};
use crate::harness::codex::{CodexClient, CodexLaunchConfig};
use crate::harness::pi::{PiClient, PiLaunchConfig};
use crate::lifecycle::{
    DEFAULT_AGY_IDLE_RECLAIM_TIMEOUT, DEFAULT_PI_IDLE_RECLAIM_TIMEOUT, ProcessReclaimReport,
};
use crate::watch::{DEFAULT_CHILD_STALL_CHECK_TIMEOUT, DEFAULT_STALL_OBSERVATION_WINDOW};
pub use crate::watch::{
    WatchdogAlertEntry, WatchdogConfig, WatchdogEntryPhase, WatchdogJudgeConfig,
};
use crate::model::{
    AgyBackgroundStatus, AgyModeOption, AgyPlanSnapshot, AgyQuotaSnapshot, AgySlashCommand,
    ArchivedThreadRecord, BiliActionFeedback, BiliConfig, BiliRuntimeSnapshot, BiliSessionOffload,
    CodexRateLimitsSnapshot, DraftAnnotation, DraftPayload, HarnessDefaultConfig, HarnessKind,
    InitialStoreSnapshot, InteractionResolution, LocalSessionImportItem, LocalSessionImportOutcome,
    LocalSessionScanRoots, LocalSessionScanSummary, ModelOption, PayloadBlobKind, PayloadBlobMeta,
    PayloadSlice, PayloadSliceRange, PeerTransportKind, PendingInteractionRef,
    PinnedMessageCandidate, QuestionPromptAnswer, SequencedTranscriptItem, SessionUsageSnapshot,
    SlashPromptTemplate, StopTurnOutcome, SubmitOrigin, ThinkingLevel, ThreadForkInfo,
    ThreadPromptAnchor, ThreadReference, ThreadReferenceExcerpt, ThreadRunState, ThreadSearchPage,
    ThreadSummary, ThreadWorktreeInfo, TranscriptItem, TranscriptPage, TurnMetrics,
    UnifiedDiffFile, WorkspaceProject, WorktreePolicy,
};
use crate::peer::{
    HostIdentitySummary, IssuedPairingCode, PairedPeerRecord, PeerGrantDraft, PeerPermissionGrant,
    RelayTlsConfig, RemoteCapabilitiesResponse, RemoteChangeSummary, RemoteDirEntry,
    RemoteHostThreadsPage, RemoteInteractionAction, RemotePendingInteraction, RemoteResyncReason,
    RemoteThreadSummary, RemoteThreadViewUpdate, SharedWorkspaceRecord,
};
use crate::process::ProcessTreeTelemetry;

/// Factory used by [`CoreRuntime`] to lazily create a [`CodexClient`] on first demand.
pub type CodexClientFactory = Arc<dyn Fn() -> Result<CodexClient, HarnessError> + Send + Sync>;

/// Per-session launch parameters passed to [`PiClientFactory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiSessionLaunchRequest {
    pub local_thread_id: String,
    pub cwd: Option<PathBuf>,
    pub session_file: Option<PathBuf>,
    /// Native system instructions appended via Pi's `--append-system-prompt` flag (`WO-031`).
    pub append_system_prompt: Option<String>,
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
    /// Ensures the spawned `agy acp --stdio` process carries `--dangerously-skip-permissions`
    /// when starting or cold-resuming a session persisted in `dangerously-skip-permissions` mode (`WO-026`).
    pub require_skip_permissions: bool,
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
    /// None disables the watchdog. Durations preserve sub-second test overrides.
    pub child_stall_check_timeout: Option<Duration>,
    pub stall_observation_window: Duration,
    pub watchdog_judge: Option<WatchdogJudgeConfig>,
    pub auto_wake_parent: bool,
    /// Optional override for agy's native home directory containing `.gemini/antigravity-cli`
    /// (`conversation_summaries.db`, `brain/<sid>/.system_generated/logs/transcript.jsonl`).
    pub agy_native_home: Option<PathBuf>,
    /// Poll interval for agy detached background task logs and native wake transcript fingerprints.
    pub agy_wake_poll_interval: Duration,
    /// Maximum wait window holding an agy session alive between background settlement and autonomous wake.
    pub agy_wake_expect_timeout: Duration,
    /// Whether `CoreRuntime` starts the local pipe or Unix socket control server (`M4-04`).
    pub enable_control_pipe: bool,
    /// Optional directory storing the persisted Ed25519 host identity & self-signed X.509 cert (`M6-01`).
    /// When `None`, file-backed runtimes use `<db_parent>/peer_identity` and in-memory runtimes
    /// generate an ephemeral identity.
    pub peer_identity_dir: Option<PathBuf>,
    /// Optional peer mTLS RPC listen address started automatically on runtime boot (`M6-04`).
    /// Validated strictly through `tailnet::validate_peer_bind_addr`.
    pub peer_listen_addr: Option<SocketAddr>,
    /// Permits binding `peer_listen_addr` on loopback (`127.0.0.1`/`::1`) exclusively in tests.
    pub allow_loopback_peer_for_test: bool,
    /// Optional default cloud Relay WSS URL applied on startup (overrides DB `peer_relay_url` if set, `M7-03`).
    pub peer_relay_url: Option<String>,
    /// Outer TLS trust configuration for outbound WSS Relay connections (`M7-03`).
    pub peer_relay_tls: RelayTlsConfig,
    /// When `true`, skips all direct TCP endpoints and forces outbound peer RPCs over Relay (`M7-04`).
    pub peer_disable_direct_for_test: bool,
    /// Optional initial `billion-context` (`bili`) configuration applied at runtime boot (`WO-022`).
    pub bili_config: Option<BiliConfig>,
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
            child_stall_check_timeout: Some(DEFAULT_CHILD_STALL_CHECK_TIMEOUT),
            stall_observation_window: DEFAULT_STALL_OBSERVATION_WINDOW,
            watchdog_judge: None,
            auto_wake_parent: true,
            agy_native_home: None,
            agy_wake_poll_interval: DEFAULT_AGY_WAKE_POLL_INTERVAL,
            agy_wake_expect_timeout: DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
            enable_control_pipe: cfg!(any(windows, unix)),
            peer_identity_dir: None,
            peer_listen_addr: None,
            allow_loopback_peer_for_test: false,
            peer_relay_url: None,
            peer_relay_tls: RelayTlsConfig::SystemRoots,
            peer_disable_direct_for_test: false,
            bili_config: None,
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

    pub fn with_child_stall_check_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.child_stall_check_timeout = timeout;
        self
    }

    pub fn with_stall_observation_window(mut self, window: Duration) -> Self {
        self.stall_observation_window = window;
        self
    }

    pub fn with_watchdog_config(mut self, config: WatchdogConfig) -> Self {
        self.child_stall_check_timeout = config.timeout_secs.map(Duration::from_secs);
        self.stall_observation_window = Duration::from_secs(config.observation_secs);
        self.watchdog_judge = config.judge;
        self.auto_wake_parent = config.auto_wake_parent;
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

    pub fn with_peer_identity_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.peer_identity_dir = dir;
        self
    }

    pub fn with_peer_listen_addr(
        mut self,
        addr: Option<SocketAddr>,
        allow_loopback_for_test: bool,
    ) -> Self {
        self.peer_listen_addr = addr;
        self.allow_loopback_peer_for_test = allow_loopback_for_test;
        self
    }

    pub fn with_peer_relay_url(
        mut self,
        relay_url: Option<String>,
        relay_tls: RelayTlsConfig,
    ) -> Self {
        self.peer_relay_url = relay_url;
        self.peer_relay_tls = relay_tls;
        self
    }

    pub fn with_peer_disable_direct_for_test(mut self, disable: bool) -> Self {
        self.peer_disable_direct_for_test = disable;
        self
    }

    pub fn with_bili_config(mut self, config: BiliConfig) -> Self {
        self.bili_config = Some(config);
        self
    }
}

pub use UiCommand as CoreCommand;

/// Explicitly typed commands dispatched from GPUI to the Rust core runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    LoadInitialState {
        thread_page_size: usize,
    },
    /// Hydrates lightweight summaries for user-pinned local threads (and their active descendants)
    /// that may fall outside page 0 of sidebar pagination (`WO-018`).
    HydratePinnedThreads {
        thread_ids: Vec<String>,
    },
    OpenWorkspace {
        path: String,
    },
    /// Opens or creates the built-in「未分类」default workspace (`WO-113`).
    OpenUncategorizedWorkspace,
    /// Atomically migrates all threads (active & archived) under `project_id` to
    /// `ws-uncategorized` and removes the workspace row without deleting history (`WO-118`).
    RemoveWorkspaceMigrateToUncategorized {
        project_id: String,
    },
    /// Updates a local project's `worktree_policy` (`allow` / `prefer` / `forbid`) in SQLite (`V3-07`).
    SetProjectWorktreePolicy {
        project_id: String,
        policy: WorktreePolicy,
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
    /// Selects a local thread and loads a transcript window guaranteed to cover `target_seq`
    /// (used when jumping from a full-text search hit to an older message, `V3-16`).
    SelectThreadAtSeq {
        thread_id: String,
        target_seq: i64,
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
    /// Loads up to `limit` newer transcript items strictly following `after_seq` (`WO-115`).
    LoadNewerTranscriptPage {
        thread_id: String,
        after_seq: i64,
        limit: usize,
    },
    /// Loads all transcript items in `[target_seq, before_seq)` in one batch so clicking an
    /// unloaded prompt anchor prepends the complete history cleanly (`WO-028`).
    LoadTranscriptUntilSeq {
        thread_id: String,
        target_seq: i64,
        before_seq: i64,
    },
    /// Loads the lightweight full list of real user-prompt anchors for `thread_id` (`WO-028`).
    LoadThreadPromptAnchors {
        thread_id: String,
    },
    LoadPayloadChunk {
        thread_id: String,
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
    /// Submits a user prompt together with inline draft annotations (`V3-11`), packing escaped
    /// `[#1]`/`[#2]` blocks only into the Harness prompt while keeping SQLite `UserMessage.content`
    /// strictly clean (zero FTS5 / `thread read` pollution).
    SubmitAnnotatedPrompt {
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
    },
    /// Submits a user prompt with optional text, thread references, inline annotations, and
    /// local image attachments (`V3-14`, supports image-only submissions with empty text).
    SubmitMediaPrompt {
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<crate::model::ImageAttachment>,
    },
    SetWatchdogConfig {
        config: WatchdogConfig,
    },
    DismissWatchdogAlert {
        thread_id: String,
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
    /// Approves an interactive request for the remainder of the session (`acceptForSession` /
    /// MCP `_meta: { persist: "session" }`, `WO-088`, `C-03`).
    ResolveApprovalForSession {
        thread_id: String,
        interaction_id: String,
        note: Option<String>,
    },
    ResolveQuestion {
        thread_id: String,
        interaction_id: String,
        selected_options: Vec<String>,
        free_text: Option<String>,
    },
    ResolveMultiQuestion {
        thread_id: String,
        interaction_id: String,
        answers: Vec<QuestionPromptAnswer>,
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
    /// Sets the local Codex thread permission mode (`codex-ask` / `codex-auto` / `codex-full-access`);
    /// persists to SQLite and takes effect on the next `turn/start` without sending RPC (`WO-088`, `C-01`).
    SetThreadPermissionMode {
        thread_id: String,
        mode_id: String,
    },
    /// Stages the preferred permission mode for a brand-new Codex thread draft; consumed when
    /// the subsequent `SubmitPrompt*` creates the Codex thread (`WO-088`, `C-01`).
    StageNewCodexThreadPermission {
        mode_id: Option<String>,
    },
    /// Edits a previous user message in a local idle `agy` thread by cloning & truncating its
    /// native SQLite history (or starting a fresh session for Turn 1), truncating Workbench SQLite
    /// from that message onwards, and immediately rerunning with `new_content` (`WO-029`).
    EditAndRerunAgyMessage {
        thread_id: String,
        item_id: String,
        new_content: String,
    },
    /// Reads workspace-cached `agy` slash commands from SQLite `app_preferences` without ever
    /// spawning `agy.EXE` (`V3-10`).
    LoadWorkspaceAgyCommands {
        workspace_id: String,
    },
    /// Creates or updates a local `/` 3-field prompt template persisted in `app_preferences` (`V3-10`).
    UpsertSlashTemplate {
        template: SlashPromptTemplate,
    },
    /// Deletes a local `/` prompt template by name from `app_preferences` (`V3-10`).
    DeleteSlashTemplate {
        name: String,
    },
    /// Persists the default model & default thinking level for a single `harness` in SQLite
    /// `app_preferences` so `delegate start` and new threads can inherit it authoritatively (`WO-012`).
    SetHarnessDefaults {
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    },
    /// Replaces all per-harness default model & thinking level settings in SQLite `app_preferences` (`WO-012`).
    SyncAllHarnessDefaults {
        defaults: BTreeMap<HarnessKind, HarnessDefaultConfig>,
    },
    /// Read-only lookup of recent pinnable messages (`item_seq`) across current and historical
    /// local threads for the composer `@` completion popover (`V3-15`, zero schema changes).
    LoadMentionPinnedMessages {
        workspace_id: Option<String>,
        active_thread_id: Option<String>,
        limit: usize,
    },
    /// Extracts a strictly byte-bounded read-only excerpt from a referenced thread for manual
    /// insertion into the composer draft when the source is offline or tool-less (`M4-09`).
    ExtractThreadReferenceExcerpt {
        target_draft_key: String,
        reference: ThreadReference,
        max_bytes: usize,
    },
    /// Persists and toggles optional close-to-tray background host mode (`M5-04`).
    SetBackgroundHostMode {
        enabled: bool,
    },
    /// Reads the local host's Ed25519 `host_id` and DER X.509 `cert_sha256` summary (`M6-01`).
    GetLocalHostIdentity,
    /// Generates an out-of-band one-time pairing code (`wbpair1:...`) backed by a single-use nonce (`M6-01`).
    GeneratePairingCode {
        display_name: String,
        endpoints: Vec<String>,
        relay_url: Option<String>,
        ttl_ms: Option<i64>,
    },
    /// Generates a permissioned one-time `wbpair2:` pairing code persisted in `peer_invites` (`WO-119A-1`).
    GeneratePermissionedPairingCode {
        draft: PeerGrantDraft,
        ttl_ms: Option<i64>,
    },
    /// Cancels an active one-time permissioned pairing invite (`WO-119A-1`).
    CancelPeerInvite {
        invite_id: String,
    },
    /// Creates (`expected_version == 0`) or optimistically updates a peer's inbound permission grant (`WO-119A-1`).
    UpdatePeerGrant {
        peer_id: String,
        expected_version: i64,
        draft: PeerGrantDraft,
    },
    /// Revokes a peer's inbound permission grant immediately without removing outbound peer trust (`WO-119A-1`).
    RevokePeerGrant {
        peer_id: String,
    },
    /// Lists all persisted inbound peer permission grants (`WO-119A-1`).
    ListPeerGrants,
    /// Validates and consumes a remote peer's pairing code into SQLite `paired_peers` (`M6-01`).
    ConsumePairingCode {
        code: String,
    },
    /// Lists persisted paired remote hosts (`M6-01`).
    ListPairedPeers {
        include_revoked: bool,
    },
    /// Revokes or restores a paired remote host and refreshes the live mTLS trust store (`M6-01`/`M6-02`).
    SetPairedPeerRevoked {
        host_id: String,
        revoked: bool,
    },
    /// Permanently removes a paired remote host, revokes its live mTLS trust, and closes any active
    /// remote view bound to that host (`M6-06`, clears `R-025` #4).
    RemovePairedPeer {
        host_id: String,
    },
    /// Enables or disables a local project in the `shared_workspaces` whitelist (`M6-03`).
    SetSharedWorkspaceEnabled {
        project_id: String,
        shared_workspace_id: Option<String>,
        enabled: bool,
    },
    /// Lists persisted shared workspace whitelist entries (`M6-03`).
    ListSharedWorkspaces {
        only_enabled: bool,
    },
    /// Starts the local mTLS Peer RPC listener on `addr` (`M6-04`).
    StartPeerServer {
        addr: SocketAddr,
        allow_loopback_for_test: bool,
    },
    /// Stops the local mTLS Peer RPC listener (`M6-04`).
    StopPeerServer,
    /// Persists and applies the local host's default cloud Relay WSS URL (`M7-03`).
    SetPeerRelayUrl {
        relay_url: Option<String>,
    },
    /// On-demand paginated thread listing for an expanded remote host or search query (`M6-05`).
    LoadRemoteHostThreads {
        host_id: String,
        shared_workspace_id: Option<String>,
        search: Option<String>,
        cursor: Option<String>,
        limit: usize,
    },
    /// Opens a single remote thread view and subscribes to its live incremental event stream (`M6-05`).
    OpenRemoteThread {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        tail_limit: usize,
        stream_queue_capacity: Option<usize>,
    },
    /// Creates a new ordinary thread in a remote shared workspace and subscribes to it (`WO-119C-1`).
    CreateRemoteThread {
        host_id: String,
        shared_workspace_id: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        first_prompt: String,
        annotations: Vec<DraftAnnotation>,
    },
    /// Stops an actively running turn on a remote paired host without affecting local threads (`WO-119C-1`).
    StopRemoteThread {
        host_id: String,
        thread_id: String,
    },
    /// Queries caller-scoped harnesses, models, and capabilities from a remote paired host (`WO-119C-1`).
    LoadRemoteCapabilities {
        host_id: String,
        shared_workspace_id: Option<String>,
    },
    /// Updates model/thinking config on an existing remote thread without touching local defaults (`WO-119C-1`).
    UpdateRemoteThreadConfig {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    },
    /// Loads an older (`before_seq`) or newer (`after_seq`) transcript page for the active remote thread (`WO-119C-1`).
    LoadRemoteTranscriptPage {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        before_seq: Option<i64>,
        after_seq: Option<i64>,
        limit: usize,
    },
    /// Lists direct entries of a scoped directory inside an authorized remote shared workspace (`WO-119C-2`).
    LoadRemoteWorkspaceDir {
        host_id: String,
        shared_workspace_id: String,
        relative_path: Option<String>,
    },
    /// Reads a bounded read-only file preview inside an authorized remote shared workspace (`WO-119C-2`).
    ReadRemoteWorkspaceFile {
        host_id: String,
        shared_workspace_id: String,
        relative_path: String,
    },
    /// Loads confirmed file change summaries & diff previews for a remote thread (`WO-119C-2`).
    LoadRemoteThreadChanges {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
    },
    /// Closes the active remote thread view, unsubscribes on the peer, and evicts its cache (`M6-05`).
    CloseRemoteThread,
    /// Sends a follow-up user prompt (with optional cross-host thread references) to an open remote
    /// thread over mTLS `thread_send` (`M6-06`).
    SendRemoteThreadPrompt {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        content: String,
        references: Vec<ThreadReference>,
        draft_key: String,
        draft_version: u64,
    },
    /// Sends a follow-up user prompt with inline annotations to an open remote thread (`V3-11`).
    SendRemoteAnnotatedPrompt {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        content: String,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        draft_key: String,
        draft_version: u64,
    },
    /// Explicitly rejected cross-host media prompt variant (`V3-14`: never silently drops images).
    SendRemoteMediaPrompt {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        content: String,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<crate::model::ImageAttachment>,
        draft_key: String,
        draft_version: u64,
    },
    /// Resolves a pending approval or structured question on a paired remote host over mTLS
    /// `resolve_interaction` RPC (`V3-06`). Strictly manual desktop UI click only; NEVER exposed
    /// to Codex `dynamicTools`, `workbench-cli`, or any AI-callable control channel.
    ResolveRemoteInteraction {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        interaction_id: String,
        action: RemoteInteractionAction,
    },
    /// Reconciles in-flight `Dispatching` delegations targeting `host_id` via `delegate_reconcile`
    /// without ever automatically re-running unconfirmed attempts (`M6-04`).
    ReconcileRemoteDelegations {
        host_id: String,
    },
    /// Branches a local thread from its latest message or a specific completed message (`V3-19`).
    ForkThread {
        source_thread_id: String,
        fork_from_item_seq: Option<i64>,
        fork_from_item_id: Option<String>,
        remote_host_id: Option<String>,
    },
    /// Manually renames a local thread and locks its title against automatic overwrites (`WO-007`).
    RenameThread {
        thread_id: String,
        title: String,
    },
    /// Queries the authoritative SQLite count of active (`archived_at_ms IS NULL`) recursive
    /// descendant sub-threads beneath `thread_id` for the archive confirmation dialog (`WO-007`, B-1).
    CountThreadDescendants {
        thread_id: String,
    },
    /// Recursively archives a local thread together with all descendant sub-threads (`WO-007`).
    ArchiveThread {
        thread_id: String,
    },
    /// Restores an archived local thread (and optionally its archived descendants) to the sidebar (`WO-007`).
    UnarchiveThread {
        thread_id: String,
        include_descendants: bool,
    },
    /// Loads all persisted archived local threads for the Settings "已归档" view (`WO-007`).
    ListArchivedThreads,
    /// Permanently deletes all archived local threads (`archived_at_ms IS NOT NULL`) inside a
    /// single SQLite transaction, leaving active threads untouched (`WO-118`).
    PurgeAllArchivedThreads,
    /// Read-only scan of external local Harness sessions (Codex / Antigravity `agy` / Pi).
    ScanLocalSessions {
        roots: Option<LocalSessionScanRoots>,
    },
    /// Idempotently imports selected external local Harness sessions into Workbench SQLite.
    ImportLocalSessions {
        items: Vec<LocalSessionImportItem>,
        roots: Option<LocalSessionScanRoots>,
    },
    /// Asynchronously queries `agy --print=/usage --output-format stream-json` for account quota
    /// without blocking `CoreWorker` (respects cooldown unless `force == true`).
    RefreshAgyQuota {
        force: bool,
    },
    /// Updates `billion-context` (`bili`) configuration, updates per-process launch injection,
    /// and recomputes `bili_harness_needs_restart` without force-killing active engines (`WO-022`).
    SetBiliConfig {
        config: BiliConfig,
    },
    /// Starts the workbench-managed `bili` process (or probes external service) (`WO-022`).
    StartBiliService,
    /// Stops any workbench-managed `bili` process tree cleanly (`WO-022`).
    StopBiliService,
    /// Restarts the workbench-managed `bili` process tree cleanly (`WO-022`).
    RestartBiliService,
    /// On-demand probe of `bili` binary, Pi plugin, `/__bili/health`, `/__bili/status`, and
    /// Codex `combined-ca.pem` (zero idle timer polling, `WO-022`).
    RefreshBiliStatus,
    /// On-demand query of `/__bili/plugin/status?conversationId=<native_id>` for `thread_id` (`WO-022`).
    RefreshBiliSessionOffload {
        thread_id: String,
    },
    /// Asynchronously runs `bili plugin install pi` and refreshes Pi plugin inspection (`WO-022`).
    InstallBiliPiPlugin,
    /// Tests connectivity to an arbitrary `bili` endpoint without mutating saved config (`WO-022`).
    TestBiliEndpoint {
        endpoint: String,
    },
    /// Runs an isolated, read-only `/btw` sidebar explanation request (`WO-120B`).
    /// Never writes SQLite `threads` / `transcript_items` and never touches active main sessions.
    AskBtwSideExplain {
        request_id: String,
        thread_id: String,
        workspace_path: Option<String>,
        harness: HarnessKind,
        model_id: Option<String>,
        prompt: String,
    },
    /// Cancels an in-flight `/btw` sidebar explanation request by terminating its isolated process (`WO-120B`).
    CancelBtwSideExplain {
        request_id: String,
    },
    Shutdown,
}

impl UiCommand {
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::LoadInitialState { .. } => "LoadInitialState",
            Self::HydratePinnedThreads { .. } => "HydratePinnedThreads",
            Self::OpenWorkspace { .. } => "OpenWorkspace",
            Self::OpenUncategorizedWorkspace => "OpenUncategorizedWorkspace",
            Self::RemoveWorkspaceMigrateToUncategorized { .. } => {
                "RemoveWorkspaceMigrateToUncategorized"
            }
            Self::SetProjectWorktreePolicy { .. } => "SetProjectWorktreePolicy",
            Self::CreateThread { .. } => "CreateThread",
            Self::SelectThread { .. } => "SelectThread",
            Self::SelectThreadAtSeq { .. } => "SelectThreadAtSeq",
            Self::SearchThreads { .. } => "SearchThreads",
            Self::LoadOlderTranscriptPage { .. } => "LoadOlderTranscriptPage",
            Self::LoadNewerTranscriptPage { .. } => "LoadNewerTranscriptPage",
            Self::LoadTranscriptUntilSeq { .. } => "LoadTranscriptUntilSeq",
            Self::LoadThreadPromptAnchors { .. } => "LoadThreadPromptAnchors",
            Self::LoadPayloadChunk { .. } => "LoadPayloadChunk",
            Self::SaveDraft { .. } => "SaveDraft",
            Self::UpdateThreadConfig { .. } => "UpdateThreadConfig",
            Self::UpdateNativeSessionId { .. } => "UpdateNativeSessionId",
            Self::SubmitPrompt { .. }
            | Self::SubmitAnnotatedPrompt { .. }
            | Self::SubmitMediaPrompt { .. } => "SubmitPrompt",
            Self::SetWatchdogConfig { .. } => "SetWatchdogConfig",
            Self::DismissWatchdogAlert { .. } => "DismissWatchdogAlert",
            Self::StopTurn { .. } => "StopTurn",
            Self::ResolveApproval { .. } => "ResolveApproval",
            Self::ResolveApprovalForSession { .. } => "ResolveApprovalForSession",
            Self::ResolveQuestion { .. } => "ResolveQuestion",
            Self::ResolveMultiQuestion { .. } => "ResolveMultiQuestion",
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
            Self::SetThreadPermissionMode { .. } => "SetThreadPermissionMode",
            Self::StageNewCodexThreadPermission { .. } => "StageNewCodexThreadPermission",
            Self::EditAndRerunAgyMessage { .. } => "EditAndRerunAgyMessage",
            Self::LoadWorkspaceAgyCommands { .. } => "LoadWorkspaceAgyCommands",
            Self::UpsertSlashTemplate { .. } => "UpsertSlashTemplate",
            Self::DeleteSlashTemplate { .. } => "DeleteSlashTemplate",
            Self::SetHarnessDefaults { .. } => "SetHarnessDefaults",
            Self::SyncAllHarnessDefaults { .. } => "SyncAllHarnessDefaults",
            Self::LoadMentionPinnedMessages { .. } => "LoadMentionPinnedMessages",
            Self::ExtractThreadReferenceExcerpt { .. } => "ExtractThreadReferenceExcerpt",
            Self::SetBackgroundHostMode { .. } => "SetBackgroundHostMode",
            Self::GetLocalHostIdentity => "GetLocalHostIdentity",
            Self::GeneratePairingCode { .. } => "GeneratePairingCode",
            Self::GeneratePermissionedPairingCode { .. } => "GeneratePermissionedPairingCode",
            Self::CancelPeerInvite { .. } => "CancelPeerInvite",
            Self::UpdatePeerGrant { .. } => "UpdatePeerGrant",
            Self::RevokePeerGrant { .. } => "RevokePeerGrant",
            Self::ListPeerGrants => "ListPeerGrants",
            Self::ConsumePairingCode { .. } => "ConsumePairingCode",
            Self::ListPairedPeers { .. } => "ListPairedPeers",
            Self::SetPairedPeerRevoked { .. } => "SetPairedPeerRevoked",
            Self::RemovePairedPeer { .. } => "RemovePairedPeer",
            Self::SetSharedWorkspaceEnabled { .. } => "SetSharedWorkspaceEnabled",
            Self::ListSharedWorkspaces { .. } => "ListSharedWorkspaces",
            Self::StartPeerServer { .. } => "StartPeerServer",
            Self::StopPeerServer => "StopPeerServer",
            Self::SetPeerRelayUrl { .. } => "SetPeerRelayUrl",
            Self::LoadRemoteHostThreads { .. } => "LoadRemoteHostThreads",
            Self::OpenRemoteThread { .. } => "OpenRemoteThread",
            Self::CreateRemoteThread { .. } => "CreateRemoteThread",
            Self::StopRemoteThread { .. } => "StopRemoteThread",
            Self::LoadRemoteCapabilities { .. } => "LoadRemoteCapabilities",
            Self::UpdateRemoteThreadConfig { .. } => "UpdateRemoteThreadConfig",
            Self::LoadRemoteTranscriptPage { .. } => "LoadRemoteTranscriptPage",
            Self::LoadRemoteWorkspaceDir { .. } => "LoadRemoteWorkspaceDir",
            Self::ReadRemoteWorkspaceFile { .. } => "ReadRemoteWorkspaceFile",
            Self::LoadRemoteThreadChanges { .. } => "LoadRemoteThreadChanges",
            Self::CloseRemoteThread => "CloseRemoteThread",
            Self::SendRemoteThreadPrompt { .. }
            | Self::SendRemoteAnnotatedPrompt { .. }
            | Self::SendRemoteMediaPrompt { .. } => {
                "SendRemoteThreadPrompt"
            }
            Self::ResolveRemoteInteraction { .. } => "ResolveRemoteInteraction",
            Self::ReconcileRemoteDelegations { .. } => "ReconcileRemoteDelegations",
            Self::ForkThread { .. } => "ForkThread",
            Self::RenameThread { .. } => "RenameThread",
            Self::CountThreadDescendants { .. } => "CountThreadDescendants",
            Self::ArchiveThread { .. } => "ArchiveThread",
            Self::UnarchiveThread { .. } => "UnarchiveThread",
            Self::ListArchivedThreads => "ListArchivedThreads",
            Self::PurgeAllArchivedThreads => "PurgeAllArchivedThreads",
            Self::ScanLocalSessions { .. } => "ScanLocalSessions",
            Self::ImportLocalSessions { .. } => "ImportLocalSessions",
            Self::RefreshAgyQuota { .. } => "RefreshAgyQuota",
            Self::SetBiliConfig { .. } => "SetBiliConfig",
            Self::StartBiliService => "StartBiliService",
            Self::StopBiliService => "StopBiliService",
            Self::RestartBiliService => "RestartBiliService",
            Self::RefreshBiliStatus => "RefreshBiliStatus",
            Self::RefreshBiliSessionOffload { .. } => "RefreshBiliSessionOffload",
            Self::InstallBiliPiPlugin => "InstallBiliPiPlugin",
            Self::TestBiliEndpoint { .. } => "TestBiliEndpoint",
            Self::AskBtwSideExplain { .. } => "AskBtwSideExplain",
            Self::CancelBtwSideExplain { .. } => "CancelBtwSideExplain",
            Self::Shutdown => "Shutdown",
        }
    }
}

/// Structured events emitted by the Rust core runtime back to GPUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    WatchdogStatusUpdated {
        alerts: Vec<WatchdogAlertEntry>,
    },
    InitialStateLoaded(InitialStoreSnapshot),
    /// Lightweight summaries hydrated for pinned local threads residing outside page 0 (`WO-018`).
    PinnedThreadsHydrated {
        threads: Vec<ThreadSummary>,
    },
    WorkspaceOpened {
        project: WorkspaceProject,
        projects: Vec<WorkspaceProject>,
    },
    /// A local workspace was removed after atomically migrating all its threads to
    /// `ws-uncategorized` (`WO-118`).
    WorkspaceRemoved {
        project_id: String,
        migrated_threads: usize,
        projects: Vec<WorkspaceProject>,
        shared_workspaces: Vec<SharedWorkspaceRecord>,
    },
    ThreadCreated {
        thread: ThreadSummary,
        tail_page: TranscriptPage,
    },
    ThreadSelected {
        thread: ThreadSummary,
        tail_page: TranscriptPage,
        draft: Option<DraftPayload>,
        usage: Option<SessionUsageSnapshot>,
    },
    /// Refreshed transcript tail page emitted after an in-place thread rollback/truncation (`WO-029`).
    ThreadTailPageLoaded {
        thread: ThreadSummary,
        tail_page: TranscriptPage,
    },
    SearchResults(ThreadSearchPage),
    OlderTranscriptPageLoaded(TranscriptPage),
    /// Newer transcript page loaded via `LoadNewerTranscriptPage` (`WO-115`).
    NewerTranscriptPageLoaded(TranscriptPage),
    /// Full lightweight list of real user-prompt navigation anchors for `thread_id` (`WO-028`).
    ThreadPromptAnchorsLoaded {
        thread_id: String,
        anchors: Vec<ThreadPromptAnchor>,
    },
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
    /// Live `agy` ACP `availableModes` list reported by `session/new` or `session/load` (`V3-09`).
    AgyModesLoaded {
        modes: Vec<AgyModeOption>,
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
    /// Latest read-only agy execution plan snapshot (overwrites in-place; never blocks Gate-4 reclaim, `V3-12`).
    AgyPlanUpdated {
        thread_id: String,
        plan: AgyPlanSnapshot,
    },
    /// Native `agy` slash commands updated from live ACP `available_commands_update` or workspace
    /// cache (`thread_id == None` when loaded from workspace cache without spawning `agy.EXE`, `V3-10`).
    AgyCommandsUpdated {
        workspace_id: String,
        thread_id: Option<String>,
        commands: Vec<AgySlashCommand>,
    },
    /// Full sorted list of persisted local `/` 3-field prompt templates after upsert/delete (`V3-10`).
    SlashTemplatesUpdated {
        templates: Vec<SlashPromptTemplate>,
    },
    /// Updated authoritative per-harness default model & thinking level map from `app_preferences` (`WO-012`).
    HarnessDefaultsUpdated {
        defaults: BTreeMap<HarnessKind, HarnessDefaultConfig>,
    },
    /// Recent pinnable message candidates (`item_seq`) returned for `@` completion (`V3-15`).
    MentionPinnedMessagesLoaded {
        workspace_id: Option<String>,
        messages: Vec<PinnedMessageCandidate>,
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
    /// Per-thread rich usage, performance (TTFT / tok/s / duration), cache, and cost snapshot.
    ThreadUsageUpdated {
        thread_id: String,
        usage: SessionUsageSnapshot,
    },
    /// Cached `agy` account quota snapshot and refresh status.
    AgyQuotaUpdated {
        quota: Option<AgyQuotaSnapshot>,
        refreshing: bool,
        error: Option<String>,
    },
    /// Authoritative `billion-context` (`bili`) runtime status, plugin/CA check, and per-harness
    /// `needs_engine_restart` drift snapshot (`WO-022`).
    BiliServiceStatusUpdated(BiliRuntimeSnapshot),
    /// Per-thread on-demand `/__bili/plugin/status` observation (`offload == None` on error
    /// preserves the previously stored snapshot in `WorkbenchStore`, `WO-022`).
    BiliSessionOffloadUpdated {
        thread_id: String,
        offload: Option<BiliSessionOffload>,
        refreshing: bool,
        error: Option<String>,
    },
    /// Structured feedback from user-initiated `bili` actions (start/stop/restart/test/install, `WO-022`).
    BiliActionFeedback(BiliActionFeedback),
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
    /// Persisted close-to-tray background host mode preference updated (`M5-04`).
    BackgroundHostModeChanged {
        enabled: bool,
    },
    /// Local host Ed25519 cryptographic identity summary (`M6-01`).
    LocalHostIdentityLoaded(HostIdentitySummary),
    /// Newly issued one-time out-of-band pairing code (`M6-01`).
    PairingCodeGenerated(IssuedPairingCode),
    /// Newly issued permissioned one-time `wbpair2:` pairing code (`WO-119A-1`).
    PermissionedPairingCodeGenerated {
        invite_id: String,
        code: String,
        expires_at_ms: i64,
        grant_digest: String,
    },
    /// Result of cancelling a persisted `wbpair2:` invite (`WO-119A-1`).
    PeerInviteCancelled {
        invite_id: String,
        cancelled: bool,
    },
    /// Inbound peer permission grant created or updated (`WO-119A-1`).
    PeerGrantUpdated {
        grant: PeerPermissionGrant,
    },
    /// Inbound peer permission grant revoked (`WO-119A-1`).
    PeerGrantRevoked {
        peer_id: String,
    },
    /// Snapshot of persisted inbound peer permission grants (`WO-119A-1`).
    PeerGrantsLoaded {
        grants: Vec<PeerPermissionGrant>,
    },
    /// Remote peer paired and persisted into SQLite `paired_peers` (`M6-01`).
    PeerPaired {
        peer: PairedPeerRecord,
        peers: Vec<PairedPeerRecord>,
    },
    /// Snapshot of persisted paired remote hosts (`M6-01`).
    PairedPeersLoaded(Vec<PairedPeerRecord>),
    /// Paired peer revocation state updated in SQLite and live mTLS trust store (`M6-01`/`M6-02`).
    PairedPeerRevocationUpdated {
        host_id: String,
        revoked: bool,
        peers: Vec<PairedPeerRecord>,
    },
    /// Paired remote host permanently removed from SQLite and live mTLS trust store (`M6-06`).
    PairedPeerRemoved {
        host_id: String,
        peers: Vec<PairedPeerRecord>,
    },
    /// Persisted `worktree_policy` updated for a local workspace project (`V3-07`).
    ProjectWorktreePolicyUpdated {
        project: WorkspaceProject,
        projects: Vec<WorkspaceProject>,
    },
    /// Managed Git worktree bound to a delegated local thread (`V3-07`).
    ThreadWorktreeUpdated {
        thread_id: String,
        worktree: ThreadWorktreeInfo,
    },
    /// Shared workspace whitelist entry created or toggled (`M6-03`).
    SharedWorkspaceUpdated {
        workspace: SharedWorkspaceRecord,
        workspaces: Vec<SharedWorkspaceRecord>,
    },
    /// Snapshot of persisted shared workspace whitelist entries (`M6-03`).
    SharedWorkspacesLoaded(Vec<SharedWorkspaceRecord>),
    /// Local mTLS Peer RPC listener bound and ready (`M6-04`).
    PeerServerStarted {
        host_id: String,
        listen_addr: String,
    },
    /// Persisted local cloud Relay WSS URL updated (`M7-03`).
    PeerRelayConfigUpdated {
        relay_url: Option<String>,
    },
    /// Live local host Relay `/register` daemon status update (`M7-03`).
    PeerRelayStatusUpdated {
        relay_url: Option<String>,
        connected: bool,
        message: String,
    },
    /// Observed active transport path for a paired remote host (`TailscaleDirect`/`Direct`/`Relay`, `M7-03`).
    PeerTransportUpdated {
        host_id: String,
        transport: PeerTransportKind,
    },
    /// On-demand single page of remote host threads loaded (`M6-05`).
    RemoteHostThreadsLoaded(RemoteHostThreadsPage),
    /// Active remote thread view opened with initial transcript snapshot and live stream (`M6-05`).
    RemoteThreadOpened {
        host_id: String,
        thread: RemoteThreadSummary,
        snapshot: TranscriptPage,
        pending_interactions: Vec<PendingInteractionRef>,
        subscription_id: u64,
    },
    /// Live incremental update applied to the currently open remote thread view (`M6-05`).
    RemoteThreadUpdated {
        host_id: String,
        thread_id: String,
        update: RemoteThreadViewUpdate,
        latest_seq: Option<i64>,
    },
    /// Active remote thread view resynchronized via `item_seq` snapshot after `Lagged` or reconnect (`M6-05`).
    RemoteThreadResynced {
        host_id: String,
        thread_id: String,
        items: Vec<SequencedTranscriptItem>,
        latest_seq: Option<i64>,
        thread: Option<RemoteThreadSummary>,
        pending_interactions: Vec<PendingInteractionRef>,
        reason: RemoteResyncReason,
    },
    /// Active remote thread view closed, unsubscribed on peer, and local cache evicted (`M6-05`).
    RemoteThreadClosed {
        host_id: String,
        thread_id: String,
    },
    /// Prompt accepted by remote peer over mTLS `thread_send` (`M6-06`).
    RemotePromptSubmitted {
        host_id: String,
        thread_id: String,
        draft_key: String,
        draft_version: u64,
    },
    /// Remote `thread_cancel` accepted for `(host_id, thread_id)` (`WO-119C-1`).
    RemoteThreadStopped {
        host_id: String,
        thread_id: String,
    },
    /// Caller-scoped effective capabilities loaded from a remote paired host (`WO-119C-1`).
    RemoteCapabilitiesLoaded(RemoteCapabilitiesResponse),
    /// Remote thread model/thinking configuration updated authoritatively on the callee (`WO-119C-1`).
    RemoteThreadConfigUpdated {
        host_id: String,
        thread_id: String,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    },
    /// Scoped directory listing loaded from an authorized remote shared workspace (`WO-119C-2`).
    RemoteWorkspaceDirLoaded {
        host_id: String,
        shared_workspace_id: String,
        relative_path: String,
        entries: Vec<RemoteDirEntry>,
    },
    /// Bounded read-only file preview loaded from an authorized remote shared workspace (`WO-119C-2`).
    RemoteWorkspaceFileLoaded {
        host_id: String,
        shared_workspace_id: String,
        relative_path: String,
        content: String,
        total_bytes: u64,
        truncated: bool,
        is_binary: bool,
    },
    /// Confirmed file change summaries loaded for a remote thread (`WO-119C-2`).
    RemoteThreadChangesLoaded {
        host_id: String,
        thread_id: String,
        changes: Vec<RemoteChangeSummary>,
    },
    /// Pending approvals/questions synced from a paired remote host for local sidebar inbox (`V3-06`).
    RemoteHostPendingInteractionsSynced {
        host_id: String,
        is_append: bool,
        pending_interactions: Vec<RemotePendingInteraction>,
    },
    /// Confirmed result of a manual desktop UI `ResolveRemoteInteraction` RPC (`V3-06`).
    RemoteInteractionResolved {
        host_id: String,
        thread_id: String,
        interaction_id: String,
        resolved: bool,
        already_resolved: bool,
        resolution: Option<InteractionResolution>,
        state: ThreadRunState,
        pending_interactions: Vec<PendingInteractionRef>,
    },
    /// Remote delegations reconciled after disconnect via `(caller_id, request_id)` + `payload_hash` (`M6-04`).
    RemoteDelegationsReconciled {
        host_id: String,
        updated: Vec<DelegationRecord>,
    },
    /// A local thread was branched via native harness fork or explicit excerpt fallback (`V3-19`).
    ThreadForked {
        thread: ThreadSummary,
        fork_info: ThreadForkInfo,
        excerpt_draft_text: Option<String>,
        worktree: Option<ThreadWorktreeInfo>,
    },
    /// Authoritative SQLite count of active (`archived_at_ms IS NULL`) recursive descendant
    /// sub-threads beneath `thread_id` (`WO-007`, B-1).
    ThreadDescendantCount {
        thread_id: String,
        active_descendant_count: usize,
    },
    /// A local thread and all of its recursive descendant sub-threads were archived (`WO-007`).
    ThreadArchived {
        root_thread_id: String,
        archived_thread_ids: Vec<String>,
        archived_threads: Vec<ArchivedThreadRecord>,
        native_archive_synced_count: usize,
    },
    /// One or more archived local threads were restored back to the active sidebar (`WO-007`).
    ThreadUnarchived {
        root_thread_id: String,
        restored_threads: Vec<ThreadSummary>,
        archived_threads: Vec<ArchivedThreadRecord>,
    },
    /// Snapshot of all archived local threads for the Settings "已归档" page (`WO-007`).
    ArchivedThreadsLoaded(Vec<ArchivedThreadRecord>),
    /// All archived local threads were permanently deleted (`WO-118`).
    ArchivedThreadsPurged {
        deleted_count: usize,
        archived_threads: Vec<ArchivedThreadRecord>,
    },
    /// Result of a read-only local external session scan (`WO-006`).
    LocalSessionsScanned(LocalSessionScanSummary),
    /// Result of a batch idempotent local external session import (`WO-006`).
    LocalSessionsImported(LocalSessionImportOutcome),
    /// Non-persisted static Codex configuration warning downgraded from transcript notice (`WO-057`).
    CodexConfigWarning {
        message: String,
    },
    /// Live Codex account rate-limit snapshot updated (`account/rateLimits/updated`) or cleared
    /// (`account/updated`) (`WO-088`, `C-05`).
    CodexRateLimitsUpdated(Option<CodexRateLimitsSnapshot>),
    /// Streaming text chunk for an isolated `/btw` sidebar explanation request (`WO-120B`).
    BtwExplainDelta {
        request_id: String,
        thread_id: String,
        delta: String,
    },
    /// Terminal completion signal for an isolated `/btw` sidebar explanation request (`WO-120B`).
    BtwExplainFinished {
        request_id: String,
        thread_id: String,
        ok: bool,
        error: Option<String>,
    },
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
