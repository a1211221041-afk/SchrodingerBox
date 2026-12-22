//! Symmetric length-prefixed Peer RPC wire framing and typed method contracts (`M6-04`/`M6-05`).
//!
//! Runs directly over any authenticated `AsyncRead + AsyncWrite + Unpin` stream (M6 Tailscale
//! direct mTLS streams and M7 Relay WSS tunnel mTLS streams share the exact same framing layer).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::PeerError;
use crate::delegation::{DelegationPhase, DelegationRecord, compute_payload_hash};
use crate::model::{
    DraftAnnotation, HarnessKind, InteractionResolution, PendingInteractionKind,
    PendingInteractionRef, SequencedTranscriptItem, ThinkingLevel, ThreadReference,
    ThreadRunState, ThreadSummary, TranscriptPage, TurnMetrics,
};
use crate::watch::WatchTerminalOutcome;

/// Hard upper bound for a single Peer RPC frame payload (4 MiB).
pub const MAX_PEER_RPC_FRAME_BYTES: usize = 4 * 1024 * 1024;

pub const METHOD_LIST_SHARED_WORKSPACES: &str = "list_shared_workspaces";
pub const METHOD_GET_CAPABILITIES: &str = "get_capabilities";
pub const METHOD_LIST_THREADS: &str = "list_threads";
pub const METHOD_CREATE_THREAD: &str = "create_thread";
pub const METHOD_UPDATE_THREAD_CONFIG: &str = "update_thread_config";
pub const METHOD_READ_THREAD: &str = "read_thread";
pub const METHOD_DELEGATE_START: &str = "delegate_start";
pub const METHOD_DELEGATE_RECONCILE: &str = "delegate_reconcile";
pub const METHOD_DELEGATE_STATUS: &str = "delegate_status";
pub const METHOD_THREAD_SEND: &str = "thread_send";
pub const METHOD_THREAD_CANCEL: &str = "thread_cancel";
pub const METHOD_WATCH_REGISTER: &str = "watch_register";
pub const METHOD_WATCH_TERMINAL_CALLBACK: &str = "watch_terminal_callback";
pub const METHOD_SUBSCRIBE_THREAD_VIEW: &str = "subscribe_thread_view";
pub const METHOD_UNSUBSCRIBE_THREAD_VIEW: &str = "unsubscribe_thread_view";
pub const METHOD_THREAD_TRANSCRIPT_SNAPSHOT: &str = "thread_transcript_snapshot";
/// Read-only scoped workspace directory listing RPC (`WO-119C-2`).
pub const METHOD_LIST_DIR: &str = "list_dir";
/// Read-only bounded workspace file preview RPC (`WO-119C-2`).
pub const METHOD_READ_FILE: &str = "read_file";
/// Read-only confirmed thread change summary & diff preview RPC (`WO-119C-2`).
pub const METHOD_LIST_CHANGES: &str = "list_changes";
/// Manual desktop UI-only Peer RPC method resolving a pending approval or question on a remote
/// shared-workspace thread (`V3-06`). NEVER exposed to Codex `dynamicTools` or `workbench-cli`.
pub const METHOD_RESOLVE_INTERACTION: &str = "resolve_interaction";
/// Internal control method invoked by `PeerRpcServer` to authorize `subscribe_thread_view`
/// against `CoreWorker` and capture the initial snapshot.
pub(crate) const METHOD_AUTHORIZE_THREAD_VIEW: &str = "__authorize_thread_view";

/// Computes the canonical remote delegation `payload_hash` shared between caller and callee,
/// including optional `model_id`, `thinking_level`, `worktree_branch`, and `worktree_base_ref`
/// so distinct model/thinking/worktree parameters under the same `request_id` trigger
/// `409 Conflict` rather than false idempotent replays (`V3-04` / `V3-07`).
pub fn canonical_remote_delegate_payload_hash_with_worktree(
    shared_workspace_id: &str,
    harness: HarnessKind,
    prompt: &str,
    model_id: Option<&str>,
    thinking_level: Option<ThinkingLevel>,
    worktree_branch: Option<&str>,
    worktree_base_ref: Option<&str>,
) -> String {
    let normalized_model = model_id.map(str::trim).filter(|s| !s.is_empty());
    let normalized_thinking = thinking_level.map(ThinkingLevel::code);
    let normalized_wt_branch = worktree_branch.map(str::trim).filter(|s| !s.is_empty());
    let normalized_wt_base = worktree_base_ref.map(str::trim).filter(|s| !s.is_empty());
    let canonical = json!({
        "shared_workspace_id": shared_workspace_id.trim(),
        "harness": harness.code(),
        "prompt": prompt,
        "model_id": normalized_model,
        "thinking_level": normalized_thinking,
        "worktree_branch": normalized_wt_branch,
        "worktree_base_ref": normalized_wt_base,
    })
    .to_string();
    compute_payload_hash(&canonical)
}

