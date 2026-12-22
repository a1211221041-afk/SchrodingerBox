//! Codex `app-server --stdio` JSON-RPC 2.0 protocol client & event projector (`M1-04`).
//!
//! Verified against local `codex-cli 0.177.0-alpha.2.1` JSON Schema:
//! - Spawns `codex.exe app-server --stdio` inside a Windows Job Object ([`ManagedProcessTree`])
//! - Runs independent reader, writer, and stderr-drain threads connected by bounded `flume`
//!   channels so neither `CoreRuntime` nor GPUI ever blocks on stdio I/O
//! - Implements `initialize` + `initialized`, `model/list`, `thread/start`, `thread/resume`,
//!   `thread/read`, `turn/start`, `turn/interrupt`, and projects all streaming notifications
//! - Answers unhandled server-initiated requests with JSON-RPC `-32601` so the server never stalls
//!   (and exposes a [`ServerRequestHandler`] hook reserved for M1-05)

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use flume::{Receiver, Selector, Sender, TrySendError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::harness::{
    HarnessError, JSONRPC_METHOD_NOT_FOUND, ServerRequestHandler, ServerRequestResponse,
    apply_sanitized_harness_env,
};
use crate::model::{
    ApprovalDetail, ApprovalTargetKind, CODEX_MODE_ASK, CODEX_MODE_AUTO, CODEX_MODE_FULL_ACCESS,
    CodexRateLimitWindow, CodexRateLimitsSnapshot, HarnessKind, InteractionCard,
    InteractionPayload, InteractionResolution, ModelOption, PendingInteractionKind,
    PendingInteractionRef, QuestionDetail, QuestionOption, QuestionPromptItem, ToolCallRecord,
    ToolPayload, ToolStatus, TranscriptItem, UnifiedDiffFile,
};
use crate::process::{JobError, ManagedProcessTree, ProcessJob, discover_codex_binary};
use crate::theme::ToolCategory;

/// Bounded outbound JSON-RPC line queue capacity.
pub const DEFAULT_WRITER_QUEUE_CAPACITY: usize = 256;
/// Bounded high-priority outbound bidirectional reply queue capacity (tool calls & server requests).
pub const DEFAULT_REPLY_QUEUE_CAPACITY: usize = 256;
/// Bounded inbound projected event queue capacity.
pub const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 1024;
/// Default RPC request timeout.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Reliable write timeout for bidirectional server-request / tool-call replies.
const SERVER_REPLY_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Number of recent stderr lines retained for diagnostics without risking pipe deadlock.
const MAX_STDERR_LINES: usize = 32;
/// Monotonic process/connection generation counter for Codex clients (`M4-01`).
static NEXT_CODEX_CONNECTION_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Launch specification for a `codex app-server` subprocess (real binary or test fixture).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexLaunchConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

impl CodexLaunchConfig {
    /// Builds the standard `codex.exe app-server --stdio` launch configuration for `binary_path`.
    pub fn for_binary(binary_path: PathBuf) -> Self {
        Self {
            program: binary_path,
            args: vec!["app-server".to_string(), "--stdio".to_string()],
            cwd: None,
            env: Vec::new(),
        }
    }

    /// Discovers the local `codex.exe` binary via M1-03 precedence and builds its launch config.
    pub fn discover(override_path: Option<&Path>) -> Result<Self, HarnessError> {
        let path = discover_codex_binary(override_path).ok_or_else(|| {
            HarnessError::new(
                "未在本机找到 codex.exe（请通过 --codex-path 或 WORKBENCH_CODEX_PATH 指定路径）",
            )
        })?;
        Ok(Self::for_binary(path))
    }

    /// Inserts or replaces an environment variable passed solely to this Codex subprocess.
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into();
        let value = value.into();
        if let Some((_, existing)) = self.env.iter_mut().find(|(k, _)| *k == key) {
            *existing = value;
        } else {
            self.env.push((key, value));
        }
        self
    }

    /// Merges multiple per-process environment variables into this Codex launch configuration.
    pub fn with_env_vars(mut self, vars: &[(String, String)]) -> Self {
        for (k, v) in vars {
            self = self.with_env(k.clone(), v.clone());
        }
        self
    }
}

/// Response returned by `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeResult {
    pub user_agent: String,
    pub codex_home: String,
    pub platform_family: String,
    pub platform_os: String,
}

/// One model entry returned by `model/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexModelInfo {
    pub id: String,
    pub model: String,
    pub display_name: String,
    pub description: String,
    pub default_reasoning_effort: Option<String>,
    pub supported_reasoning_efforts: Vec<String>,
    #[serde(default)]
    pub supports_image: Option<bool>,
    pub is_default: bool,
    pub hidden: bool,
}

impl CodexModelInfo {
    pub fn to_model_option(&self) -> ModelOption {
        let model_id = if !self.model.trim().is_empty() {
            self.model.clone()
        } else {
            self.id.clone()
        };
        let label = if !self.display_name.trim().is_empty() {
            self.display_name.clone()
        } else {
            model_id.clone()
        };
        ModelOption {
            id: model_id,
            label,
            harness: HarnessKind::Codex,
            context_window_tokens: None,
            supports_image: self.supports_image,
            supported_thinking_levels: crate::harness::codex_supported_thinking_levels(
                &self.supported_reasoning_efforts,
            ),
        }
    }
}

/// Paginated response returned by `model/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelListResult {
    pub data: Vec<CodexModelInfo>,
    pub next_cursor: Option<String>,
}

/// Dynamic client-side function tool specification registered via `thread/start` (`M4-03`).
///
/// Matches `codex app-server` v2 `DynamicToolSpec` (`{ "type": "function", name, description, inputSchema }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodexDynamicToolSpec {
    #[serde(rename = "type", default = "default_dynamic_tool_type")]
    pub tool_type: String,
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(rename = "deferLoading", skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
}

fn default_dynamic_tool_type() -> String {
    "function".to_string()
}

impl CodexDynamicToolSpec {
    pub fn function(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            tool_type: default_dynamic_tool_type(),
            name: name.into(),
            description: description.into(),
            input_schema,
            defer_loading: None,
        }
    }
}

/// Default native `dynamicTools` registered on every new Codex `thread/start` (`M4-03`).
///
/// Caller identity is always bound by the host from the protocol frame's `threadId`;
/// any caller fields supplied inside `arguments` are ignored.
pub fn default_workbench_dynamic_tools() -> Vec<CodexDynamicToolSpec> {
    vec![
        CodexDynamicToolSpec::function(
            "delegate_start",
            "Register a durable, idempotent sub-session delegation request in the workbench. Caller identity is strictly derived from the protocol threadId.",
            json!({
                "type": "object",
                "properties": {
                    "request_id": {
                        "type": "string",
                        "description": "Caller-scoped idempotency key uniquely identifying this delegation attempt."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Task instructions to delegate to the child session."
                    },
                    "harness": {
                        "type": "string",
                        "enum": ["codex", "pi", "agy"],
                        "description": "Target harness for the child session (defaults to codex)."
                    },
                    "model_id": {
                        "type": "string",
                        "description": "Optional target model ID for the delegated child session."
                    },
                    "thinking_level": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high", "xhigh", "max", "ultra"],
                        "description": "Optional reasoning/thinking level for the delegated child session."
                    },
                    "workspace_id": {
                        "type": "string",
                        "description": "Optional target workspace ID (defaults to the caller thread's workspace)."
                    },
                    "target_host_id": {
                        "type": "string",
                        "description": "Optional paired remote peer host ID for cross-host delegation."
                    },
                    "watch": {
                        "type": "boolean",
                        "description": "When true, registers a durable terminal Watch that wakes the caller thread once the delegated child thread finishes."
                    },
                    "watch_timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "description": "Optional absolute Watch timeout in milliseconds (omit to bind the Watch to the child thread lifecycle with no wall-clock timeout; implies watch=true unless watch=false)."
                    },
                    "worktree": {
                        "type": "string",
                        "description": "Optional isolated Git worktree branch name to provision under the managed .worktrees directory (hard-rejected when project worktree_policy is forbid)."
                    },
                    "worktree_branch": {
                        "type": "string",
                        "description": "Alias for worktree specifying the isolated Git worktree branch name."
                    },
                    "worktree_base_ref": {
                        "type": "string",
                        "description": "Optional Git base ref/commit-ish to branch the managed worktree from (requires worktree/worktree_branch)."
                    },
                    "base_ref": {
                        "type": "string",
                        "description": "Alias for worktree_base_ref."
                    }
                },
                "required": ["request_id", "prompt"],
                "additionalProperties": false
            }),
        ),
        CodexDynamicToolSpec::function(
            "delegate_status",
            "Query the status of a delegation request by delegation_id or caller-scoped request_id, or list delegations created by the current thread.",
            json!({
                "type": "object",
                "properties": {
                    "delegation_id": {
                        "type": "string",
                        "description": "Primary delegation record ID."
                    },
                    "request_id": {
                        "type": "string",
                        "description": "Caller-scoped idempotency request_id."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum number of delegation records to return when listing."
                    }
                },
                "additionalProperties": false
            }),
        ),
        CodexDynamicToolSpec::function(
            "thread_read",
            "Read-only access to another workbench thread's latest finalized assistant result or cursor-paginated user/assistant messages from SQLite.",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": {
                        "type": "string",
                        "description": "Local workbench thread ID or canonical thread://<thread_id> URI."
                    },
                    "uri": {
                        "type": "string",
                        "description": "Optional alias for thread_id accepting thread://<thread_id> or thread://<host_id>/<thread_id>."
                    },
                    "view": {
                        "type": "string",
                        "enum": ["result", "messages"],
                        "description": "View mode: 'result' returns the latest committed assistant message (or exact pinned message when at_seq/cursor_seq is provided); 'messages' returns cursor-paginated user/assistant messages."
                    },
                    "at_seq": {
                        "type": "integer",
                        "description": "Exact SQLite item_seq to read as a pinned snapshot with SHA-256 content digest."
                    },
                    "cursor_seq": {
                        "type": "integer",
                        "description": "Alias for at_seq (e.g. result_cursor_seq from a watch wake notice)."
                    },
                    "expected_sha256": {
                        "type": "string",
                        "description": "Optional expected lowercase 64-hex SHA-256 digest of the full message content; returns 409 conflict if the item drifted in place."
                    },
                    "before_seq": {
                        "type": "integer",
                        "description": "Exclusive upper SQLite item_seq cursor for upward pagination in 'messages' view."
                    },
                    "after_seq": {
                        "type": "integer",
                        "description": "Exclusive lower SQLite item_seq cursor for forward incremental pagination in 'messages' view."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum number of messages to return in 'messages' view."
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 32768,
                        "description": "Strict UTF-8 byte budget cap (result defaults to 16384, messages defaults to 32768, max 32768)."
                    }
                },
                "required": ["thread_id"],
                "additionalProperties": false
            }),
        ),
        CodexDynamicToolSpec::function(
            "thread_watch",
            "Register a durable one-shot Watch on a target thread so the caller thread is woken automatically once the target thread reaches terminal state (never triggered by needsInput).",
            json!({
                "type": "object",
                "properties": {
                    "target_thread_id": {
                        "type": "string",
                        "description": "Target thread ID or canonical thread://<thread_id> URI to observe."
                    },
                    "thread_id": {
                        "type": "string",
                        "description": "Alias for target_thread_id."
                    },
                    "uri": {
                        "type": "string",
                        "description": "Alias for target_thread_id accepting thread://<thread_id>."
                    },
                    "notify_thread_id": {
                        "type": "string",
                        "description": "Optional thread ID to wake on completion (defaults to the verified caller thread)."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "description": "Optional absolute watch timeout in milliseconds (omit to bind the Watch to the target thread lifecycle with no wall-clock timeout)."
                    },
                    "delegation_request_id": {
                        "type": "string",
                        "description": "Optional delegation record ID associated with the target thread."
                    }
                },
                "additionalProperties": false
            }),
        ),
        CodexDynamicToolSpec::function(
            "thread_watches",
            "List durable Watches registered in SQLite (defaults to undelivered watches notifying the caller thread).",
            json!({
                "type": "object",
                "properties": {
                    "target_thread_id": {
                        "type": "string",
                        "description": "Optional filter by watched target thread ID."
                    },
                    "thread_id": {
                        "type": "string",
                        "description": "Alias for target_thread_id."
                    },
                    "notify_thread_id": {
                        "type": "string",
                        "description": "Optional filter by notify parent thread ID."
                    },
                    "state": {
                        "type": "string",
                        "enum": [
                            "armed",
                            "pending_delivery",
                            "delivering",
                            "delivered",
                            "timed_out",
                            "cancelled",
                            "undeliverable"
                        ],
                        "description": "Optional filter by Watch lifecycle state."
                    },
                    "include_terminal": {
                        "type": "boolean",
                        "description": "When true, include terminal watches (delivered/timed_out/cancelled/undeliverable)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum number of watches to return."
                    }
                },
                "additionalProperties": false
            }),
        ),
    ]
}

/// Parameters for `thread/start`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThreadStartRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(rename = "approvalPolicy", skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<String>,
    #[serde(rename = "approvalsReviewer", skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    #[serde(rename = "dynamicTools", default, skip_serializing_if = "Vec::is_empty")]
    pub dynamic_tools: Vec<CodexDynamicToolSpec>,
}

/// Response returned by `thread/start`.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadStartResult {
    pub thread_id: String,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub reasoning_effort: Option<String>,
    pub reported_permission_mode: Option<String>,
    pub raw: Value,
}

/// Parameters for `thread/resume`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadResumeRequest {
    pub thread_id: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub exclude_turns: bool,
    pub approval_policy: Option<String>,
    pub approvals_reviewer: Option<String>,
    pub sandbox: Option<String>,
}

/// Response returned by `thread/resume`.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadResumeResult {
    pub thread_id: String,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub reasoning_effort: Option<String>,
    pub reported_permission_mode: Option<String>,
    pub raw: Value,
}

/// Parameters for native Codex `thread/fork` (`V3-19`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThreadForkRequest {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(rename = "approvalPolicy", skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<String>,
    #[serde(rename = "approvalsReviewer", skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    #[serde(rename = "dynamicTools", default, skip_serializing_if = "Vec::is_empty")]
    pub dynamic_tools: Vec<CodexDynamicToolSpec>,
}

/// Response returned by native Codex `thread/fork` (`V3-19`).
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadForkResult {
    pub thread_id: String,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub reasoning_effort: Option<String>,
    pub raw: Value,
}

/// Derives the reported Codex permission mode from a `thread/start` or `thread/resume` response,
/// aligned with Orca `reportedCodexPermissionMode` (`WO-088`, `C-01`).
///
/// Unrecognized combinations return `None` rather than guessing.
pub fn reported_codex_permission_mode(reply: &Value) -> Option<String> {
    let approval = str_field(reply, "approvalPolicy")
        .or_else(|| str_field(reply, "approval_policy"));
    let reviewer = str_field(reply, "approvalsReviewer")
        .or_else(|| str_field(reply, "approvals_reviewer"));
    let sandbox_type = reply.get("sandbox").and_then(|sb| {
        sb.as_str()
            .map(str::to_string)
            .or_else(|| str_field(sb, "type"))
    });
    let read_only = matches!(sandbox_type.as_deref(), Some("readOnly" | "read-only"));
    let workspace = matches!(
        sandbox_type.as_deref(),
        Some("workspaceWrite" | "workspace-write")
    );
    let full = matches!(
        sandbox_type.as_deref(),
        Some("dangerFullAccess" | "danger-full-access")
    );
    if approval.as_deref() == Some("on-request") && reviewer.as_deref() == Some("user") && read_only
    {
        return Some(CODEX_MODE_ASK.to_string());
    }
    if approval.as_deref() == Some("on-request")
        && reviewer.as_deref() == Some("auto_review")
        && workspace
    {
        return Some(CODEX_MODE_AUTO.to_string());
    }
    if full && approval.as_deref() == Some("never") {
        return Some(CODEX_MODE_FULL_ACCESS.to_string());
    }
    if read_only {
        return Some("read-only".to_string());
    }
    None
}

/// Classified `thread/resume` failure category aligned with Orca (`WO-088`, `C-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexResumeErrorKind {
    /// Rollout is archived (`session/thread <id> is archived`); recoverable via `thread/unarchive`.
    Archived,
    /// Thread already has an active writer (`thread <id> already has an active writer`).
    ActiveWriter,
    /// Thread is currently closing (`thread <id> is closing`).
    Closing,
    /// No rollout exists on disk (`no rollout found for thread id <id>`).
    NoRollout,
    /// Any other unclassified error.
    Other,
}

fn extract_thread_token_before(lower_msg: &str, suffix: &str) -> Option<String> {
    let idx = lower_msg.find(suffix)?;
    let prefix = lower_msg[..idx].trim_end();
    let token = prefix.split_whitespace().last()?;
    let preceding = prefix[..prefix.len().saturating_sub(token.len())].trim_end();
    if preceding.ends_with("thread") || preceding.ends_with("session") {
        Some(token.to_string())
    } else {
        None
    }
}

/// Classifies a `thread/resume` error into a structured recovery category (`WO-088`, `C-04`).
pub fn classify_codex_resume_error(err: &HarnessError, thread_id: &str) -> CodexResumeErrorKind {
    let lower = err.message.to_ascii_lowercase();
    let target = thread_id.trim().to_ascii_lowercase();

    if let Some(pos) = lower.find("no rollout found for thread id ") {
        let rest = lower[pos + "no rollout found for thread id ".len()..].trim();
        if target.is_empty() || rest == target || rest.starts_with(&target) {
            return CodexResumeErrorKind::NoRollout;
        }
    }
    if let Some(tok) = extract_thread_token_before(&lower, " is archived")
        && (target.is_empty() || tok == target)
    {
        return CodexResumeErrorKind::Archived;
    }
    if lower.contains("is archived") && (target.is_empty() || lower.contains(&target)) {
        return CodexResumeErrorKind::Archived;
    }
    if let Some(tok) = extract_thread_token_before(&lower, " already has an active writer")
        && (target.is_empty() || tok == target)
    {
        return CodexResumeErrorKind::ActiveWriter;
    }
    if lower.contains("already has an active writer")
        && (target.is_empty() || lower.contains(&target))
    {
        return CodexResumeErrorKind::ActiveWriter;
    }
    if let Some(tok) = extract_thread_token_before(&lower, " is closing")
        && (target.is_empty() || tok == target)
    {
        return CodexResumeErrorKind::Closing;
    }
    if lower.contains("is closing") && (target.is_empty() || lower.contains(&target)) {
        return CodexResumeErrorKind::Closing;
    }
    CodexResumeErrorKind::Other
}

/// Formats a user-facing Chinese error message for a failed `thread/resume` after retries (`WO-088`, `C-04`).
pub fn format_codex_resume_error_message(
    kind: CodexResumeErrorKind,
    err: &HarnessError,
) -> String {
    match kind {
        CodexResumeErrorKind::Archived => {
            format!("该 Codex 会话处于归档状态，自动取消归档重试后仍无法恢复：{}", err.message)
        }
        CodexResumeErrorKind::ActiveWriter => {
            format!(
                "该 Codex 会话正被其他进程或窗口占用（存在活跃写入者），等待重试后仍无法恢复：{}",
                err.message
            )
        }
        CodexResumeErrorKind::Closing => {
            format!("该 Codex 会话正在关闭中，短暂等待重试后仍未就绪：{}", err.message)
        }
        CodexResumeErrorKind::NoRollout => {
            format!("未找到该 Codex 会话的本地 rollout 记录，无法继续恢复：{}", err.message)
        }
        CodexResumeErrorKind::Other => err.message.clone(),
    }
}

/// Returns `true` when a `thread/unarchive` failure simply indicates the rollout was already
/// unarchived elsewhere (`WO-088`, `C-04`).
pub fn is_codex_already_unarchived_error(err: &HarnessError) -> bool {
    err.message
        .to_ascii_lowercase()
        .contains("no archived rollout found for thread id")
}

/// Returns `true` when a `turn/steer` RPC error should gracefully fall back to normal prompt
/// queueing/dispatch (e.g. `-32601` unsupported or `activeTurnNotSteerable` during `compact`, `WO-088`, `C-02`).
pub fn is_codex_steer_fallback_error(err: &HarnessError) -> bool {
    if err.rpc_code == Some(JSONRPC_METHOD_NOT_FOUND) {
        return true;
    }
    let lower = err.message.to_ascii_lowercase();
    lower.contains("method not found")
        || lower.contains("unknown method")
        || lower.contains("activeturnnotsteerable")
        || lower.contains("active turn not steerable")
        || lower.contains("not steerable")
        || lower.contains("compact")
        || lower.contains("expectedturnid")
        || lower.contains("no active turn")
}

/// Returns `true` when a Codex `codexErrorInfo` kind denotes `usageLimitExceeded` (`WO-088`, `C-05`).
pub fn is_codex_usage_limit_exceeded(codex_error_info: Option<&str>) -> bool {
    codex_error_info.is_some_and(|kind| {
        let lower = kind.trim().to_ascii_lowercase();
        lower == "usagelimitexceeded" || lower == "usage_limit_exceeded"
    })
}

/// Incremental update parsed from Codex `account/rateLimits/updated` (`WO-088`, `C-05`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CodexRateLimitsUpdate {
    pub limit_id: Option<String>,
    pub plan_type: Option<String>,
    /// `Some(Some(val))` updates; `Some(None)` clears; `None` leaves unchanged.
    pub rate_limit_reached_type: Option<Option<String>>,
    /// `Some(Some(win))` merges fields into primary; `Some(None)` clears primary; `None` unchanged.
    pub primary: Option<Option<CodexRateLimitWindow>>,
    /// `Some(Some(win))` merges fields into secondary; `Some(None)` clears secondary; `None` unchanged.
    pub secondary: Option<Option<CodexRateLimitWindow>>,
}

impl CodexRateLimitsUpdate {
    /// Merges this incremental update into `target`, preserving omitted window fields like Orca.
    pub fn apply_to(&self, target: &mut CodexRateLimitsSnapshot) {
        if let Some(ref limit_id) = self.limit_id {
            target.limit_id = Some(limit_id.clone());
        }
        if let Some(ref plan_type) = self.plan_type {
            target.plan_type = Some(plan_type.clone());
        }
        if let Some(ref reached) = self.rate_limit_reached_type {
            target.rate_limit_reached_type = reached.clone();
        }
        merge_rate_limit_window(&mut target.primary, &self.primary);
        merge_rate_limit_window(&mut target.secondary, &self.secondary);
    }
}

fn merge_rate_limit_window(
    slot: &mut Option<CodexRateLimitWindow>,
    incoming: &Option<Option<CodexRateLimitWindow>>,
) {
    match incoming {
        None => {}
        Some(None) => *slot = None,
        Some(Some(patch)) => {
            let entry = slot.get_or_insert_with(CodexRateLimitWindow::default);
            if patch.used_percent.is_some() {
                entry.used_percent = patch.used_percent;
            }
            if patch.resets_at.is_some() {
                entry.resets_at = patch.resets_at;
            }
            if patch.window_duration_mins.is_some() {
                entry.window_duration_mins = patch.window_duration_mins;
            }
        }
    }
}

/// Returns `true` when a Codex `thread/fork` error indicates the runtime lacks `thread/fork`
/// support or the source session cannot be forked natively (triggering `ForkMode::ExcerptFallback`).
pub fn is_codex_fork_unsupported_error(err: &HarnessError) -> bool {
    if err.rpc_code == Some(JSONRPC_METHOD_NOT_FOUND) {
        return true;
    }
    let lower = err.message.to_ascii_lowercase();
    lower.contains("method not found")
        || lower.contains("unknown method")
        || lower.contains("unsupported")
        || lower.contains("not implemented")
        || lower.contains("thread not found")
        || lower.contains("not found")
}

/// Parameters for `turn/start`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnStartRequest {
    pub thread_id: String,
    pub input_text: String,
    /// Absolute local image paths sent as Codex `localImage` input items (`V3-14`).
    pub local_images: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub cwd: Option<String>,
    /// Per-turn `approvalPolicy` override (`WO-088`, `C-01`).
    pub approval_policy: Option<String>,
    /// Per-turn `approvalsReviewer` override (`WO-088`, `C-01`).
    pub approvals_reviewer: Option<String>,
    /// Per-turn `sandboxPolicy` JSON object (`{ "type": "readOnly" }` / `{ "type": "dangerFullAccess" }`, `WO-088`, `C-01`).
    pub sandbox_policy: Option<Value>,
}

/// Response returned by `turn/steer` (`WO-088`, `C-02`).
#[derive(Debug, Clone, PartialEq)]
pub struct TurnSteerResult {
    pub turn_id: Option<String>,
    pub raw: Value,
}

/// Builds the Codex `turn/start` `input` array combining optional text and `localImage` items.
pub fn build_codex_turn_input_items(
    input_text: &str,
    local_images: &[String],
) -> Result<Vec<Value>, HarnessError> {
    let mut items = Vec::new();
    if !input_text.trim().is_empty() {
        items.push(json!({
            "type": "text",
            "text": input_text,
            "text_elements": []
        }));
    }
    for path in local_images {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(HarnessError::new("Codex localImage 路径不能为空"));
        }
        items.push(json!({
            "type": "localImage",
            "path": trimmed
        }));
    }
    if items.is_empty() {
        return Err(HarnessError::new("Codex prompt 不能为空（既无正文也无图片附件）"));
    }
    Ok(items)
}

/// Response returned by `turn/start`.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnStartResult {
    pub turn_id: String,
    pub status: String,
    pub raw: Value,
}