/// Computes the canonical remote delegation `payload_hash` shared between caller and callee,
/// including optional `model_id` and `thinking_level` (`V3-04`).
pub fn canonical_remote_delegate_payload_hash_with_config(
    shared_workspace_id: &str,
    harness: HarnessKind,
    prompt: &str,
    model_id: Option<&str>,
    thinking_level: Option<ThinkingLevel>,
) -> String {
    canonical_remote_delegate_payload_hash_with_worktree(
        shared_workspace_id,
        harness,
        prompt,
        model_id,
        thinking_level,
        None,
        None,
    )
}

/// Computes the canonical remote delegation `payload_hash` when no explicit `model_id` or
/// `thinking_level` override is specified.
pub fn canonical_remote_delegate_payload_hash(
    shared_workspace_id: &str,
    harness: HarnessKind,
    prompt: &str,
) -> String {
    canonical_remote_delegate_payload_hash_with_config(
        shared_workspace_id,
        harness,
        prompt,
        None,
        None,
    )
}

/// Structured RPC error returned across the Peer RPC wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerRpcError {
    pub status_code: u16,
    pub code: String,
    pub message: String,
}

impl PeerRpcError {
    pub fn new(status_code: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status_code,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::new(503, "remote_host_offline", message)
    }
}

impl fmt::Display for PeerRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{} {}] {}", self.status_code, self.code, self.message)
    }
}

impl std::error::Error for PeerRpcError {}

impl From<PeerError> for PeerRpcError {
    fn from(value: PeerError) -> Self {
        match value {
            PeerError::TrustRejected(msg) => Self::new(403, "trust_rejected", msg),
            PeerError::InvalidInput(msg) => Self::new(400, "invalid_input", msg),
            other => Self::transport(other.to_string()),
        }
    }
}

/// Multiplexed full-duplex Peer RPC wire frame sent over a length-prefixed mTLS stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeerRpcFrame {
    Request {
        id: u64,
        method: String,
        #[serde(default)]
        params: Value,
    },
    Response {
        id: u64,
        ok: bool,
        status_code: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
    },
    Event {
        event: PeerPushEvent,
    },
}

/// Asynchronous server-to-client push frame carried on the same mTLS stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum PeerPushEvent {
    ThreadViewUpdate {
        subscription_id: u64,
        host_id: String,
        thread_id: String,
        update: RemoteThreadViewUpdate,
    },
    ThreadViewLagged {
        subscription_id: u64,
        host_id: String,
        thread_id: String,
        missed_from_seq: u64,
    },
    WatchTerminal {
        callback: WatchTerminalCallbackParams,
    },
}

/// Incremental live view event pushed for an actively subscribed remote thread (`M6-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "update_type", rename_all = "snake_case")]
pub enum RemoteThreadViewUpdate {
    TranscriptItemAppended {
        item: Box<SequencedTranscriptItem>,
    },
    TranscriptItemUpserted {
        item: Box<SequencedTranscriptItem>,
    },
    StreamTextDelta {
        item_id: String,
        delta: String,
    },
    ReasoningDelta {
        item_id: String,
        delta: String,
        is_summary: bool,
    },
    ToolOutputDelta {
        item_id: String,
        delta: String,
    },
    ThreadStateUpdated {
        state: ThreadRunState,
        turn_metrics: TurnMetrics,
    },
    ThreadTitleUpdated {
        title: String,
    },
    TurnMetricsUpdated {
        turn_metrics: TurnMetrics,
    },
    /// New blocking approval or structured question arrived on the subscribed remote thread (`V3-06`).
    InteractionRequested {
        item: Box<SequencedTranscriptItem>,
        state: ThreadRunState,
        #[serde(default)]
        pending_interactions: Vec<PendingInteractionRef>,
    },
    /// A pending approval or structured question was resolved or settled on the remote thread (`V3-06`).
    InteractionResolved {
        interaction_id: String,
        resolution: InteractionResolution,
        state: ThreadRunState,
        #[serde(default)]
        pending_interactions: Vec<PendingInteractionRef>,
    },
}

/// Writes one bounded 4-byte big-endian length-prefixed JSON [`PeerRpcFrame`].
pub async fn write_rpc_frame<W>(writer: &mut W, frame: &PeerRpcFrame) -> Result<(), PeerError>
where
    W: AsyncWrite + Unpin,
{
    let payload = serde_json::to_vec(frame)
        .map_err(|err| PeerError::InvalidInput(format!("failed to encode PeerRpcFrame: {err}")))?;
    if payload.is_empty() || payload.len() > MAX_PEER_RPC_FRAME_BYTES {
        return Err(PeerError::InvalidInput(format!(
            "PeerRpcFrame size {} out of bounds (1..={MAX_PEER_RPC_FRAME_BYTES})",
            payload.len()
        )));
    }
    let len_u32 = u32::try_from(payload.len())
        .map_err(|_| PeerError::InvalidInput("PeerRpcFrame length overflow".into()))?;
    writer.write_all(&len_u32.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads one bounded 4-byte big-endian length-prefixed JSON [`PeerRpcFrame`].
/// Returns `Ok(None)` on clean EOF before the next frame header.
pub async fn read_rpc_frame<R>(reader: &mut R) -> Result<Option<PeerRpcFrame>, PeerError>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(PeerError::Io(err.to_string())),
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_PEER_RPC_FRAME_BYTES {
        return Err(PeerError::InvalidInput(format!(
            "incoming PeerRpcFrame length {len} exceeds allowed bounds (1..={MAX_PEER_RPC_FRAME_BYTES})"
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let frame: PeerRpcFrame = serde_json::from_slice(&buf)
        .map_err(|err| PeerError::InvalidInput(format!("malformed PeerRpcFrame JSON: {err}")))?;
    Ok(Some(frame))
}

/// Safe public descriptor of an enabled shared workspace (never exposes local filesystem paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSharedWorkspaceInfo {
    pub shared_workspace_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSharedWorkspacesResponse {
    pub host_id: String,
    pub workspaces: Vec<RemoteSharedWorkspaceInfo>,
}

/// Lightweight summary of a thread residing on a remote paired host (`M6-04`/`M6-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteThreadSummary {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub title: String,
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
    pub state: ThreadRunState,
    pub updated_label: String,
    pub updated_at_ms: i64,
    pub total_transcript_items: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_phase: Option<DelegationPhase>,
    #[serde(default)]
    pub pending_interaction_count: usize,
}

impl RemoteThreadSummary {
    pub fn from_local_summary(
        host_id: &str,
        shared_workspace_id: &str,
        summary: &ThreadSummary,
    ) -> Self {
        Self {
            host_id: host_id.to_string(),
            shared_workspace_id: shared_workspace_id.to_string(),
            thread_id: summary.id.clone(),
            title: summary.title.clone(),
            harness: summary.harness,
            model_id: summary.model_id.clone(),
            thinking_level: summary.thinking_level,
            state: summary.state.clone(),
            updated_label: summary.updated_label.clone(),
            updated_at_ms: summary.updated_at_ms,
            total_transcript_items: summary.total_transcript_items,
            parent_thread_id: summary.parent_thread_id.clone(),
            delegation_request_id: summary.delegation_request_id.clone(),
            delegation_phase: summary.delegation_phase,
            pending_interaction_count: summary.pending_interactions.len(),
        }
    }

    pub fn canonical_uri(&self) -> String {
        format!("thread://{}/{}", self.host_id, self.thread_id)
    }

    /// Converts this remote thread summary into a canonical cross-host [`ThreadReference`]
    /// (`thread://<host_id>/<thread_id>`).
    pub fn to_reference(&self) -> ThreadReference {
        ThreadReference::remote(
            self.host_id.clone(),
            self.thread_id.clone(),
            self.title.clone(),
            self.harness,
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteGetCapabilitiesParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
}

/// Caller-scoped effective capabilities trimmed strictly by the active [`super::PeerPermissionGrant`] (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCapabilitiesResponse {
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_workspace_id: Option<String>,
    pub harnesses: Vec<HarnessKind>,
    pub models_by_harness: BTreeMap<HarnessKind, Vec<String>>,
    pub capabilities: super::PeerCapabilities,
}

/// Request payload for Peer RPC `create_thread` (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteCreateThreadParams {
    pub shared_workspace_id: String,
    pub harness: HarnessKind,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    pub first_prompt: String,
    #[serde(default)]
    pub client_op_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<DraftAnnotation>,
}

/// Response returned after creating an ordinary remote thread and submitting its first message (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCreateThreadResponse {
    pub host_id: String,
    pub thread_id: String,
    pub shared_workspace_id: String,
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
    pub user_item_seq: i64,
}

/// Request payload for Peer RPC `update_thread_config` (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteUpdateThreadConfigParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
}

/// Response returned after updating a remote thread's effective model/thinking config (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUpdateThreadConfigResponse {
    pub host_id: String,
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
}

/// Request payload for Peer RPC `list_dir` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteListDirParams {
    pub shared_workspace_id: String,
    #[serde(default)]
    pub relative_path: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Single sanitized workspace directory entry returned by `list_dir` (never contains host paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDirEntry {
    pub name: String,
    pub relative_path: String,
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// Response returned by Peer RPC `list_dir` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteListDirResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub relative_path: String,
    pub entries: Vec<RemoteDirEntry>,
    #[serde(default)]
    pub truncated: bool,
}

/// Request payload for Peer RPC `read_file` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteReadFileParams {
    pub shared_workspace_id: String,
    pub relative_path: String,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

/// Bounded read-only text preview returned by Peer RPC `read_file` (never contains host paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteReadFileResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub relative_path: String,
    pub content: String,
    pub total_bytes: u64,
    pub truncated: bool,
    pub is_binary: bool,
}

/// Request payload for Peer RPC `list_changes` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteListChangesParams {
    pub thread_id: String,
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
}