/// Terminal or in-progress status reported on a Codex `Turn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexTurnStatus {
    InProgress,
    Completed,
    Interrupted,
    Failed,
}

impl CodexTurnStatus {
    pub fn from_wire(raw: &str) -> Self {
        match raw {
            "completed" => Self::Completed,
            "interrupted" => Self::Interrupted,
            "failed" => Self::Failed,
            _ => Self::InProgress,
        }
    }
}

/// Thread lifecycle status reported by `thread/status/changed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexThreadStatus {
    NotLoaded,
    Idle,
    SystemError,
    Active {
        waiting_on_approval: bool,
        waiting_on_user_input: bool,
    },
}

/// Single file patch entry inside a Codex `fileChange` item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexFileChange {
    pub path: String,
    pub kind: String,
    pub diff: String,
}

/// Parsed Codex `ThreadItem` from `item/started` or `item/completed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexThreadItem {
    UserMessage {
        id: String,
        text: String,
        local_image_paths: Vec<String>,
    },
    AgentMessage {
        id: String,
        text: String,
        phase: Option<String>,
    },
    Reasoning {
        id: String,
        summary: Vec<String>,
        content: Vec<String>,
    },
    CommandExecution {
        id: String,
        command: String,
        cwd: Option<String>,
        status: ToolStatus,
        aggregated_output: Option<String>,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
    },
    FileChange {
        id: String,
        status: ToolStatus,
        changes: Vec<CodexFileChange>,
    },
    McpToolCall {
        id: String,
        server: String,
        tool: String,
        status: ToolStatus,
        output_text: Option<String>,
        error_message: Option<String>,
        duration_ms: Option<u64>,
    },
    DynamicToolCall {
        id: String,
        tool: String,
        status: ToolStatus,
        output_text: Option<String>,
        duration_ms: Option<u64>,
    },
    WebSearch {
        id: String,
        query: String,
    },
    CollabAgentToolCall {
        id: String,
        tool: String,
        prompt: Option<String>,
        status: ToolStatus,
    },
    Other {
        id: String,
        item_type: String,
        summary: String,
        detail: String,
    },
}

impl CodexThreadItem {
    pub fn id(&self) -> &str {
        match self {
            Self::UserMessage { id, .. }
            | Self::AgentMessage { id, .. }
            | Self::Reasoning { id, .. }
            | Self::CommandExecution { id, .. }
            | Self::FileChange { id, .. }
            | Self::McpToolCall { id, .. }
            | Self::DynamicToolCall { id, .. }
            | Self::WebSearch { id, .. }
            | Self::CollabAgentToolCall { id, .. }
            | Self::Other { id, .. } => id.as_str(),
        }
    }

    /// Concise live action summary shown in the sidebar & info hero while running.
    pub fn running_action_summary(&self) -> Option<String> {
        match self {
            Self::CommandExecution { command, .. } => Some(format!("执行命令：{command}")),
            Self::FileChange { changes, .. } => {
                if let Some(first) = changes.first() {
                    if changes.len() > 1 {
                        Some(format!("编辑 {} 等 {} 个文件", first.path, changes.len()))
                    } else {
                        Some(format!("编辑 {}", first.path))
                    }
                } else {
                    Some("应用文件改动…".to_string())
                }
            }
            Self::Reasoning { summary, .. } => summary
                .last()
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!("思考：{}", s.trim()))
                .or_else(|| Some("正在思考…".to_string())),
            Self::WebSearch { query, .. } => Some(format!("检索：{query}")),
            Self::McpToolCall { server, tool, .. } => Some(format!("调用 MCP {server}/{tool}")),
            Self::DynamicToolCall { tool, .. } => Some(format!("调用工具：{tool}")),
            Self::CollabAgentToolCall { tool, .. } => Some(format!("子代理：{tool}")),
            Self::AgentMessage { .. } => Some("正在生成回复…".to_string()),
            Self::Other { item_type, .. } if item_type == "contextCompaction" => {
                Some("正在压缩上下文…".to_string())
            }
            Self::UserMessage { .. } | Self::Other { .. } => None,
        }
    }

    /// Projects this Codex wire item into our persistence-ready [`TranscriptItem`].
    ///
    /// Returns `None` for `userMessage` (already persisted by `SubmitPrompt`) and empty noise items.
    pub fn to_transcript_item(
        &self,
        completed: bool,
        accumulated_text: Option<&str>,
    ) -> Option<TranscriptItem> {
        match self {
            Self::UserMessage { .. } => None,
            Self::AgentMessage { id, text, .. } => {
                let final_text = if !text.is_empty() {
                    text.as_str()
                } else {
                    accumulated_text.unwrap_or("")
                };
                Some(TranscriptItem::assistant(
                    id.clone(),
                    final_text,
                    "刚刚",
                    !completed,
                ))
            }
            Self::Reasoning {
                id,
                summary,
                content,
            } => {
                let mut detail_parts = Vec::new();
                if !summary.is_empty() {
                    detail_parts.push(summary.join("\n"));
                }
                if !content.is_empty() {
                    detail_parts.push(content.join("\n"));
                }
                let detail = if !detail_parts.is_empty() {
                    detail_parts.join("\n\n")
                } else {
                    accumulated_text.unwrap_or("").to_string()
                };
                let headline = summary
                    .first()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("思考：{s}"))
                    .unwrap_or_else(|| {
                        if completed {
                            "已完成思考".to_string()
                        } else {
                            "正在思考…".to_string()
                        }
                    });
                Some(TranscriptItem::tool_call(ToolCallRecord {
                    id: id.clone(),
                    category: ToolCategory::Agent,
                    tool_name: "reasoning".to_string(),
                    summary: headline,
                    status: if completed {
                        ToolStatus::Succeeded
                    } else {
                        ToolStatus::Running
                    },
                    line_count: None,
                    duration_ms: None,
                    payload: ToolPayload::Text { detail },
                    expanded: false,
                }))
            }
            Self::CommandExecution {
                id,
                command,
                cwd,
                status,
                aggregated_output,
                exit_code,
                duration_ms,
            } => {
                let output = aggregated_output
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or(accumulated_text)
                    .unwrap_or("")
                    .to_string();
                let resolved_status = if completed && *status == ToolStatus::Running {
                    if exit_code.unwrap_or(0) == 0 {
                        ToolStatus::Succeeded
                    } else {
                        ToolStatus::Failed
                    }
                } else {
                    *status
                };
                Some(TranscriptItem::tool_call(ToolCallRecord {
                    id: id.clone(),
                    category: ToolCategory::Exec,
                    tool_name: "bash".to_string(),
                    summary: if command.trim().is_empty() {
                        "执行命令".to_string()
                    } else {
                        crate::model::sanitize_single_line_summary(command)
                    },
                    status: resolved_status,
                    line_count: None,
                    duration_ms: *duration_ms,
                    payload: ToolPayload::Command {
                        command: command.clone(),
                        output,
                        exit_code: *exit_code,
                        cwd: cwd.clone(),
                    },
                    expanded: false,
                }))
            }
            Self::FileChange {
                id,
                status,
                changes,
            } => {
                let resolved_status = if completed && *status == ToolStatus::Running {
                    ToolStatus::Succeeded
                } else {
                    *status
                };
                let confirmed = completed && resolved_status == ToolStatus::Succeeded;
                let files: Vec<UnifiedDiffFile> = changes
                    .iter()
                    .map(|c| UnifiedDiffFile::from_unified_diff(c.path.clone(), &c.diff, confirmed))
                    .collect();
                let summary = match files.as_slice() {
                    [] => "文件改动".to_string(),
                    [single] => format!("修改 {}", single.path),
                    [first, rest @ ..] => format!("修改 {} 等 {} 个文件", first.path, rest.len() + 1),
                };
                let payload = if !files.is_empty() {
                    ToolPayload::Diff { files }
                } else {
                    ToolPayload::Text {
                        detail: accumulated_text.unwrap_or("").to_string(),
                    }
                };
                Some(TranscriptItem::tool_call(ToolCallRecord {
                    id: id.clone(),
                    category: ToolCategory::Edit,
                    tool_name: "edit".to_string(),
                    summary,
                    status: resolved_status,
                    line_count: None,
                    duration_ms: None,
                    payload,
                    expanded: false,
                }))
            }
            Self::McpToolCall {
                id,
                server,
                tool,
                status,
                output_text,
                error_message,
                duration_ms,
            } => {
                let detail = error_message
                    .as_deref()
                    .or(output_text.as_deref())
                    .or(accumulated_text)
                    .unwrap_or("")
                    .to_string();
                let resolved_status = if completed && *status == ToolStatus::Running {
                    if error_message.is_some() {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Succeeded
                    }
                } else {
                    *status
                };
                Some(TranscriptItem::tool_call(ToolCallRecord {
                    id: id.clone(),
                    category: ToolCategory::Agent,
                    tool_name: format!("mcp:{server}"),
                    summary: format!("{server} · {tool}"),
                    status: resolved_status,
                    line_count: None,
                    duration_ms: *duration_ms,
                    payload: ToolPayload::Text { detail },
                    expanded: false,
                }))
            }
            Self::DynamicToolCall {
                id,
                tool,
                status,
                output_text,
                duration_ms,
            } => {
                let detail = output_text
                    .as_deref()
                    .or(accumulated_text)
                    .unwrap_or("")
                    .to_string();
                let resolved_status = if completed && *status == ToolStatus::Running {
                    ToolStatus::Succeeded
                } else {
                    *status
                };
                Some(TranscriptItem::tool_call(ToolCallRecord {
                    id: id.clone(),
                    category: classify_tool_category(tool),
                    tool_name: tool.clone(),
                    summary: format!("调用工具 {tool}"),
                    status: resolved_status,
                    line_count: None,
                    duration_ms: *duration_ms,
                    payload: ToolPayload::Text { detail },
                    expanded: false,
                }))
            }
            Self::WebSearch { id, query } => Some(TranscriptItem::tool_call(ToolCallRecord {
                id: id.clone(),
                category: ToolCategory::Web,
                tool_name: "web".to_string(),
                summary: format!("搜索：{query}"),
                status: if completed {
                    ToolStatus::Succeeded
                } else {
                    ToolStatus::Running
                },
                line_count: None,
                duration_ms: None,
                payload: ToolPayload::Text {
                    detail: format!("query: {query}"),
                },
                expanded: false,
            })),
            Self::CollabAgentToolCall {
                id,
                tool,
                prompt,
                status,
            } => Some(TranscriptItem::tool_call(ToolCallRecord {
                id: id.clone(),
                category: ToolCategory::Agent,
                tool_name: "agent".to_string(),
                summary: format!("子代理 · {tool}"),
                status: if completed && *status == ToolStatus::Running {
                    ToolStatus::Succeeded
                } else {
                    *status
                },
                line_count: None,
                duration_ms: None,
                payload: ToolPayload::Text {
                    detail: prompt.clone().unwrap_or_default(),
                },
                expanded: false,
            })),
            Self::Other {
                id,
                item_type,
                summary,
                detail,
            } => {
                if item_type == "contextCompaction" {
                    return Some(TranscriptItem::system_notice(
                        id.clone(),
                        "Codex 已完成上下文压缩。",
                        "刚刚",
                    ));
                }
                Some(TranscriptItem::tool_call(ToolCallRecord {
                    id: id.clone(),
                    category: ToolCategory::Agent,
                    tool_name: item_type.clone(),
                    summary: summary.clone(),
                    status: if completed {
                        ToolStatus::Succeeded
                    } else {
                        ToolStatus::Running
                    },
                    line_count: None,
                    duration_ms: None,
                    payload: ToolPayload::Text {
                        detail: detail.clone(),
                    },
                    expanded: false,
                }))
            }
        }
    }
}

/// Single selectable option inside a Codex `item/tool/requestUserInput` question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexUserInputOption {
    pub label: String,
    pub description: String,
}

/// Single structured question inside a Codex `item/tool/requestUserInput` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexUserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub is_other: bool,
    pub is_secret: bool,
    pub options: Vec<CodexUserInputOption>,
}

/// Canonical string key for a JSON-RPC `RequestId` (`int64 | string`) preventing number/string collisions.
pub fn request_id_key(id: &Value) -> String {
    if let Some(n) = id.as_i64() {
        format!("i:{n}")
    } else if let Some(u) = id.as_u64() {
        format!("i:{u}")
    } else if let Some(s) = id.as_str() {
        format!("s:{s}")
    } else {
        format!("v:{id}")
    }
}

/// All interactive bidirectional `ServerRequest` variants supported by `codex-cli 0.177.0` (`M1-05`).
#[derive(Debug, Clone, PartialEq)]
pub enum CodexServerRequestKind {
    CommandExecutionApproval {
        legacy: bool,
        turn_id: Option<String>,
        item_id: String,
        approval_id: Option<String>,
        command: Option<String>,
        cwd: Option<String>,
        reason: Option<String>,
    },
    FileChangeApproval {
        legacy: bool,
        turn_id: Option<String>,
        item_id: String,
        reason: Option<String>,
        grant_root: Option<String>,
        preview_files: Vec<UnifiedDiffFile>,
    },
    ToolRequestUserInput {
        turn_id: String,
        item_id: String,
        is_blocking: bool,
        questions: Vec<CodexUserInputQuestion>,
    },
    McpServerElicitation {
        turn_id: Option<String>,
        server_name: String,
        mode: String,
        message: String,
        url: Option<String>,
        elicitation_id: Option<String>,
        requested_schema: Option<Value>,
        meta_reason: Option<String>,
    },
    PermissionsApproval {
        turn_id: String,
        item_id: String,
        cwd: String,
        reason: Option<String>,
        permissions: Value,
    },
}

/// Parsed interactive Codex `ServerRequest` queued for user action and single-response reply.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexServerRequest {
    pub request_id: Value,
    pub request_key: String,
    pub method: String,
    pub thread_id: String,
    pub kind: CodexServerRequestKind,
}

/// Inbound `item/tool/call` server request routed to host dynamic tool execution (`M4-03`).
#[derive(Debug, Clone, PartialEq)]
pub struct CodexDynamicToolCallRequest {
    pub connection_generation: u64,
    pub request_id: Value,
    pub request_key: String,
    pub thread_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub namespace: Option<String>,
    pub tool: String,
    pub arguments: Value,
}

/// One structured output item inside `DynamicToolCallResponse.contentItems`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum CodexDynamicToolOutputItem {
    #[serde(rename = "inputText")]
    InputText { text: String },
}

/// Wire response returned for `item/tool/call` (`DynamicToolCallResponse`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexDynamicToolCallResponse {
    #[serde(rename = "contentItems")]
    pub content_items: Vec<CodexDynamicToolOutputItem>,
    pub success: bool,
}

impl CodexDynamicToolCallResponse {
    pub fn ok_text(text: impl Into<String>) -> Self {
        Self {
            content_items: vec![CodexDynamicToolOutputItem::InputText { text: text.into() }],
            success: true,
        }
    }

    pub fn ok_json(value: &Value) -> Self {
        Self::ok_text(serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string()))
    }

    pub fn err_text(message: impl Into<String>) -> Self {
        Self {
            content_items: vec![CodexDynamicToolOutputItem::InputText {
                text: message.into(),
            }],
            success: false,
        }
    }

    pub fn err_json(value: &Value) -> Self {
        Self::err_text(serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string()))
    }
}

/// Classification result of any inbound `codex app-server` JSON-RPC `ServerRequest`.
#[derive(Debug, Clone, PartialEq)]
pub enum CodexServerRequestDispatch {
    /// Supported interactive request mapped to an inline approval/question/confirmation card.
    Interactive(Box<CodexServerRequest>),
    /// Supported native dynamic tool invocation (`item/tool/call`).
    DynamicToolCall(Box<CodexDynamicToolCallRequest>),
    /// Explicitly unsupported or unknown method; must immediately receive JSON-RPC `-32601`.
    Unsupported {
        method: String,
        thread_id: Option<String>,
        reason: String,
    },
}

impl CodexServerRequest {
    /// Associated turn ID if the protocol method carries one.
    pub fn turn_id(&self) -> Option<&str> {
        match &self.kind {
            CodexServerRequestKind::CommandExecutionApproval { turn_id, .. }
            | CodexServerRequestKind::FileChangeApproval { turn_id, .. }
            | CodexServerRequestKind::McpServerElicitation { turn_id, .. } => turn_id.as_deref(),
            CodexServerRequestKind::ToolRequestUserInput { turn_id, .. }
            | CodexServerRequestKind::PermissionsApproval { turn_id, .. } => Some(turn_id.as_str()),
        }
    }

    /// Associated tool/item ID if the protocol method carries one.
    pub fn item_id(&self) -> Option<&str> {
        match &self.kind {
            CodexServerRequestKind::CommandExecutionApproval { item_id, .. }
            | CodexServerRequestKind::FileChangeApproval { item_id, .. }
            | CodexServerRequestKind::ToolRequestUserInput { item_id, .. }
            | CodexServerRequestKind::PermissionsApproval { item_id, .. } => Some(item_id.as_str()),
            CodexServerRequestKind::McpServerElicitation { .. } => None,
        }
    }

    /// Builds an inline [`InteractionCard`] and matching [`PendingInteractionRef`] for the UI/SQLite.
    pub fn to_interaction_card(
        &self,
        interaction_id: String,
        fallback_preview_files: Vec<UnifiedDiffFile>,
    ) -> (InteractionCard, PendingInteractionRef) {
        match &self.kind {
            CodexServerRequestKind::CommandExecutionApproval {
                item_id,
                command,
                cwd,
                reason,
                ..
            } => {
                let cmd_display = command
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("执行受限命令");
                let summary = format!("批准执行 {cmd_display}");
                let card = InteractionCard {
                    id: interaction_id.clone(),
                    related_tool_id: (!item_id.is_empty()).then(|| item_id.clone()),
                    title: "执行命令审批".to_string(),
                    summary: summary.clone(),
                    payload: InteractionPayload::Approval(ApprovalDetail {
                        target: ApprovalTargetKind::Command,
                        command: command.clone(),
                        cwd: cwd.clone(),
                        diff_files: Vec::new(),
                        reason: reason.clone(),
                    }),
                    resolution: None,
                };
                let pending = PendingInteractionRef {
                    id: interaction_id,
                    kind: PendingInteractionKind::Approval,
                    summary,
                };
                (card, pending)
            }
            CodexServerRequestKind::FileChangeApproval {
                item_id,
                reason,
                grant_root,
                preview_files,
                ..
            } => {
                let mut diff_files = if !preview_files.is_empty() {
                    preview_files.clone()
                } else {
                    fallback_preview_files
                };
                for file in &mut diff_files {
                    // Pending approval previews must never be marked confirmed.
                    file.confirmed = false;
                }
                let summary = match diff_files.as_slice() {
                    [] => match grant_root.as_deref() {
                        Some(root) if !root.trim().is_empty() => {
                            format!("批准写入目录 {root}")
                        }
                        _ => "批准应用文件改动".to_string(),
                    },
                    [single] => format!("批准修改 {}", single.path),
                    [first, rest @ ..] => {
                        format!("批准修改 {} 等 {} 个文件", first.path, rest.len() + 1)
                    }
                };
                let composed_reason = match (reason.as_deref(), grant_root.as_deref()) {
                    (Some(r), Some(root)) if !r.trim().is_empty() && !root.trim().is_empty() => {
                        Some(format!("{r}（申请写入范围：{root}）"))
                    }
                    (Some(r), _) if !r.trim().is_empty() => Some(r.to_string()),
                    (_, Some(root)) if !root.trim().is_empty() => {
                        Some(format!("申请写入目录范围：{root}"))
                    }
                    _ => None,
                };
                let card = InteractionCard {
                    id: interaction_id.clone(),
                    related_tool_id: (!item_id.is_empty()).then(|| item_id.clone()),
                    title: "文件改动审批".to_string(),
                    summary: summary.clone(),
                    payload: InteractionPayload::Approval(ApprovalDetail {
                        target: ApprovalTargetKind::FileChange,
                        command: None,
                        cwd: grant_root.clone(),
                        diff_files,
                        reason: composed_reason,
                    }),
                    resolution: None,
                };
                let pending = PendingInteractionRef {
                    id: interaction_id,
                    kind: PendingInteractionKind::Approval,
                    summary,
                };
                (card, pending)
            }
            CodexServerRequestKind::ToolRequestUserInput {
                item_id, questions, ..
            } => {
                let (title, prompt, multi_select, options, allow_free_text, prompts) =
                    if let [single] = questions.as_slice() {
                        let title = if single.header.trim().is_empty() {
                            "需要你回答问题".to_string()
                        } else {
                            single.header.clone()
                        };
                        let options: Vec<QuestionOption> = single
                            .options
                            .iter()
                            .enumerate()
                            .map(|(idx, opt)| QuestionOption {
                                id: format!("opt-{idx}"),
                                label: opt.label.clone(),
                                description: (!opt.description.trim().is_empty())
                                    .then(|| opt.description.clone()),
                            })
                            .collect();
                        let allow_free_text = single.is_other || options.is_empty();
                        (
                            title,
                            single.question.clone(),
                            false,
                            options,
                            allow_free_text,
                            Vec::new(),
                        )
                    } else {
                        let title = questions
                            .first()
                            .map(|q| q.header.clone())
                            .filter(|h| !h.trim().is_empty())
                            .unwrap_or_else(|| "需要你确认多项信息".to_string());
                        let prompt = questions
                            .iter()
                            .enumerate()
                            .map(|(qi, q)| format!("{}. [{}] {}", qi + 1, q.header, q.question))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let prompts: Vec<QuestionPromptItem> = questions
                            .iter()
                            .enumerate()
                            .map(|(qi, q)| {
                                let opts: Vec<QuestionOption> = q
                                    .options
                                    .iter()
                                    .enumerate()
                                    .map(|(oi, opt)| QuestionOption {
                                        id: format!("q{qi}-opt-{oi}"),
                                        label: opt.label.clone(),
                                        description: (!opt.description.trim().is_empty())
                                            .then(|| opt.description.clone()),
                                    })
                                    .collect();
                                let allow_free_text = q.is_other || opts.is_empty();
                                QuestionPromptItem {
                                    id: q.id.clone(),
                                    header: q.header.clone(),
                                    question: q.question.clone(),
                                    is_multi_select: false,
                                    options: opts,
                                    allow_free_text,
                                    multiline: false,
                                    free_text_placeholder: Some(if q.is_secret {
                                        "输入补充回答…".to_string()
                                    } else {
                                        "输入自定义回答或补充说明…".to_string()
                                    }),
                                    selected_option_ids: Vec::new(),
                                    draft_free_text: String::new(),
                                }
                            })
                            .collect();
                        (title, prompt, false, Vec::new(), false, prompts)
                    };

                let summary = if prompt.trim().is_empty() {
                    title.clone()
                } else {
                    prompt.lines().next().unwrap_or(&title).trim().to_string()
                };
                let card = InteractionCard {
                    id: interaction_id.clone(),
                    related_tool_id: (!item_id.is_empty()).then(|| item_id.clone()),
                    title,
                    summary: summary.clone(),
                    payload: InteractionPayload::Question(QuestionDetail {
                        prompt,
                        multi_select,
                        options,
                        allow_free_text,
                        multiline: false,
                        free_text_placeholder: Some(if questions.iter().any(|q| q.is_secret) {
                            "输入补充回答…".to_string()
                        } else {
                            "输入自定义回答或补充说明…".to_string()
                        }),
                        draft_selected: Vec::new(),
                        draft_free_text: String::new(),
                        prompts,
                    }),
                    resolution: None,
                };
                let pending = PendingInteractionRef {
                    id: interaction_id,
                    kind: PendingInteractionKind::Question,
                    summary,
                };
                (card, pending)
            }
            CodexServerRequestKind::McpServerElicitation {
                server_name,
                mode,
                message,
                url,
                meta_reason,
                ..
            } => {
                let mut reason_parts = Vec::new();
                if !message.trim().is_empty() {
                    reason_parts.push(message.trim().to_string());
                }
                if let Some(r) = meta_reason.as_deref()
                    && !r.trim().is_empty()
                    && r.trim() != message.trim()
                {
                    reason_parts.push(r.trim().to_string());
                }
                if let Some(u) = url.as_deref()
                    && !u.trim().is_empty()
                {
                    reason_parts.push(format!("链接：{u}"));
                }
                reason_parts.push(format!("MCP 服务：{server_name}（模式：{mode}）"));

                let title = format!("MCP 确认 · {server_name}");
                let summary = if !message.trim().is_empty() {
                    message.trim().to_string()
                } else {
                    format!("确认 MCP 服务 {server_name} 的请求")
                };
                let card = InteractionCard {
                    id: interaction_id.clone(),
                    related_tool_id: None,
                    title,
                    summary: summary.clone(),
                    payload: InteractionPayload::Approval(ApprovalDetail {
                        target: ApprovalTargetKind::Elicitation,
                        command: None,
                        cwd: None,
                        diff_files: Vec::new(),
                        reason: Some(reason_parts.join("\n")),
                    }),
                    resolution: None,
                };
                let pending = PendingInteractionRef {
                    id: interaction_id,
                    kind: PendingInteractionKind::Approval,
                    summary,
                };
                (card, pending)
            }
            CodexServerRequestKind::PermissionsApproval {
                item_id,
                cwd,
                reason,
                permissions,
                ..
            } => {
                let perm_summary = summarize_permission_profile(permissions);
                let mut reason_parts = Vec::new();
                if let Some(r) = reason.as_deref()
                    && !r.trim().is_empty()
                {
                    reason_parts.push(r.trim().to_string());
                }
                if !perm_summary.is_empty() {
                    reason_parts.push(format!("申请权限：{perm_summary}"));
                }
                if !cwd.trim().is_empty() {
                    reason_parts.push(format!("工作目录：{cwd}"));
                }
                let summary = if !perm_summary.is_empty() {
                    format!("授予权限：{perm_summary}")
                } else {
                    "确认附加沙箱权限请求".to_string()
                };
                let card = InteractionCard {
                    id: interaction_id.clone(),
                    related_tool_id: (!item_id.is_empty()).then(|| item_id.clone()),
                    title: "附加权限确认".to_string(),
                    summary: summary.clone(),
                    payload: InteractionPayload::Approval(ApprovalDetail {
                        target: ApprovalTargetKind::Permissions,
                        command: None,
                        cwd: (!cwd.trim().is_empty()).then(|| cwd.clone()),
                        diff_files: Vec::new(),
                        reason: (!reason_parts.is_empty()).then(|| reason_parts.join("\n")),
                    }),
                    resolution: None,
                };
                let pending = PendingInteractionRef {
                    id: interaction_id,
                    kind: PendingInteractionKind::Approval,
                    summary,
                };
                (card, pending)
            }
        }
    }

    /// Builds the exact `codex-cli 0.177.0` JSON-RPC response payload for `resolution`.
    pub fn build_response(&self, resolution: &InteractionResolution) -> ServerRequestResponse {
        match &self.kind {
            CodexServerRequestKind::CommandExecutionApproval { legacy, .. } => {
                if *legacy {
                    match resolution {
                        InteractionResolution::Approved { .. }
                            if resolution.is_approved_for_session() =>
                        {
                            ServerRequestResponse::Result(json!({
                                "decision": "approved_for_session"
                            }))
                        }
                        InteractionResolution::Approved { .. } => {
                            ServerRequestResponse::Result(json!({ "decision": "approved" }))
                        }
                        InteractionResolution::Rejected { note } => {
                            let rejection = note
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or("用户拒绝执行命令");
                            ServerRequestResponse::Result(json!({
                                "decision": { "denied": { "rejection": rejection } }
                            }))
                        }
                        InteractionResolution::Cancelled
                        | InteractionResolution::Settled { .. }
                        | InteractionResolution::Submitted { .. }
                        | InteractionResolution::SubmittedMulti { .. } => {
                            ServerRequestResponse::Result(json!({ "decision": "abort" }))
                        }
                    }
                } else {
                    let decision = match resolution {
                        InteractionResolution::Approved { .. }
                            if resolution.is_approved_for_session() =>
                        {
                            "acceptForSession"
                        }
                        InteractionResolution::Approved { .. } => "accept",
                        InteractionResolution::Rejected { .. } => "decline",
                        InteractionResolution::Cancelled
                        | InteractionResolution::Settled { .. }
                        | InteractionResolution::Submitted { .. }
                        | InteractionResolution::SubmittedMulti { .. } => "cancel",
                    };
                    ServerRequestResponse::Result(json!({ "decision": decision }))
                }
            }
            CodexServerRequestKind::FileChangeApproval { legacy, .. } => {
                if *legacy {
                    match resolution {
                        InteractionResolution::Approved { .. }
                            if resolution.is_approved_for_session() =>
                        {
                            ServerRequestResponse::Result(json!({
                                "decision": "approved_for_session"
                            }))
                        }
                        InteractionResolution::Approved { .. } => {
                            ServerRequestResponse::Result(json!({ "decision": "approved" }))
                        }
                        InteractionResolution::Rejected { note } => {
                            let rejection = note
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or("用户拒绝应用文件补丁");
                            ServerRequestResponse::Result(json!({
                                "decision": { "denied": { "rejection": rejection } }
                            }))
                        }
                        InteractionResolution::Cancelled
                        | InteractionResolution::Settled { .. }
                        | InteractionResolution::Submitted { .. }
                        | InteractionResolution::SubmittedMulti { .. } => {
                            ServerRequestResponse::Result(json!({ "decision": "abort" }))
                        }
                    }
                } else {
                    let decision = match resolution {
                        InteractionResolution::Approved { .. }
                            if resolution.is_approved_for_session() =>
                        {
                            "acceptForSession"
                        }
                        InteractionResolution::Approved { .. } => "accept",
                        InteractionResolution::Rejected { .. } => "decline",
                        InteractionResolution::Cancelled
                        | InteractionResolution::Settled { .. }
                        | InteractionResolution::Submitted { .. }
                        | InteractionResolution::SubmittedMulti { .. } => "cancel",
                    };
                    ServerRequestResponse::Result(json!({ "decision": decision }))
                }
            }
            CodexServerRequestKind::ToolRequestUserInput { questions, .. } => match resolution {
                InteractionResolution::Submitted {
                    selected_options,
                    free_text,
                } => {
                    let mut answers_map = serde_json::Map::new();
                    let trimmed_free = free_text
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());

                    if let [single] = questions.as_slice() {
                        let mut values: Vec<String> = selected_options
                            .iter()
                            .map(|opt_id| {
                                opt_id
                                    .strip_prefix("opt-")
                                    .and_then(|n| n.parse::<usize>().ok())
                                    .and_then(|idx| single.options.get(idx))
                                    .map(|o| o.label.clone())
                                    .unwrap_or_else(|| opt_id.clone())
                            })
                            .collect();
                        if let Some(text) = trimmed_free {
                            values.push(text.to_string());
                        }
                        answers_map.insert(single.id.clone(), json!({ "answers": values }));
                    } else {
                        let mut per_question: Vec<Vec<String>> = vec![Vec::new(); questions.len()];
                        for opt_id in selected_options {
                            if let Some((q_part, o_part)) = opt_id.split_once("-opt-")
                                && let Some(qi) =
                                    q_part.strip_prefix('q').and_then(|n| n.parse::<usize>().ok())
                                && let Ok(oi) = o_part.parse::<usize>()
                                && let Some(q) = questions.get(qi)
                                && let Some(opt) = q.options.get(oi)
                            {
                                per_question[qi].push(opt.label.clone());
                            }
                        }
                        if let Some(text) = trimmed_free {
                            let target_qi = questions
                                .iter()
                                .position(|q| q.is_other || q.options.is_empty())
                                .unwrap_or_else(|| questions.len().saturating_sub(1));
                            if let Some(bucket) = per_question.get_mut(target_qi) {
                                bucket.push(text.to_string());
                            }
                        }
                        for (q, vals) in questions.iter().zip(per_question) {
                            answers_map.insert(q.id.clone(), json!({ "answers": vals }));
                        }
                    }

                    ServerRequestResponse::Result(json!({ "answers": answers_map }))
                }
                InteractionResolution::SubmittedMulti { answers } => {
                    let mut answers_map = serde_json::Map::new();
                    for (qi, q) in questions.iter().enumerate() {
                        let mut values: Vec<String> = Vec::new();
                        if let Some(ans) = answers
                            .iter()
                            .find(|a| a.prompt_id == q.id)
                            .or_else(|| answers.get(qi))
                        {
                            for opt_id in &ans.selected_options {
                                let label = opt_id
                                    .split_once("-opt-")
                                    .and_then(|(_, o_part)| o_part.parse::<usize>().ok())
                                    .or_else(|| {
                                        opt_id
                                            .strip_prefix("opt-")
                                            .and_then(|n| n.parse::<usize>().ok())
                                    })
                                    .and_then(|oi| q.options.get(oi))
                                    .map(|o| o.label.clone())
                                    .unwrap_or_else(|| opt_id.clone());
                                values.push(label);
                            }
                            if let Some(text) = ans
                                .free_text
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                values.push(text.to_string());
                            }
                        }
                        answers_map.insert(q.id.clone(), json!({ "answers": values }));
                    }
                    ServerRequestResponse::Result(json!({ "answers": answers_map }))
                }
                InteractionResolution::Cancelled
                | InteractionResolution::Settled { .. }
                | InteractionResolution::Rejected { .. }
                | InteractionResolution::Approved { .. } => {
                    ServerRequestResponse::Result(json!({ "answers": {} }))
                }
            },
            CodexServerRequestKind::McpServerElicitation {
                mode,
                requested_schema,
                ..
            } => match resolution {
                InteractionResolution::Approved { .. } => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("action".to_string(), json!("accept"));
                    if mode != "url" {
                        let content =
                            extract_elicitation_default_content(requested_schema.as_ref());
                        obj.insert("content".to_string(), content);
                    }
                    if resolution.is_approved_for_session() {
                        obj.insert("_meta".to_string(), json!({ "persist": "session" }));
                    }
                    ServerRequestResponse::Result(Value::Object(obj))
                }
                InteractionResolution::Rejected { .. } => {
                    ServerRequestResponse::Result(json!({ "action": "decline" }))
                }
                InteractionResolution::Cancelled
                | InteractionResolution::Settled { .. }
                | InteractionResolution::Submitted { .. }
                | InteractionResolution::SubmittedMulti { .. } => {
                    ServerRequestResponse::Result(json!({ "action": "cancel" }))
                }
            },
            CodexServerRequestKind::PermissionsApproval { permissions, .. } => match resolution {
                InteractionResolution::Approved { .. } => {
                    let granted = if permissions.is_object() {
                        permissions.clone()
                    } else {
                        json!({})
                    };
                    let scope = if resolution.is_approved_for_session() {
                        "session"
                    } else {
                        "turn"
                    };
                    ServerRequestResponse::Result(json!({
                        "permissions": granted,
                        "scope": scope,
                    }))
                }
                InteractionResolution::Rejected { .. }
                | InteractionResolution::Cancelled
                | InteractionResolution::Settled { .. }
                | InteractionResolution::Submitted { .. }
                | InteractionResolution::SubmittedMulti { .. } => ServerRequestResponse::Result(json!({
                    "permissions": {},
                    "scope": "turn",
                })),
            },
        }
    }

    /// Builds the protocol-valid cancellation response sent when a turn is aborted while waiting.
    pub fn build_cancel_response(&self, reason: &str) -> ServerRequestResponse {
        self.build_response(&InteractionResolution::Settled {
            reason: reason.to_string(),
        })
    }
}

/// Parses and classifies any inbound `codex app-server` JSON-RPC `ServerRequest` against the
/// `codex-cli 0.177.0` 10-method registry.
pub fn classify_codex_server_request(
    request_id: &Value,
    method: &str,
    params: &Value,
) -> CodexServerRequestDispatch {
    let request_key = request_id_key(request_id);
    match method {
        "item/commandExecution/requestApproval" => {
            let thread_id = str_field(params, "threadId").unwrap_or_default();
            let turn_id = str_field(params, "turnId");
            let item_id = str_field(params, "itemId").unwrap_or_default();
            let approval_id = str_field(params, "approvalId");
            let command = str_field(params, "command").or_else(|| {
                params
                    .get("commandActions")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|a| str_field(a, "command"))
            });
            let cwd = str_field(params, "cwd");
            let reason = str_field(params, "reason").or_else(|| {
                params
                    .get("networkApprovalContext")
                    .and_then(|ctx| str_field(ctx, "host"))
                    .map(|host| format!("请求访问网络主机：{host}"))
            });
            CodexServerRequestDispatch::Interactive(Box::new(CodexServerRequest {
                request_id: request_id.clone(),
                request_key,
                method: method.to_string(),
                thread_id,
                kind: CodexServerRequestKind::CommandExecutionApproval {
                    legacy: false,
                    turn_id,
                    item_id,
                    approval_id,
                    command,
                    cwd,
                    reason,
                },
            }))
        }
        "execCommandApproval" => {
            let thread_id = str_field(params, "conversationId")
                .or_else(|| str_field(params, "threadId"))
                .unwrap_or_default();
            let item_id = str_field(params, "callId")
                .or_else(|| str_field(params, "itemId"))
                .unwrap_or_default();
            let approval_id = str_field(params, "approvalId");
            let command = params.get("command").and_then(|v| {
                v.as_str().map(str::to_string).or_else(|| {
                    v.as_array().map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                })
            });
            let cwd = str_field(params, "cwd");
            let reason = str_field(params, "reason");
            CodexServerRequestDispatch::Interactive(Box::new(CodexServerRequest {
                request_id: request_id.clone(),
                request_key,
                method: method.to_string(),
                thread_id,
                kind: CodexServerRequestKind::CommandExecutionApproval {
                    legacy: true,
                    turn_id: None,
                    item_id,
                    approval_id,
                    command,
                    cwd,
                    reason,
                },
            }))
        }
        "item/fileChange/requestApproval" => {
            let thread_id = str_field(params, "threadId").unwrap_or_default();
            let turn_id = str_field(params, "turnId");
            let item_id = str_field(params, "itemId").unwrap_or_default();
            let reason = str_field(params, "reason");
            let grant_root = str_field(params, "grantRoot");
            let preview_files = parse_legacy_file_change_map(params.get("fileChanges"));
            CodexServerRequestDispatch::Interactive(Box::new(CodexServerRequest {
                request_id: request_id.clone(),
                request_key,
                method: method.to_string(),
                thread_id,
                kind: CodexServerRequestKind::FileChangeApproval {
                    legacy: false,
                    turn_id,
                    item_id,
                    reason,
                    grant_root,
                    preview_files,
                },
            }))
        }
        "applyPatchApproval" => {
            let thread_id = str_field(params, "conversationId")
                .or_else(|| str_field(params, "threadId"))
                .unwrap_or_default();
            let item_id = str_field(params, "callId")
                .or_else(|| str_field(params, "itemId"))
                .unwrap_or_default();
            let reason = str_field(params, "reason");
            let grant_root = str_field(params, "grantRoot");
            let preview_files = parse_legacy_file_change_map(params.get("fileChanges"));
            CodexServerRequestDispatch::Interactive(Box::new(CodexServerRequest {
                request_id: request_id.clone(),
                request_key,
                method: method.to_string(),
                thread_id,
                kind: CodexServerRequestKind::FileChangeApproval {
                    legacy: true,
                    turn_id: None,
                    item_id,
                    reason,
                    grant_root,
                    preview_files,
                },
            }))
        }
        "item/tool/requestUserInput" => {
            let thread_id = str_field(params, "threadId").unwrap_or_default();
            let turn_id = str_field(params, "turnId").unwrap_or_default();
            let item_id = str_field(params, "itemId").unwrap_or_default();
            let is_blocking = params
                .get("isBlocking")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let questions = params
                .get("questions")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|q| {
                            let id = str_field(q, "id")?;
                            let header = str_field(q, "header").unwrap_or_default();
                            let question = str_field(q, "question").unwrap_or_default();
                            let is_other = q
                                .get("isOther")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let is_secret = q
                                .get("isSecret")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let options = q
                                .get("options")
                                .and_then(Value::as_array)
                                .map(|opts| {
                                    opts.iter()
                                        .filter_map(|o| {
                                            let label = str_field(o, "label")?;
                                            let description =
                                                str_field(o, "description").unwrap_or_default();
                                            Some(CodexUserInputOption { label, description })
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            Some(CodexUserInputQuestion {
                                id,
                                header,
                                question,
                                is_other,
                                is_secret,
                                options,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            CodexServerRequestDispatch::Interactive(Box::new(CodexServerRequest {
                request_id: request_id.clone(),
                request_key,
                method: method.to_string(),
                thread_id,
                kind: CodexServerRequestKind::ToolRequestUserInput {
                    turn_id,
                    item_id,
                    is_blocking,
                    questions,
                },
            }))
        }
        "mcpServer/elicitation/request" => {
            let thread_id = str_field(params, "threadId").unwrap_or_default();
            let turn_id = str_field(params, "turnId");
            let server_name =
                str_field(params, "serverName").unwrap_or_else(|| "mcp-server".to_string());
            let mode = str_field(params, "mode").unwrap_or_else(|| "form".to_string());
            let message = str_field(params, "message").unwrap_or_default();
            let url = str_field(params, "url");
            let elicitation_id = str_field(params, "elicitationId");
            let requested_schema = params.get("requestedSchema").cloned();
            let meta_reason = params.get("_meta").and_then(|m| str_field(m, "reason"));
            CodexServerRequestDispatch::Interactive(Box::new(CodexServerRequest {
                request_id: request_id.clone(),
                request_key,
                method: method.to_string(),
                thread_id,
                kind: CodexServerRequestKind::McpServerElicitation {
                    turn_id,
                    server_name,
                    mode,
                    message,
                    url,
                    elicitation_id,
                    requested_schema,
                    meta_reason,
                },
            }))
        }
        "item/permissions/requestApproval" => {
            let thread_id = str_field(params, "threadId").unwrap_or_default();
            let turn_id = str_field(params, "turnId").unwrap_or_default();
            let item_id = str_field(params, "itemId").unwrap_or_default();
            let cwd = str_field(params, "cwd").unwrap_or_default();
            let reason = str_field(params, "reason");
            let permissions = params
                .get("permissions")
                .cloned()
                .unwrap_or_else(|| json!({}));
            CodexServerRequestDispatch::Interactive(Box::new(CodexServerRequest {
                request_id: request_id.clone(),
                request_key,
                method: method.to_string(),
                thread_id,
                kind: CodexServerRequestKind::PermissionsApproval {
                    turn_id,
                    item_id,
                    cwd,
                    reason,
                    permissions,
                },
            }))
        }
        "item/tool/call" => {
            let thread_id = str_field(params, "threadId").unwrap_or_default();
            let turn_id = str_field(params, "turnId").unwrap_or_default();
            let call_id = str_field(params, "callId").unwrap_or_default();
            let namespace = str_field(params, "namespace");
            let tool = str_field(params, "tool")
                .or_else(|| str_field(params, "name"))
                .unwrap_or_default();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            CodexServerRequestDispatch::DynamicToolCall(Box::new(CodexDynamicToolCallRequest {
                connection_generation: 0,
                request_id: request_id.clone(),
                request_key,
                thread_id,
                turn_id,
                call_id,
                namespace,
                tool,
                arguments,
            }))
        }
        "account/chatgptAuthTokens/refresh" => CodexServerRequestDispatch::Unsupported {
            method: method.to_string(),
            thread_id: None,
            reason: "外部 ChatGPT 令牌刷新 account/chatgptAuthTokens/refresh 暂未受工作台支持"
                .to_string(),
        },
        "attestation/generate" => CodexServerRequestDispatch::Unsupported {
            method: method.to_string(),
            thread_id: None,
            reason: "上游证明生成 attestation/generate 暂未受工作台支持".to_string(),
        },
        other => CodexServerRequestDispatch::Unsupported {
            method: other.to_string(),
            thread_id: str_field(params, "threadId")
                .or_else(|| str_field(params, "conversationId")),
            reason: format!("未知的服务端请求方法 '{other}' 未在当前协议版本登记"),
        },
    }
}

fn parse_legacy_file_change_map(value: Option<&Value>) -> Vec<UnifiedDiffFile> {
    let Some(obj) = value.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for (path, change) in obj {
        let change_type = str_field(change, "type").unwrap_or_default();
        let file = match change_type.as_str() {
            "update" => {
                let diff = str_field(change, "unified_diff")
                    .or_else(|| str_field(change, "diff"))
                    .unwrap_or_default();
                UnifiedDiffFile::from_unified_diff(path.clone(), &diff, false)
            }
            "add" => {
                let content = str_field(change, "content").unwrap_or_default();
                UnifiedDiffFile::from_whole_file_change(path.clone(), &content, true, false)
            }
            "delete" => {
                let content = str_field(change, "content").unwrap_or_default();
                UnifiedDiffFile::from_whole_file_change(path.clone(), &content, false, false)
            }
            _ => continue,
        };
        files.push(file);
    }
    files
}

fn extract_elicitation_default_content(schema: Option<&Value>) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(props) = schema
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
    {
        for (key, prop) in props {
            if let Some(default_val) = prop.get("default").filter(|v| !v.is_null()) {
                out.insert(key.clone(), default_val.clone());
            }
        }
    }
    Value::Object(out)
}

fn summarize_permission_profile(profile: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(fs) = profile.get("fileSystem").filter(|v| v.is_object()) {
        if let Some(read) = fs.get("read").and_then(Value::as_array)
            && !read.is_empty()
        {
            let paths: Vec<&str> = read.iter().filter_map(Value::as_str).collect();
            if !paths.is_empty() {
                parts.push(format!("读取 {}", paths.join(", ")));
            }
        }
        if let Some(write) = fs.get("write").and_then(Value::as_array)
            && !write.is_empty()
        {
            let paths: Vec<&str> = write.iter().filter_map(Value::as_str).collect();
            if !paths.is_empty() {
                parts.push(format!("写入 {}", paths.join(", ")));
            }
        }
        if let Some(entries) = fs.get("entries").and_then(Value::as_array)
            && !entries.is_empty()
        {
            parts.push(format!("文件系统条目 {} 项", entries.len()));
        }
    }
    if let Some(net) = profile.get("network").filter(|v| v.is_object())
        && net.get("enabled").and_then(Value::as_bool) == Some(true)
    {
        parts.push("网络访问".to_string());
    }
    parts.join("；")
}

/// Typed inbound notifications & transport lifecycle events emitted by [`CodexClient`].
#[derive(Debug, Clone, PartialEq)]
pub enum CodexEvent {
    TurnStarted {
        thread_id: String,
        turn_id: String,
        started_at: Option<i64>,
    },
    TurnCompleted {
        thread_id: String,
        turn_id: String,
        status: CodexTurnStatus,
        duration_ms: Option<u64>,
        error_message: Option<String>,
    },
    ItemStarted {
        thread_id: String,
        turn_id: String,
        item: CodexThreadItem,
    },
    ItemCompleted {
        thread_id: String,
        turn_id: String,
        item: CodexThreadItem,
    },
    AgentMessageDelta {
        thread_id: String,
        turn_id: String,
        item_id: String,
        delta: String,
    },
    ReasoningSummaryTextDelta {
        thread_id: String,
        turn_id: String,
        item_id: String,
        summary_index: i64,
        delta: String,
    },
    ReasoningTextDelta {
        thread_id: String,
        turn_id: String,
        item_id: String,
        content_index: i64,
        delta: String,
    },
    CommandOutputDelta {
        thread_id: String,
        turn_id: String,
        item_id: String,
        delta: String,
    },
    FileChangeOutputDelta {
        thread_id: String,
        turn_id: String,
        item_id: String,
        delta: String,
    },
    FileChangePatchUpdated {
        thread_id: String,
        turn_id: String,
        item_id: String,
        changes: Vec<CodexFileChange>,
    },
    TurnDiffUpdated {
        thread_id: String,
        turn_id: String,
        diff: String,
    },
    TokenUsageUpdated {
        thread_id: String,
        turn_id: String,
        context_used_tokens: Option<u64>,
        total_tokens: Option<u64>,
        context_window_tokens: Option<u64>,
        total_input_tokens: Option<u64>,
        total_cached_input_tokens: Option<u64>,
        total_output_tokens: Option<u64>,
        total_reasoning_output_tokens: Option<u64>,
        last_input_tokens: Option<u64>,
        last_cached_input_tokens: Option<u64>,
        last_output_tokens: Option<u64>,
    },
    ThreadStatusChanged {
        thread_id: String,
        status: CodexThreadStatus,
    },
    Error {
        thread_id: String,
        turn_id: String,
        message: String,
        will_retry: bool,
        codex_error_info: Option<String>,
    },
    Warning {
        thread_id: Option<String>,
        message: String,
    },
    /// Account rate-limit snapshot update (`account/rateLimits/updated`, `WO-088`, `C-05`).
    RateLimitsUpdated(CodexRateLimitsUpdate),
    /// Account state changed (`account/updated`); clears cached rate-limit snapshot (`WO-088`, `C-05`).
    AccountUpdated,
    /// Interactive server-initiated JSON-RPC request awaiting user action and single reply.
    ServerRequestReceived(Box<CodexServerRequest>),
    /// Dynamic client tool invocation (`item/tool/call`) awaiting host dispatch and reply (`M4-03`).
    DynamicToolCallRequested(Box<CodexDynamicToolCallRequest>),
    /// Server-side notification that an outstanding `ServerRequest` was resolved/expired.
    ServerRequestResolved {
        thread_id: String,
        request_id: Value,
        request_key: String,
    },
    ServerRequestRejected {
        request_id: Value,
        thread_id: Option<String>,
        method: String,
        reason: String,
    },
    TransportClosed {
        reason: String,
        recent_stderr: Vec<String>,
    },
}

type PendingRpcMap = Arc<Mutex<HashMap<i64, Sender<Result<Value, HarnessError>>>>>;
type PendingServerRequestMap = Arc<Mutex<HashMap<String, Value>>>;

enum WriterCommand {
    Line(String),
    Shutdown,
}

enum WriterInput {
    Reply(Result<String, flume::RecvError>),
    Command(Result<WriterCommand, flume::RecvError>),
}

/// Cloneable, thread-safe RPC handle detached from [`CodexClient`] process ownership.
///
/// Allows background I/O tasks to execute `thread/start`, `thread/resume`, `turn/start`,
/// and reliable bidirectional `ServerRequest` / tool-call replies without blocking the
/// single-threaded `CoreWorker` event loop (`M4-01`).
#[derive(Clone)]
pub struct CodexRpcHandle {
    connection_generation: u64,
    writer_tx: Sender<WriterCommand>,
    reply_tx: Sender<String>,
    pending: PendingRpcMap,
    pending_server_requests: PendingServerRequestMap,
    next_id: Arc<AtomicI64>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
}

impl CodexRpcHandle {
    /// Monotonic generation identifying the underlying `codex app-server` connection instance.
    pub const fn connection_generation(&self) -> u64 {
        self.connection_generation
    }

    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr_lines
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HarnessError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = flume::bounded(1);
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| HarnessError::new("pending rpc map poisoned"))?;
            map.insert(id, resp_tx);
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload)
            .map_err(|e| HarnessError::new(format!("serialize rpc request failed: {e}")))?;

        if let Err(err) = self
            .writer_tx
            .send_timeout(WriterCommand::Line(line), Duration::from_secs(2))
        {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(HarnessError::new(format!(
                "failed to enqueue rpc request '{method}': {err}"
            )));
        }

        match resp_rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(flume::RecvTimeoutError::Timeout) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err(HarnessError::new(format!(
                    "JSON-RPC request '{method}' (id={id}) timed out after {}ms",
                    timeout.as_millis()
                )))
            }
            Err(flume::RecvTimeoutError::Disconnected) => {
                let stderr = self.recent_stderr();
                let suffix = if stderr.is_empty() {
                    String::new()
                } else {
                    format!(" | stderr: {}", stderr.join(" ; "))
                };
                Err(HarnessError::new(format!(
                    "codex transport closed while awaiting '{method}'{suffix}"
                )))
            }
        }
    }

    pub fn thread_start(
        &self,
        req: &ThreadStartRequest,
    ) -> Result<ThreadStartResult, HarnessError> {
        let params = build_thread_start_params(req)?;
        let value = self.request("thread/start", params, DEFAULT_RPC_TIMEOUT)?;
        let thread_id = value
            .get("thread")
            .and_then(|t| str_field(t, "id"))
            .ok_or_else(|| {
                HarnessError::new(format!("thread/start response missing thread.id: {value}"))
            })?;
        let reported_permission_mode = reported_codex_permission_mode(&value);
        Ok(ThreadStartResult {
            thread_id,
            model: str_field(&value, "model"),
            cwd: str_field(&value, "cwd"),
            reasoning_effort: str_field(&value, "reasoningEffort"),
            reported_permission_mode,
            raw: value,
        })
    }

    pub fn thread_resume(
        &self,
        req: &ThreadResumeRequest,
    ) -> Result<ThreadResumeResult, HarnessError> {
        let params = build_thread_resume_params(req);
        let value = self.request("thread/resume", params, DEFAULT_RPC_TIMEOUT)?;
        let thread_id = value
            .get("thread")
            .and_then(|t| str_field(t, "id"))
            .unwrap_or_else(|| req.thread_id.clone());
        let reported_permission_mode = reported_codex_permission_mode(&value);
        Ok(ThreadResumeResult {
            thread_id,
            model: str_field(&value, "model"),
            cwd: str_field(&value, "cwd"),
            reasoning_effort: str_field(&value, "reasoningEffort"),
            reported_permission_mode,
            raw: value,
        })
    }

    /// Unarchives a previously archived Codex native thread (`thread/unarchive`, `WO-088`, `C-04`).
    pub fn thread_unarchive(&self, thread_id: &str) -> Result<Value, HarnessError> {
        let tid = thread_id.trim();
        if tid.is_empty() {
            return Err(HarnessError::new("thread/unarchive 需要非空的 threadId"));
        }
        self.request(
            "thread/unarchive",
            json!({ "threadId": tid }),
            Duration::from_secs(5),
        )
    }

    /// Forks an existing Codex native thread (`thread/fork`, `V3-19`), returning the newly
    /// created independent native `thread_id`.
    pub fn thread_fork(
        &self,
        req: &ThreadForkRequest,
    ) -> Result<ThreadForkResult, HarnessError> {
        let params = build_thread_fork_params(req)?;
        let value = self.request("thread/fork", params, DEFAULT_RPC_TIMEOUT)?;
        let thread_id = value
            .get("thread")
            .and_then(|t| str_field(t, "id"))
            .or_else(|| str_field(&value, "threadId"))
            .ok_or_else(|| {
                HarnessError::new(format!("thread/fork response missing thread.id: {value}"))
            })?;
        Ok(ThreadForkResult {
            thread_id,
            model: str_field(&value, "model"),
            cwd: str_field(&value, "cwd"),
            reasoning_effort: str_field(&value, "reasoningEffort"),
            raw: value,
        })
    }

    pub fn turn_start(&self, req: &TurnStartRequest) -> Result<TurnStartResult, HarnessError> {
        let params = build_turn_start_params(req)?;
        let value = self.request("turn/start", params, DEFAULT_RPC_TIMEOUT)?;
        let turn = value.get("turn").unwrap_or(&Value::Null);
        let turn_id = str_field(turn, "id").ok_or_else(|| {
            HarnessError::new(format!("turn/start response missing turn.id: {value}"))
        })?;
        let status = str_field(turn, "status").unwrap_or_else(|| "inProgress".to_string());
        Ok(TurnStartResult {
            turn_id,
            status,
            raw: value,
        })
    }

    /// Steers an in-progress turn by injecting follow-up input (`turn/steer`, `WO-088`, `C-02`).
    pub fn turn_steer(
        &self,
        thread_id: &str,
        expected_turn_id: &str,
        input: Vec<Value>,
    ) -> Result<TurnSteerResult, HarnessError> {
        let params = build_turn_steer_params(thread_id, expected_turn_id, input)?;
        let value = self.request("turn/steer", params, DEFAULT_RPC_TIMEOUT)?;
        Ok(parse_turn_steer_result(value))
    }

    pub fn turn_interrupt(&self, thread_id: &str, turn_id: &str) -> Result<(), HarnessError> {
        let _ = self.request(
            "turn/interrupt",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
            }),
            Duration::from_secs(10),
        )?;
        Ok(())
    }

    /// Reliably enqueues a JSON-RPC reply on the dedicated high-priority bidirectional reply
    /// channel so tool/server-request responses are never silently dropped by `try_send`.
    pub fn reply_raw_server_request(
        &self,
        request_id: &Value,
        response: ServerRequestResponse,
    ) -> Result<(), HarnessError> {
        let encoded = encode_server_request_reply(request_id, response)?;
        self.reply_tx
            .send_timeout(encoded, SERVER_REPLY_SEND_TIMEOUT)
            .map_err(|err| {
                HarnessError::new(format!(
                    "failed to send bidirectional server request reply: {err}"
                ))
            })
    }

    pub fn reply_server_request(
        &self,
        request_key: &str,
        response: ServerRequestResponse,
    ) -> Result<bool, HarnessError> {
        let Some(raw_id) = self
            .pending_server_requests
            .lock()
            .map_err(|_| HarnessError::new("pending server request map poisoned"))?
            .remove(request_key)
        else {
            return Ok(false);
        };
        self.reply_raw_server_request(&raw_id, response)?;
        Ok(true)
    }

    /// Reliably replies to an inbound `item/tool/call` over the dedicated high-priority reply
    /// channel, consuming `request_key` atomically so each tool call is answered at most once.
    pub fn respond_dynamic_tool_call(
        &self,
        request_key: &str,
        response: &CodexDynamicToolCallResponse,
    ) -> Result<bool, HarnessError> {
        let payload = serde_json::to_value(response).map_err(|err| {
            HarnessError::new(format!("serialize dynamic tool call response failed: {err}"))
        })?;
        self.reply_server_request(request_key, ServerRequestResponse::Result(payload))
    }

    /// Non-blocking fast-path variant for `CoreWorker`: attempts immediate enqueue onto the
    /// high-priority `reply_tx` and returns `Ok(Some(encoded))` if the queue is temporarily full
    /// so the caller can offload reliable `send_timeout` delivery to a background thread.
    pub fn try_respond_dynamic_tool_call_or_defer(
        &self,
        request_key: &str,
        response: &CodexDynamicToolCallResponse,
    ) -> Result<Option<String>, HarnessError> {
        let Some(raw_id) = self
            .pending_server_requests
            .lock()
            .map_err(|_| HarnessError::new("pending server request map poisoned"))?
            .remove(request_key)
        else {
            return Ok(None);
        };
        let payload = serde_json::to_value(response).map_err(|err| {
            HarnessError::new(format!("serialize dynamic tool call response failed: {err}"))
        })?;
        let encoded = encode_server_request_reply(&raw_id, ServerRequestResponse::Result(payload))?;
        match self.reply_tx.try_send(encoded) {
            Ok(()) => Ok(None),
            Err(TrySendError::Full(line)) => Ok(Some(line)),
            Err(TrySendError::Disconnected(_)) => Err(HarnessError::new(
                "failed to send dynamic tool call reply: reply channel disconnected",
            )),
        }
    }

    /// Reliably delivers an already-encoded reply frame on the high-priority `reply_tx`.
    pub fn send_encoded_reply_reliable(&self, encoded: String) -> Result<(), HarnessError> {
        self.reply_tx
            .send_timeout(encoded, SERVER_REPLY_SEND_TIMEOUT)
            .map_err(|err| {
                HarnessError::new(format!(
                    "failed to send deferred bidirectional reply: {err}"
                ))
            })
    }
}