/// Sanitized confirmed file-change summary returned by Peer RPC `list_changes` (never contains host paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteChangeSummary {
    pub relative_path: String,
    pub additions: usize,
    pub deletions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_preview: Option<String>,
}

impl RemoteChangeSummary {
    /// Converts this sanitized remote change entry into a confirmed [`crate::model::UnifiedDiffFile`]
    /// for right-panel Diff rendering.
    pub fn to_unified_diff_file(&self) -> crate::model::UnifiedDiffFile {
        if let Some(ref preview) = self.diff_preview
            && !preview.trim().is_empty()
        {
            let mut parsed = crate::model::UnifiedDiffFile::from_unified_diff(
                self.relative_path.clone(),
                preview,
                true,
            );
            if parsed.additions == 0 && parsed.deletions == 0 {
                parsed.additions = self.additions;
                parsed.deletions = self.deletions;
            }
            parsed
        } else {
            crate::model::UnifiedDiffFile {
                path: self.relative_path.clone(),
                hunks: Vec::new(),
                additions: self.additions,
                deletions: self.deletions,
                confirmed: true,
            }
        }
    }
}

/// Response returned by Peer RPC `list_changes` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteListChangesResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub changes: Vec<RemoteChangeSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRemoteThreadsParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Lightweight summary of a pending approval or question on a remote paired host (`V3-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePendingInteraction {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub thread_title: String,
    pub harness: HarnessKind,
    pub interaction_id: String,
    pub kind: PendingInteractionKind,
    pub summary: String,
    pub updated_at_ms: i64,
}

/// Strictly typed resolution payload sent by manual desktop UI clicks over `resolve_interaction` (`V3-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteInteractionAction {
    Approval {
        approved: bool,
        #[serde(default)]
        note: Option<String>,
    },
    Question {
        #[serde(default)]
        selected_options: Vec<String>,
        #[serde(default)]
        free_text: Option<String>,
        #[serde(default)]
        cancel: bool,
    },
    MultiQuestion {
        #[serde(default)]
        answers: Vec<crate::model::QuestionPromptAnswer>,
        #[serde(default)]
        cancel: bool,
    },
}