/// Non-blocking line-delimited JSON-RPC 2.0 stdio client for `codex app-server --stdio`.
pub struct CodexClient {
    connection_generation: u64,
    process: Option<ManagedProcessTree>,
    writer_tx: Option<Sender<WriterCommand>>,
    reply_tx: Option<Sender<String>>,
    event_rx: Receiver<CodexEvent>,
    pending: PendingRpcMap,
    pending_server_requests: PendingServerRequestMap,
    next_id: Arc<AtomicI64>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

pub(crate) fn build_spawn_command(config: &CodexLaunchConfig) -> Command {
    let mut cmd = Command::new(&config.program);
    cmd.args(&config.args);
    if let Some(ref cwd) = config.cwd {
        cmd.current_dir(cwd);
    }
    apply_sanitized_harness_env(&mut cmd, &config.env);
    cmd
}

impl CodexClient {
    /// Spawns `codex app-server --stdio` (or a custom test binary) inside a Windows Job Object
    /// and starts independent stdio reader, writer, and stderr drain threads.
    pub fn spawn(
        config: &CodexLaunchConfig,
        server_request_handler: Option<ServerRequestHandler>,
    ) -> Result<Self, HarnessError> {
        let mut cmd = build_spawn_command(config);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut tree = ManagedProcessTree::spawn(&mut cmd)
            .map_err(|err| HarnessError::new(format!("启动 Codex 进程失败：{err}")))?;
        let (stdin, stdout, stderr) = tree.take_stdio();
        let stdin = stdin.ok_or_else(|| HarnessError::new("failed to capture codex stdin"))?;
        let stdout = stdout.ok_or_else(|| HarnessError::new("failed to capture codex stdout"))?;

        Ok(Self::from_streams(
            Some(tree),
            stdout,
            stdin,
            stderr,
            server_request_handler,
        ))
    }

    /// Constructs a [`CodexClient`] over arbitrary `Read` + `Write` streams (ideal for
    /// deterministic in-memory JSON-RPC protocol tests without spawning a subprocess).
    pub fn from_io<R, W>(
        reader: R,
        writer: W,
        server_request_handler: Option<ServerRequestHandler>,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::from_streams(None, reader, writer, None::<std::io::Empty>, server_request_handler)
    }

    /// Test-only constructor pairing deterministic JSON-RPC stdio streams with a real
    /// Windows Job Object [`ManagedProcessTree`] to verify zero-survivor Job teardown.
    #[cfg(test)]
    pub(crate) fn from_io_with_process<R, W>(
        process: ManagedProcessTree,
        reader: R,
        writer: W,
        server_request_handler: Option<ServerRequestHandler>,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::from_streams(
            Some(process),
            reader,
            writer,
            None::<std::io::Empty>,
            server_request_handler,
        )
    }

    fn from_streams<R, W, E>(
        process: Option<ManagedProcessTree>,
        reader: R,
        writer: W,
        stderr: Option<E>,
        server_request_handler: Option<ServerRequestHandler>,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
        E: Read + Send + 'static,
    {
        let connection_generation =
            NEXT_CODEX_CONNECTION_GENERATION.fetch_add(1, Ordering::Relaxed);
        let (writer_tx, writer_rx) = flume::bounded::<WriterCommand>(DEFAULT_WRITER_QUEUE_CAPACITY);
        let (reply_tx, reply_rx) = flume::bounded::<String>(DEFAULT_REPLY_QUEUE_CAPACITY);
        let (event_tx, event_rx) = flume::bounded::<CodexEvent>(DEFAULT_EVENT_QUEUE_CAPACITY);
        let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_server_requests: PendingServerRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let next_id = Arc::new(AtomicI64::new(1));
        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));

        let stderr_thread = stderr.map(|err_stream| {
            let buf_ref = Arc::clone(&stderr_lines);
            thread::Builder::new()
                .name("codex-stdio-stderr".to_string())
                .spawn(move || {
                    let mut br = BufReader::new(err_stream);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match br.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                                if !trimmed.is_empty()
                                    && let Ok(mut guard) = buf_ref.lock()
                                {
                                    if guard.len() >= MAX_STDERR_LINES {
                                        guard.pop_front();
                                    }
                                    guard.push_back(trimmed);
                                }
                            }
                        }
                    }
                })
                .expect("failed to spawn codex-stdio-stderr thread")
        });

        let writer_thread = thread::Builder::new()
            .name("codex-stdio-writer".to_string())
            .spawn(move || {
                let mut bw = BufWriter::new(writer);
                let write_line = |bw: &mut BufWriter<W>, line: &str| -> bool {
                    bw.write_all(line.as_bytes()).is_ok()
                        && bw.write_all(b"\n").is_ok()
                        && bw.flush().is_ok()
                };
                loop {
                    // Always drain high-priority bidirectional tool/server replies first so
                    // inbound `ServerRequest` / `item/tool/call` responses cannot be starved
                    // by outbound request bursts.
                    let mut reply_closed = false;
                    while let Ok(line) = reply_rx.try_recv() {
                        if !write_line(&mut bw, &line) {
                            return;
                        }
                    }
                    if reply_rx.is_disconnected() {
                        reply_closed = true;
                    }

                    let input = if reply_closed {
                        WriterInput::Command(writer_rx.recv())
                    } else {
                        Selector::new()
                            .recv(&reply_rx, WriterInput::Reply)
                            .recv(&writer_rx, WriterInput::Command)
                            .wait()
                    };

                    match input {
                        WriterInput::Reply(Ok(line)) => {
                            if !write_line(&mut bw, &line) {
                                break;
                            }
                        }
                        WriterInput::Reply(Err(_)) => {
                            if writer_rx.is_disconnected() {
                                break;
                            }
                        }
                        WriterInput::Command(Ok(WriterCommand::Line(line))) => {
                            if !write_line(&mut bw, &line) {
                                break;
                            }
                        }
                        WriterInput::Command(Ok(WriterCommand::Shutdown))
                        | WriterInput::Command(Err(_)) => {
                            // Drain any remaining queued bidirectional replies before exit.
                            while let Ok(line) = reply_rx.try_recv() {
                                if !write_line(&mut bw, &line) {
                                    break;
                                }
                            }
                            break;
                        }
                    }
                }
            })
            .expect("failed to spawn codex-stdio-writer thread");

        let reader_pending = Arc::clone(&pending);
        let reader_pending_srv = Arc::clone(&pending_server_requests);
        let reader_reply_tx = reply_tx.clone();
        let reader_stderr = Arc::clone(&stderr_lines);
        let reader_thread = thread::Builder::new()
            .name("codex-stdio-reader".to_string())
            .spawn(move || {
                run_reader_loop(
                    connection_generation,
                    reader,
                    reader_pending,
                    reader_pending_srv,
                    reader_reply_tx,
                    event_tx,
                    reader_stderr,
                    server_request_handler,
                );
            })
            .expect("failed to spawn codex-stdio-reader thread");

        Self {
            connection_generation,
            process,
            writer_tx: Some(writer_tx),
            reply_tx: Some(reply_tx),
            event_rx,
            pending,
            pending_server_requests,
            next_id,
            stderr_lines,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
            stderr_thread,
        }
    }

    /// Monotonic generation uniquely identifying this `codex app-server` connection instance.
    pub const fn connection_generation(&self) -> u64 {
        self.connection_generation
    }

    /// Returns a cloneable [`CodexRpcHandle`] for non-blocking background RPC & bidirectional
    /// tool/server-request replies (`M4-01`).
    pub fn rpc_handle(&self) -> Result<CodexRpcHandle, HarnessError> {
        let Some(ref writer_tx) = self.writer_tx else {
            return Err(HarnessError::new("codex stdio client is shut down"));
        };
        let Some(ref reply_tx) = self.reply_tx else {
            return Err(HarnessError::new("codex stdio client reply channel is shut down"));
        };
        Ok(CodexRpcHandle {
            connection_generation: self.connection_generation,
            writer_tx: writer_tx.clone(),
            reply_tx: reply_tx.clone(),
            pending: Arc::clone(&self.pending),
            pending_server_requests: Arc::clone(&self.pending_server_requests),
            next_id: Arc::clone(&self.next_id),
            stderr_lines: Arc::clone(&self.stderr_lines),
        })
    }

    /// Receiver of projected inbound [`CodexEvent`] notifications.
    pub fn events(&self) -> &Receiver<CodexEvent> {
        &self.event_rx
    }

    pub fn clone_event_receiver(&self) -> Receiver<CodexEvent> {
        self.event_rx.clone()
    }

    /// Root process PID if backed by a [`ManagedProcessTree`].
    pub fn root_pid(&self) -> Option<u32> {
        self.process.as_ref().map(ManagedProcessTree::root_pid)
    }

    /// Shared Job Object handle if backed by a [`ManagedProcessTree`].
    pub fn job(&self) -> Option<Arc<ProcessJob>> {
        self.process.as_ref().map(ManagedProcessTree::job)
    }

    /// Alive PIDs inside the managed Job Object (`Ok(vec![])` for in-memory stream clients).
    pub fn alive_pids(&self) -> Result<Vec<u32>, JobError> {
        match self.process.as_ref() {
            Some(tree) => tree.alive_pids(),
            None => Ok(Vec::new()),
        }
    }

    /// Returns `true` if the underlying process tree still has alive processes (or if stream-only).
    pub fn is_alive(&self) -> bool {
        match self.process.as_ref() {
            Some(tree) => tree.has_alive_processes(),
            None => self.writer_tx.is_some(),
        }
    }

    /// Snapshot of recently captured stderr lines for error diagnostics.
    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr_lines
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Sends a JSON-RPC 2.0 request and waits up to `timeout` for its correlated response.
    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HarnessError> {
        let Some(ref tx) = self.writer_tx else {
            return Err(HarnessError::new("codex stdio client is shut down"));
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = flume::bounded(1);
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| HarnessError::new("pending rpc map poisoned"))?;
            map.insert(id, resp_tx);
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload)
            .map_err(|e| HarnessError::new(format!("serialize rpc request failed: {e}")))?;

        if let Err(err) = tx.send_timeout(WriterCommand::Line(line), Duration::from_secs(2)) {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(HarnessError::new(format!(
                "failed to enqueue rpc request '{method}': {err}"
            )));
        }

        match resp_rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(flume::RecvTimeoutError::Timeout) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err(HarnessError::new(format!(
                    "JSON-RPC request '{method}' (id={id}) timed out after {}ms",
                    timeout.as_millis()
                )))
            }
            Err(flume::RecvTimeoutError::Disconnected) => {
                let stderr = self.recent_stderr();
                let suffix = if stderr.is_empty() {
                    String::new()
                } else {
                    format!(" | stderr: {}", stderr.join(" ; "))
                };
                Err(HarnessError::new(format!(
                    "codex transport closed while awaiting '{method}'{suffix}"
                )))
            }
        }
    }

    /// Atomically consumes `request_key` from `pending_server_requests` and writes the JSON-RPC
    /// 2.0 response frame to `codex app-server` strictly once over the dedicated reply channel.
    ///
    /// Returns `Ok(true)` if a response was sent, or `Ok(false)` if `request_key` was already
    /// answered, resolved by the server, or cleared.
    pub fn reply_server_request(
        &self,
        request_key: &str,
        response: ServerRequestResponse,
    ) -> Result<bool, HarnessError> {
        let Some(raw_id) = self
            .pending_server_requests
            .lock()
            .map_err(|_| HarnessError::new("pending server request map poisoned"))?
            .remove(request_key)
        else {
            return Ok(false);
        };
        let Some(ref tx) = self.reply_tx else {
            return Err(HarnessError::new("codex stdio client is shut down"));
        };
        let encoded = encode_server_request_reply(&raw_id, response)?;
        tx.send_timeout(encoded, SERVER_REPLY_SEND_TIMEOUT)
            .map_err(|err| {
                HarnessError::new(format!(
                    "failed to send server request reply for '{request_key}': {err}"
                ))
            })?;
        Ok(true)
    }

    /// Reliably replies to an inbound `item/tool/call` over the dedicated high-priority reply
    /// channel (`M4-03`).
    pub fn respond_dynamic_tool_call(
        &self,
        request_key: &str,
        response: &CodexDynamicToolCallResponse,
    ) -> Result<bool, HarnessError> {
        let payload = serde_json::to_value(response).map_err(|err| {
            HarnessError::new(format!("serialize dynamic tool call response failed: {err}"))
        })?;
        self.reply_server_request(request_key, ServerRequestResponse::Result(payload))
    }

    /// Removes a pending server request without sending a response (e.g. upon `serverRequest/resolved`).
    pub fn cancel_pending_server_request(&self, request_key: &str) -> bool {
        self.pending_server_requests
            .lock()
            .map(|mut map| map.remove(request_key).is_some())
            .unwrap_or(false)
    }

    /// Clears all pending server-request slots (used on transport disconnect/shutdown).
    pub fn clear_pending_server_requests(&self) {
        if let Ok(mut map) = self.pending_server_requests.lock() {
            map.clear();
        }
    }

    /// Number of currently unanswered server-initiated requests tracked by this client.
    pub fn pending_server_request_count(&self) -> usize {
        self.pending_server_requests
            .lock()
            .map(|map| map.len())
            .unwrap_or(0)
    }

    /// Sends a JSON-RPC 2.0 notification (no `id`, expects no response).
    pub fn notify(&self, method: &str, params: Option<Value>) -> Result<(), HarnessError> {
        let Some(ref tx) = self.writer_tx else {
            return Err(HarnessError::new("codex stdio client is shut down"));
        };
        let payload = match params {
            Some(p) => json!({ "jsonrpc": "2.0", "method": method, "params": p }),
            None => json!({ "jsonrpc": "2.0", "method": method }),
        };
        let line = serde_json::to_string(&payload)
            .map_err(|e| HarnessError::new(format!("serialize rpc notification failed: {e}")))?;
        tx.send_timeout(WriterCommand::Line(line), Duration::from_secs(2))
            .map_err(|err| HarnessError::new(format!("failed to send notification '{method}': {err}")))
    }

    /// Performs the required `initialize` handshake followed immediately by the `initialized` notification.
    pub fn initialize(&self) -> Result<InitializeResult, HarnessError> {
        let params = json!({
            "clientInfo": {
                "name": "gpui-harness-workbench",
                "title": "Harness Workbench",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {
                "experimentalApi": true
            }
        });
        let value = self.request("initialize", params, DEFAULT_RPC_TIMEOUT)?;
        self.notify("initialized", None)?;

        Ok(InitializeResult {
            user_agent: str_field(&value, "userAgent").unwrap_or_default(),
            codex_home: str_field(&value, "codexHome").unwrap_or_default(),
            platform_family: str_field(&value, "platformFamily").unwrap_or_default(),
            platform_os: str_field(&value, "platformOs").unwrap_or_default(),
        })
    }

    /// Calls `model/list` for a single page.
    pub fn model_list(
        &self,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<ModelListResult, HarnessError> {
        let mut params = serde_json::Map::new();
        if let Some(c) = cursor {
            params.insert("cursor".to_string(), Value::String(c.to_string()));
        }
        if let Some(l) = limit {
            params.insert("limit".to_string(), Value::from(l));
        }
        let value = self.request("model/list", Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
        let data = value
            .get("data")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(parse_codex_model).collect())
            .unwrap_or_default();
        let next_cursor = value
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok(ModelListResult { data, next_cursor })
    }

    /// Paginates through `model/list` until `nextCursor` is exhausted (capped at 16 pages).
    pub fn list_all_models(&self) -> Result<Vec<CodexModelInfo>, HarnessError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..16 {
            let page = self.model_list(cursor.as_deref(), None)?;
            all.extend(page.data);
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(all)
    }

    /// Starts a new Codex thread (`thread/start`) and returns its `native_session_id` (`thread.id`).
    pub fn thread_start(
        &self,
        req: &ThreadStartRequest,
    ) -> Result<ThreadStartResult, HarnessError> {
        let params = build_thread_start_params(req)?;
        let value = self.request("thread/start", params, DEFAULT_RPC_TIMEOUT)?;
        let thread_id = value
            .get("thread")
            .and_then(|t| str_field(t, "id"))
            .ok_or_else(|| {
                HarnessError::new(format!("thread/start response missing thread.id: {value}"))
            })?;
        let reported_permission_mode = reported_codex_permission_mode(&value);
        Ok(ThreadStartResult {
            thread_id,
            model: str_field(&value, "model"),
            cwd: str_field(&value, "cwd"),
            reasoning_effort: str_field(&value, "reasoningEffort"),
            reported_permission_mode,
            raw: value,
        })
    }

    /// Resumes an existing Codex thread by its persisted `native_session_id` (`thread/resume`).
    pub fn thread_resume(
        &self,
        req: &ThreadResumeRequest,
    ) -> Result<ThreadResumeResult, HarnessError> {
        let params = build_thread_resume_params(req);
        let value = self.request("thread/resume", params, DEFAULT_RPC_TIMEOUT)?;
        let thread_id = value
            .get("thread")
            .and_then(|t| str_field(t, "id"))
            .unwrap_or_else(|| req.thread_id.clone());
        let reported_permission_mode = reported_codex_permission_mode(&value);
        Ok(ThreadResumeResult {
            thread_id,
            model: str_field(&value, "model"),
            cwd: str_field(&value, "cwd"),
            reasoning_effort: str_field(&value, "reasoningEffort"),
            reported_permission_mode,
            raw: value,
        })
    }

    /// Forks an existing Codex native thread (`thread/fork`, `V3-19`), returning the newly
    /// created independent native `thread_id`.
    pub fn thread_fork(
        &self,
        req: &ThreadForkRequest,
    ) -> Result<ThreadForkResult, HarnessError> {
        let params = build_thread_fork_params(req)?;
        let value = self.request("thread/fork", params, DEFAULT_RPC_TIMEOUT)?;
        let thread_id = value
            .get("thread")
            .and_then(|t| str_field(t, "id"))
            .or_else(|| str_field(&value, "threadId"))
            .ok_or_else(|| {
                HarnessError::new(format!("thread/fork response missing thread.id: {value}"))
            })?;
        Ok(ThreadForkResult {
            thread_id,
            model: str_field(&value, "model"),
            cwd: str_field(&value, "cwd"),
            reasoning_effort: str_field(&value, "reasoningEffort"),
            raw: value,
        })
    }

    /// Reads thread metadata / turns from Codex (`thread/read`).
    pub fn thread_read(&self, thread_id: &str, include_turns: bool) -> Result<Value, HarnessError> {
        self.request(
            "thread/read",
            json!({
                "threadId": thread_id,
                "includeTurns": include_turns,
            }),
            DEFAULT_RPC_TIMEOUT,
        )
    }

    /// Archives an existing Codex native thread (`thread/archive`, `WO-007`).
    pub fn thread_archive(&self, thread_id: &str) -> Result<Value, HarnessError> {
        let tid = thread_id.trim();
        if tid.is_empty() {
            return Err(HarnessError::new("thread/archive 需要非空的 threadId"));
        }
        self.request(
            "thread/archive",
            json!({ "threadId": tid }),
            Duration::from_secs(2),
        )
    }

    /// Unarchives a previously archived Codex native thread (`thread/unarchive`, `WO-007`).
    pub fn thread_unarchive(&self, thread_id: &str) -> Result<Value, HarnessError> {
        let tid = thread_id.trim();
        if tid.is_empty() {
            return Err(HarnessError::new("thread/unarchive 需要非空的 threadId"));
        }
        self.request(
            "thread/unarchive",
            json!({ "threadId": tid }),
            Duration::from_secs(2),
        )
    }

    /// Updates a Codex native thread's display name (`thread/name/set`, `WO-007`).
    pub fn thread_name_set(&self, thread_id: &str, name: &str) -> Result<Value, HarnessError> {
        let tid = thread_id.trim();
        let trimmed_name = name.trim();
        if tid.is_empty() || trimmed_name.is_empty() {
            return Err(HarnessError::new("thread/name/set 需要非空的 threadId 与 name"));
        }
        self.request(
            "thread/name/set",
            json!({ "threadId": tid, "name": trimmed_name }),
            Duration::from_secs(2),
        )
    }

    /// Starts a new turn on `req.thread_id` (`turn/start`) carrying text/localImage input, model,
    /// effort, and per-turn permission overrides.
    pub fn turn_start(&self, req: &TurnStartRequest) -> Result<TurnStartResult, HarnessError> {
        let params = build_turn_start_params(req)?;
        let value = self.request("turn/start", params, DEFAULT_RPC_TIMEOUT)?;
        let turn = value.get("turn").unwrap_or(&Value::Null);
        let turn_id = str_field(turn, "id").ok_or_else(|| {
            HarnessError::new(format!("turn/start response missing turn.id: {value}"))
        })?;
        let status = str_field(turn, "status").unwrap_or_else(|| "inProgress".to_string());
        Ok(TurnStartResult {
            turn_id,
            status,
            raw: value,
        })
    }

    /// Steers an in-progress turn by injecting follow-up input (`turn/steer`, `WO-088`, `C-02`).
    pub fn turn_steer(
        &self,
        thread_id: &str,
        expected_turn_id: &str,
        input: Vec<Value>,
    ) -> Result<TurnSteerResult, HarnessError> {
        let params = build_turn_steer_params(thread_id, expected_turn_id, input)?;
        let value = self.request("turn/steer", params, DEFAULT_RPC_TIMEOUT)?;
        Ok(parse_turn_steer_result(value))
    }

    /// Interrupts an in-progress turn (`turn/interrupt`).
    pub fn turn_interrupt(&self, thread_id: &str, turn_id: &str) -> Result<(), HarnessError> {
        let _ = self.request(
            "turn/interrupt",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
            }),
            Duration::from_secs(10),
        )?;
        Ok(())
    }

    /// Gracefully closes stdin, tears down the entire Windows Job Object process tree if needed,
    /// verifies zero surviving PIDs, and joins all stdio threads without risking writer join deadlock.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<(), HarnessError> {
        // R-008: Enqueue `Shutdown` first so any pending writes drain and a healthy child
        // receives stdin EOF promptly, but never block indefinitely on `writer_thread.join()`
        // before tearing down the Job Object (a wedged child that stops reading stdin can
        // block the writer's pipe write).
        if let Some(tx) = self.reply_tx.take() {
            drop(tx);
        }
        if let Some(tx) = self.writer_tx.take() {
            let _ = tx.send_timeout(WriterCommand::Shutdown, Duration::from_millis(50));
            drop(tx);
        }

        let writer_grace = timeout.min(Duration::from_millis(150));
        let writer_deadline = Instant::now() + writer_grace;
        let mut writer_finished = self
            .writer_thread
            .as_ref()
            .is_none_or(JoinHandle::is_finished);
        while !writer_finished && Instant::now() < writer_deadline {
            thread::sleep(Duration::from_millis(5));
            writer_finished = self
                .writer_thread
                .as_ref()
                .is_none_or(JoinHandle::is_finished);
        }

        let mut proc_err: Option<HarnessError> = None;
        if let Some(ref mut tree) = self.process {
            let res = if writer_finished {
                let grace = timeout.min(Duration::from_millis(400));
                tree.shutdown_gracefully_or_terminate(grace, timeout)
            } else {
                // Writer is blocked in OS pipe write (child is not draining stdin);
                // terminate the Job Object immediately to break the pipe and unblock threads.
                tree.terminate_and_wait(timeout)
            };
            if let Err(err) = res {
                proc_err = Some(HarnessError::new(format!(
                    "shutting down codex process tree failed: {err}"
                )));
            }
        }

        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }

        match proc_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for CodexClient {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_secs(2));
    }
}

fn build_thread_start_params(req: &ThreadStartRequest) -> Result<Value, HarnessError> {
    serde_json::to_value(req)
        .map_err(|err| HarnessError::new(format!("serialize thread/start params failed: {err}")))
}

fn build_thread_resume_params(req: &ThreadResumeRequest) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("threadId".to_string(), Value::String(req.thread_id.clone()));
    params.insert("excludeTurns".to_string(), Value::Bool(req.exclude_turns));
    if let Some(ref cwd) = req.cwd {
        params.insert("cwd".to_string(), Value::String(cwd.clone()));
    }
    if let Some(ref model) = req.model {
        params.insert("model".to_string(), Value::String(model.clone()));
    }
    if let Some(ref approval_policy) = req.approval_policy {
        params.insert(
            "approvalPolicy".to_string(),
            Value::String(approval_policy.clone()),
        );
    }
    if let Some(ref approvals_reviewer) = req.approvals_reviewer {
        params.insert(
            "approvalsReviewer".to_string(),
            Value::String(approvals_reviewer.clone()),
        );
    }
    if let Some(ref sandbox) = req.sandbox {
        params.insert("sandbox".to_string(), Value::String(sandbox.clone()));
    }
    Value::Object(params)
}

fn build_thread_fork_params(req: &ThreadForkRequest) -> Result<Value, HarnessError> {
    if req.thread_id.trim().is_empty() {
        return Err(HarnessError::new("thread/fork 需要非空的源 threadId"));
    }
    serde_json::to_value(req)
        .map_err(|err| HarnessError::new(format!("serialize thread/fork params failed: {err}")))
}

fn build_turn_start_params(req: &TurnStartRequest) -> Result<Value, HarnessError> {
    let input_items = build_codex_turn_input_items(&req.input_text, &req.local_images)?;
    let mut params = serde_json::Map::new();
    params.insert("threadId".to_string(), Value::String(req.thread_id.clone()));
    params.insert("input".to_string(), Value::Array(input_items));
    if let Some(ref model) = req.model {
        params.insert("model".to_string(), Value::String(model.clone()));
    }
    if let Some(ref effort) = req.effort {
        params.insert("effort".to_string(), Value::String(effort.clone()));
    }
    if let Some(ref cwd) = req.cwd {
        params.insert("cwd".to_string(), Value::String(cwd.clone()));
    }
    if let Some(ref approval_policy) = req.approval_policy {
        params.insert(
            "approvalPolicy".to_string(),
            Value::String(approval_policy.clone()),
        );
    }
    if let Some(ref approvals_reviewer) = req.approvals_reviewer {
        params.insert(
            "approvalsReviewer".to_string(),
            Value::String(approvals_reviewer.clone()),
        );
    }
    if let Some(ref sandbox_policy) = req.sandbox_policy {
        params.insert("sandboxPolicy".to_string(), sandbox_policy.clone());
    }
    Ok(Value::Object(params))
}

fn build_turn_steer_params(
    thread_id: &str,
    expected_turn_id: &str,
    input: Vec<Value>,
) -> Result<Value, HarnessError> {
    if thread_id.trim().is_empty() || expected_turn_id.trim().is_empty() {
        return Err(HarnessError::new(
            "turn/steer 需要非空的 threadId 与 expectedTurnId",
        ));
    }
    if input.is_empty() {
        return Err(HarnessError::new("turn/steer input 不能为空"));
    }
    Ok(json!({
        "threadId": thread_id,
        "expectedTurnId": expected_turn_id,
        "input": input,
    }))
}

fn parse_turn_steer_result(value: Value) -> TurnSteerResult {
    let turn_id = value
        .get("turn")
        .and_then(|t| str_field(t, "id"))
        .or_else(|| str_field(&value, "turnId"));
    TurnSteerResult {
        turn_id,
        raw: value,
    }
}

fn encode_server_request_reply(
    request_id: &Value,
    reply: ServerRequestResponse,
) -> Result<String, HarnessError> {
    let wire_reply = match reply {
        ServerRequestResponse::Result(result) => json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": result,
        }),
        ServerRequestResponse::Error {
            code,
            message,
            data,
        } => {
            let mut err_obj = serde_json::Map::new();
            err_obj.insert("code".to_string(), Value::from(code));
            err_obj.insert("message".to_string(), Value::String(message));
            if let Some(d) = data {
                err_obj.insert("data".to_string(), d);
            }
            json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "error": Value::Object(err_obj),
            })
        }
    };
    serde_json::to_string(&wire_reply)
        .map_err(|e| HarnessError::new(format!("serialize server request reply failed: {e}")))
}

#[allow(clippy::too_many_arguments)]
fn run_reader_loop<R: Read>(
    connection_generation: u64,
    reader: R,
    pending: PendingRpcMap,
    pending_server_requests: PendingServerRequestMap,
    reply_tx: Sender<String>,
    event_tx: Sender<CodexEvent>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    server_request_handler: Option<ServerRequestHandler>,
) {
    let mut br = BufReader::new(reader);
    let mut line = String::new();
    let close_reason;

    loop {
        line.clear();
        match br.read_line(&mut line) {
            Ok(0) => {
                close_reason = "stdout EOF".to_string();
                break;
            }
            Err(err) => {
                close_reason = format!("stdout read error: {err}");
                break;
            }
            Ok(_) => {}
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };

        let has_id = obj.contains_key("id") && !obj["id"].is_null();
        let method = obj.get("method").and_then(Value::as_str);

        if has_id && let Some(method_name) = method {
            // Bidirectional ServerRequest from codex app-server.
            let request_id = obj["id"].clone();
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            if let Some(ref handler) = server_request_handler {
                let reply = handler(&request_id, method_name, &params);
                if let Ok(encoded) = encode_server_request_reply(&request_id, reply) {
                    send_reply_reliable(&reply_tx, encoded);
                }
                continue;
            }

            match classify_codex_server_request(&request_id, method_name, &params) {
                CodexServerRequestDispatch::Interactive(req) => {
                    if let Ok(mut map) = pending_server_requests.lock() {
                        map.insert(req.request_key.clone(), req.request_id.clone());
                    }
                    send_event_nonblocking(&event_tx, CodexEvent::ServerRequestReceived(req));
                }
                CodexServerRequestDispatch::DynamicToolCall(mut req) => {
                    req.connection_generation = connection_generation;
                    let request_key = req.request_key.clone();
                    let raw_id = req.request_id.clone();
                    if let Ok(mut map) = pending_server_requests.lock() {
                        map.insert(request_key.clone(), raw_id.clone());
                    }
                    // Deliver critical dynamic tool invocations reliably (never drop via try_send).
                    // If the consumer is completely stalled past the generous timeout, fail cleanly
                    // with a structured `success: false` tool reply so the app-server never hangs.
                    if event_tx
                        .send_timeout(
                            CodexEvent::DynamicToolCallRequested(req),
                            SERVER_REPLY_SEND_TIMEOUT,
                        )
                        .is_err()
                    {
                        let still_pending = pending_server_requests
                            .lock()
                            .ok()
                            .and_then(|mut map| map.remove(&request_key))
                            .is_some();
                        if still_pending {
                            let fail_resp = CodexDynamicToolCallResponse::err_text(
                                "workbench event queue unavailable while routing item/tool/call",
                            );
                            if let Ok(payload) = serde_json::to_value(&fail_resp)
                                && let Ok(encoded) = encode_server_request_reply(
                                    &raw_id,
                                    ServerRequestResponse::Result(payload),
                                )
                            {
                                send_reply_reliable(&reply_tx, encoded);
                            }
                        }
                    }
                }
                CodexServerRequestDispatch::Unsupported {
                    method,
                    thread_id,
                    reason,
                } => {
                    send_event_nonblocking(
                        &event_tx,
                        CodexEvent::ServerRequestRejected {
                            request_id: request_id.clone(),
                            thread_id,
                            method,
                            reason: reason.clone(),
                        },
                    );
                    let reply = ServerRequestResponse::Error {
                        code: JSONRPC_METHOD_NOT_FOUND,
                        message: reason,
                        data: None,
                    };
                    if let Ok(encoded) = encode_server_request_reply(&request_id, reply) {
                        send_reply_reliable(&reply_tx, encoded);
                    }
                }
            }
            continue;
        }

        if has_id {
            // Response to one of our outgoing requests.
            if let Some(id_num) = obj["id"].as_i64()
                && let Ok(mut map) = pending.lock()
                && let Some(waiter) = map.remove(&id_num)
            {
                let res = if let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) {
                    let code = err_val.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                    let mut msg = err_val
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown JSON-RPC error")
                        .to_string();
                    if let Some(info) = err_val
                        .get("data")
                        .and_then(|d| d.get("codexErrorInfo"))
                        .filter(|v| !v.is_null())
                    {
                        let info_text = info
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| info.to_string());
                        if !info_text.trim().is_empty() && !msg.contains(&info_text) {
                            msg.push_str(&format!(" (codexErrorInfo: {info_text})"));
                        }
                    }
                    Err(HarnessError::rpc(code, msg))
                } else {
                    Ok(obj.get("result").cloned().unwrap_or(Value::Null))
                };
                let _ = waiter.send(res);
            }
            continue;
        }

        if let Some(method_name) = method {
            let params = obj.get("params").unwrap_or(&Value::Null);
            if let Some(event) = parse_codex_notification(method_name, params) {
                if let CodexEvent::ServerRequestResolved {
                    ref request_key, ..
                } = event
                    && let Ok(mut map) = pending_server_requests.lock()
                {
                    map.remove(request_key);
                }
                send_event_nonblocking(&event_tx, event);
            }
        }
    }

    // Fail any in-flight callers immediately when transport terminates and clear pending server requests.
    let recent_stderr = stderr_lines
        .lock()
        .map(|g| g.iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    if let Ok(mut map) = pending.lock() {
        for (_, waiter) in map.drain() {
            let _ = waiter.send(Err(HarnessError::new(format!(
                "codex stdio closed: {close_reason}"
            ))));
        }
    }
    if let Ok(mut map) = pending_server_requests.lock() {
        map.clear();
    }
    send_event_nonblocking(
        &event_tx,
        CodexEvent::TransportClosed {
            reason: close_reason,
            recent_stderr,
        },
    );
}

fn send_reply_reliable(reply_tx: &Sender<String>, encoded: String) {
    let _ = reply_tx.send_timeout(encoded, SERVER_REPLY_SEND_TIMEOUT);
}

fn send_event_nonblocking(tx: &Sender<CodexEvent>, event: CodexEvent) {
    match tx.try_send(event) {
        Ok(()) => {}
        Err(TrySendError::Full(ev)) => {
            let _ = tx.send_timeout(ev, Duration::from_millis(100));
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Parses a Codex `ServerNotification` `(method, params)` into a typed [`CodexEvent`].
pub fn parse_codex_notification(method: &str, params: &Value) -> Option<CodexEvent> {
    match method {
        "turn/started" => {
            let thread_id = str_field(params, "threadId")?;
            let turn = params.get("turn")?;
            let turn_id = str_field(turn, "id")?;
            let started_at = turn.get("startedAt").and_then(Value::as_i64);
            Some(CodexEvent::TurnStarted {
                thread_id,
                turn_id,
                started_at,
            })
        }
        "turn/completed" => {
            let thread_id = str_field(params, "threadId")?;
            let turn = params.get("turn")?;
            let turn_id = str_field(turn, "id")?;
            let status = str_field(turn, "status")
                .as_deref()
                .map(CodexTurnStatus::from_wire)
                .unwrap_or(CodexTurnStatus::Completed);
            let duration_ms = turn
                .get("durationMs")
                .and_then(Value::as_i64)
                .and_then(|v| u64::try_from(v).ok());
            let error_message = turn
                .get("error")
                .and_then(|e| str_field(e, "message"));
            Some(CodexEvent::TurnCompleted {
                thread_id,
                turn_id,
                status,
                duration_ms,
                error_message,
            })
        }
        "item/started" => {
            let thread_id = str_field(params, "threadId")?;
            let turn_id = str_field(params, "turnId").unwrap_or_default();
            let item = parse_thread_item(params.get("item")?)?;
            Some(CodexEvent::ItemStarted {
                thread_id,
                turn_id,
                item,
            })
        }
        "item/completed" => {
            let thread_id = str_field(params, "threadId")?;
            let turn_id = str_field(params, "turnId").unwrap_or_default();
            let item = parse_thread_item(params.get("item")?)?;
            Some(CodexEvent::ItemCompleted {
                thread_id,
                turn_id,
                item,
            })
        }
        "item/agentMessage/delta" => Some(CodexEvent::AgentMessageDelta {
            thread_id: str_field(params, "threadId")?,
            turn_id: str_field(params, "turnId").unwrap_or_default(),
            item_id: str_field(params, "itemId")?,
            delta: str_field(params, "delta").unwrap_or_default(),
        }),
        "item/reasoning/summaryTextDelta" => Some(CodexEvent::ReasoningSummaryTextDelta {
            thread_id: str_field(params, "threadId")?,
            turn_id: str_field(params, "turnId").unwrap_or_default(),
            item_id: str_field(params, "itemId")?,
            summary_index: params
                .get("summaryIndex")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            delta: str_field(params, "delta").unwrap_or_default(),
        }),
        "item/reasoning/textDelta" => Some(CodexEvent::ReasoningTextDelta {
            thread_id: str_field(params, "threadId")?,
            turn_id: str_field(params, "turnId").unwrap_or_default(),
            item_id: str_field(params, "itemId")?,
            content_index: params
                .get("contentIndex")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            delta: str_field(params, "delta").unwrap_or_default(),
        }),
        "item/commandExecution/outputDelta" => Some(CodexEvent::CommandOutputDelta {
            thread_id: str_field(params, "threadId")?,
            turn_id: str_field(params, "turnId").unwrap_or_default(),
            item_id: str_field(params, "itemId")?,
            delta: str_field(params, "delta").unwrap_or_default(),
        }),
        "item/fileChange/outputDelta" => Some(CodexEvent::FileChangeOutputDelta {
            thread_id: str_field(params, "threadId")?,
            turn_id: str_field(params, "turnId").unwrap_or_default(),
            item_id: str_field(params, "itemId")?,
            delta: str_field(params, "delta").unwrap_or_default(),
        }),
        "item/fileChange/patchUpdated" => Some(CodexEvent::FileChangePatchUpdated {
            thread_id: str_field(params, "threadId")?,
            turn_id: str_field(params, "turnId").unwrap_or_default(),
            item_id: str_field(params, "itemId")?,
            changes: parse_file_change_entries(params.get("changes")),
        }),
        "turn/diff/updated" => Some(CodexEvent::TurnDiffUpdated {
            thread_id: str_field(params, "threadId")?,
            turn_id: str_field(params, "turnId").unwrap_or_default(),
            diff: str_field(params, "diff").unwrap_or_default(),
        }),
        "serverRequest/resolved" => {
            let thread_id = str_field(params, "threadId")?;
            let request_id = params.get("requestId")?.clone();
            if request_id.is_null() {
                return None;
            }
            let request_key = request_id_key(&request_id);
            Some(CodexEvent::ServerRequestResolved {
                thread_id,
                request_id,
                request_key,
            })
        }
        "thread/tokenUsage/updated" => {
            let thread_id = str_field(params, "threadId")?;
            let turn_id = str_field(params, "turnId").unwrap_or_default();
            let usage = params.get("tokenUsage")?;
            let opt_u64 = |parent: Option<&Value>, key: &str| {
                parent
                    .and_then(|obj| obj.get(key))
                    .and_then(Value::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
            };
            let last_obj = usage.get("last");
            let total_obj = usage.get("total");
            let last_total = opt_u64(last_obj, "totalTokens");
            let last_input = opt_u64(last_obj, "inputTokens");
            let last_cached_input = opt_u64(last_obj, "cachedInputTokens");
            let last_output = opt_u64(last_obj, "outputTokens");
            let total_tokens = opt_u64(total_obj, "totalTokens");
            let total_input_tokens = opt_u64(total_obj, "inputTokens");
            let total_cached_input_tokens = opt_u64(total_obj, "cachedInputTokens");
            let total_output_tokens = opt_u64(total_obj, "outputTokens");
            let total_reasoning_output_tokens = opt_u64(total_obj, "reasoningOutputTokens");
            // C-06 (Orca codex-context-usage.ts):
            // - Only `last.totalTokens > 0` measures current context usage (`0` is not a
            //   measurement, and `total.totalTokens` is cumulative session spend).
            // - `modelContextWindow` must be > 0; when absent/0, report `None` so downstream clears
            //   any stale window from a previous model rather than computing a wrong percentage.
            let context_used_tokens = last_total.filter(|&v| v > 0);
            let context_window_tokens = usage
                .get("modelContextWindow")
                .and_then(Value::as_i64)
                .and_then(|v| u64::try_from(v).ok())
                .filter(|&v| v > 0);
            Some(CodexEvent::TokenUsageUpdated {
                thread_id,
                turn_id,
                context_used_tokens,
                total_tokens,
                context_window_tokens,
                total_input_tokens,
                total_cached_input_tokens,
                total_output_tokens,
                total_reasoning_output_tokens,
                last_input_tokens: last_input,
                last_cached_input_tokens: last_cached_input,
                last_output_tokens: last_output,
            })
        }
        "account/rateLimits/updated" => parse_codex_rate_limits_update(params)
            .map(CodexEvent::RateLimitsUpdated),
        "account/updated" => Some(CodexEvent::AccountUpdated),
        "thread/status/changed" => {
            let thread_id = str_field(params, "threadId")?;
            let status_obj = params.get("status")?;
            let status = match str_field(status_obj, "type").as_deref() {
                Some("notLoaded") => CodexThreadStatus::NotLoaded,
                Some("idle") => CodexThreadStatus::Idle,
                Some("systemError") => CodexThreadStatus::SystemError,
                Some("active") => {
                    let flags = status_obj
                        .get("activeFlags")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let waiting_on_approval = flags
                        .iter()
                        .any(|v| v.as_str() == Some("waitingOnApproval"));
                    let waiting_on_user_input = flags
                        .iter()
                        .any(|v| v.as_str() == Some("waitingOnUserInput"));
                    CodexThreadStatus::Active {
                        waiting_on_approval,
                        waiting_on_user_input,
                    }
                }
                _ => return None,
            };
            Some(CodexEvent::ThreadStatusChanged { thread_id, status })
        }
        "error" => {
            let thread_id = str_field(params, "threadId").unwrap_or_default();
            let turn_id = str_field(params, "turnId").unwrap_or_default();
            let message = params
                .get("error")
                .and_then(|e| str_field(e, "message"))
                .or_else(|| str_field(params, "message"))
                .unwrap_or_else(|| "Codex 发生未知错误".to_string());
            let will_retry = params
                .get("willRetry")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let codex_error_info = extract_codex_error_info_kind(params);
            Some(CodexEvent::Error {
                thread_id,
                turn_id,
                message,
                will_retry,
                codex_error_info,
            })
        }
        "warning" => Some(CodexEvent::Warning {
            thread_id: str_field(params, "threadId"),
            message: str_field(params, "message")?,
        }),
        _ => None,
    }
}

fn parse_rate_limit_window(val: &Value) -> CodexRateLimitWindow {
    let used_percent = val.get("usedPercent").and_then(|v| {
        v.as_u64()
            .map(|n| n.min(100) as u8)
            .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f.round().clamp(0.0, 100.0) as u8))
    });
    let resets_at = val.get("resetsAt").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f.round() as i64))
    });
    let window_duration_mins = val.get("windowDurationMins").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
    });
    CodexRateLimitWindow {
        used_percent,
        resets_at,
        window_duration_mins,
    }
}