/// Strict request parameters for Peer RPC `resolve_interaction` (`V3-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteResolveInteractionParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    pub interaction_id: String,
    pub action: RemoteInteractionAction,
}

/// Idempotent response returned by Peer RPC `resolve_interaction` (`V3-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteResolveInteractionResponse {
    pub host_id: String,
    pub thread_id: String,
    pub interaction_id: String,
    /// `true` when this call performed the state transition; `false` when already resolved.
    pub resolved: bool,
    /// `true` when `interaction_id` had already been resolved/settled prior to this call.
    pub already_resolved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<InteractionResolution>,
    pub state: ThreadRunState,
    #[serde(default)]
    pub pending_interaction_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<PendingInteractionRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRemoteThreadsResponse {
    pub host_id: String,
    pub threads: Vec<RemoteThreadSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    /// Pending approval/question entries across the returned shared-workspace threads (`V3-06`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<RemotePendingInteraction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadRemoteThreadParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    #[serde(default = "default_read_view")]
    pub view: String,
    #[serde(default)]
    pub at_seq: Option<i64>,
    #[serde(default)]
    pub cursor_seq: Option<i64>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub before_seq: Option<i64>,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

fn default_read_view() -> String {
    "result".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDelegateStartParams {
    pub request_id: String,
    #[serde(default)]
    pub payload_hash: Option<String>,
    pub shared_workspace_id: String,
    pub harness: HarnessKind,
    pub prompt: String,
    #[serde(default)]
    pub parent_thread_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub references: Vec<ThreadReference>,
    #[serde(default)]
    pub watch: bool,
    #[serde(default)]
    pub watch_timeout_ms: Option<i64>,
    #[serde(default)]
    pub worktree_branch: Option<String>,
    #[serde(default)]
    pub worktree_base_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDelegateStartResponse {
    pub host_id: String,
    pub deduplicated: bool,
    pub delegation: DelegationRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDelegateReconcileParams {
    pub request_id: String,
    pub payload_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDelegateReconcileResponse {
    pub host_id: String,
    pub found: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<DelegationRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_thread_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDelegateStatusParams {
    #[serde(default)]
    pub delegation_id: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteThreadSendParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    pub message: String,
    /// Structured inline annotations / quote references carried separately from `message`
    /// so the callee persists clean `UserMessage.content` + structured `annotations` (`WO-120A`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<DraftAnnotation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteThreadCancelParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    #[serde(default)]
    pub delegation_id: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteWatchRegisterParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub target_thread_id: String,
    pub notify_thread_id: String,
    #[serde(default)]
    pub delegation_request_id: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteWatchRegisterResponse {
    pub host_id: String,
    pub watch_id: String,
    pub target_thread_id: String,
    pub already_terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<WatchTerminalOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_cursor_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchTerminalCallbackParams {
    pub target_thread_id: String,
    pub notify_thread_id: String,
    #[serde(default)]
    pub delegation_request_id: Option<String>,
    pub outcome: WatchTerminalOutcome,
    #[serde(default)]
    pub result_cursor_seq: Option<i64>,
    #[serde(default)]
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribeThreadViewParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub tail_limit: Option<usize>,
    #[serde(default)]
    pub queue_capacity: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeThreadViewResponse {
    pub host_id: String,
    pub subscription_id: u64,
    pub thread: RemoteThreadSummary,
    pub snapshot: TranscriptPage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<PendingInteractionRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeThreadViewParams {
    pub subscription_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadTranscriptSnapshotParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub before_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Optional active subscription ID whose server-side `Lagged` marker should be acknowledged
    /// after returning this resync snapshot (`M6-05`).
    #[serde(default)]
    pub ack_subscription_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AuthorizedThreadViewSnapshot {
    pub host_id: String,
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_expires_at_ms: Option<i64>,
    pub thread: RemoteThreadSummary,
    pub snapshot: TranscriptPage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<PendingInteractionRef>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rpc_frame_roundtrip_and_size_bound_enforced() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let req = PeerRpcFrame::Request {
            id: 7,
            method: METHOD_LIST_SHARED_WORKSPACES.into(),
            params: json!({}),
        };
        write_rpc_frame(&mut client, &req).await.expect("write frame");
        let decoded = read_rpc_frame(&mut server)
            .await
            .expect("read frame")
            .expect("some frame");
        assert_eq!(decoded, req);

        // Oversized length prefix must be rejected before allocation.
        let oversized = ((MAX_PEER_RPC_FRAME_BYTES as u32) + 1).to_be_bytes();
        client.write_all(&oversized).await.unwrap();
        client.flush().await.unwrap();
        let err = read_rpc_frame(&mut server)
            .await
            .expect_err("oversized frame must fail");
        assert!(matches!(err, PeerError::InvalidInput(_)));
    }

    #[test]
    fn v3_04_canonical_remote_delegate_payload_hash_distinguishes_model_and_thinking() {
        let base = canonical_remote_delegate_payload_hash("sws-1", HarnessKind::Codex, "check");
        let base_explicit_none = canonical_remote_delegate_payload_hash_with_config(
            "sws-1",
            HarnessKind::Codex,
            "check",
            None,
            None,
        );
        assert_eq!(base, base_explicit_none);

        let with_model_a = canonical_remote_delegate_payload_hash_with_config(
            "sws-1",
            HarnessKind::Codex,
            "check",
            Some("gpt-5.3-codex"),
            Some(ThinkingLevel::High),
        );
        let with_model_b = canonical_remote_delegate_payload_hash_with_config(
            "sws-1",
            HarnessKind::Codex,
            "check",
            Some("gpt-5.2-codex"),
            Some(ThinkingLevel::High),
        );
        let with_thinking_low = canonical_remote_delegate_payload_hash_with_config(
            "sws-1",
            HarnessKind::Codex,
            "check",
            Some("gpt-5.3-codex"),
            Some(ThinkingLevel::Low),
        );
        assert_ne!(base, with_model_a);
        assert_ne!(with_model_a, with_model_b);
        assert_ne!(with_model_a, with_thinking_low);
    }

    #[test]
    fn wo_120a_remote_send_prompt_preserves_structured_annotations() {
        let quote_ref = DraftAnnotation::new("q-1", "msg-1", 0..12, "hello world!", "");
        let ann = DraftAnnotation::new("a-1", "msg-2", 4..16, "retry_policy", "这里需要退避上限");
        let params = RemoteThreadSendParams {
            shared_workspace_id: Some("sws-alpha".into()),
            thread_id: "thr-remote-1".into(),
            message: "请结合引用与批注修改".into(),
            annotations: vec![quote_ref.clone(), ann.clone()],
        };

        let encoded = serde_json::to_string(&params).expect("serialize params with annotations");
        assert!(encoded.contains("\"annotations\""));
        let decoded: RemoteThreadSendParams =
            serde_json::from_str(&encoded).expect("deserialize params with annotations");
        assert_eq!(decoded, params);
        assert_eq!(decoded.annotations.len(), 2);
        assert!(decoded.annotations[0].is_quote_only());
        assert!(!decoded.annotations[1].is_quote_only());

        // Empty annotations must be omitted on the wire for strict compatibility with older peers.
        let plain = RemoteThreadSendParams {
            shared_workspace_id: None,
            thread_id: "thr-remote-2".into(),
            message: "普通消息".into(),
            annotations: Vec::new(),
        };
        let plain_json = serde_json::to_string(&plain).expect("serialize plain params");
        assert!(!plain_json.contains("\"annotations\""));

        // Legacy payload without `annotations` field must still deserialize cleanly.
        let legacy_json = r#"{"shared_workspace_id":"sws-alpha","thread_id":"thr-legacy","message":"hi"}"#;
        let legacy_decoded: RemoteThreadSendParams =
            serde_json::from_str(legacy_json).expect("deserialize legacy params without annotations");
        assert_eq!(legacy_decoded.thread_id, "thr-legacy");
        assert_eq!(legacy_decoded.message, "hi");
        assert!(legacy_decoded.annotations.is_empty());
    }
}