fn parse_codex_rate_limits_update(params: &Value) -> Option<CodexRateLimitsUpdate> {
    let update = params.get("rateLimits")?.as_object()?;
    let limit_id = update
        .get("limitId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref id) = limit_id
        && id != "codex"
    {
        return None;
    }
    let parse_slot = |key: &str| -> Option<Option<CodexRateLimitWindow>> {
        let val = update.get(key)?;
        if val.is_null() {
            Some(None)
        } else if val.is_object() {
            Some(Some(parse_rate_limit_window(val)))
        } else {
            None
        }
    };
    let plan_type = update
        .get("planType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let rate_limit_reached_type = update.get("rateLimitReachedType").map(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    Some(CodexRateLimitsUpdate {
        limit_id,
        plan_type,
        rate_limit_reached_type,
        primary: parse_slot("primary"),
        secondary: parse_slot("secondary"),
    })
}

/// Extracts the error-kind identifier from `codexErrorInfo` on an `error` notification (`WO-088`, `C-05`).
pub fn extract_codex_error_info_kind(params: &Value) -> Option<String> {
    let info = params
        .get("error")
        .and_then(|e| e.get("codexErrorInfo"))
        .or_else(|| params.get("codexErrorInfo"))
        .filter(|v| !v.is_null())?;
    if let Some(s) = info.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    if let Some(obj) = info.as_object() {
        if let Some(s) = obj
            .get("error")
            .or_else(|| obj.get("type"))
            .or_else(|| obj.get("kind"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
        if obj.len() == 1
            && let Some(key) = obj.keys().next()
            && !key.trim().is_empty()
        {
            return Some(key.clone());
        }
    }
    None
}

fn parse_codex_model(val: &Value) -> Option<CodexModelInfo> {
    let id = str_field(val, "id")?;
    let model = str_field(val, "model").unwrap_or_else(|| id.clone());
    let display_name = str_field(val, "displayName").unwrap_or_else(|| model.clone());
    let description = str_field(val, "description").unwrap_or_default();
    let default_reasoning_effort = str_field(val, "defaultReasoningEffort");
    let supported_reasoning_efforts = val
        .get("supportedReasoningEfforts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .or_else(|| str_field(item, "reasoningEffort"))
                })
                .collect()
        })
        .unwrap_or_default();
    let is_default = val
        .get("isDefault")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let hidden = val.get("hidden").and_then(Value::as_bool).unwrap_or(false);
    let supports_image = parse_model_supports_image(val);

    Some(CodexModelInfo {
        id,
        model,
        display_name,
        description,
        default_reasoning_effort,
        supported_reasoning_efforts,
        supports_image,
        is_default,
        hidden,
    })
}

fn parse_model_supports_image(val: &Value) -> Option<bool> {
    if let Some(arr) = val
        .get("inputModalities")
        .or_else(|| val.get("input_modalities"))
        .and_then(Value::as_array)
        && !arr.is_empty()
    {
        let has_image = arr.iter().any(|entry| {
            entry
                .as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("image"))
        });
        return Some(has_image);
    }
    for key in [
        "supportsImage",
        "supports_image",
        "supportsVision",
        "supports_vision",
    ] {
        if let Some(flag) = val.get(key).and_then(Value::as_bool) {
            return Some(flag);
        }
    }
    None
}

pub fn parse_thread_item(val: &Value) -> Option<CodexThreadItem> {
    let id = str_field(val, "id")?;
    let item_type = str_field(val, "type")?;

    match item_type.as_str() {
        "userMessage" => {
            let mut local_image_paths = Vec::new();
            let text = val
                .get("content")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| {
                            if let Some(s) = part.as_str() {
                                return Some(s.to_string());
                            }
                            let part_type = part.get("type").and_then(Value::as_str);
                            if part_type == Some("localImage") {
                                if let Some(path) = str_field(part, "path") {
                                    local_image_paths.push(path);
                                }
                                return None;
                            }
                            let is_text = part_type.is_none_or(|t| t == "text");
                            if is_text {
                                str_field(part, "text")
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|s| !s.is_empty())
                .or_else(|| str_field(val, "text"))
                .unwrap_or_default();
            Some(CodexThreadItem::UserMessage {
                id,
                text,
                local_image_paths,
            })
        }
        "agentMessage" => Some(CodexThreadItem::AgentMessage {
            id,
            text: str_field(val, "text").unwrap_or_default(),
            phase: str_field(val, "phase"),
        }),
        "reasoning" => Some(CodexThreadItem::Reasoning {
            id,
            summary: string_array_field(val, "summary"),
            content: string_array_field(val, "content"),
        }),
        "commandExecution" => Some(CodexThreadItem::CommandExecution {
            id,
            command: str_field(val, "command").unwrap_or_default(),
            cwd: str_field(val, "cwd"),
            status: parse_wire_tool_status(str_field(val, "status").as_deref()),
            aggregated_output: str_field(val, "aggregatedOutput"),
            exit_code: val
                .get("exitCode")
                .and_then(Value::as_i64)
                .map(|c| c as i32),
            duration_ms: val
                .get("durationMs")
                .and_then(Value::as_i64)
                .and_then(|v| u64::try_from(v).ok()),
        }),
        "fileChange" => {
            let changes = parse_file_change_entries(val.get("changes"));
            Some(CodexThreadItem::FileChange {
                id,
                status: parse_wire_tool_status(str_field(val, "status").as_deref()),
                changes,
            })
        }
        "mcpToolCall" => {
            let output_text = val
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|c| str_field(c, "text"))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|s| !s.is_empty());
            let error_message = val.get("error").and_then(|e| str_field(e, "message"));
            Some(CodexThreadItem::McpToolCall {
                id,
                server: str_field(val, "server").unwrap_or_else(|| "mcp".to_string()),
                tool: str_field(val, "tool").unwrap_or_else(|| "tool".to_string()),
                status: parse_wire_tool_status(str_field(val, "status").as_deref()),
                output_text,
                error_message,
                duration_ms: val
                    .get("durationMs")
                    .and_then(Value::as_i64)
                    .and_then(|v| u64::try_from(v).ok()),
            })
        }
        "dynamicToolCall" => {
            let output_text = val
                .get("contentItems")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|c| str_field(c, "text"))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|s| !s.is_empty());
            Some(CodexThreadItem::DynamicToolCall {
                id,
                tool: str_field(val, "tool").unwrap_or_else(|| "tool".to_string()),
                status: parse_wire_tool_status(str_field(val, "status").as_deref()),
                output_text,
                duration_ms: val
                    .get("durationMs")
                    .and_then(Value::as_i64)
                    .and_then(|v| u64::try_from(v).ok()),
            })
        }
        "webSearch" => Some(CodexThreadItem::WebSearch {
            id,
            query: str_field(val, "query").unwrap_or_default(),
        }),
        "collabAgentToolCall" => Some(CodexThreadItem::CollabAgentToolCall {
            id,
            tool: str_field(val, "tool").unwrap_or_else(|| "spawnAgent".to_string()),
            prompt: str_field(val, "prompt"),
            status: parse_wire_tool_status(str_field(val, "status").as_deref()),
        }),
        _ => {
            let detail = str_field(val, "text")
                .or_else(|| str_field(val, "review"))
                .unwrap_or_default();
            Some(CodexThreadItem::Other {
                id,
                summary: item_type.clone(),
                item_type,
                detail,
            })
        }
    }
}

fn parse_file_change_entries(value: Option<&Value>) -> Vec<CodexFileChange> {
    value
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| {
                    let path = str_field(entry, "path")?;
                    let diff = str_field(entry, "diff").unwrap_or_default();
                    let kind = entry
                        .get("kind")
                        .and_then(|k| {
                            k.as_str()
                                .map(str::to_string)
                                .or_else(|| str_field(k, "type"))
                        })
                        .unwrap_or_else(|| "update".to_string());
                    Some(CodexFileChange { path, kind, diff })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_wire_tool_status(raw: Option<&str>) -> ToolStatus {
    match raw {
        Some("completed") => ToolStatus::Succeeded,
        Some("failed" | "declined" | "interrupted") => ToolStatus::Failed,
        _ => ToolStatus::Running,
    }
}

fn classify_tool_category(tool_name: &str) -> ToolCategory {
    let lower = tool_name.to_ascii_lowercase();
    if lower.contains("read") || lower.contains("grep") || lower.contains("glob") || lower.contains("find") {
        ToolCategory::Read
    } else if lower.contains("edit") || lower.contains("write") || lower.contains("patch") {
        ToolCategory::Edit
    } else if lower.contains("web") || lower.contains("search") || lower.contains("fetch") {
        ToolCategory::Web
    } else if lower.contains("exec") || lower.contains("shell") || lower.contains("bash") || lower.contains("cmd") {
        ToolCategory::Exec
    } else {
        ToolCategory::Agent
    }
}

fn str_field(obj: &Value, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn string_array_field(obj: &Value, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| str_field(v, "text"))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::PipeReader;

    fn spawn_mock_codex_pipe_server<F>(server_fn: F) -> (CodexClient, JoinHandle<()>)
    where
        F: FnOnce(PipeReader, std::io::PipeWriter) + Send + 'static,
    {
        let (c2s_read, c2s_write) = std::io::pipe().expect("create c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("create s2c pipe");
        let server_thread = thread::spawn(move || server_fn(c2s_read, s2c_write));
        let client = CodexClient::from_io(s2c_read, c2s_write, None);
        (client, server_thread)
    }

    fn send_json_line(w: &mut impl Write, val: &Value) {
        let s = serde_json::to_string(val).unwrap();
        w.write_all(s.as_bytes()).unwrap();
        w.write_all(b"\n").unwrap();
        w.flush().unwrap();
    }

    #[test]
    fn codex_stdio_mock_covers_handshake_models_thread_start_resume_streaming_tokens_interrupt_and_server_request_rejection()
    {
        let (mut client, server_thread) = spawn_mock_codex_pipe_server(|reader, mut writer| {
            let mut br = BufReader::new(reader);
            let mut line = String::new();
            let mut saw_initialized = false;
            let mut saw_server_request_rejection = false;

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();

                // Verify client answered our unsupported ServerRequest with -32601.
                if msg.get("id").and_then(Value::as_str) == Some("srv-req-1") {
                    assert_eq!(msg["error"]["code"].as_i64(), Some(JSONRPC_METHOD_NOT_FOUND));
                    saw_server_request_rejection = true;
                    continue;
                }

                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();

                match method {
                    "initialize" => {
                        assert_eq!(msg["params"]["clientInfo"]["name"], "gpui-harness-workbench");
                        send_json_line(
                            &mut writer,
                            &json!({
                                "id": id.unwrap(),
                                "result": {
                                    "userAgent": "codex-mock/0.177.0",
                                    "codexHome": "C:\\Users\\test\\.codex",
                                    "platformFamily": "windows",
                                    "platformOs": "windows"
                                }
                            }),
                        );
                    }
                    "initialized" => {
                        assert!(id.is_none());
                        saw_initialized = true;
                    }
                    "model/list" => {
                        let cursor = msg["params"].get("cursor").and_then(Value::as_str);
                        if cursor.is_none() {
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "data": [{
                                            "id": "m-1",
                                            "model": "gpt-5.3-codex",
                                            "displayName": "GPT-5.3 Codex",
                                            "description": "Primary coding model",
                                            "defaultReasoningEffort": "high",
                                            "supportedReasoningEfforts": [
                                                {"reasoningEffort": "low", "description": "Fast"},
                                                {"reasoningEffort": "high", "description": "Deep"}
                                            ],
                                            "isDefault": true,
                                            "hidden": false
                                        }],
                                        "nextCursor": "page-2"
                                    }
                                }),
                            );
                        } else {
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "data": [{
                                            "id": "m-2",
                                            "model": "gpt-5.2-codex",
                                            "displayName": "GPT-5.2 Codex",
                                            "description": "Secondary model",
                                            "defaultReasoningEffort": "medium",
                                            "supportedReasoningEfforts": [],
                                            "isDefault": false,
                                            "hidden": false
                                        }],
                                        "nextCursor": null
                                    }
                                }),
                            );
                        }
                    }
                    "thread/start" => {
                        assert_eq!(msg["params"]["cwd"], r"D:\Projects\demo");
                        send_json_line(
                            &mut writer,
                            &json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": "codex-thr-100" },
                                    "model": "gpt-5.3-codex",
                                    "cwd": r"D:\Projects\demo",
                                    "reasoningEffort": "high"
                                }
                            }),
                        );
                    }
                    "thread/resume" => {
                        assert_eq!(msg["params"]["threadId"], "codex-thr-100");
                        send_json_line(
                            &mut writer,
                            &json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": "codex-thr-100" },
                                    "model": "gpt-5.3-codex",
                                    "cwd": r"D:\Projects\demo"
                                }
                            }),
                        );
                    }
                    "thread/read" => {
                        send_json_line(
                            &mut writer,
                            &json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": msg["params"]["threadId"], "turns": [] }
                                }
                            }),
                        );
                    }
                    "turn/start" => {
                        assert_eq!(msg["params"]["threadId"], "codex-thr-100");
                        assert_eq!(msg["params"]["effort"], "high");
                        let text = msg["params"]["input"][0]["text"].as_str().unwrap();
                        let turn_id = if text.contains("interrupt") {
                            "turn-2"
                        } else {
                            "turn-1"
                        };
                        send_json_line(
                            &mut writer,
                            &json!({
                                "id": id.unwrap(),
                                "result": {
                                    "turn": { "id": turn_id, "status": "inProgress", "items": [] }
                                }
                            }),
                        );

                        if turn_id == "turn-1" {
                            // Emit full streaming lifecycle notifications + 1 unsupported ServerRequest.
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turn": { "id": "turn-1", "status": "inProgress", "items": [], "startedAt": 1700000000 }
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "thread/status/changed",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "status": { "type": "active", "activeFlags": [] }
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/started",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "startedAtMs": 1000,
                                        "item": { "id": "rsn-1", "type": "reasoning", "summary": [], "content": [] }
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/reasoning/summaryTextDelta",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "itemId": "rsn-1",
                                        "summaryIndex": 0,
                                        "delta": "Inspect workspace"
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/reasoning/textDelta",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "itemId": "rsn-1",
                                        "contentIndex": 0,
                                        "delta": "Checking Cargo.toml"
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/started",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "startedAtMs": 1010,
                                        "item": {
                                            "id": "cmd-1",
                                            "type": "commandExecution",
                                            "command": "cargo test",
                                            "cwd": r"D:\Projects\demo",
                                            "status": "inProgress"
                                        }
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/commandExecution/outputDelta",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "itemId": "cmd-1",
                                        "delta": "running 12 tests\n"
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "completedAtMs": 1250,
                                        "item": {
                                            "id": "cmd-1",
                                            "type": "commandExecution",
                                            "command": "cargo test",
                                            "cwd": r"D:\Projects\demo",
                                            "status": "completed",
                                            "aggregatedOutput": "running 12 tests\ntest result: ok.",
                                            "exitCode": 0,
                                            "durationMs": 240
                                        }
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/fileChange/outputDelta",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "itemId": "fc-1",
                                        "delta": "applying patch..."
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "completedAtMs": 1300,
                                        "item": {
                                            "id": "fc-1",
                                            "type": "fileChange",
                                            "status": "completed",
                                            "changes": [{
                                                "path": "src/lib.rs",
                                                "kind": { "type": "update" },
                                                "diff": "@@ -1,1 +1,2 @@\n pub fn a() {}\n+pub fn b() {}"
                                            }]
                                        }
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/agentMessage/delta",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "itemId": "msg-1",
                                        "delta": "Hello "
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/agentMessage/delta",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "itemId": "msg-1",
                                        "delta": "Codex!"
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "completedAtMs": 1400,
                                        "item": {
                                            "id": "msg-1",
                                            "type": "agentMessage",
                                            "text": "Hello Codex!",
                                            "phase": "final_answer"
                                        }
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "thread/tokenUsage/updated",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turnId": "turn-1",
                                        "tokenUsage": {
                                            "total": { "totalTokens": 9000, "inputTokens": 7000, "cachedInputTokens": 0, "outputTokens": 2000, "reasoningOutputTokens": 400 },
                                            "last": { "totalTokens": 4200, "inputTokens": 3800, "cachedInputTokens": 0, "outputTokens": 400, "reasoningOutputTokens": 100 },
                                            "modelContextWindow": 200000
                                        }
                                    }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "warning",
                                    "params": { "threadId": "codex-thr-100", "message": "sandbox warning" }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "id": "srv-req-1",
                                    "method": "account/chatgptAuthTokens/refresh",
                                    "params": { "reason": "unauthorized" }
                                }),
                            );
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-thr-100",
                                        "turn": { "id": "turn-1", "status": "completed", "items": [], "durationMs": 1450 }
                                    }
                                }),
                            );
                        }
                    }
                    "turn/interrupt" => {
                        assert_eq!(msg["params"]["threadId"], "codex-thr-100");
                        assert_eq!(msg["params"]["turnId"], "turn-2");
                        send_json_line(&mut writer, &json!({ "id": id.unwrap(), "result": {} }));
                        send_json_line(
                            &mut writer,
                            &json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-thr-100",
                                    "turn": { "id": "turn-2", "status": "interrupted", "items": [], "durationMs": 300 }
                                }
                            }),
                        );
                    }
                    other => panic!("unexpected mock method: {other}"),
                }
            }

            assert!(saw_initialized, "client must send initialized notification");
            assert!(
                saw_server_request_rejection,
                "client must reply -32601 to unhandled ServerRequest"
            );
        });

        let init = client.initialize().expect("initialize");
        assert_eq!(init.user_agent, "codex-mock/0.177.0");
        assert_eq!(init.platform_os, "windows");

        let models = client.list_all_models().expect("model/list paginated");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model, "gpt-5.3-codex");
        assert_eq!(models[1].model, "gpt-5.2-codex");

        let started = client
            .thread_start(&ThreadStartRequest {
                cwd: Some(r"D:\Projects\demo".to_string()),
                model: Some("gpt-5.3-codex".to_string()),
                ..Default::default()
            })
            .expect("thread/start");
        assert_eq!(started.thread_id, "codex-thr-100");

        let resumed = client
            .thread_resume(&ThreadResumeRequest {
                thread_id: "codex-thr-100".to_string(),
                cwd: Some(r"D:\Projects\demo".to_string()),
                model: Some("gpt-5.3-codex".to_string()),
                exclude_turns: true,
                ..Default::default()
            })
            .expect("thread/resume");
        assert_eq!(resumed.thread_id, "codex-thr-100");

        let read_val = client.thread_read("codex-thr-100", false).expect("thread/read");
        assert_eq!(read_val["thread"]["id"], "codex-thr-100");

        let turn1 = client
            .turn_start(&TurnStartRequest {
                thread_id: "codex-thr-100".to_string(),
                input_text: "run tests".to_string(),
                local_images: Vec::new(),
                model: Some("gpt-5.3-codex".to_string()),
                effort: Some("high".to_string()),
                cwd: Some(r"D:\Projects\demo".to_string()),
                ..Default::default()
            })
            .expect("turn/start 1");
        assert_eq!(turn1.turn_id, "turn-1");

        // Drain all streamed events until TurnCompleted(turn-1).
        let mut collected = Vec::new();
        loop {
            let ev = client
                .events()
                .recv_timeout(Duration::from_secs(3))
                .expect("expected streamed codex event");
            let done = matches!(
                ev,
                CodexEvent::TurnCompleted {
                    ref turn_id,
                    status: CodexTurnStatus::Completed,
                    ..
                } if turn_id == "turn-1"
            );
            collected.push(ev);
            if done {
                break;
            }
        }

        assert!(collected.iter().any(|e| matches!(e, CodexEvent::TurnStarted { turn_id, .. } if turn_id == "turn-1")));
        assert!(collected.iter().any(|e| matches!(e, CodexEvent::ReasoningSummaryTextDelta { delta, .. } if delta == "Inspect workspace")));
        assert!(collected.iter().any(|e| matches!(e, CodexEvent::ReasoningTextDelta { delta, .. } if delta == "Checking Cargo.toml")));
        assert!(collected.iter().any(|e| matches!(e, CodexEvent::CommandOutputDelta { delta, .. } if delta.contains("running 12 tests"))));
        assert!(collected.iter().any(|e| matches!(e, CodexEvent::FileChangeOutputDelta { delta, .. } if delta.contains("applying patch"))));
        assert!(collected.iter().any(|e| matches!(e, CodexEvent::AgentMessageDelta { delta, .. } if delta == "Codex!")));
        assert!(collected.iter().any(|e| matches!(
            e,
            CodexEvent::TokenUsageUpdated {
                context_used_tokens: Some(4200),
                context_window_tokens: Some(200000),
                ..
            }
        )));
        assert!(collected.iter().any(|e| matches!(e, CodexEvent::Warning { message, .. } if message == "sandbox warning")));
        assert!(collected.iter().any(|e| matches!(e, CodexEvent::ServerRequestRejected { method, .. } if method == "account/chatgptAuthTokens/refresh")));

        // Verify fileChange projection marks completed diffs as confirmed for right panel "改动".
        let file_change_item = collected
            .iter()
            .find_map(|e| match e {
                CodexEvent::ItemCompleted { item, .. }
                    if matches!(item, CodexThreadItem::FileChange { .. }) =>
                {
                    item.to_transcript_item(true, None)
                }
                _ => None,
            })
            .expect("projected fileChange TranscriptItem");
        match file_change_item {
            TranscriptItem::ToolCall(rec) => {
                assert_eq!(rec.status, ToolStatus::Succeeded);
                match rec.payload {
                    ToolPayload::Diff { files } => {
                        assert_eq!(files.len(), 1);
                        assert!(files[0].confirmed);
                        assert_eq!(files[0].additions, 1);
                    }
                    other => panic!("expected Diff payload, got {other:?}"),
                }
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        // Verify turn/interrupt lifecycle.
        let turn2 = client
            .turn_start(&TurnStartRequest {
                thread_id: "codex-thr-100".to_string(),
                input_text: "long task to interrupt".to_string(),
                local_images: Vec::new(),
                model: Some("gpt-5.3-codex".to_string()),
                effort: Some("high".to_string()),
                cwd: None,
                ..Default::default()
            })
            .expect("turn/start 2");
        assert_eq!(turn2.turn_id, "turn-2");

        client
            .turn_interrupt("codex-thr-100", "turn-2")
            .expect("turn/interrupt");
        let interrupted = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .expect("interrupted completion event");
        assert!(matches!(
            interrupted,
            CodexEvent::TurnCompleted {
                ref turn_id,
                status: CodexTurnStatus::Interrupted,
                ..
            } if turn_id == "turn-2"
        ));

        client.shutdown(Duration::from_secs(2)).expect("shutdown");
        server_thread.join().expect("mock server exited cleanly");
    }

    #[test]
    fn codex_all_ten_server_requests_reply_once_and_reject_unsupported_with_32601() {
        let replies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let replies_srv = Arc::clone(&replies);

        let (mut client, server_thread) = spawn_mock_codex_pipe_server(move |reader, mut writer| {
            let mut br = BufReader::new(reader);
            let mut line = String::new();

            // Send all 10 codex-cli 0.177.0 ServerRequests + 1 unknown method + 1 serverRequest/resolved.
            let outbound = vec![
                // 1. item/commandExecution/requestApproval
                json!({
                    "id": 101,
                    "method": "item/commandExecution/requestApproval",
                    "params": {
                        "threadId": "thr-1",
                        "turnId": "turn-1",
                        "itemId": "cmd-1",
                        "command": "cargo test --workspace",
                        "cwd": r"D:\repo",
                        "reason": "运行单测",
                        "startedAtMs": 1000
                    }
                }),
                // 2. execCommandApproval (legacy)
                json!({
                    "id": "legacy-exec-1",
                    "method": "execCommandApproval",
                    "params": {
                        "conversationId": "thr-1",
                        "callId": "call-exec-1",
                        "command": ["rm", "-rf", "tmp"],
                        "cwd": r"D:\repo",
                        "parsedCmd": [],
                        "reason": "清理临时目录"
                    }
                }),
                // 3. item/fileChange/requestApproval
                json!({
                    "id": 103,
                    "method": "item/fileChange/requestApproval",
                    "params": {
                        "threadId": "thr-1",
                        "turnId": "turn-1",
                        "itemId": "fc-1",
                        "reason": "允许写入 src/main.rs",
                        "grantRoot": r"D:\repo",
                        "startedAtMs": 1010
                    }
                }),
                // 4. applyPatchApproval (legacy)
                json!({
                    "id": "legacy-patch-1",
                    "method": "applyPatchApproval",
                    "params": {
                        "conversationId": "thr-1",
                        "callId": "call-patch-1",
                        "fileChanges": {
                            "src/a.rs": { "type": "update", "unified_diff": "@@ -1,1 +1,2 @@\n a\n+b" },
                            "src/new.rs": { "type": "add", "content": "pub fn added() {}\n" },
                            "src/old.rs": { "type": "delete", "content": "pub fn removed() {}\n" }
                        },
                        "reason": "应用补丁"
                    }
                }),
                // 5. item/tool/requestUserInput (submitted)
                json!({
                    "id": 105,
                    "method": "item/tool/requestUserInput",
                    "params": {
                        "threadId": "thr-1",
                        "turnId": "turn-1",
                        "itemId": "q-1",
                        "isBlocking": true,
                        "questions": [{
                            "id": "strategy",
                            "header": "策略选择",
                            "question": "选择合并策略",
                            "isOther": true,
                            "isSecret": false,
                            "options": [
                                { "label": "Rebase", "description": "保持线性历史" },
                                { "label": "Merge", "description": "保留合并提交" }
                            ]
                        }]
                    }
                }),
                // 5b. item/tool/requestUserInput (cancelled)
                json!({
                    "id": 106,
                    "method": "item/tool/requestUserInput",
                    "params": {
                        "threadId": "thr-1",
                        "turnId": "turn-1",
                        "itemId": "q-2",
                        "isBlocking": true,
                        "questions": [{
                            "id": "note",
                            "header": "备注",
                            "question": "补充说明",
                            "isOther": true,
                            "isSecret": false,
                            "options": null
                        }]
                    }
                }),
                // 6. mcpServer/elicitation/request (form)
                json!({
                    "id": 107,
                    "method": "mcpServer/elicitation/request",
                    "params": {
                        "threadId": "thr-1",
                        "turnId": "turn-1",
                        "serverName": "github-mcp",
                        "mode": "form",
                        "message": "允许创建 PR 吗？",
                        "requestedSchema": {
                            "type": "object",
                            "properties": {
                                "draft": { "type": "boolean", "default": true }
                            }
                        }
                    }
                }),
                // 7. item/permissions/requestApproval
                json!({
                    "id": 108,
                    "method": "item/permissions/requestApproval",
                    "params": {
                        "threadId": "thr-1",
                        "turnId": "turn-1",
                        "itemId": "perm-1",
                        "cwd": r"D:\repo",
                        "reason": "需要联网拉取依赖",
                        "startedAtMs": 1020,
                        "permissions": {
                            "network": { "enabled": true }
                        }
                    }
                }),
                // 8. item/tool/call (supported dynamic tool call -> DynamicToolCallRequested)
                json!({
                    "id": 109,
                    "method": "item/tool/call",
                    "params": { "threadId": "thr-1", "turnId": "turn-1", "callId": "tc-1", "tool": "dyn", "arguments": { "k": "v" } }
                }),
                // 9. account/chatgptAuthTokens/refresh (unsupported -> -32601)
                json!({
                    "id": 110,
                    "method": "account/chatgptAuthTokens/refresh",
                    "params": { "reason": "unauthorized" }
                }),
                // 10. attestation/generate (unsupported -> -32601)
                json!({
                    "id": 111,
                    "method": "attestation/generate",
                    "params": {}
                }),
                // 11. Unknown method (unsupported -> -32601)
                json!({
                    "id": "unknown-112",
                    "method": "experimental/neverRegistered",
                    "params": { "threadId": "thr-1" }
                }),
                // 12. Extra interactive request that server resolves before client answers
                json!({
                    "id": 113,
                    "method": "item/commandExecution/requestApproval",
                    "params": {
                        "threadId": "thr-1",
                        "turnId": "turn-1",
                        "itemId": "cmd-expired",
                        "command": "echo stale",
                        "startedAtMs": 1030
                    }
                }),
            ];
            for msg in &outbound {
                send_json_line(&mut writer, msg);
            }
            send_json_line(
                &mut writer,
                &json!({
                    "method": "serverRequest/resolved",
                    "params": { "threadId": "thr-1", "requestId": 113 }
                }),
            );

            // Read every response sent back by client until pipe closes.
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
                    replies_srv.lock().unwrap().push(val);
                }
            }
        });

        let mut received = Vec::new();
        let mut dynamic_calls = Vec::new();
        let mut rejected_methods = Vec::new();
        let mut saw_server_resolved_113 = false;

        // Collect all 9 interactive requests + 1 dynamic tool call + 3 rejections + 1 serverRequest/resolved.
        while received.len() < 9
            || dynamic_calls.is_empty()
            || rejected_methods.len() < 3
            || !saw_server_resolved_113
        {
            let ev = client
                .events()
                .recv_timeout(Duration::from_secs(3))
                .expect("expected codex server request event");
            match ev {
                CodexEvent::ServerRequestReceived(req) => received.push(*req),
                CodexEvent::DynamicToolCallRequested(req) => dynamic_calls.push(*req),
                CodexEvent::ServerRequestRejected { method, .. } => rejected_methods.push(method),
                CodexEvent::ServerRequestResolved { request_key, .. }
                    if request_key == "i:113" =>
                {
                    saw_server_resolved_113 = true;
                }
                _ => {}
            }
        }

        assert_eq!(dynamic_calls.len(), 1);
        assert_eq!(dynamic_calls[0].tool, "dyn");
        assert_eq!(dynamic_calls[0].call_id, "tc-1");
        assert_eq!(
            dynamic_calls[0].connection_generation,
            client.connection_generation()
        );
        assert_eq!(
            rejected_methods,
            vec![
                "account/chatgptAuthTokens/refresh",
                "attestation/generate",
                "experimental/neverRegistered"
            ]
        );

        // Verify legacy applyPatchApproval previews are strictly unconfirmed.
        let legacy_patch = received
            .iter()
            .find(|r| r.method == "applyPatchApproval")
            .expect("applyPatchApproval");
        let (patch_card, _) = legacy_patch.to_interaction_card("int-patch".into(), Vec::new());
        match patch_card.payload {
            InteractionPayload::Approval(detail) => {
                assert_eq!(detail.target, ApprovalTargetKind::FileChange);
                assert_eq!(detail.diff_files.len(), 3);
                assert!(detail.diff_files.iter().all(|f| !f.confirmed));
            }
            other => panic!("expected Approval payload, got {other:?}"),
        }

        // Answer each of the 8 active interactive requests, verifying single-reply idempotency.
        for req in &received {
            let res = match req.request_key.as_str() {
                "i:101" => InteractionResolution::Approved { note: None },
                "s:legacy-exec-1" => InteractionResolution::Rejected {
                    note: Some("禁止删除目录".into()),
                },
                "i:103" => InteractionResolution::Rejected { note: None },
                "s:legacy-patch-1" => InteractionResolution::Approved { note: None },
                "i:105" => InteractionResolution::Submitted {
                    selected_options: vec!["opt-0".into()],
                    free_text: Some("保持 squash 清晰".into()),
                },
                "i:106" => InteractionResolution::Cancelled,
                "i:107" => InteractionResolution::Approved { note: None },
                "i:108" => InteractionResolution::Approved { note: None },
                "i:113" => {
                    // Already cleared by serverRequest/resolved -> must NOT send any reply!
                    let sent = client
                        .reply_server_request(
                            &req.request_key,
                            req.build_response(&InteractionResolution::Approved { note: None }),
                        )
                        .expect("reply 113");
                    assert!(!sent, "serverRequest/resolved must prevent duplicate reply");
                    continue;
                }
                other => panic!("unexpected request_key {other}"),
            };

            let first = client
                .reply_server_request(&req.request_key, req.build_response(&res))
                .expect("first reply");
            assert!(first, "first reply for {} must send", req.request_key);

            // Second attempt for the exact same request_key must be a strict no-op.
            let second = client
                .reply_server_request(&req.request_key, req.build_response(&res))
                .expect("second reply");
            assert!(!second, "second reply for {} must be ignored", req.request_key);
        }

        // Answer dynamic tool call 109 once and verify single-reply idempotency.
        let tool_resp = CodexDynamicToolCallResponse::ok_text("dyn-ok");
        assert!(
            client
                .respond_dynamic_tool_call(&dynamic_calls[0].request_key, &tool_resp)
                .expect("first dynamic tool reply")
        );
        assert!(
            !client
                .respond_dynamic_tool_call(&dynamic_calls[0].request_key, &tool_resp)
                .expect("duplicate dynamic tool reply must be no-op")
        );

        assert_eq!(client.pending_server_request_count(), 0);
        client.shutdown(Duration::from_secs(2)).expect("shutdown");
        server_thread.join().expect("server thread joined");

        let recorded = replies.lock().unwrap();
        // Exactly 8 interactive replies + 1 dynamic tool reply + 3 -32601 error replies = 12 total.
        assert_eq!(recorded.len(), 12);

        let find_reply = |id: Value| -> Value {
            let matches: Vec<Value> = recorded
                .iter()
                .filter(|m| m.get("id") == Some(&id))
                .cloned()
                .collect();
            assert_eq!(matches.len(), 1, "expected strictly one reply for id={id}");
            matches.into_iter().next().unwrap()
        };

        assert_eq!(find_reply(json!(101))["result"]["decision"], "accept");
        assert_eq!(
            find_reply(json!("legacy-exec-1"))["result"]["decision"]["denied"]["rejection"],
            "禁止删除目录"
        );
        assert_eq!(find_reply(json!(103))["result"]["decision"], "decline");
        assert_eq!(
            find_reply(json!("legacy-patch-1"))["result"]["decision"],
            "approved"
        );
        assert_eq!(
            find_reply(json!(105))["result"]["answers"]["strategy"]["answers"],
            json!(["Rebase", "保持 squash 清晰"])
        );
        assert_eq!(find_reply(json!(106))["result"]["answers"], json!({}));
        assert_eq!(find_reply(json!(107))["result"]["action"], "accept");
        assert_eq!(
            find_reply(json!(107))["result"]["content"],
            json!({ "draft": true })
        );
        assert_eq!(
            find_reply(json!(108))["result"]["permissions"]["network"]["enabled"],
            json!(true)
        );
        assert_eq!(find_reply(json!(108))["result"]["scope"], "turn");

        let dyn_reply = find_reply(json!(109));
        assert_eq!(dyn_reply["result"]["success"], json!(true));
        assert_eq!(
            dyn_reply["result"]["contentItems"][0]["type"],
            json!("inputText")
        );
        assert_eq!(
            dyn_reply["result"]["contentItems"][0]["text"],
            json!("dyn-ok")
        );

        for unsupported_id in [json!(110), json!(111), json!("unknown-112")] {
            let err_reply = find_reply(unsupported_id);
            assert_eq!(
                err_reply["error"]["code"].as_i64(),
                Some(JSONRPC_METHOD_NOT_FOUND)
            );
            assert!(
                !err_reply["error"]["message"]
                    .as_str()
                    .unwrap_or("")
                    .is_empty()
            );
        }
        assert!(
            recorded.iter().all(|m| m.get("id") != Some(&json!(113))),
            "resolved request 113 must never receive a reply"
        );
    }

    #[cfg(windows)]
    #[test]
    fn r008_codex_client_shutdown_terminates_wedged_child_without_writer_join_deadlock() {
        let launch = CodexLaunchConfig {
            program: PathBuf::from("cmd.exe"),
            args: vec![
                "/C".to_string(),
                "ping -n 30 127.0.0.1 >nul".to_string(),
            ],
            cwd: None,
            env: Vec::new(),
        };
        let mut client =
            CodexClient::spawn(&launch, None).expect("spawn wedged child inside Job Object");
        let job = client.job().expect("Job handle");

        // Saturate Windows anonymous stdin pipe (~4-64 KiB) while child ignores stdin so the
        // writer thread is genuinely blocked in OS WriteFile when shutdown() is invoked.
        let big_payload = "x".repeat(32 * 1024);
        for _ in 0..8 {
            let _ = client.notify("noop", Some(json!({ "pad": big_payload })));
        }

        let started = Instant::now();
        client
            .shutdown(Duration::from_secs(3))
            .expect("shutdown must terminate wedged Job Object cleanly without deadlocking");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "shutdown took too long: {:?}",
            started.elapsed()
        );
        assert!(
            job.alive_pids().expect("query post-shutdown Job PIDs").is_empty(),
            "Job Object must have zero surviving PIDs after shutdown"
        );
    }

    /// Real local `codex.exe app-server --stdio` handshake, model/list, Job Object private
    /// working set sampling, and clean zero-survivor teardown probe (run explicitly with `--ignored --nocapture`).
    #[cfg(windows)]
    #[test]
    #[ignore = "live local codex.exe app-server handshake & Job Object verification probe"]
    fn live_codex_app_server_handshake_model_list_memory_telemetry_and_clean_job_exit() {
        use crate::process::{ProcessTreeSampler, discover_codex_binary_detailed};

        let discovered = discover_codex_binary_detailed(None)
            .expect("local codex.exe must be discoverable on this Windows host");
        println!(
            "[LIVE-PROBE] discovered codex: {} (source={})",
            discovered.path.display(),
            discovered.source.as_str()
        );

        let launch = CodexLaunchConfig::for_binary(discovered.path.clone());
        let mut client =
            CodexClient::spawn(&launch, None).expect("spawn real codex app-server --stdio in Job");
        let root_pid = client.root_pid().expect("root pid");
        println!("[LIVE-PROBE] spawned in Windows Job Object root_pid={root_pid}");

        let init = client.initialize().expect("real initialize + initialized");
        println!(
            "[LIVE-PROBE] initialize OK: userAgent={} platform={}/{} codexHome={}",
            init.user_agent, init.platform_family, init.platform_os, init.codex_home
        );
        assert!(!init.user_agent.is_empty());

        let models = client.list_all_models().expect("real model/list");
        println!("[LIVE-PROBE] model/list returned {} models:", models.len());
        for m in models.iter().take(12) {
            println!(
                "  - id={} model={} displayName={} default={} hidden={} efforts={:?}",
                m.id,
                m.model,
                m.display_name,
                m.is_default,
                m.hidden,
                m.supported_reasoning_efforts
            );
        }

        let job = client.job().expect("Job Object handle");
        let alive_before = job.alive_pids().expect("query alive Job PIDs");
        let mut sampler = ProcessTreeSampler::new();
        let telemetry_active = sampler
            .sample(Some(root_pid), &alive_before)
            .expect("sample active process tree telemetry");
        println!(
            "[LIVE-PROBE] active Job PIDs={:?} | app_pws={:.2} MiB | codex_pws={:.2} MiB | other_children_pws={:.2} MiB | total={:.2} MiB | peak={:.2} MiB | skipped={}",
            telemetry_active.alive_child_pids,
            (telemetry_active.app_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_active.codex_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_active.other_children_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_active.total_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_active.peak_total_private_ws_bytes as f64) / (1024.0 * 1024.0),
            telemetry_active.skipped_pids
        );
        assert!(alive_before.contains(&root_pid));
        assert!(telemetry_active.codex_private_ws_bytes > 0);

        client
            .shutdown(Duration::from_secs(5))
            .expect("graceful/Job shutdown");
        let alive_after = job.alive_pids().expect("query alive Job PIDs after shutdown");
        let telemetry_after = sampler
            .sample(None, &alive_after)
            .expect("sample post-shutdown process tree telemetry");
        println!(
            "[LIVE-PROBE] post-shutdown Job PIDs={:?} (count={}) | app_pws={:.2} MiB | peak_retained={:.2} MiB",
            alive_after,
            alive_after.len(),
            (telemetry_after.app_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_after.peak_total_private_ws_bytes as f64) / (1024.0 * 1024.0),
        );
        assert!(
            alive_after.is_empty(),
            "Job Object must have 0 alive child processes after shutdown, got {alive_after:?}"
        );
    }

    #[test]
    fn m4_01_bidirectional_tool_reply_channel_delivers_all_replies_under_outbound_burst() {
        let total_tool_calls = 32_usize;
        let total_outbound_requests = 48_usize;

        let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("s2c pipe");

        let tool_replies_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let tool_replies_srv = Arc::clone(&tool_replies_seen);

        let server_thread = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut writer = s2c_write;
            let mut line = String::new();
            let mut tool_calls_sent = false;
            let mut outbound_replied = 0usize;

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg.get("method").and_then(Value::as_str);

                if method == Some("initialize") {
                    send_json_line(
                        &mut writer,
                        &json!({
                            "id": msg["id"],
                            "result": {
                                "userAgent": "mock-codex/0.167.0",
                                "codexHome": "C:\\mock",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    );
                } else if method == Some("model/list") {
                    if !tool_calls_sent {
                        tool_calls_sent = true;
                        for idx in 0..total_tool_calls {
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "id": format!("tool-call-{idx}"),
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-t1",
                                        "turnId": "turn-1",
                                        "callId": format!("call-{idx}"),
                                        "tool": "delegate_status"
                                    }
                                }),
                            );
                        }
                    }
                    send_json_line(
                        &mut writer,
                        &json!({
                            "id": msg["id"],
                            "result": { "data": [], "nextCursor": null }
                        }),
                    );
                    outbound_replied += 1;
                } else if method.is_none()
                    && let Some(id_str) = msg.get("id").and_then(Value::as_str)
                    && id_str.starts_with("tool-call-")
                {
                    assert_eq!(msg["result"]["ok"], json!(true));
                    tool_replies_srv.lock().unwrap().push(id_str.to_string());
                }

                if outbound_replied >= total_outbound_requests
                    && tool_replies_srv.lock().unwrap().len() >= total_tool_calls
                {
                    break;
                }
            }
        });

        let handler: ServerRequestHandler = Arc::new(|_id, method, params| {
            if method == "item/tool/call" {
                ServerRequestResponse::Result(json!({
                    "ok": true,
                    "callId": params["callId"],
                }))
            } else {
                ServerRequestResponse::Error {
                    code: JSONRPC_METHOD_NOT_FOUND,
                    message: "unsupported".into(),
                    data: None,
                }
            }
        });

        let mut client = CodexClient::from_io(s2c_read, c2s_write, Some(handler));
        let gen1 = client.connection_generation();
        assert!(gen1 >= 1);
        client.initialize().expect("initialize");

        let rpc = client.rpc_handle().expect("rpc handle");
        assert_eq!(rpc.connection_generation(), gen1);

        let mut callers = Vec::new();
        for _ in 0..total_outbound_requests {
            let rpc_clone = rpc.clone();
            callers.push(thread::spawn(move || {
                let _ = rpc_clone
                    .request("model/list", json!({}), Duration::from_secs(5))
                    .expect("model/list ok under bidirectional reply burst");
            }));
        }
        for c in callers {
            c.join().expect("caller thread joined");
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        while tool_replies_seen.lock().unwrap().len() < total_tool_calls
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            tool_replies_seen.lock().unwrap().len(),
            total_tool_calls,
            "every bidirectional tool reply must be delivered without silent try_send drop"
        );

        client.shutdown(Duration::from_secs(2)).expect("shutdown");
        server_thread.join().expect("server thread exited");

        // Second client instance gets strictly higher connection_generation.
        let (r2, w2) = std::io::pipe().unwrap();
        let (_r3, w3) = std::io::pipe().unwrap();
        let mut client2 = CodexClient::from_io(r2, w3, None);
        assert!(client2.connection_generation() > gen1);
        drop(w2);
        let _ = client2.shutdown(Duration::from_secs(1));
    }

    #[test]
    fn m4_03_codex_experimental_api_dynamic_tools_dual_threads_and_cold_resume_pipe_roundtrip() {
        let saw_experimental_api = Arc::new(Mutex::new(false));
        let registered_tool_names = Arc::new(Mutex::new(Vec::<String>::new()));
        let resume_had_dynamic_tools = Arc::new(Mutex::new(false));
        let recorded_tool_replies = Arc::new(Mutex::new(Vec::<Value>::new()));

        // Generation 1: initialize(experimentalApi=true) + thread/start(dynamicTools) + concurrent item/tool/call.
        let (c2s_read1, c2s_write1) = std::io::pipe().unwrap();
        let (s2c_read1, s2c_write1) = std::io::pipe().unwrap();
        let exp_srv = Arc::clone(&saw_experimental_api);
        let tools_srv = Arc::clone(&registered_tool_names);
        let replies_srv1 = Arc::clone(&recorded_tool_replies);

        let srv1 = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read1);
            let mut w = s2c_write1;
            let mut line = String::new();
            let mut thread_seq = 0usize;
            let mut replies_got = 0usize;

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => {
                        *exp_srv.lock().unwrap() =
                            msg["params"]["capabilities"]["experimentalApi"] == json!(true);
                        send_json_line(
                            &mut w,
                            &json!({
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
                            let mut names = tools_srv.lock().unwrap();
                            if names.is_empty() {
                                for spec in arr {
                                    assert_eq!(spec["type"], json!("function"));
                                    assert!(spec["inputSchema"].is_object());
                                    names.push(spec["name"].as_str().unwrap().to_string());
                                }
                            }
                        }
                        send_json_line(
                            &mut w,
                            &json!({
                                "id": msg["id"],
                                "result": {
                                    "thread": { "id": format!("native-thr-{thread_seq}") },
                                    "model": "gpt-6"
                                }
                            }),
                        );
                        if thread_seq == 2 {
                            // Emit concurrent item/tool/call frames for both threads.
                            send_json_line(
                                &mut w,
                                &json!({
                                    "id": "call-req-a",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-thr-1",
                                        "turnId": "turn-a",
                                        "callId": "call-a",
                                        "tool": "delegate_start",
                                        "arguments": { "request_id": "r-a", "prompt": "task a" }
                                    }
                                }),
                            );
                            send_json_line(
                                &mut w,
                                &json!({
                                    "id": "call-req-b",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-thr-2",
                                        "turnId": "turn-b",
                                        "callId": "call-b",
                                        "tool": "delegate_status",
                                        "arguments": { "request_id": "r-b" }
                                    }
                                }),
                            );
                        }
                    }
                    None if msg.get("id").is_some() => {
                        replies_srv1.lock().unwrap().push(msg);
                        replies_got += 1;
                        if replies_got >= 2 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        let mut client1 = CodexClient::from_io(s2c_read1, c2s_write1, None);
        let gen1 = client1.connection_generation();
        client1.initialize().expect("init gen1");
        assert!(*saw_experimental_api.lock().unwrap(), "initialize must set experimentalApi=true");

        let req = ThreadStartRequest {
            cwd: Some(r"D:\repo".into()),
            dynamic_tools: default_workbench_dynamic_tools(),
            ..Default::default()
        };
        let t1 = client1.thread_start(&req).expect("thread 1 start");
        let t2 = client1.thread_start(&req).expect("thread 2 start");
        assert_eq!(t1.thread_id, "native-thr-1");
        assert_eq!(t2.thread_id, "native-thr-2");
        assert_eq!(
            *registered_tool_names.lock().unwrap(),
            vec![
                "delegate_start",
                "delegate_status",
                "thread_read",
                "thread_watch",
                "thread_watches",
            ]
        );

        let mut got_calls = Vec::new();
        while got_calls.len() < 2 {
            let ev = client1
                .events()
                .recv_timeout(Duration::from_secs(3))
                .expect("tool call event");
            if let CodexEvent::DynamicToolCallRequested(call) = ev {
                assert_eq!(call.connection_generation, gen1);
                got_calls.push(*call);
            }
        }
        for call in &got_calls {
            let reply = CodexDynamicToolCallResponse::ok_json(&json!({
                "thread": call.thread_id,
                "turn": call.turn_id,
                "call": call.call_id,
            }));
            assert!(
                client1
                    .respond_dynamic_tool_call(&call.request_key, &reply)
                    .expect("reply ok")
            );
        }

        srv1.join().expect("srv1 exit");
        client1.shutdown(Duration::from_secs(2)).expect("shutdown gen1");

        // Generation 2: cold resume WITHOUT re-sending dynamicTools still handles item/tool/call.
        let (c2s_read2, c2s_write2) = std::io::pipe().unwrap();
        let (s2c_read2, s2c_write2) = std::io::pipe().unwrap();
        let resume_tools_srv = Arc::clone(&resume_had_dynamic_tools);
        let replies_srv2 = Arc::clone(&recorded_tool_replies);

        let srv2 = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read2);
            let mut w = s2c_write2;
            let mut line = String::new();
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => {
                        send_json_line(
                            &mut w,
                            &json!({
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
                    Some("thread/resume") => {
                        *resume_tools_srv.lock().unwrap() =
                            msg["params"].get("dynamicTools").is_some();
                        send_json_line(
                            &mut w,
                            &json!({
                                "id": msg["id"],
                                "result": {
                                    "thread": { "id": "native-thr-1" },
                                    "model": "gpt-6"
                                }
                            }),
                        );
                        send_json_line(
                            &mut w,
                            &json!({
                                "id": "call-req-resumed",
                                "method": "item/tool/call",
                                "params": {
                                    "threadId": "native-thr-1",
                                    "turnId": "turn-after-resume",
                                    "callId": "call-after-resume",
                                    "tool": "thread_read",
                                    "arguments": { "thread_id": "t1" }
                                }
                            }),
                        );
                    }
                    None if msg.get("id").is_some() => {
                        replies_srv2.lock().unwrap().push(msg);
                        break;
                    }
                    _ => {}
                }
            }
        });

        let mut client2 = CodexClient::from_io(s2c_read2, c2s_write2, None);
        let gen2 = client2.connection_generation();
        assert!(gen2 > gen1);
        client2.initialize().expect("init gen2");
        let resumed = client2
            .thread_resume(&ThreadResumeRequest {
                thread_id: "native-thr-1".into(),
                cwd: Some(r"D:\repo".into()),
                model: None,
                exclude_turns: true,
                ..Default::default()
            })
            .expect("thread_resume ok");
        assert_eq!(resumed.thread_id, "native-thr-1");
        assert!(
            !*resume_had_dynamic_tools.lock().unwrap(),
            "thread/resume must not re-send dynamicTools"
        );

        let ev = client2
            .events()
            .recv_timeout(Duration::from_secs(3))
            .expect("post-resume tool call");
        match ev {
            CodexEvent::DynamicToolCallRequested(call) => {
                assert_eq!(call.connection_generation, gen2);
                assert_eq!(call.turn_id, "turn-after-resume");
                assert!(
                    client2
                        .respond_dynamic_tool_call(
                            &call.request_key,
                            &CodexDynamicToolCallResponse::ok_text("resumed-ok"),
                        )
                        .expect("reply post-resume")
                );
            }
            other => panic!("expected DynamicToolCallRequested, got {other:?}"),
        }

        srv2.join().expect("srv2 exit");
        client2.shutdown(Duration::from_secs(2)).expect("shutdown gen2");

        let replies = recorded_tool_replies.lock().unwrap();
        assert_eq!(replies.len(), 3);
        assert!(replies.iter().all(|r| r["result"]["success"] == json!(true)));
    }

    #[test]
    #[ignore = "live local codex.exe experimentalApi + thread/start(dynamicTools) handshake probe"]
    fn live_codex_m4_03_experimental_api_dynamic_tools_thread_start_probe() {
        use crate::process::discover_codex_binary_detailed;

        let discovered = discover_codex_binary_detailed(None)
            .expect("local codex.exe must be discoverable on this Windows host");
        println!(
            "[LIVE-M4-03] discovered codex: {} (source={})",
            discovered.path.display(),
            discovered.source.as_str()
        );

        let cfg = CodexLaunchConfig::for_binary(discovered.path);
        let mut client = CodexClient::spawn(&cfg, None).expect("spawn live codex app-server");
        let job = client.job().expect("codex Job Object handle");

        let init = client
            .initialize()
            .expect("initialize with capabilities.experimentalApi=true must succeed");
        println!(
            "[LIVE-M4-03] initialize ok: userAgent={} os={}",
            init.user_agent, init.platform_os
        );

        let cwd = std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().to_string());
        let tools = default_workbench_dynamic_tools();
        let started = client
            .thread_start(&ThreadStartRequest {
                cwd,
                dynamic_tools: tools.clone(),
                ..Default::default()
            })
            .expect("thread/start with default dynamicTools must succeed on live codex.exe");
        println!(
            "[LIVE-M4-03] thread/start ok: native_thread_id={} model={:?} tools={}",
            started.thread_id,
            started.model,
            tools.len()
        );
        assert!(
            !started.thread_id.trim().is_empty(),
            "live codex.exe must return a non-empty thread.id"
        );

        client
            .shutdown(Duration::from_secs(3))
            .expect("clean shutdown");
        let survivors = job.alive_pids().expect("query Job alive_pids");
        println!("[LIVE-M4-03] survivors after shutdown: {survivors:?}");
        assert!(survivors.is_empty(), "zero surviving codex processes");
    }

    #[test]
    fn v3_19_codex_thread_fork_wire_protocol_and_unsupported_detection() {
        use std::io::{BufRead, BufReader, Write};

        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();

        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured_srv = Arc::clone(&captured);

        let srv = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                if method == "thread/fork" {
                    captured_srv.lock().unwrap().push(msg["params"].clone());
                    let tid = msg["params"]["threadId"].as_str().unwrap_or("");
                    if tid == "codex-unsupported" {
                        send(
                            &mut w,
                            json!({
                                "id": id.unwrap(),
                                "error": { "code": -32601, "message": "Method not found: thread/fork" }
                            }),
                        );
                    } else {
                        send(
                            &mut w,
                            json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": "codex-forked-01" },
                                    "model": "gpt-6-luna",
                                    "cwd": "D:\\repo",
                                    "reasoningEffort": "high"
                                }
                            }),
                        );
                    }
                }
                line.clear();
            }
        });

        let mut client = CodexClient::from_io(s2c_read, c2s_write, None);
        let res = client
            .thread_fork(&ThreadForkRequest {
                thread_id: "codex-orig-01".into(),
                cwd: Some("D:\\repo".into()),
                model: Some("gpt-6-luna".into()),
                approval_policy: Some("on-request".into()),
                approvals_reviewer: None,
                sandbox: Some("workspace-write".into()),
                dynamic_tools: default_workbench_dynamic_tools(),
            })
            .expect("native thread/fork succeeds");
        assert_eq!(res.thread_id, "codex-forked-01");
        assert_eq!(res.model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(res.cwd.as_deref(), Some("D:\\repo"));
        assert_eq!(res.reasoning_effort.as_deref(), Some("high"));

        let err = client
            .thread_fork(&ThreadForkRequest {
                thread_id: "codex-unsupported".into(),
                ..Default::default()
            })
            .expect_err("method not found error");
        assert!(is_codex_fork_unsupported_error(&err));

        let seen = captured.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["threadId"], "codex-orig-01");
        assert!(seen[0]["dynamicTools"].as_array().is_some_and(|a| !a.is_empty()));

        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();
    }

    #[test]
    fn wo_063_codex_multi_question_splits_prompts_isolates_state_and_replies_by_question_id() {
        use crate::model::QuestionPromptAnswer;
        use crate::store::{InteractionResolveAction, WorkbenchDb};

        let params = json!({
            "threadId": "codex-thr-multi",
            "turnId": "turn-multi-1",
            "itemId": "item-ask-multi-1",
            "isBlocking": true,
            "questions": [
                {
                    "id": "q_target_env",
                    "header": "部署环境",
                    "question": "选择目标发布环境：",
                    "isOther": false,
                    "isSecret": false,
                    "options": [
                        { "label": "staging", "description": "预发验证" },
                        { "label": "prod", "description": "生产发布" }
                    ]
                },
                {
                    "id": "q_rollout_mode",
                    "header": "灰度策略",
                    "question": "选择灰度比例或填写自定义方案：",
                    "isOther": true,
                    "isSecret": false,
                    "options": [
                        { "label": "10%", "description": "小流量" },
                        { "label": "50%", "description": "半量" }
                    ]
                },
                {
                    "id": "q_release_note",
                    "header": "变更备注",
                    "question": "输入本次发布的说明：",
                    "isOther": false,
                    "isSecret": false,
                    "options": []
                }
            ]
        });

        let dispatch = classify_codex_server_request(
            &json!(901),
            "item/tool/requestUserInput",
            &params,
        );
        let CodexServerRequestDispatch::Interactive(req) = dispatch else {
            panic!("expected interactive request");
        };
        let (mut card, _) = req.to_interaction_card("i:901".into(), Vec::new());

        // 1. Multi-question card stores 3 isolated prompts instead of flattening into detail.options.
        let InteractionPayload::Question(ref detail) = card.payload else {
            panic!("expected question payload");
        };
        assert_eq!(detail.prompts.len(), 3);
        assert!(detail.options.is_empty());
        assert_eq!(detail.prompts[0].id, "q_target_env");
        assert!(!detail.prompts[0].is_multi_select);
        assert!(!detail.prompts[0].allow_free_text);
        assert_eq!(detail.prompts[1].id, "q_rollout_mode");
        assert!(detail.prompts[1].allow_free_text);
        assert_eq!(detail.prompts[2].id, "q_release_note");
        assert!(detail.prompts[2].options.is_empty());
        assert!(detail.prompts[2].allow_free_text);

        // 2. Toggling & typing in each prompt never clobbers the other prompts.
        assert!(!card.can_submit_question());
        assert!(card.toggle_option("q0-opt-1"));
        assert!(card.toggle_option("q1-opt-0"));
        assert!(card.set_prompt_free_text(1, "优先华东机房".into()));
        assert!(!card.can_submit_question(), "Q3 is still empty");
        assert!(card.set_prompt_free_text(2, "WO-063 回归验证".into()));
        assert!(card.can_submit_question());

        let InteractionPayload::Question(ref detail_after) = card.payload else {
            unreachable!();
        };
        assert_eq!(detail_after.prompts[0].selected_option_ids, vec!["q0-opt-1"]);
        assert_eq!(detail_after.prompts[1].selected_option_ids, vec!["q1-opt-0"]);
        assert_eq!(detail_after.prompts[1].draft_free_text, "优先华东机房");
        assert_eq!(detail_after.prompts[2].draft_free_text, "WO-063 回归验证");

        let answers = detail_after.collect_prompt_answers();
        assert_eq!(answers.len(), 3);

        // 3. Persist through SQLite `WorkbenchDb::resolve_interaction` and serialize back to Codex.
        let mut db = WorkbenchDb::open_in_memory().expect("in-memory db");
        let ws = db
            .open_or_create_project("D:\\repo\\wo-063-test", 100)
            .expect("workspace");
        let meta = db
            .create_thread(
                &ws.id,
                "多问题测试",
                HarnessKind::Codex,
                None,
                None,
                None,
                101,
            )
            .expect("thread");
        db.append_transcript_item(
            &meta.id,
            &TranscriptItem::Interaction {
                item_id: "item-ask-multi-1".into(),
                card: card.clone(),
            },
            102,
        )
        .expect("append interaction");

        let (_updated, resolution) = db
            .resolve_interaction(
                &meta.id,
                "i:901",
                InteractionResolveAction::MultiQuestion {
                    answers: answers.clone(),
                },
                103,
            )
            .expect("resolve db")
            .expect("resolved tuple");

        assert!(matches!(
            resolution,
            InteractionResolution::SubmittedMulti { ref answers } if answers.len() == 3
        ));

        let reply = req.build_response(&resolution);
        let ServerRequestResponse::Result(payload) = reply else {
            panic!("expected JSON result");
        };
        assert_eq!(
            payload["answers"]["q_target_env"]["answers"],
            json!(["prod"])
        );
        assert_eq!(
            payload["answers"]["q_rollout_mode"]["answers"],
            json!(["10%", "优先华东机房"])
        );
        assert_eq!(
            payload["answers"]["q_release_note"]["answers"],
            json!(["WO-063 回归验证"])
        );

        // 4. Backward compatibility: legacy single-question JSON without `prompts` still deserializes.
        let legacy_json = json!({
            "prompt": "单题确认？",
            "multi_select": false,
            "options": [{ "id": "opt-0", "label": "是", "description": null }],
            "allow_free_text": true,
            "free_text_placeholder": null,
            "draft_selected": ["opt-0"],
            "draft_free_text": ""
        });
        let legacy: QuestionDetail = serde_json::from_value(legacy_json).expect("legacy json");
        assert!(!legacy.has_structured_prompts());
        assert!(legacy.has_submit_content());
        let _: Vec<QuestionPromptAnswer> = answers;
    }

    #[test]
    fn wo_088_codex_three_tier_permission_policy_and_auto_never_escalates() {
        use crate::model::{
            WorkbenchStore, codex_permission_catalog, codex_permission_policy,
            is_codex_full_access_mode, normalize_codex_permission_mode,
        };

        assert_eq!(codex_permission_catalog().len(), 3);
        assert_eq!(
            normalize_codex_permission_mode("codex-ask").as_deref(),
            Some(CODEX_MODE_ASK)
        );
        assert_eq!(
            normalize_codex_permission_mode("codex-auto").as_deref(),
            Some(CODEX_MODE_AUTO)
        );
        assert_eq!(
            normalize_codex_permission_mode("codex-full-access").as_deref(),
            Some(CODEX_MODE_FULL_ACCESS)
        );
        assert_eq!(
            normalize_codex_permission_mode("dangerously-skip-permissions").as_deref(),
            Some(CODEX_MODE_FULL_ACCESS)
        );
        // Bare "auto" / "full-auto" MUST NEVER escalate to full-access!
        assert_eq!(normalize_codex_permission_mode("auto"), None);
        assert_eq!(normalize_codex_permission_mode("full-auto"), None);
        assert!(!is_codex_full_access_mode("auto"));
        assert!(is_codex_full_access_mode("codex-full-access"));
        assert!(is_codex_full_access_mode("dangerously-skip-permissions"));

        let ask = codex_permission_policy(Some(CODEX_MODE_ASK));
        assert_eq!(ask.approval_policy, Some("on-request"));
        assert_eq!(ask.approvals_reviewer, Some("user"));
        assert_eq!(ask.sandbox_start, Some("read-only"));
        assert_eq!(ask.turn_sandbox_policy, Some(json!({ "type": "readOnly" })));

        let auto = codex_permission_policy(Some(CODEX_MODE_AUTO));
        assert_eq!(auto.approval_policy, Some("on-request"));
        assert_eq!(auto.approvals_reviewer, Some("auto_review"));
        assert_eq!(auto.sandbox_start, Some("workspace-write"));
        assert_eq!(
            auto.turn_sandbox_policy,
            Some(json!({ "type": "workspaceWrite" }))
        );

        let full = codex_permission_policy(Some(CODEX_MODE_FULL_ACCESS));
        assert_eq!(full.approval_policy, Some("never"));
        assert_eq!(full.approvals_reviewer, None);
        assert_eq!(full.sandbox_start, Some("danger-full-access"));
        assert_eq!(
            full.turn_sandbox_policy,
            Some(json!({ "type": "dangerFullAccess" }))
        );

        let dirty_auto = codex_permission_policy(Some("auto"));
        assert!(dirty_auto.is_empty());

        // Verify reported_codex_permission_mode read-back.
        assert_eq!(
            reported_codex_permission_mode(&json!({
                "approvalPolicy": "on-request",
                "approvalsReviewer": "user",
                "sandbox": { "type": "readOnly" }
            }))
            .as_deref(),
            Some(CODEX_MODE_ASK)
        );
        assert_eq!(
            reported_codex_permission_mode(&json!({
                "approvalPolicy": "on-request",
                "approvalsReviewer": "auto_review",
                "sandbox": "workspace-write"
            }))
            .as_deref(),
            Some(CODEX_MODE_AUTO)
        );
        assert_eq!(
            reported_codex_permission_mode(&json!({
                "approvalPolicy": "never",
                "sandbox": { "type": "dangerFullAccess" }
            }))
            .as_deref(),
            Some(CODEX_MODE_FULL_ACCESS)
        );
        assert_eq!(
            reported_codex_permission_mode(&json!({
                "approvalPolicy": "on-request",
                "sandbox": "workspace-write"
            })),
            None
        );

        // Verify WorkbenchStore draft pref & active_codex_permission_view.
        let mut store = WorkbenchStore::empty_state();
        store.selected_new_thread_harness = HarnessKind::Codex;
        assert!(store.set_codex_new_thread_permission_pref(Some("auto")).is_err());
        assert!(
            store
                .set_codex_new_thread_permission_pref(Some(CODEX_MODE_FULL_ACCESS))
                .is_ok()
        );
        let view = store
            .active_codex_permission_view()
            .expect("codex draft view");
        assert_eq!(view.thread_id, None);
        assert_eq!(view.mode_id, CODEX_MODE_FULL_ACCESS);
        assert_eq!(view.available_modes.len(), 3);
        assert_eq!(
            store.take_codex_new_thread_permission_pref().as_deref(),
            Some(CODEX_MODE_FULL_ACCESS)
        );
        store.selected_new_thread_harness = HarnessKind::Pi;
        assert_eq!(store.active_codex_permission_view(), None);
    }

    #[test]
    fn wo_088_codex_rpc_permission_fields_steer_and_session_approval() {
        let recorded = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let recorded_srv = Arc::clone(&recorded);
        let (mut client, srv) = spawn_mock_codex_pipe_server(move |reader, mut writer| {
            let mut br = BufReader::new(reader);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("").to_string();
                let id = msg.get("id").cloned();
                let params = msg["params"].clone();
                recorded_srv.lock().unwrap().push((method.clone(), params.clone()));
                match method.as_str() {
                    "thread/start" => send_json_line(
                        &mut writer,
                        &json!({
                            "id": id.unwrap(),
                            "result": {
                                "thread": { "id": "codex-p-1" },
                                "approvalPolicy": "on-request",
                                "approvalsReviewer": "auto_review",
                                "sandbox": "workspace-write"
                            }
                        }),
                    ),
                    "thread/resume" => send_json_line(
                        &mut writer,
                        &json!({
                            "id": id.unwrap(),
                            "result": {
                                "thread": { "id": "codex-p-1" },
                                "approvalPolicy": "never",
                                "sandbox": { "type": "dangerFullAccess" }
                            }
                        }),
                    ),
                    "turn/start" => send_json_line(
                        &mut writer,
                        &json!({
                            "id": id.unwrap(),
                            "result": { "turn": { "id": "turn-p-1", "status": "inProgress" } }
                        }),
                    ),
                    "turn/steer" => {
                        if params["expectedTurnId"] == "turn-compact" {
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "id": id.unwrap(),
                                    "error": {
                                        "code": -32600,
                                        "message": "active turn not steerable",
                                        "data": { "codexErrorInfo": { "activeTurnNotSteerable": { "turnKind": "compact" } } }
                                    }
                                }),
                            );
                        } else {
                            send_json_line(
                                &mut writer,
                                &json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-p-1" } }
                                }),
                            );
                        }
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        let rpc = client.rpc_handle().expect("rpc handle");
        let started = rpc
            .thread_start(&ThreadStartRequest {
                cwd: Some("D:\\repo".into()),
                approval_policy: Some("on-request".into()),
                approvals_reviewer: Some("auto_review".into()),
                sandbox: Some("workspace-write".into()),
                ..Default::default()
            })
            .expect("thread_start");
        assert_eq!(
            started.reported_permission_mode.as_deref(),
            Some(CODEX_MODE_AUTO)
        );

        let resumed = client
            .thread_resume(&ThreadResumeRequest {
                thread_id: "codex-p-1".into(),
                exclude_turns: true,
                approval_policy: Some("never".into()),
                sandbox: Some("danger-full-access".into()),
                ..Default::default()
            })
            .expect("thread_resume");
        assert_eq!(
            resumed.reported_permission_mode.as_deref(),
            Some(CODEX_MODE_FULL_ACCESS)
        );

        let _ = rpc
            .turn_start(&TurnStartRequest {
                thread_id: "codex-p-1".into(),
                input_text: "hello".into(),
                approval_policy: Some("on-request".into()),
                approvals_reviewer: Some("user".into()),
                sandbox_policy: Some(json!({ "type": "readOnly" })),
                ..Default::default()
            })
            .expect("turn_start");

        let steer_ok = client
            .turn_steer(
                "codex-p-1",
                "turn-p-1",
                build_codex_turn_input_items("steer msg", &[]).unwrap(),
            )
            .expect("turn_steer ok");
        assert_eq!(steer_ok.turn_id.as_deref(), Some("turn-p-1"));

        let steer_err = rpc
            .turn_steer(
                "codex-p-1",
                "turn-compact",
                build_codex_turn_input_items("during compact", &[]).unwrap(),
            )
            .expect_err("compact turn must reject steer");
        assert!(is_codex_steer_fallback_error(&steer_err));

        let log = recorded.lock().unwrap().clone();
        assert_eq!(log[0].0, "thread/start");
        assert_eq!(log[0].1["approvalsReviewer"], "auto_review");
        assert_eq!(log[1].0, "thread/resume");
        assert_eq!(log[1].1["approvalPolicy"], "never");
        assert_eq!(log[1].1["sandbox"], "danger-full-access");
        assert_eq!(log[2].0, "turn/start");
        assert_eq!(log[2].1["approvalsReviewer"], "user");
        assert_eq!(log[2].1["sandboxPolicy"], json!({ "type": "readOnly" }));
        assert_eq!(log[3].0, "turn/steer");
        assert_eq!(log[3].1["expectedTurnId"], "turn-p-1");

        // Verify session-scoped approval wire replies (C-03).
        let session_res = InteractionResolution::approved_for_session(Some("信任本会话".into()));
        assert!(session_res.is_approved_for_session());
        assert_eq!(session_res.badge(), "本会话已批准");
        assert_eq!(session_res.display_note(), Some("信任本会话"));

        let cmd_req = match classify_codex_server_request(
            &json!(1),
            "item/commandExecution/requestApproval",
            &json!({ "threadId": "t1", "itemId": "i1", "command": "cargo test" }),
        ) {
            CodexServerRequestDispatch::Interactive(r) => r,
            other => panic!("expected Interactive, got {other:?}"),
        };
        assert_eq!(
            cmd_req.build_response(&session_res),
            ServerRequestResponse::Result(json!({ "decision": "acceptForSession" }))
        );

        let file_req = match classify_codex_server_request(
            &json!(2),
            "item/fileChange/requestApproval",
            &json!({ "threadId": "t1", "itemId": "i2" }),
        ) {
            CodexServerRequestDispatch::Interactive(r) => r,
            other => panic!("expected Interactive, got {other:?}"),
        };
        assert_eq!(
            file_req.build_response(&session_res),
            ServerRequestResponse::Result(json!({ "decision": "acceptForSession" }))
        );

        let mcp_req = match classify_codex_server_request(
            &json!(3),
            "mcpServer/elicitation/request",
            &json!({ "threadId": "t1", "serverName": "github", "mode": "url", "message": "allow?" }),
        ) {
            CodexServerRequestDispatch::Interactive(r) => r,
            other => panic!("expected Interactive, got {other:?}"),
        };
        assert_eq!(
            mcp_req.build_response(&session_res),
            ServerRequestResponse::Result(json!({
                "action": "accept",
                "_meta": { "persist": "session" }
            }))
        );

        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();
    }

    #[test]
    fn wo_088_codex_resume_error_classification_rate_limits_and_context_usage() {
        // C-04: resume error classification
        assert_eq!(
            classify_codex_resume_error(
                &HarnessError::rpc(-32600, "thread thr-1 is archived"),
                "thr-1"
            ),
            CodexResumeErrorKind::Archived
        );
        assert_eq!(
            classify_codex_resume_error(
                &HarnessError::rpc(-32600, "session thr-1 is archived"),
                "thr-1"
            ),
            CodexResumeErrorKind::Archived
        );
        assert_eq!(
            classify_codex_resume_error(
                &HarnessError::rpc(-32600, "thread thr-1 already has an active writer"),
                "thr-1"
            ),
            CodexResumeErrorKind::ActiveWriter
        );
        assert_eq!(
            classify_codex_resume_error(
                &HarnessError::rpc(-32600, "thread thr-1 is closing"),
                "thr-1"
            ),
            CodexResumeErrorKind::Closing
        );
        assert_eq!(
            classify_codex_resume_error(
                &HarnessError::rpc(-32600, "no rollout found for thread id thr-1"),
                "thr-1"
            ),
            CodexResumeErrorKind::NoRollout
        );
        assert_eq!(
            classify_codex_resume_error(&HarnessError::rpc(-32600, "other failure"), "thr-1"),
            CodexResumeErrorKind::Other
        );

        // C-05: rateLimits & account/updated & usageLimitExceeded
        let rl_ev = parse_codex_notification(
            "account/rateLimits/updated",
            &json!({
                "rateLimits": {
                    "limitId": "codex",
                    "planType": "plus",
                    "primary": { "usedPercent": 64, "resetsAt": 1_800_000_000, "windowDurationMins": 300 },
                    "secondary": { "usedPercent": 22.4, "resetsAt": 1_800_500_000, "windowDurationMins": 10080 }
                }
            }),
        )
        .expect("rateLimits parsed");
        match rl_ev {
            CodexEvent::RateLimitsUpdated(upd) => {
                let mut snap = CodexRateLimitsSnapshot::default();
                upd.apply_to(&mut snap);
                assert_eq!(snap.limit_id.as_deref(), Some("codex"));
                assert_eq!(snap.plan_type.as_deref(), Some("plus"));
                assert_eq!(snap.primary.as_ref().and_then(|w| w.used_percent), Some(64));
                assert_eq!(snap.primary.as_ref().and_then(|w| w.window_duration_mins), Some(300));
                assert_eq!(snap.secondary.as_ref().and_then(|w| w.used_percent), Some(22));
            }
            other => panic!("expected RateLimitsUpdated, got {other:?}"),
        }
        // Non-codex limitId is ignored.
        assert_eq!(
            parse_codex_notification(
                "account/rateLimits/updated",
                &json!({ "rateLimits": { "limitId": "other-product", "primary": { "usedPercent": 99 } } }),
            ),
            None
        );
        assert_eq!(
            parse_codex_notification("account/updated", &json!({})),
            Some(CodexEvent::AccountUpdated)
        );

        let err_ev = parse_codex_notification(
            "error",
            &json!({
                "threadId": "t1",
                "turnId": "turn-1",
                "willRetry": false,
                "error": {
                    "message": "You have hit your usage limit.",
                    "codexErrorInfo": { "error": "usageLimitExceeded" }
                }
            }),
        )
        .expect("error parsed");
        match err_ev {
            CodexEvent::Error {
                codex_error_info, ..
            } => {
                assert!(is_codex_usage_limit_exceeded(codex_error_info.as_deref()));
            }
            other => panic!("expected Error, got {other:?}"),
        }

        // C-06: context usage ONLY trusts last.totalTokens > 0 and never falls back to total_tokens.
        let zero_last = parse_codex_notification(
            "thread/tokenUsage/updated",
            &json!({
                "threadId": "t1",
                "turnId": "turn-1",
                "tokenUsage": {
                    "total": { "totalTokens": 9500, "inputTokens": 7000, "outputTokens": 2500 },
                    "last": { "totalTokens": 0, "inputTokens": 400, "outputTokens": 0 }
                }
            }),
        )
        .expect("tokenUsage parsed");
        match zero_last {
            CodexEvent::TokenUsageUpdated {
                context_used_tokens,
                total_tokens,
                context_window_tokens,
                ..
            } => {
                assert_eq!(context_used_tokens, None);
                assert_eq!(total_tokens, Some(9500));
                assert_eq!(context_window_tokens, None);
            }
            other => panic!("expected TokenUsageUpdated, got {other:?}"),
        }
    }
}
