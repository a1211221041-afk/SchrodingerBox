//! agy (`agy acp --stdio`) Agent Client Protocol (ACP) JSON-RPC 2.0 stdio client,
//! `session/update` projector, and bidirectional `session/request_permission` +
//! `elicitation/create` interaction bridge (`M3-01` & `M3-02`).
//!
//! Aligned with `agy-background-wake/packages/adapters/antigravity/src/{acp-transport.ts,acp-types.ts,acp-projection.ts}`
//! and `.workorders/001/TECH_BASELINES.md` §4.3:
//! - Spawns `agy acp --stdio` inside a Windows Job Object ([`ManagedProcessTree`])
//! - Runs independent reader, writer, and stderr-drain threads connected by bounded `flume`
//!   channels with anti-deadlock shutdown
//! - Supports ACP Client -> Server methods: `initialize`, `session/new`, `session/load`,
//!   `session/prompt` (non-blocking async dispatch supporting concurrent in-flight steering),
//!   `session/cancel` (JSON-RPC notification), `session/set_mode`, and `session/set_config_option`
//! - Projects all ACP `session/update` notifications: `agent_message_chunk` (`agent.text`),
//!   `agent_thought_chunk` (`agent.thought`), `tool_call` (`tool.call`), `tool_call_update`
//!   (`tool.update`), `usage_update` (`usage.context`), `config_option_update` (`config.update`),
//!   `current_mode_update` (`mode.update`), and `session_info_update` (`session.info`)
//! - Bridges ACP Server -> Client bidirectional requests (`session/request_permission` and
//!   `elicitation/create`) with locally unique keys & atomic single-consume replies, while
//!   immediately answering unknown bidirectional requests with JSON-RPC `-32601`.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flume::{Receiver, Sender, TrySendError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::harness::{
    HarnessError, JSONRPC_METHOD_NOT_FOUND, ServerRequestResponse, agy_thought_level_str,
    apply_sanitized_harness_env, thinking_level_from_agy,
};
use crate::model::{
    AgyModeOption, AgyPlanEntry, AgyPlanStepStatus, AgySlashCommand, ApprovalDetail,
    ApprovalTargetKind, HarnessKind, InteractionCard, InteractionPayload, InteractionResolution,
    ModelOption, PendingInteractionKind, PendingInteractionRef, QuestionDetail, QuestionOption,
    QuestionPromptItem, ThinkingLevel, ToolCallRecord, ToolPayload, ToolStatus, UnifiedDiffFile,
    normalize_agy_slash_commands,
};
use crate::process::{JobError, ManagedProcessTree, ProcessJob, discover_agy_binary};
use crate::theme::ToolCategory;

/// ACP protocol version negotiated during `initialize`.
pub const AGY_ACP_PROTOCOL_VERSION: u64 = 1;
/// Bounded outbound JSON-RPC line queue capacity.
pub const DEFAULT_WRITER_QUEUE_CAPACITY: usize = 256;
/// Bounded inbound projected event queue capacity.
pub const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 1024;
/// Default RPC timeout for control requests (`initialize`, `session/new`, `session/load`, etc.).
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Environment variable disabling agy's background auto-updater (`A-03` / P1-6).
/// Prevents Windows background updater focus-stealing and mid-probe binary replacement.
pub const AGY_CLI_DISABLE_AUTO_UPDATE_ENV: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";

/// Platform-aware probe timeout for agy ACP startup/readiness checks (`A-03` / P1-6).
/// Windows keeps >= 15s to tolerate slow `agy.exe` cold start and session listing.
pub const fn agy_probe_timeout_for_platform(is_windows: bool) -> Duration {
    if is_windows {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    }
}

/// Default agy ACP probe timeout on the current platform (`15s` on Windows, `5s` on Unix).
pub const DEFAULT_PROBE_TIMEOUT: Duration = agy_probe_timeout_for_platform(cfg!(windows));

/// Default timeout for ACP `initialize` handshake (at least [`DEFAULT_PROBE_TIMEOUT`] and >= 15s on Windows).
pub const DEFAULT_INITIALIZE_TIMEOUT: Duration = DEFAULT_RPC_TIMEOUT;
/// Number of recent stderr lines retained for diagnostics without risking pipe deadlock.
const MAX_STDERR_LINES: usize = 32;

/// Process-wide monotonic sequence guaranteeing locally unique server-request tracking keys
/// even when the peer reuses JSON-RPC IDs (`1`, `2`, ...) across sessions or restarts (`R-012`).
static AGY_SERVER_REQ_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_agy_server_request_key() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let seq = AGY_SERVER_REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("agy-sreq-{ms:x}-{seq}")
}

/// Launch specification for an `agy acp --stdio` subprocess (real `agy.EXE` or test fixture).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyLaunchConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

impl AgyLaunchConfig {
    /// Builds the standard `agy acp --stdio` launch configuration for `binary_path`
    /// (without `--dangerously-skip-permissions`; opt in explicitly via [`Self::with_skip_permissions`]).
    /// Always injects `AGY_CLI_DISABLE_AUTO_UPDATE=true` to prevent background updater interference.
    pub fn for_binary(binary_path: PathBuf) -> Self {
        Self {
            program: binary_path,
            args: vec!["acp".to_string(), "--stdio".to_string()],
            cwd: None,
            env: vec![(
                AGY_CLI_DISABLE_AUTO_UPDATE_ENV.to_string(),
                "true".to_string(),
            )],
        }
    }

    /// Discovers the local `agy` binary via M3-01 precedence and builds its launch config.
    pub fn discover(override_path: Option<&Path>) -> Result<Self, HarnessError> {
        let path = discover_agy_binary(override_path).ok_or_else(|| {
            HarnessError::new(
                "未在本机找到 agy.EXE（请通过 --agy-path 或 WORKBENCH_AGY_PATH 指定路径）",
            )
        })?;
        Ok(Self::for_binary(path))
    }

    /// Sets the working directory for the spawned `agy acp --stdio` process.
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Returns `true` when `--dangerously-skip-permissions` is present in `self.args`.
    pub fn has_skip_permissions(&self) -> bool {
        self.args
            .iter()
            .any(|a| a == "--dangerously-skip-permissions")
    }

    /// Appends or removes `--dangerously-skip-permissions` as requested.
    pub fn with_skip_permissions(mut self, skip: bool) -> Self {
        if skip {
            if !self
                .args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
            {
                self.args.push("--dangerously-skip-permissions".to_string());
            }
        } else {
            self.args
                .retain(|a| a != "--dangerously-skip-permissions");
        }
        self
    }

    /// Inserts or replaces an environment variable passed to the spawned `agy acp --stdio` process.
    ///
    /// On Windows, deduplicates ASCII case-variant keys and ignores alternate-case spellings of
    /// `AGY_CLI_DISABLE_AUTO_UPDATE` so they cannot shadow the canonical uppercase entry.
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into();
        let value = value.into();
        #[cfg(windows)]
        {
            if key.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV)
                && key != AGY_CLI_DISABLE_AUTO_UPDATE_ENV
            {
                return self;
            }
            self.env.retain(|(k, _)| !k.eq_ignore_ascii_case(&key));
            self.env.push((key, value));
        }
        #[cfg(not(windows))]
        {
            if let Some((_, existing)) = self.env.iter_mut().find(|(k, _)| *k == key) {
                *existing = value;
            } else {
                self.env.push((key, value));
            }
        }
        self
    }

    /// Merges multiple environment variables into this agy launch configuration.
    pub fn with_env_vars(mut self, vars: &[(String, String)]) -> Self {
        for (k, v) in vars {
            self = self.with_env(k.clone(), v.clone());
        }
        self
    }
}

/// Parsed response from ACP `initialize`.
#[derive(Debug, Clone, PartialEq)]
pub struct AgyInitializeResult {
    pub protocol_version: u64,
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    pub supports_load_session: bool,
    pub supports_resume_session: bool,
    /// Explicitly reported ACP `agentCapabilities.sessionCapabilities.fork` / `forkSession` capability (`V3-19`).
    /// `None` when not advertised (client attempts `session/fork` and degrades gracefully on method-not-found).
    pub supports_fork_session: Option<bool>,
    /// Explicitly reported ACP `agentCapabilities.promptCapabilities.image` flag (`V3-14`).
    pub supports_image_prompt: Option<bool>,
    pub raw: Value,
}

/// Returns `true` when an ACP `session/fork` error indicates the running `agy` binary does not
/// implement `session/fork` or cannot natively fork the target session (`V3-19`).
pub fn is_agy_fork_unsupported_error(err: &HarnessError) -> bool {
    if err.rpc_code == Some(JSONRPC_METHOD_NOT_FOUND) {
        return true;
    }
    let lower = err.message.to_ascii_lowercase();
    lower.contains("method not found")
        || lower.contains("unknown method")
        || lower.contains("not supported")
        || lower.contains("unsupported")
        || lower.contains("not implemented")
        || lower.contains("session not found")
        || lower.contains("not found")
}

/// One selectable choice inside an ACP [`AgyConfigOption`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyConfigOptionChoice {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub supports_image: Option<bool>,
}

/// One session configuration option advertised by `session/new`, `session/load`,
/// `session/set_config_option`, or `config_option_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyConfigOption {
    pub id: String,
    pub name: String,
    pub category: Option<String>,
    pub option_type: Option<String>,
    pub current_value: String,
    pub options: Vec<AgyConfigOptionChoice>,
}

/// One mode entry inside ACP `modes.availableModes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyModeEntry {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

impl AgyModeEntry {
    pub fn to_mode_option(&self) -> AgyModeOption {
        AgyModeOption {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
        }
    }
}

/// ACP session mode state (`currentModeId` + `availableModes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyModesState {
    pub current_mode_id: Option<String>,
    pub available_modes: Vec<AgyModeEntry>,
}

/// Model entry inside ACP `models.availableModels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyAvailableModel {
    pub model_id: String,
    pub name: String,
    #[serde(default)]
    pub supports_image: Option<bool>,
}

/// Base64-encoded image content block sent in ACP `session/prompt` (`V3-14`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyImageBlock {
    pub mime_type: String,
    pub data_base64: String,
}

/// Builds the ACP `session/prompt` `prompt` array combining optional text and `image` blocks.
pub fn build_agy_prompt_blocks(
    text: &str,
    images: &[AgyImageBlock],
) -> Result<Vec<Value>, HarnessError> {
    let mut blocks = Vec::new();
    if !text.trim().is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": text,
        }));
    }
    for img in images {
        let mime = img.mime_type.trim();
        if mime.is_empty() || img.data_base64.is_empty() {
            return Err(HarnessError::new("agy ACP 图像块缺少 mimeType 或 base64 数据"));
        }
        blocks.push(json!({
            "type": "image",
            "data": img.data_base64,
            "mimeType": mime,
        }));
    }
    if blocks.is_empty() {
        return Err(HarnessError::new("agy prompt 不能为空（既无正文也无图片附件）"));
    }
    Ok(blocks)
}

/// Result returned by ACP `session/new` or `session/load`.
#[derive(Debug, Clone, PartialEq)]
pub struct AgySessionOpenResult {
    pub session_id: String,
    pub current_model_id: Option<String>,
    pub available_models: Vec<AgyAvailableModel>,
    pub modes: Option<AgyModesState>,
    pub config_options: Vec<AgyConfigOption>,
    /// Non-replay control/metadata/interaction events concurrently consumed during `session/load`
    /// (plus any post-load events already queued when the response arrived), in exact FIFO order.
    pub retained_events: Vec<AgyEvent>,
    pub raw: Value,
}

impl AgySessionOpenResult {
    /// Projects ACP `configOptions` and `models.availableModels` into workbench
    /// `(models, thinking_levels, effective_model_id, effective_thinking_level)`.
    pub fn project_catalog(
        &self,
    ) -> (
        Vec<ModelOption>,
        Vec<ThinkingLevel>,
        Option<String>,
        Option<ThinkingLevel>,
    ) {
        project_agy_config_options(
            &self.config_options,
            &self.available_models,
            self.current_model_id.as_deref(),
        )
    }
}

/// Projects ACP `configOptions` (and optional fallback `availableModels`) into workbench
/// model options, thinking levels, and active effective selections.
pub fn project_agy_config_options(
    config_options: &[AgyConfigOption],
    available_models: &[AgyAvailableModel],
    fallback_current_model: Option<&str>,
) -> (
    Vec<ModelOption>,
    Vec<ThinkingLevel>,
    Option<String>,
    Option<ThinkingLevel>,
) {
    let model_opt = config_options
        .iter()
        .find(|opt| opt.category.as_deref() == Some("model") || opt.id == "model");
    let thought_opt = config_options
        .iter()
        .find(|opt| opt.id == "thought_level" || opt.category.as_deref() == Some("thought_level"));

    let mut models = Vec::new();
    if let Some(opt) = model_opt {
        for choice in &opt.options {
            let label = if choice.name.trim().is_empty() {
                choice.value.clone()
            } else {
                choice.name.clone()
            };
            models.push(ModelOption {
                id: choice.value.clone(),
                label,
                harness: HarnessKind::Agy,
                context_window_tokens: None,
                supports_image: choice.supports_image,
                supported_thinking_levels: Vec::new(),
            });
        }
    }
    if models.is_empty() {
        for avail in available_models {
            let label = if avail.name.trim().is_empty() {
                avail.model_id.clone()
            } else {
                avail.name.clone()
            };
            models.push(ModelOption {
                id: avail.model_id.clone(),
                label,
                harness: HarnessKind::Agy,
                context_window_tokens: None,
                supports_image: avail.supports_image,
                supported_thinking_levels: Vec::new(),
            });
        }
    }

    let current_model = model_opt
        .map(|opt| opt.current_value.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            fallback_current_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    let mut levels = Vec::new();
    if let Some(opt) = thought_opt {
        for choice in &opt.options {
            if let Some(lvl) = thinking_level_from_agy(&choice.value)
                && !levels.contains(&lvl)
            {
                levels.push(lvl);
            }
        }
    }
    let current_thinking = thought_opt.and_then(|opt| thinking_level_from_agy(&opt.current_value));

    (models, levels, current_model, current_thinking)
}

/// Resolves a workbench model ID against live ACP `configOptions`, returning `(config_id, value)`.
pub fn resolve_agy_model_config_target(
    config_options: &[AgyConfigOption],
    requested_model_id: &str,
) -> Option<(String, String)> {
    let trimmed = requested_model_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(opt) = config_options
        .iter()
        .find(|o| o.category.as_deref() == Some("model") || o.id == "model")
    {
        if let Some(exact) = opt.options.iter().find(|c| c.value == trimmed) {
            return Some((opt.id.clone(), exact.value.clone()));
        }
        if let Some(by_name) = opt
            .options
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(trimmed))
        {
            return Some((opt.id.clone(), by_name.value.clone()));
        }
        if opt.options.is_empty() {
            return Some((opt.id.clone(), trimmed.to_string()));
        }
        return None;
    }
    if config_options.is_empty() {
        Some(("model".to_string(), trimmed.to_string()))
    } else {
        None
    }
}

/// Resolves a workbench [`ThinkingLevel`] against live ACP `thought_level` `configOptions`,
/// returning `(config_id, wire_value)`.
pub fn resolve_agy_thought_level_target(
    config_options: &[AgyConfigOption],
    level: ThinkingLevel,
) -> Option<(String, String)> {
    let desired = agy_thought_level_str(level);
    if let Some(opt) = config_options
        .iter()
        .find(|o| o.id == "thought_level" || o.category.as_deref() == Some("thought_level"))
    {
        if let Some(exact) = opt
            .options
            .iter()
            .find(|c| c.value.eq_ignore_ascii_case(desired))
        {
            return Some((opt.id.clone(), exact.value.clone()));
        }
        if let Some(mapped) = opt
            .options
            .iter()
            .find(|c| thinking_level_from_agy(&c.value) == Some(level))
        {
            return Some((opt.id.clone(), mapped.value.clone()));
        }
        if opt.options.is_empty() {
            return Some((opt.id.clone(), desired.to_string()));
        }
        return None;
    }
    if config_options.is_empty() {
        Some(("thought_level".to_string(), desired.to_string()))
    } else {
        None
    }
}

/// Token usage optionally returned on ACP `PromptResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgyPromptUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub thought_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

/// Parsed ACP `tool_call` or `tool_call_update` payload.
#[derive(Debug, Clone, PartialEq)]
pub struct AgyToolCallUpdate {
    pub tool_call_id: String,
    pub name: Option<String>,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub args: Option<Value>,
    pub raw_output: Option<Value>,
    pub content: Vec<Value>,
    pub locations: Vec<String>,
}

impl AgyToolCallUpdate {
    /// Merges non-empty fields from an incremental `tool_call_update` into this state.
    pub fn merge_from(&mut self, incoming: AgyToolCallUpdate) {
        if let Some(name) = incoming.name.filter(|s| !s.trim().is_empty()) {
            self.name = Some(name);
        }
        if let Some(title) = incoming.title.filter(|s| !s.trim().is_empty()) {
            self.title = Some(title);
        }
        if let Some(kind) = incoming.kind.filter(|s| !s.trim().is_empty()) {
            self.kind = Some(kind);
        }
        if let Some(status) = incoming.status.filter(|s| !s.trim().is_empty()) {
            self.status = Some(status);
        }
        if let Some(args) = incoming.args {
            self.args = Some(args);
        }
        if let Some(raw_output) = incoming.raw_output {
            self.raw_output = Some(raw_output);
        }
        if !incoming.content.is_empty() {
            self.content = incoming.content;
        }
        if !incoming.locations.is_empty() {
            self.locations = incoming.locations;
        }
    }

    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.title.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or("tool")
    }

    pub fn tool_status(&self) -> ToolStatus {
        match self.status.as_deref().map(str::trim) {
            Some("completed") => ToolStatus::Succeeded,
            Some("failed") | Some("error") => ToolStatus::Failed,
            _ => ToolStatus::Running,
        }
    }

    pub fn running_action_summary(&self) -> String {
        let name = self.display_name();
        let lower = compact_tool_name(name);
        if self.kind.as_deref() == Some("execute") || is_command_tool_name(&lower) {
            if let Some(cmd) = extract_command_line(self.args.as_ref()) {
                return format!("执行命令：{cmd}");
            }
            if let Some(title) = self.title.as_deref().filter(|s| !s.trim().is_empty()) {
                return format!("执行：{title}");
            }
            return format!("执行命令：{name}");
        }
        if matches!(self.kind.as_deref(), Some("edit" | "delete" | "move"))
            || is_file_mutating_tool_name(&lower)
        {
            if let Some(path) = self
                .locations
                .first()
                .cloned()
                .or_else(|| extract_target_path(self.args.as_ref()))
            {
                return format!("编辑 {path}");
            }
            return format!("编辑文件：{name}");
        }
        if (matches!(self.kind.as_deref(), Some("read" | "search")) || is_read_tool_name(&lower))
            && let Some(target) = self
                .locations
                .first()
                .cloned()
                .or_else(|| extract_target_path(self.args.as_ref()))
                .or_else(|| self.title.clone())
        {
            return format!("读取：{target}");
        }
        if let Some(title) = self.title.as_deref().filter(|s| !s.trim().is_empty()) {
            return format!("调用工具：{title}");
        }
        format!("调用工具：{name}")
    }
}

/// Projects an accumulated ACP [`AgyToolCallUpdate`] into a unified workbench [`ToolCallRecord`]
/// plus any confirmed [`UnifiedDiffFile`] changes extracted from ACP `type == "diff"` content blocks.
pub fn build_agy_tool_call_record(
    item_id: &str,
    tool: &AgyToolCallUpdate,
    fallback_cwd: Option<&str>,
    duration_ms: Option<u64>,
) -> (ToolCallRecord, Vec<UnifiedDiffFile>) {
    let status = tool.tool_status();
    let confirmed = status.is_succeeded();
    let name = tool.display_name().to_string();
    let lower = compact_tool_name(&name);
    let output_text = extract_tool_output_text(tool.raw_output.as_ref(), &tool.content);
    let diff_files = extract_acp_diff_files(&tool.content, confirmed);

    let cmd_line = extract_command_line(tool.args.as_ref());
    if tool.kind.as_deref() == Some("execute") || is_command_tool_name(&lower) || cmd_line.is_some()
    {
        let command = cmd_line
            .or_else(|| tool.title.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| name.clone());
        let cwd = extract_cwd(tool.args.as_ref()).or_else(|| fallback_cwd.map(str::to_string));
        let line_count = (!output_text.is_empty()).then(|| output_text.lines().count());
        let summary_raw = tool
            .args
            .as_ref()
            .and_then(|v| v.get("toolSummary").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&command);
        let record = ToolCallRecord {
            id: item_id.to_string(),
            category: ToolCategory::Exec,
            tool_name: name,
            summary: crate::model::sanitize_single_line_summary(summary_raw),
            status,
            line_count,
            duration_ms,
            payload: ToolPayload::Command {
                command,
                output: output_text,
                exit_code: match status {
                    ToolStatus::Succeeded => Some(0),
                    ToolStatus::Failed => Some(1),
                    ToolStatus::Running => None,
                },
                cwd,
            },
            expanded: false,
        };
        return (record, diff_files);
    }

    if matches!(tool.kind.as_deref(), Some("edit" | "delete" | "move"))
        || is_file_mutating_tool_name(&lower)
        || !diff_files.is_empty()
    {
        let summary = if let Some(first) = diff_files.first() {
            if diff_files.len() > 1 {
                format!("{} 等 {} 个文件", first.path, diff_files.len())
            } else {
                first.path.clone()
            }
        } else if let Some(path) = tool
            .locations
            .first()
            .cloned()
            .or_else(|| extract_target_path(tool.args.as_ref()))
        {
            path
        } else {
            tool.title.clone().unwrap_or_else(|| name.clone())
        };
        let payload = if !diff_files.is_empty() {
            ToolPayload::Diff {
                files: diff_files.clone(),
            }
        } else {
            let detail = if !output_text.is_empty() {
                output_text
            } else if let Some(ref args) = tool.args {
                serde_json::to_string_pretty(args).unwrap_or_default()
            } else {
                String::new()
            };
            ToolPayload::Text { detail }
        };
        let confirmed_changes = if confirmed { diff_files } else { Vec::new() };
        let record = ToolCallRecord {
            id: item_id.to_string(),
            category: ToolCategory::Edit,
            tool_name: name,
            summary,
            status,
            line_count: None,
            duration_ms,
            payload,
            expanded: false,
        };
        return (record, confirmed_changes);
    }

    if matches!(tool.kind.as_deref(), Some("read" | "search")) || is_read_tool_name(&lower) {
        let target = tool
            .locations
            .first()
            .cloned()
            .or_else(|| extract_target_path(tool.args.as_ref()))
            .or_else(|| tool.title.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| name.clone());
        let line_count = (!output_text.is_empty()).then(|| output_text.lines().count());
        let record = ToolCallRecord {
            id: item_id.to_string(),
            category: ToolCategory::Read,
            tool_name: name,
            summary: target.clone(),
            status,
            line_count,
            duration_ms,
            payload: ToolPayload::ReadResult {
                path: target,
                line_range: None,
                preview: output_text,
            },
            expanded: false,
        };
        return (record, Vec::new());
    }

    let category = if tool.kind.as_deref() == Some("fetch")
        || lower.contains("web")
        || lower.contains("url")
        || lower.contains("fetch")
    {
        ToolCategory::Web
    } else {
        ToolCategory::Agent
    };
    let detail = if !output_text.is_empty() {
        output_text
    } else if let Some(ref args) = tool.args {
        serde_json::to_string_pretty(args).unwrap_or_default()
    } else {
        String::new()
    };
    let line_count = (!detail.is_empty()).then(|| detail.lines().count());
    let summary = tool
        .title
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| name.clone());
    let record = ToolCallRecord {
        id: item_id.to_string(),
        category,
        tool_name: name,
        summary,
        status,
        line_count,
        duration_ms,
        payload: ToolPayload::Text { detail },
        expanded: false,
    };
    (record, Vec::new())
}

/// Projected ACP `session/update` notification variants (`M3-01`).
#[derive(Debug, Clone, PartialEq)]
pub enum AgySessionUpdate {
    UserText {
        text: String,
        message_id: Option<String>,
    },
    AgentText {
        text: String,
        message_id: Option<String>,
    },
    AgentThought {
        text: String,
        message_id: Option<String>,
    },
    ToolCall(AgyToolCallUpdate),
    ToolUpdate(AgyToolCallUpdate),
    UsageContext { used: u64, size: u64 },
    ConfigUpdate { config_options: Vec<AgyConfigOption> },
    ModeUpdate { current_mode_id: String },
    SessionInfo { title: Option<String> },
    /// Standard ACP `sessionUpdate: "plan"` snapshot (`V3-12`).
    Plan { entries: Vec<AgyPlanEntry> },
    /// Standard ACP `sessionUpdate: "available_commands_update"` slash command catalog (`V3-10`).
    AvailableCommands { commands: Vec<AgySlashCommand> },
    /// Control/metadata `session/update` variants not yet specialized.
    Other { kind: String, raw: Value },
}

impl AgySessionUpdate {
    /// Returns `true` ONLY for historical transcript content frames replayed during ACP
    /// `session/load` that must be discarded to avoid duplicating persisted SQLite rows.
    ///
    /// Exhaustive match intentionally ensures control/metadata variants (including `Plan`,
    /// `AvailableCommands`, `Other`, mode/config/usage/session info) are preserved.
    pub fn is_historical_replay_frame(&self) -> bool {
        match self {
            Self::UserText { .. }
            | Self::AgentText { .. }
            | Self::AgentThought { .. }
            | Self::ToolCall(_)
            | Self::ToolUpdate(_) => true,
            Self::UsageContext { .. }
            | Self::ConfigUpdate { .. }
            | Self::ModeUpdate { .. }
            | Self::SessionInfo { .. }
            | Self::Plan { .. }
            | Self::AvailableCommands { .. }
            | Self::Other { .. } => false,
        }
    }
}

/// One permission option advertised in ACP `session/request_permission`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyPermissionOption {
    pub option_id: String,
    pub name: String,
    /// `allow_once`, `allow_always`, `allow_session`, `reject_once`, `reject_always`.
    pub kind: String,
}

impl AgyPermissionOption {
    pub fn is_allow(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "allow_once" | "allow_always" | "allow_session"
        )
    }

    pub fn is_reject(&self) -> bool {
        matches!(self.kind.as_str(), "reject_once" | "reject_always")
    }
}

/// Parsed ACP `session/request_permission` bidirectional request (`M3-02`).
#[derive(Debug, Clone, PartialEq)]
pub struct AgyPermissionRequest {
    pub request_id: Value,
    pub request_key: String,
    pub session_id: String,
    pub tool_call_id: Option<String>,
    pub tool_name: String,
    pub tool_title: Option<String>,
    pub tool_kind: Option<String>,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub description: Option<String>,
    pub diff_files: Vec<UnifiedDiffFile>,
    pub options: Vec<AgyPermissionOption>,
}

impl AgyPermissionRequest {
    /// Converts this ACP permission request into a unified inline approval card while
    /// preserving the action summary, diff/command details, and available permission options.
    pub fn to_interaction_card(
        &self,
        interaction_id: String,
        related_tool_id: Option<String>,
    ) -> (InteractionCard, PendingInteractionRef) {
        let display_name = self
            .tool_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.tool_name);
        let lower = compact_tool_name(&self.tool_name);
        let target = if self.tool_kind.as_deref() == Some("execute") || self.command.is_some() {
            ApprovalTargetKind::Command
        } else if matches!(self.tool_kind.as_deref(), Some("edit" | "delete" | "move"))
            || is_file_mutating_tool_name(&lower)
            || !self.diff_files.is_empty()
        {
            ApprovalTargetKind::FileChange
        } else {
            ApprovalTargetKind::Permissions
        };

        let mut reason_parts = Vec::new();
        if let Some(ref desc) = self.description
            && !desc.trim().is_empty()
            && self.command.as_deref() != Some(desc.as_str())
        {
            reason_parts.push(desc.trim().to_string());
        }
        if !self.options.is_empty() {
            let labels: Vec<String> = self
                .options
                .iter()
                .map(|o| format!("{} ({})", o.name, o.kind))
                .collect();
            reason_parts.push(format!("权限选项：{}", labels.join(" / ")));
        }

        let summary = match target {
            ApprovalTargetKind::Command => match self.command.as_deref() {
                Some(cmd) if !cmd.trim().is_empty() => format!("批准执行 {cmd}"),
                _ => format!("批准执行 {display_name}"),
            },
            ApprovalTargetKind::FileChange => match self.diff_files.as_slice() {
                [single] => format!("批准修改 {}", single.path),
                [first, rest @ ..] => {
                    format!("批准修改 {} 等 {} 个文件", first.path, rest.len() + 1)
                }
                [] => format!("批准文件改动：{display_name}"),
            },
            _ => format!("批准 agy 工具权限：{display_name}"),
        };

        let title = match target {
            ApprovalTargetKind::Command => format!("agy 命令审批 · {display_name}"),
            ApprovalTargetKind::FileChange => format!("agy 文件改动审批 · {display_name}"),
            _ => format!("agy 权限审批 · {display_name}"),
        };

        let mut preview_files = self.diff_files.clone();
        for f in &mut preview_files {
            // Pending approval previews must never be marked confirmed.
            f.confirmed = false;
        }

        let card = InteractionCard {
            id: interaction_id.clone(),
            related_tool_id,
            title,
            summary: summary.clone(),
            payload: InteractionPayload::Approval(ApprovalDetail {
                target,
                command: self.command.clone(),
                cwd: self.cwd.clone(),
                diff_files: preview_files,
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

    /// Builds the exact ACP `RequestPermissionResponse` for `resolution`.
    pub fn build_response(&self, resolution: &InteractionResolution) -> ServerRequestResponse {
        match resolution {
            InteractionResolution::Approved { .. } => {
                let chosen = self
                    .options
                    .iter()
                    .find(|o| o.kind == "allow_once")
                    .or_else(|| self.options.iter().find(|o| o.kind == "allow_session"))
                    .or_else(|| self.options.iter().find(|o| o.kind == "allow_always"))
                    .or_else(|| self.options.iter().find(|o| o.is_allow()));
                if let Some(opt) = chosen {
                    ServerRequestResponse::Result(json!({
                        "outcome": {
                            "outcome": "selected",
                            "optionId": opt.option_id,
                        }
                    }))
                } else {
                    Self::cancel_response()
                }
            }
            InteractionResolution::Rejected { .. } => {
                let chosen = self
                    .options
                    .iter()
                    .find(|o| o.kind == "reject_once")
                    .or_else(|| self.options.iter().find(|o| o.kind == "reject_always"))
                    .or_else(|| self.options.iter().find(|o| o.is_reject()));
                if let Some(opt) = chosen {
                    ServerRequestResponse::Result(json!({
                        "outcome": {
                            "outcome": "selected",
                            "optionId": opt.option_id,
                        }
                    }))
                } else {
                    Self::cancel_response()
                }
            }
            InteractionResolution::Cancelled
            | InteractionResolution::Settled { .. }
            | InteractionResolution::Submitted { .. }
            | InteractionResolution::SubmittedMulti { .. } => Self::cancel_response(),
        }
    }

    /// Selects the preferred option ID for automatic full-access approval (`A-02` / P1-7):
    /// first `kind == "allow_once"`, falling back to first `kind == "allow_always"`.
    pub fn select_auto_allow_option_id(&self) -> Option<&str> {
        self.options
            .iter()
            .find(|o| o.kind == "allow_once")
            .or_else(|| self.options.iter().find(|o| o.kind == "allow_always"))
            .map(|o| o.option_id.as_str())
    }

    /// Standard ACP selected response (`{"outcome": {"outcome": "selected", "optionId": ...}}`).
    pub fn selected_response(option_id: &str) -> ServerRequestResponse {
        ServerRequestResponse::Result(json!({
            "outcome": {
                "outcome": "selected",
                "optionId": option_id,
            }
        }))
    }

    /// Standard ACP cancelled response (`{"outcome": {"outcome": "cancelled"}}`).
    pub fn cancel_response() -> ServerRequestResponse {
        ServerRequestResponse::Result(json!({
            "outcome": { "outcome": "cancelled" }
        }))
    }
}

/// One choice option inside an ACP `elicitation/create` form field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyElicitationOption {
    pub const_value: String,
    pub label: String,
    pub description: Option<String>,
}

/// One field extracted from an ACP `elicitation/create` `requestedSchema.properties`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyElicitationField {
    pub key: String,
    pub other_key: Option<String>,
    pub prompt: String,
    pub multi_select: bool,
    pub is_secret: bool,
    pub optional: bool,
    pub options: Vec<AgyElicitationOption>,
}

/// Parsed ACP `elicitation/create` bidirectional request (`M3-02`).
#[derive(Debug, Clone, PartialEq)]
pub struct AgyElicitationRequest {
    pub request_id: Value,
    pub request_key: String,
    pub session_id: String,
    pub tool_call_id: Option<String>,
    pub mode: String,
    pub title: String,
    pub message: String,
    pub url: Option<String>,
    pub fields: Vec<AgyElicitationField>,
}

impl AgyElicitationRequest {
    /// Maps this ACP `elicitation/create` request into a unified inline structured question card
    /// (single-select, multi-select, free-text, or multi-field form).
    pub fn to_interaction_card(
        &self,
        interaction_id: String,
        related_tool_id: Option<String>,
    ) -> (InteractionCard, PendingInteractionRef) {
        if self.mode == "url" {
            let mut reason_parts = Vec::new();
            if !self.message.trim().is_empty() {
                reason_parts.push(self.message.trim().to_string());
            }
            if let Some(ref url) = self.url
                && !url.trim().is_empty()
            {
                reason_parts.push(format!("链接：{url}"));
            }
            let summary = if !self.message.trim().is_empty() {
                self.message.trim().to_string()
            } else {
                self.title.clone()
            };
            let card = InteractionCard {
                id: interaction_id.clone(),
                related_tool_id,
                title: self.title.clone(),
                summary: summary.clone(),
                payload: InteractionPayload::Approval(ApprovalDetail {
                    target: ApprovalTargetKind::Elicitation,
                    command: None,
                    cwd: None,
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
            return (card, pending);
        }

        let (title, prompt, multi_select, options, allow_free_text, is_secret, prompts) =
            if let [single] = self.fields.as_slice() {
                let options: Vec<QuestionOption> = single
                    .options
                    .iter()
                    .enumerate()
                    .map(|(idx, opt)| QuestionOption {
                        id: format!("opt-{idx}"),
                        label: opt.label.clone(),
                        description: opt.description.clone(),
                    })
                    .collect();
                let allow_free_text = single.other_key.is_some() || options.is_empty();
                (
                    self.title.clone(),
                    single.prompt.clone(),
                    single.multi_select,
                    options,
                    allow_free_text,
                    single.is_secret,
                    Vec::new(),
                )
            } else if !self.fields.is_empty() {
                let prompt = self
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(fi, f)| format!("{}. {}", fi + 1, f.prompt))
                    .collect::<Vec<_>>()
                    .join("\n");
                let prompts: Vec<QuestionPromptItem> = self
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(fi, f)| {
                        let opts: Vec<QuestionOption> = f
                            .options
                            .iter()
                            .enumerate()
                            .map(|(oi, opt)| QuestionOption {
                                id: format!("q{fi}-opt-{oi}"),
                                label: opt.label.clone(),
                                description: opt.description.clone(),
                            })
                            .collect();
                        let allow_free_text = f.other_key.is_some() || opts.is_empty();
                        QuestionPromptItem {
                            id: f.key.clone(),
                            header: f.key.clone(),
                            question: f.prompt.clone(),
                            is_multi_select: f.multi_select,
                            options: opts,
                            allow_free_text,
                            multiline: false,
                            free_text_placeholder: Some(if f.is_secret {
                                "输入敏感回答…".to_string()
                            } else {
                                "输入文本回答或补充说明…".to_string()
                            }),
                            selected_option_ids: Vec::new(),
                            draft_free_text: String::new(),
                        }
                    })
                    .collect();
                let is_secret = self.fields.iter().any(|f| f.is_secret);
                (
                    self.title.clone(),
                    prompt,
                    false,
                    Vec::new(),
                    false,
                    is_secret,
                    prompts,
                )
            } else {
                let prompt = if !self.message.trim().is_empty() {
                    self.message.clone()
                } else {
                    self.title.clone()
                };
                (
                    self.title.clone(),
                    prompt,
                    false,
                    Vec::new(),
                    true,
                    false,
                    Vec::new(),
                )
            };

        let summary = prompt
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(str::trim)
            .unwrap_or(&title)
            .to_string();

        let card = InteractionCard {
            id: interaction_id.clone(),
            related_tool_id,
            title,
            summary: summary.clone(),
            payload: InteractionPayload::Question(QuestionDetail {
                prompt,
                multi_select,
                options,
                allow_free_text,
                multiline: false,
                free_text_placeholder: Some(if is_secret {
                    "输入敏感回答…".to_string()
                } else {
                    "输入文本回答或补充说明…".to_string()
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

    /// Builds the exact ACP `CreateElicitationResponse` for `resolution`.
    pub fn build_response(&self, resolution: &InteractionResolution) -> ServerRequestResponse {
        match resolution {
            InteractionResolution::Approved { .. } if self.mode == "url" => {
                ServerRequestResponse::Result(json!({ "action": "accept" }))
            }
            InteractionResolution::Rejected { .. } => {
                ServerRequestResponse::Result(json!({ "action": "decline" }))
            }
            InteractionResolution::Submitted {
                selected_options,
                free_text,
            } => {
                let mut content = serde_json::Map::new();
                let trimmed_free = free_text
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                if let [single] = self.fields.as_slice() {
                    if single.options.is_empty() {
                        content.insert(
                            single.key.clone(),
                            Value::String(trimmed_free.unwrap_or("").to_string()),
                        );
                    } else {
                        let resolved: Vec<String> = selected_options
                            .iter()
                            .filter_map(|opt_id| {
                                opt_id
                                    .strip_prefix("opt-")
                                    .and_then(|n| n.parse::<usize>().ok())
                                    .and_then(|idx| single.options.get(idx))
                                    .map(|o| o.const_value.clone())
                                    .or_else(|| {
                                        single
                                            .options
                                            .iter()
                                            .find(|o| o.const_value == *opt_id || o.label == *opt_id)
                                            .map(|o| o.const_value.clone())
                                    })
                            })
                            .collect();
                        if single.multi_select {
                            content.insert(
                                single.key.clone(),
                                Value::Array(resolved.into_iter().map(Value::String).collect()),
                            );
                        } else if let Some(first) = resolved.into_iter().next() {
                            content.insert(single.key.clone(), Value::String(first));
                        }
                        if let Some(ref other_key) = single.other_key {
                            content.insert(
                                other_key.clone(),
                                Value::String(trimmed_free.unwrap_or("").to_string()),
                            );
                        }
                    }
                } else if !self.fields.is_empty() {
                    let mut per_field: Vec<Vec<String>> = vec![Vec::new(); self.fields.len()];
                    for opt_id in selected_options {
                        if let Some((q_part, o_part)) = opt_id.split_once("-opt-")
                            && let Some(fi) =
                                q_part.strip_prefix('q').and_then(|n| n.parse::<usize>().ok())
                            && let Ok(oi) = o_part.parse::<usize>()
                            && let Some(field) = self.fields.get(fi)
                            && let Some(opt) = field.options.get(oi)
                        {
                            per_field[fi].push(opt.const_value.clone());
                        }
                    }
                    let free_target_fi = self
                        .fields
                        .iter()
                        .position(|f| f.options.is_empty() || f.other_key.is_some());
                    for (fi, (field, values)) in self.fields.iter().zip(per_field).enumerate() {
                        if field.options.is_empty() {
                            let val = if free_target_fi == Some(fi) {
                                trimmed_free.unwrap_or("")
                            } else {
                                ""
                            };
                            content.insert(field.key.clone(), Value::String(val.to_string()));
                        } else {
                            if field.multi_select {
                                content.insert(
                                    field.key.clone(),
                                    Value::Array(values.into_iter().map(Value::String).collect()),
                                );
                            } else if let Some(first) = values.into_iter().next() {
                                content.insert(field.key.clone(), Value::String(first));
                            }
                            if let Some(ref other_key) = field.other_key {
                                let other_val = if free_target_fi == Some(fi) {
                                    trimmed_free.unwrap_or("")
                                } else {
                                    ""
                                };
                                content.insert(
                                    other_key.clone(),
                                    Value::String(other_val.to_string()),
                                );
                            }
                        }
                    }
                } else if let Some(text) = trimmed_free {
                    content.insert("value".to_string(), Value::String(text.to_string()));
                }

                ServerRequestResponse::Result(json!({
                    "action": "accept",
                    "content": Value::Object(content),
                }))
            }
            InteractionResolution::SubmittedMulti { answers } => {
                let mut content = serde_json::Map::new();
                for (fi, field) in self.fields.iter().enumerate() {
                    let ans = answers
                        .iter()
                        .find(|a| a.prompt_id == field.key)
                        .or_else(|| answers.get(fi));
                    let trimmed_free = ans
                        .and_then(|a| a.free_text.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if field.options.is_empty() {
                        content.insert(
                            field.key.clone(),
                            Value::String(trimmed_free.unwrap_or("").to_string()),
                        );
                    } else {
                        let resolved: Vec<String> = ans
                            .map(|a| {
                                a.selected_options
                                    .iter()
                                    .filter_map(|opt_id| {
                                        opt_id
                                            .split_once("-opt-")
                                            .and_then(|(_, o_part)| o_part.parse::<usize>().ok())
                                            .or_else(|| {
                                                opt_id
                                                    .strip_prefix("opt-")
                                                    .and_then(|n| n.parse::<usize>().ok())
                                            })
                                            .and_then(|oi| field.options.get(oi))
                                            .map(|o| o.const_value.clone())
                                            .or_else(|| {
                                                field
                                                    .options
                                                    .iter()
                                                    .find(|o| {
                                                        o.const_value == *opt_id
                                                            || o.label == *opt_id
                                                    })
                                                    .map(|o| o.const_value.clone())
                                            })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        if field.multi_select {
                            content.insert(
                                field.key.clone(),
                                Value::Array(resolved.into_iter().map(Value::String).collect()),
                            );
                        } else if let Some(first) = resolved.into_iter().next() {
                            content.insert(field.key.clone(), Value::String(first));
                        }
                        if let Some(ref other_key) = field.other_key {
                            content.insert(
                                other_key.clone(),
                                Value::String(trimmed_free.unwrap_or("").to_string()),
                            );
                        }
                    }
                }
                ServerRequestResponse::Result(json!({
                    "action": "accept",
                    "content": Value::Object(content),
                }))
            }
            InteractionResolution::Cancelled
            | InteractionResolution::Settled { .. }
            | InteractionResolution::Approved { .. } => Self::cancel_response(),
        }
    }

    /// Standard ACP cancelled response (`{"action": "cancel"}`).
    pub fn cancel_response() -> ServerRequestResponse {
        ServerRequestResponse::Result(json!({ "action": "cancel" }))
    }
}

/// Typed inbound events emitted by [`AgyClient`].
#[derive(Debug, Clone, PartialEq)]
pub enum AgyEvent {
    SessionUpdate {
        session_id: String,
        update: AgySessionUpdate,
    },
    PromptCompleted {
        request_id: i64,
        session_id: String,
        stop_reason: String,
        usage: Option<AgyPromptUsage>,
        /// Native ACP `messageId` returned by `session/prompt` when advertised (`V3-19`).
        message_id: Option<String>,
        error: Option<HarnessError>,
    },
    PermissionRequested(Box<AgyPermissionRequest>),
    ElicitationRequested(Box<AgyElicitationRequest>),
    ServerRequestRejected {
        request_id: Value,
        session_id: Option<String>,
        method: String,
        reason: String,
    },
    TransportClosed {
        reason: String,
        recent_stderr: Vec<String>,
    },
}

impl AgyEvent {
    /// Returns `true` ONLY for historical transcript replay frames that should be dropped
    /// while ACP `session/load` is replaying prior conversation turns.
    pub fn is_session_load_replay_frame(&self) -> bool {
        match self {
            Self::SessionUpdate { update, .. } => update.is_historical_replay_frame(),
            Self::PermissionRequested(_)
            | Self::ElicitationRequested(_)
            | Self::ServerRequestRejected { .. }
            | Self::PromptCompleted { .. }
            | Self::TransportClosed { .. } => false,
        }
    }
}

struct ActiveSessionLoadGuard<'a> {
    slot: &'a AtomicI64,
    rpc_id: i64,
}

impl Drop for ActiveSessionLoadGuard<'_> {
    fn drop(&mut self) {
        let _ = self
            .slot
            .compare_exchange(self.rpc_id, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}

struct PendingAgyServerRequestSlot {
    raw_id: Value,
    cancel_response: ServerRequestResponse,
}

type PendingRpcMap = Arc<Mutex<HashMap<i64, Sender<Result<Value, HarnessError>>>>>;
type InFlightPromptMap = Arc<Mutex<HashMap<i64, String>>>;
type PendingServerRequestMap = Arc<Mutex<HashMap<String, PendingAgyServerRequestSlot>>>;

enum WriterCommand {
    Line(String),
    Shutdown,
}

/// Non-blocking line-delimited JSON-RPC 2.0 ACP stdio client for `agy acp --stdio`.
pub struct AgyClient {
    process: Option<ManagedProcessTree>,
    writer_tx: Option<Sender<WriterCommand>>,
    event_rx: Receiver<AgyEvent>,
    pending_rpc: PendingRpcMap,
    in_flight_prompts: InFlightPromptMap,
    pending_server_requests: PendingServerRequestMap,
    /// Whether this `agy acp --stdio` process was spawned with `--dangerously-skip-permissions` (`WO-002`).
    launched_with_skip_permissions: bool,
    /// Native ACP `modes.availableModes` IDs reported by `session/new` or `session/load`.
    acp_available_mode_ids: Arc<Mutex<Vec<String>>>,
    /// Latest session mode ID reported by ACP (`session/new`, `session/load`, `session/set_mode`,
    /// or `session/update` mode/config updates), used to guard full-access auto-approval against `plan`.
    acp_reported_mode: Arc<Mutex<Option<String>>>,
    /// Non-zero JSON-RPC request ID while `session/load` is in flight so the reader thread
    /// drops historical transcript replay frames strictly before the `session/load` response
    /// arrives on stdout without touching the bounded event channel.
    active_session_load_rpc_id: Arc<AtomicI64>,
    next_id: AtomicI64,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl AgyClient {
    /// Spawns `agy acp --stdio` (or a custom fixture binary) inside a Windows Job Object
    /// and starts independent stdio reader, writer, and stderr drain threads.
    pub fn spawn(config: &AgyLaunchConfig) -> Result<Self, HarnessError> {
        let mut cmd = build_spawn_command(config);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut tree = ManagedProcessTree::spawn(&mut cmd)
            .map_err(|err| HarnessError::new(format!("启动 agy ACP 进程失败：{err}")))?;
        let (stdin, stdout, stderr) = tree.take_stdio();
        let stdin = stdin.ok_or_else(|| HarnessError::new("failed to capture agy stdin"))?;
        let stdout = stdout.ok_or_else(|| HarnessError::new("failed to capture agy stdout"))?;

        Ok(Self::from_streams(
            Some(tree),
            stdout,
            stdin,
            stderr,
            config.has_skip_permissions(),
        ))
    }

    /// Constructs an [`AgyClient`] over arbitrary `Read` + `Write` streams for deterministic tests.
    pub fn from_io<R, W>(reader: R, writer: W) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::from_streams(None, reader, writer, None::<std::io::Empty>, false)
    }

    fn from_streams<R, W, E>(
        process: Option<ManagedProcessTree>,
        reader: R,
        writer: W,
        stderr: Option<E>,
        launched_with_skip_permissions: bool,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
        E: Read + Send + 'static,
    {
        let (writer_tx, writer_rx) = flume::bounded::<WriterCommand>(DEFAULT_WRITER_QUEUE_CAPACITY);
        let (event_tx, event_rx) = flume::bounded::<AgyEvent>(DEFAULT_EVENT_QUEUE_CAPACITY);
        let pending_rpc: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let in_flight_prompts: InFlightPromptMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_server_requests: PendingServerRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let active_session_load_rpc_id = Arc::new(AtomicI64::new(0));
        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));

        let stderr_thread = stderr.map(|err_stream| {
            let buf_ref = Arc::clone(&stderr_lines);
            thread::Builder::new()
                .name("agy-acp-stderr".to_string())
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
                .expect("failed to spawn agy-acp-stderr thread")
        });

        let writer_thread = thread::Builder::new()
            .name("agy-acp-writer".to_string())
            .spawn(move || {
                let mut bw = BufWriter::new(writer);
                while let Ok(cmd) = writer_rx.recv() {
                    match cmd {
                        WriterCommand::Line(line) => {
                            if bw.write_all(line.as_bytes()).is_err()
                                || bw.write_all(b"\n").is_err()
                                || bw.flush().is_err()
                            {
                                break;
                            }
                        }
                        WriterCommand::Shutdown => break,
                    }
                }
            })
            .expect("failed to spawn agy-acp-writer thread");

        let reader_pending_rpc = Arc::clone(&pending_rpc);
        let reader_in_flight = Arc::clone(&in_flight_prompts);
        let reader_pending_srv = Arc::clone(&pending_server_requests);
        let reader_active_load_id = Arc::clone(&active_session_load_rpc_id);
        let reader_writer_tx = writer_tx.clone();
        let reader_stderr = Arc::clone(&stderr_lines);
        let reader_thread = thread::Builder::new()
            .name("agy-acp-reader".to_string())
            .spawn(move || {
                run_reader_loop(
                    reader,
                    reader_pending_rpc,
                    reader_in_flight,
                    reader_pending_srv,
                    reader_active_load_id,
                    reader_writer_tx,
                    event_tx,
                    reader_stderr,
                );
            })
            .expect("failed to spawn agy-acp-reader thread");

        Self {
            process,
            writer_tx: Some(writer_tx),
            event_rx,
            pending_rpc,
            in_flight_prompts,
            pending_server_requests,
            launched_with_skip_permissions,
            acp_available_mode_ids: Arc::new(Mutex::new(Vec::new())),
            acp_reported_mode: Arc::new(Mutex::new(None)),
            active_session_load_rpc_id,
            next_id: AtomicI64::new(1),
            stderr_lines,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
            stderr_thread,
        }
    }

    /// Returns `true` if this `AgyClient` process was spawned with `--dangerously-skip-permissions`.
    pub fn launched_with_skip_permissions(&self) -> bool {
        self.launched_with_skip_permissions
    }

    /// Returns the latest session mode ID reported by ACP (e.g. `"default"`, `"plan"`, `"auto"`).
    pub fn acp_reported_mode(&self) -> Option<String> {
        self.acp_reported_mode
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Updates the cached ACP-reported session mode ID.
    pub fn set_acp_reported_mode(&self, mode_id: Option<&str>) {
        if let Ok(mut guard) = self.acp_reported_mode.lock() {
            *guard = mode_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }

    fn record_acp_open_state(&self, parsed: &AgySessionOpenResult) {
        self.record_acp_available_modes(parsed.modes.as_ref());
        let mode_from_modes = parsed
            .modes
            .as_ref()
            .and_then(|m| m.current_mode_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mode_from_config = parsed
            .config_options
            .iter()
            .find(|opt| opt.category.as_deref() == Some("mode") || opt.id == "mode")
            .map(|opt| opt.current_value.trim())
            .filter(|s| !s.is_empty());
        if let Some(mode) = mode_from_modes.or(mode_from_config) {
            self.set_acp_reported_mode(Some(mode));
        }
    }

    fn record_acp_available_modes(&self, modes: Option<&AgyModesState>) {
        let Some(modes) = modes else {
            return;
        };
        if let Ok(mut guard) = self.acp_available_mode_ids.lock() {
            *guard = modes
                .available_modes
                .iter()
                .map(|m| m.id.trim().to_string())
                .filter(|id| !id.is_empty())
                .collect();
        }
    }

    fn resolve_native_skip_permissions_mode_id(&self) -> Option<String> {
        self.acp_available_mode_ids.lock().ok().and_then(|ids| {
            ids.iter()
                .find(|id| AgyModeOption::is_dangerously_skip_permissions_mode_id(id))
                .cloned()
        })
    }

    pub fn event_receiver(&self) -> &Receiver<AgyEvent> {
        &self.event_rx
    }

    pub fn clone_event_receiver(&self) -> Receiver<AgyEvent> {
        self.event_rx.clone()
    }

    pub fn root_pid(&self) -> Option<u32> {
        self.process.as_ref().map(ManagedProcessTree::root_pid)
    }

    pub fn job(&self) -> Option<Arc<ProcessJob>> {
        self.process.as_ref().map(ManagedProcessTree::job)
    }

    pub fn alive_pids(&self) -> Result<Vec<u32>, JobError> {
        match self.process.as_ref() {
            Some(tree) => tree.alive_pids(),
            None => Ok(Vec::new()),
        }
    }

    pub fn is_alive(&self) -> bool {
        match self.process.as_ref() {
            Some(tree) => tree.has_alive_processes(),
            None => self.writer_tx.is_some(),
        }
    }

    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr_lines
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn pending_server_request_count(&self) -> usize {
        self.pending_server_requests
            .lock()
            .map(|map| map.len())
            .unwrap_or(0)
    }

    fn send_raw_line(&self, line: String) -> Result<(), HarnessError> {
        let Some(ref tx) = self.writer_tx else {
            return Err(HarnessError::new("agy ACP 客户端已关闭"));
        };
        tx.send_timeout(WriterCommand::Line(line), Duration::from_secs(2))
            .map_err(|err| HarnessError::new(format!("写入 agy ACP 指令失败：{err}")))
    }

    /// Sends a synchronous JSON-RPC 2.0 request and waits up to `timeout` for its response.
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
                .pending_rpc
                .lock()
                .map_err(|_| HarnessError::new("agy pending rpc map poisoned"))?;
            map.insert(id, resp_tx);
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload)
            .map_err(|err| HarnessError::new(format!("序列化 agy ACP 请求失败：{err}")))?;

        if let Err(err) = self.send_raw_line(line) {
            if let Ok(mut map) = self.pending_rpc.lock() {
                map.remove(&id);
            }
            return Err(err);
        }

        match resp_rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(flume::RecvTimeoutError::Timeout) => {
                if let Ok(mut map) = self.pending_rpc.lock() {
                    map.remove(&id);
                }
                Err(HarnessError::new(format!(
                    "agy ACP 请求 '{method}' (id={id}) 超时（{}ms）",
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
                    "agy ACP 连接在等待 '{method}' 响应时断开{suffix}"
                )))
            }
        }
    }

    /// Sends a JSON-RPC 2.0 notification (no `id`, expects no response).
    pub fn notify(&self, method: &str, params: Value) -> Result<(), HarnessError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload)
            .map_err(|err| HarnessError::new(format!("序列化 agy ACP 通知失败：{err}")))?;
        self.send_raw_line(line)
    }

    /// Executes ACP `initialize` handshake and validates `protocolVersion == 1`.
    pub fn initialize(&self) -> Result<AgyInitializeResult, HarnessError> {
        self.initialize_with_timeout(DEFAULT_INITIALIZE_TIMEOUT)
    }

    /// Executes ACP `initialize` handshake with an explicit RPC `timeout` and validates `protocolVersion == 1`.
    pub fn initialize_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<AgyInitializeResult, HarnessError> {
        let params = json!({
            "protocolVersion": AGY_ACP_PROTOCOL_VERSION,
            "clientCapabilities": {
                "elicitation": { "form": {} }
            },
            "clientInfo": {
                "name": "gpui-harness-workbench",
                "title": "Harness Workbench",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let value = self.request("initialize", params, timeout)?;
        let protocol_version = value
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if protocol_version != AGY_ACP_PROTOCOL_VERSION {
            return Err(HarnessError::new(format!(
                "不支持的 agy ACP 协议版本：{protocol_version}（期望 {AGY_ACP_PROTOCOL_VERSION}）"
            )));
        }
        let agent_info = value.get("agentInfo");
        let agent_name = agent_info.and_then(|v| str_field(v, "name"));
        let agent_version = agent_info.and_then(|v| str_field(v, "version"));
        let caps = value.get("agentCapabilities");
        let supports_load_session = caps
            .and_then(|c| {
                c.get("loadSession")
                    .or_else(|| c.get("load_session"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false)
            || caps
                .and_then(|c| c.get("sessionCapabilities").or_else(|| c.get("session_capabilities")))
                .and_then(|sc| sc.get("load"))
                .is_some();
        let supports_resume_session = caps
            .and_then(|c| c.get("sessionCapabilities").or_else(|| c.get("session_capabilities")))
            .and_then(|sc| sc.get("resume"))
            .is_some();
        let supports_fork_session = caps.and_then(|c| {
            if let Some(flag) = c
                .get("forkSession")
                .or_else(|| c.get("fork_session"))
                .and_then(Value::as_bool)
            {
                return Some(flag);
            }
            let fork_cap = c
                .get("sessionCapabilities")
                .or_else(|| c.get("session_capabilities"))
                .and_then(|sc| sc.get("fork"))?;
            match fork_cap {
                Value::Bool(b) => Some(*b),
                Value::Null => Some(false),
                Value::Object(_) => Some(true),
                _ => None,
            }
        });
        let supports_image_prompt = caps
            .and_then(|c| c.get("promptCapabilities").or_else(|| c.get("prompt_capabilities")))
            .and_then(|pc| pc.get("image"))
            .and_then(Value::as_bool);

        Ok(AgyInitializeResult {
            protocol_version,
            agent_name,
            agent_version,
            supports_load_session,
            supports_resume_session,
            supports_fork_session,
            supports_image_prompt,
            raw: value,
        })
    }

    /// Creates a new ACP session (`session/new`).
    pub fn session_new(
        &self,
        cwd: &str,
        additional_directories: &[String],
    ) -> Result<AgySessionOpenResult, HarnessError> {
        self.session_new_with_system_prompt(cwd, additional_directories, None)
    }

    /// Creates a new ACP session (`session/new`), optionally appending native system instructions
    /// via `_meta.antigravity.systemPrompt.append` (`WO-031`) without polluting user prompts.
    pub fn session_new_with_system_prompt(
        &self,
        cwd: &str,
        additional_directories: &[String],
        system_prompt_append: Option<&str>,
    ) -> Result<AgySessionOpenResult, HarnessError> {
        let mut params = serde_json::Map::new();
        params.insert("cwd".to_string(), Value::String(cwd.to_string()));
        params.insert("mcpServers".to_string(), Value::Array(Vec::new()));
        if !additional_directories.is_empty() {
            params.insert(
                "additionalDirectories".to_string(),
                Value::Array(
                    additional_directories
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        if let Some(prompt) = system_prompt_append.map(str::trim).filter(|s| !s.is_empty()) {
            params.insert(
                "_meta".to_string(),
                json!({
                    "antigravity": {
                        "systemPrompt": {
                            "append": prompt,
                        }
                    }
                }),
            );
        }
        let value = self.request("session/new", Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
        let parsed = parse_session_open_result(value, None)?;
        self.record_acp_open_state(&parsed);
        Ok(parsed)
    }

    /// Cold-resumes an existing ACP session (`session/load`) using its persisted `session_id`.
    pub fn session_load(
        &self,
        session_id: &str,
        cwd: &str,
        additional_directories: &[String],
    ) -> Result<AgySessionOpenResult, HarnessError> {
        self.session_load_with_system_prompt(session_id, cwd, additional_directories, None)
    }

    /// Cold-resumes an existing ACP session (`session/load`), optionally appending native system
    /// instructions via `_meta.antigravity.systemPrompt.append` (`WO-031`).
    pub fn session_load_with_system_prompt(
        &self,
        session_id: &str,
        cwd: &str,
        additional_directories: &[String],
        system_prompt_append: Option<&str>,
    ) -> Result<AgySessionOpenResult, HarnessError> {
        let trimmed_sid = session_id.trim();
        if trimmed_sid.is_empty() {
            return Err(HarnessError::new("session/load 需要非空的 sessionId"));
        }
        let mut params = serde_json::Map::new();
        params.insert(
            "sessionId".to_string(),
            Value::String(trimmed_sid.to_string()),
        );
        params.insert("cwd".to_string(), Value::String(cwd.to_string()));
        params.insert("mcpServers".to_string(), Value::Array(Vec::new()));
        if !additional_directories.is_empty() {
            params.insert(
                "additionalDirectories".to_string(),
                Value::Array(
                    additional_directories
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        if let Some(prompt) = system_prompt_append.map(str::trim).filter(|s| !s.is_empty()) {
            params.insert(
                "_meta".to_string(),
                json!({
                    "antigravity": {
                        "systemPrompt": {
                            "append": prompt,
                        }
                    }
                }),
            );
        }
        let (value, retained_events) =
            self.request_session_load(Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
        let mut parsed = parse_session_open_result(value, Some(trimmed_sid))?;
        parsed.retained_events = retained_events;
        self.record_acp_open_state(&parsed);
        Ok(parsed)
    }

    /// Forks an existing ACP session (`session/fork`, `V3-19`), optionally branching at a persisted
    /// native `messageId` and appending native Workbench system instructions.
    pub fn session_fork(
        &self,
        session_id: &str,
        cwd: &str,
        message_id: Option<&str>,
        additional_directories: &[String],
        system_prompt_append: Option<&str>,
    ) -> Result<AgySessionOpenResult, HarnessError> {
        let trimmed_sid = session_id.trim();
        if trimmed_sid.is_empty() {
            return Err(HarnessError::new("session/fork 需要非空的 sessionId"));
        }
        let mut params = serde_json::Map::new();
        params.insert(
            "sessionId".to_string(),
            Value::String(trimmed_sid.to_string()),
        );
        params.insert("cwd".to_string(), Value::String(cwd.to_string()));
        params.insert("mcpServers".to_string(), Value::Array(Vec::new()));
        if let Some(msg_id) = message_id.map(str::trim).filter(|s| !s.is_empty()) {
            params.insert("messageId".to_string(), Value::String(msg_id.to_string()));
        }
        if !additional_directories.is_empty() {
            params.insert(
                "additionalDirectories".to_string(),
                Value::Array(
                    additional_directories
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        if let Some(prompt) = system_prompt_append.map(str::trim).filter(|s| !s.is_empty()) {
            params.insert(
                "_meta".to_string(),
                json!({
                    "antigravity": {
                        "systemPrompt": {
                            "append": prompt,
                        }
                    }
                }),
            );
        }
        let value = self.request("session/fork", Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
        parse_session_open_result(value, None)
    }

    /// Sends `session/load` while concurrently consuming `self.event_rx` so unbounded replay
    /// bursts (> `DEFAULT_EVENT_QUEUE_CAPACITY`) never stall the reader thread or drop
    /// interleaved control/interaction events.
    fn request_session_load(
        &self,
        params: Value,
        timeout: Duration,
    ) -> Result<(Value, Vec<AgyEvent>), HarnessError> {
        enum LoadWaitItem {
            Response(Result<Result<Value, HarnessError>, flume::RecvError>),
            Event(Result<Box<AgyEvent>, flume::RecvError>),
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = flume::bounded(1);
        {
            let mut map = self
                .pending_rpc
                .lock()
                .map_err(|_| HarnessError::new("agy pending rpc map poisoned"))?;
            map.insert(id, resp_tx);
        }

        self.active_session_load_rpc_id.store(id, Ordering::Release);
        let _load_guard = ActiveSessionLoadGuard {
            slot: &self.active_session_load_rpc_id,
            rpc_id: id,
        };

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/load",
            "params": params,
        });
        let line = serde_json::to_string(&payload)
            .map_err(|err| HarnessError::new(format!("序列化 agy ACP 请求失败：{err}")))?;

        if let Err(err) = self.send_raw_line(line) {
            if let Ok(mut map) = self.pending_rpc.lock() {
                map.remove(&id);
            }
            return Err(err);
        }

        let disconnect_err = || {
            let stderr = self.recent_stderr();
            let suffix = if stderr.is_empty() {
                String::new()
            } else {
                format!(" | stderr: {}", stderr.join(" ; "))
            };
            HarnessError::new(format!(
                "agy ACP 连接在等待 'session/load' 响应时断开{suffix}"
            ))
        };

        let deadline = Instant::now() + timeout;
        let mut retained_events = Vec::new();
        let response_result = loop {
            let now = Instant::now();
            if now >= deadline {
                if let Ok(mut map) = self.pending_rpc.lock() {
                    map.remove(&id);
                }
                return Err(HarnessError::new(format!(
                    "agy ACP 请求 'session/load' (id={id}) 超时（{}ms）",
                    timeout.as_millis()
                )));
            }
            let remaining = deadline.saturating_duration_since(now);
            match flume::Selector::new()
                .recv(&resp_rx, LoadWaitItem::Response)
                .recv(&self.event_rx, |res| LoadWaitItem::Event(res.map(Box::new)))
                .wait_timeout(remaining)
            {
                Ok(LoadWaitItem::Response(Ok(res))) => break res,
                Ok(LoadWaitItem::Response(Err(_))) => return Err(disconnect_err()),
                Ok(LoadWaitItem::Event(Ok(ev))) => {
                    if !ev.is_session_load_replay_frame() {
                        retained_events.push(*ev);
                    }
                }
                Ok(LoadWaitItem::Event(Err(_))) => match resp_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(res) => break res,
                    Err(_) => return Err(disconnect_err()),
                },
                Err(flume::select::SelectError::Timeout) => {
                    if let Ok(mut map) = self.pending_rpc.lock() {
                        map.remove(&id);
                    }
                    return Err(HarnessError::new(format!(
                        "agy ACP 请求 'session/load' (id={id}) 超时（{}ms）",
                        timeout.as_millis()
                    )));
                }
            }
        };

        let value = response_result?;
        // Flush any events already queued in FIFO order (all pre-response historical replay
        // frames were already filtered out in the reader thread before `resp_tx` was sent).
        while let Ok(ev) = self.event_rx.try_recv() {
            retained_events.push(ev);
        }
        Ok((value, retained_events))
    }

    /// Dispatches an ACP `session/prompt` request asynchronously without blocking the caller.
    ///
    /// May be called concurrently while another `session/prompt` is in flight to perform
    /// mid-turn steering (`M3-01`). When the server responds to this request ID, [`AgyEvent::PromptCompleted`]
    /// is emitted on `event_receiver()`.
    pub fn session_prompt_async(&self, session_id: &str, text: &str) -> Result<i64, HarnessError> {
        self.session_prompt_with_images_async(session_id, text, &[])
    }

    /// Dispatches an ACP `session/prompt` request asynchronously carrying optional text and
    /// ACP `image` content blocks (`V3-14`).
    pub fn session_prompt_with_images_async(
        &self,
        session_id: &str,
        text: &str,
        images: &[AgyImageBlock],
    ) -> Result<i64, HarnessError> {
        let prompt_blocks = build_agy_prompt_blocks(text, images)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self
                .in_flight_prompts
                .lock()
                .map_err(|_| HarnessError::new("agy in_flight_prompts map poisoned"))?;
            map.insert(id, session_id.to_string());
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": prompt_blocks,
            }
        });
        let line = serde_json::to_string(&payload)
            .map_err(|err| HarnessError::new(format!("序列化 session/prompt 失败：{err}")))?;

        if let Err(err) = self.send_raw_line(line) {
            if let Ok(mut map) = self.in_flight_prompts.lock() {
                map.remove(&id);
            }
            return Err(err);
        }
        Ok(id)
    }

    /// Sends the ACP `session/cancel` JSON-RPC notification to abort the active prompt turn.
    pub fn session_cancel(&self, session_id: &str) -> Result<(), HarnessError> {
        self.notify("session/cancel", json!({ "sessionId": session_id }))
    }

    /// Best-effort closes/archives an active ACP session (`session/close`, `WO-007`).
    ///
    /// Uses a short 2-second timeout so runtimes that do not implement `session/close` degrade
    /// immediately without blocking local archiving.
    pub fn session_close(&self, session_id: &str) -> Result<(), HarnessError> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Err(HarnessError::new("session/close 需要非空的 sessionId"));
        }
        let _ = self.request(
            "session/close",
            json!({ "sessionId": sid }),
            Duration::from_secs(2),
        )?;
        Ok(())
    }

    /// Switches the active ACP session mode (`session/set_mode`).
    ///
    /// When `mode_id` selects the local `--dangerously-skip-permissions` launch mode (`WO-002`)
    /// and the running ACP server does not advertise that mode ID in `availableModes`, skips
    /// sending a `session/set_mode` RPC so ACP does not reject it with `-32602`.
    pub fn session_set_mode(&self, session_id: &str, mode_id: &str) -> Result<(), HarnessError> {
        let effective_mode = if AgyModeOption::is_dangerously_skip_permissions_mode_id(mode_id) {
            if let Some(native_id) = self.resolve_native_skip_permissions_mode_id() {
                native_id
            } else {
                if self.writer_tx.is_none() {
                    return Err(HarnessError::new("agy ACP 客户端已关闭"));
                }
                return Ok(());
            }
        } else {
            mode_id.trim().to_string()
        };
        let _ = self.request(
            "session/set_mode",
            json!({
                "sessionId": session_id,
                "modeId": effective_mode,
            }),
            DEFAULT_RPC_TIMEOUT,
        )?;
        self.set_acp_reported_mode(Some(&effective_mode));
        Ok(())
    }

    /// Updates an ACP session configuration option (`session/set_config_option`) and returns
    /// the full refreshed `configOptions` list reported by the agent.
    pub fn session_set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Vec<AgyConfigOption>, HarnessError> {
        let res = self.request(
            "session/set_config_option",
            json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": value,
            }),
            DEFAULT_RPC_TIMEOUT,
        )?;
        let updated = parse_config_options(res.get("configOptions"));
        if let Some(mode_opt) = updated
            .iter()
            .find(|opt| opt.category.as_deref() == Some("mode") || opt.id == "mode")
            && !mode_opt.current_value.trim().is_empty()
        {
            self.set_acp_reported_mode(Some(&mode_opt.current_value));
        }
        Ok(updated)
    }

    /// Atomically consumes `request_key` and writes its JSON-RPC 2.0 response strictly once.
    ///
    /// Returns `Ok(true)` if the reply was written, or `Ok(false)` if already answered/cancelled.
    pub fn reply_server_request(
        &self,
        request_key: &str,
        response: ServerRequestResponse,
    ) -> Result<bool, HarnessError> {
        let Some(slot) = self
            .pending_server_requests
            .lock()
            .map_err(|_| HarnessError::new("agy pending_server_requests lock poisoned"))?
            .remove(request_key)
        else {
            return Ok(false);
        };
        let encoded = encode_server_request_reply(&slot.raw_id, response)?;
        self.send_raw_line(encoded)?;
        Ok(true)
    }

    /// Atomically drains every outstanding bidirectional request (`session/request_permission`
    /// and `elicitation/create`) and writes its protocol-valid cancellation reply strictly once.
    pub fn cancel_all_pending_server_requests(&self) -> Vec<String> {
        let drained: Vec<(String, PendingAgyServerRequestSlot)> = {
            let Ok(mut map) = self.pending_server_requests.lock() else {
                return Vec::new();
            };
            map.drain().collect()
        };
        let mut cancelled_keys = Vec::with_capacity(drained.len());
        for (key, slot) in drained {
            if let Ok(line) = encode_server_request_reply(&slot.raw_id, slot.cancel_response) {
                let _ = self.send_raw_line(line);
            }
            cancelled_keys.push(key);
        }
        cancelled_keys
    }

    /// Clears all pending bidirectional request slots without writing (used on disconnect).
    pub fn clear_pending_server_requests(&self) {
        if let Ok(mut map) = self.pending_server_requests.lock() {
            map.clear();
        }
    }

    /// Gracefully closes stdin (allowing `agy acp --stdio` to exit cleanly), falls back to
    /// Windows Job Object termination if needed, verifies zero surviving PIDs, and joins all
    /// stdio threads without risking writer join deadlock.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<(), HarnessError> {
        let _ = self.cancel_all_pending_server_requests();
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
                let grace = timeout.min(Duration::from_millis(800));
                tree.shutdown_gracefully_or_terminate(grace, timeout)
            } else {
                tree.terminate_and_wait(timeout)
            };
            if let Err(err) = res {
                proc_err = Some(HarnessError::new(format!(
                    "关闭 agy ACP 进程树失败：{err}"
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

impl Drop for AgyClient {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_secs(2));
    }
}

/// Normalizes `agy` launch environment variables (`A-03` / P1-6):
/// - Always ensures `AGY_CLI_DISABLE_AUTO_UPDATE=true` unless already explicitly set under
///   the canonical uppercase key.
/// - When `case_insensitive` is `true` (Windows), removes alternate-case variants of
///   `AGY_CLI_DISABLE_AUTO_UPDATE` so they cannot shadow the canonical key, and deduplicates
///   same-name case-variant entries (last-write-wins).
pub(crate) fn normalize_agy_launch_env(
    raw_env: &[(String, String)],
    case_insensitive: bool,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::with_capacity(raw_env.len() + 1);
    for (k, v) in raw_env {
        if case_insensitive
            && k.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV)
            && k != AGY_CLI_DISABLE_AUTO_UPDATE_ENV
        {
            continue;
        }
        if case_insensitive {
            out.retain(|(existing_k, _)| !existing_k.eq_ignore_ascii_case(k));
        } else {
            out.retain(|(existing_k, _)| existing_k != k);
        }
        out.push((k.clone(), v.clone()));
    }
    if !out
        .iter()
        .any(|(k, _)| k == AGY_CLI_DISABLE_AUTO_UPDATE_ENV)
    {
        out.push((
            AGY_CLI_DISABLE_AUTO_UPDATE_ENV.to_string(),
            "true".to_string(),
        ));
    }
    out
}

#[cfg(any(windows, test))]
fn apply_windows_case_variant_dedup<I>(
    cmd: &mut Command,
    normalized_env: &[(String, String)],
    inherited: I,
) where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let inherited_vec: Vec<(std::ffi::OsString, std::ffi::OsString)> =
        inherited.into_iter().collect();
    let has_case_collision = inherited_vec.iter().any(|(inherited_k, _)| {
        let inherited_str = inherited_k.to_string_lossy();
        normalized_env.iter().any(|(target_k, _)| {
            inherited_str.eq_ignore_ascii_case(target_k) && inherited_str.as_ref() != target_k
        })
    });
    if !has_case_collision {
        return;
    }
    cmd.env_clear();
    for (inherited_k, inherited_v) in inherited_vec {
        if crate::harness::is_foreign_host_env_key(&inherited_k) {
            continue;
        }
        let inherited_str = inherited_k.to_string_lossy();
        let collides = normalized_env
            .iter()
            .any(|(target_k, _)| inherited_str.eq_ignore_ascii_case(target_k));
        if !collides {
            cmd.env(inherited_k, inherited_v);
        }
    }
}

pub(crate) fn build_spawn_command(config: &AgyLaunchConfig) -> Command {
    let mut cmd = {
        #[cfg(windows)]
        {
            let ext = config
                .program
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if matches!(ext.as_deref(), Some("cmd" | "bat")) {
                let mut cmd = Command::new("cmd.exe");
                cmd.arg("/C").arg(&config.program).args(&config.args);
                cmd
            } else {
                let mut cmd = Command::new(&config.program);
                cmd.args(&config.args);
                cmd
            }
        }
        #[cfg(not(windows))]
        {
            let mut cmd = Command::new(&config.program);
            cmd.args(&config.args);
            cmd
        }
    };
    if let Some(ref cwd) = config.cwd {
        cmd.current_dir(cwd);
    }
    let normalized_env = normalize_agy_launch_env(&config.env, cfg!(windows));
    #[cfg(windows)]
    apply_windows_case_variant_dedup(&mut cmd, &normalized_env, std::env::vars_os());
    apply_sanitized_harness_env(&mut cmd, &normalized_env);
    cmd
}

fn encode_server_request_reply(
    request_id: &Value,
    reply: ServerRequestResponse,
) -> Result<String, HarnessError> {
    let wire = match reply {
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
    serde_json::to_string(&wire)
        .map_err(|err| HarnessError::new(format!("序列化 agy ACP 双向响应失败：{err}")))
}

fn push_event(tx: &Sender<AgyEvent>, event: AgyEvent) {
    match tx.try_send(event) {
        Ok(()) => {}
        Err(TrySendError::Full(ev)) => {
            let _ = tx.send_timeout(ev, Duration::from_millis(100));
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn run_reader_loop<R: Read>(
    reader: R,
    pending_rpc: PendingRpcMap,
    in_flight_prompts: InFlightPromptMap,
    pending_server_requests: PendingServerRequestMap,
    active_session_load_rpc_id: Arc<AtomicI64>,
    writer_tx: Sender<WriterCommand>,
    event_tx: Sender<AgyEvent>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
) {
    let mut br = BufReader::new(reader);
    let mut line = String::new();
    let close_reason = loop {
        line.clear();
        match br.read_line(&mut line) {
            Ok(0) => break "agy ACP stdio 通道已关闭（EOF）".to_string(),
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                handle_inbound_frame(
                    value,
                    &pending_rpc,
                    &in_flight_prompts,
                    &pending_server_requests,
                    &active_session_load_rpc_id,
                    &writer_tx,
                    &event_tx,
                );
            }
            Err(err) => break format!("读取 agy ACP stdout 失败：{err}"),
        }
    };

    active_session_load_rpc_id.store(0, Ordering::Release);
    if let Ok(mut map) = pending_rpc.lock() {
        map.clear();
    }
    if let Ok(mut map) = in_flight_prompts.lock() {
        map.clear();
    }
    if let Ok(mut map) = pending_server_requests.lock() {
        map.clear();
    }
    let recent_stderr = stderr_lines
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default();
    push_event(
        &event_tx,
        AgyEvent::TransportClosed {
            reason: close_reason,
            recent_stderr,
        },
    );
}

fn handle_inbound_frame(
    value: Value,
    pending_rpc: &PendingRpcMap,
    in_flight_prompts: &InFlightPromptMap,
    pending_server_requests: &PendingServerRequestMap,
    active_session_load_rpc_id: &AtomicI64,
    writer_tx: &Sender<WriterCommand>,
    event_tx: &Sender<AgyEvent>,
) {
    let Some(obj) = value.as_object() else {
        return;
    };
    let has_method = obj.get("method").and_then(Value::as_str);
    let has_id = obj.get("id").filter(|id| !id.is_null());

    // 1. JSON-RPC Response (id present, no method)
    if has_method.is_none()
        && let Some(raw_id) = has_id
        && let Some(id_num) = raw_id.as_i64()
    {
        let rpc_result = parse_rpc_response_result(obj);

        // Clear the session/load replay gate strictly before waking the RPC waiter so all
        // subsequent live frames on stdout pass through without race conditions.
        let _ = active_session_load_rpc_id.compare_exchange(
            id_num,
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );

        // Synchronous control request response
        let sync_waiter = pending_rpc.lock().ok().and_then(|mut map| map.remove(&id_num));
        if let Some(tx) = sync_waiter {
            let _ = tx.send(rpc_result);
            return;
        }

        // Asynchronous `session/prompt` (or concurrent steer) response
        let prompt_sid = in_flight_prompts
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&id_num));
        if let Some(session_id) = prompt_sid {
            let event = match rpc_result {
                Ok(res) => {
                    let stop_reason =
                        str_field(&res, "stopReason").unwrap_or_else(|| "end_turn".to_string());
                    let usage = res.get("usage").and_then(parse_prompt_usage);
                    let message_id = str_field(&res, "messageId")
                        .or_else(|| str_field(&res, "message_id"))
                        .or_else(|| str_field(&res, "assistantMessageId"))
                        .or_else(|| str_field(&res, "userMessageId"));
                    AgyEvent::PromptCompleted {
                        request_id: id_num,
                        session_id,
                        stop_reason,
                        usage,
                        message_id,
                        error: None,
                    }
                }
                Err(err) => AgyEvent::PromptCompleted {
                    request_id: id_num,
                    session_id,
                    stop_reason: "error".to_string(),
                    usage: None,
                    message_id: None,
                    error: Some(err),
                },
            };
            push_event(event_tx, event);
        }
        return;
    }

    let Some(method) = has_method else {
        return;
    };
    let params = obj.get("params").unwrap_or(&Value::Null);

    // 2. Server -> Client bidirectional JSON-RPC Request (both id and method present)
    if let Some(raw_id) = has_id {
        let normalized_method = method.strip_prefix("_antigravity/").unwrap_or(method);
        match normalized_method {
            "session/request_permission" => {
                let req = parse_permission_request(raw_id, params);
                let key = req.request_key.clone();
                if let Ok(mut map) = pending_server_requests.lock() {
                    map.insert(
                        key,
                        PendingAgyServerRequestSlot {
                            raw_id: raw_id.clone(),
                            cancel_response: AgyPermissionRequest::cancel_response(),
                        },
                    );
                }
                push_event(event_tx, AgyEvent::PermissionRequested(Box::new(req)));
            }
            "elicitation/create" => {
                let req = parse_elicitation_request(raw_id, params);
                let key = req.request_key.clone();
                if let Ok(mut map) = pending_server_requests.lock() {
                    map.insert(
                        key,
                        PendingAgyServerRequestSlot {
                            raw_id: raw_id.clone(),
                            cancel_response: AgyElicitationRequest::cancel_response(),
                        },
                    );
                }
                push_event(event_tx, AgyEvent::ElicitationRequested(Box::new(req)));
            }
            other => {
                let reason = format!("未知或暂未支持的 agy ACP 双向请求方法 '{other}'");
                let reply = ServerRequestResponse::Error {
                    code: JSONRPC_METHOD_NOT_FOUND,
                    message: format!("Method not found: {other}"),
                    data: Some(json!({ "method": other })),
                };
                if let Ok(line) = encode_server_request_reply(raw_id, reply) {
                    let _ = writer_tx.send_timeout(WriterCommand::Line(line), Duration::from_secs(2));
                }
                push_event(
                    event_tx,
                    AgyEvent::ServerRequestRejected {
                        request_id: raw_id.clone(),
                        session_id: str_field(params, "sessionId"),
                        method: other.to_string(),
                        reason,
                    },
                );
            }
        }
        return;
    }

    // 3. Server -> Client Notification (`session/update`)
    if method == "session/update" {
        let session_id = str_field(params, "sessionId").unwrap_or_default();
        if let Some(raw_update) = params.get("update")
            && let Some(update) = parse_session_update(raw_update)
        {
            if active_session_load_rpc_id.load(Ordering::Acquire) != 0
                && update.is_historical_replay_frame()
            {
                return;
            }
            push_event(
                event_tx,
                AgyEvent::SessionUpdate { session_id, update },
            );
        }
    }
}

fn parse_rpc_response_result(obj: &serde_json::Map<String, Value>) -> Result<Value, HarnessError> {
    if let Some(err) = obj.get("error").filter(|v| !v.is_null()) {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        let message = str_field(err, "message").unwrap_or_else(|| err.to_string());
        return Err(HarnessError::rpc(code, message));
    }
    Ok(obj.get("result").cloned().unwrap_or(Value::Null))
}

fn parse_session_open_result(
    value: Value,
    fallback_session_id: Option<&str>,
) -> Result<AgySessionOpenResult, HarnessError> {
    let session_id = str_field(&value, "sessionId")
        .or_else(|| fallback_session_id.map(str::to_string))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            HarnessError::new(format!("agy session/new 响应缺少 sessionId：{value}"))
        })?;

    let models_obj = value.get("models");
    let current_model_id = models_obj.and_then(|m| str_field(m, "currentModelId"));
    let available_models = models_obj
        .and_then(|m| m.get("availableModels"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| {
                    let model_id = str_field(entry, "modelId")?;
                    let name = str_field(entry, "name").unwrap_or_else(|| model_id.clone());
                    let supports_image = parse_agy_supports_image(entry);
                    Some(AgyAvailableModel {
                        model_id,
                        name,
                        supports_image,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let modes = value.get("modes").and_then(|m| {
        let current_mode_id = str_field(m, "currentModeId");
        let available_modes: Vec<AgyModeEntry> = m
            .get("availableModes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|entry| {
                        let id = str_field(entry, "id")?;
                        let name = str_field(entry, "name").unwrap_or_else(|| id.clone());
                        let description = str_field(entry, "description");
                        Some(AgyModeEntry {
                            id,
                            name,
                            description,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if current_mode_id.is_some() || !available_modes.is_empty() {
            Some(AgyModesState {
                current_mode_id,
                available_modes,
            })
        } else {
            None
        }
    });

    let config_options = parse_config_options(value.get("configOptions"));

    Ok(AgySessionOpenResult {
        session_id,
        current_model_id,
        available_models,
        modes,
        config_options,
        retained_events: Vec::new(),
        raw: value,
    })
}

pub(crate) fn parse_config_options(raw: Option<&Value>) -> Vec<AgyConfigOption> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|entry| {
            let id = str_field(entry, "id")?;
            let name = str_field(entry, "name").unwrap_or_else(|| id.clone());
            let category = str_field(entry, "category");
            let option_type = str_field(entry, "type");
            let current_value = match entry.get("currentValue") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Bool(b)) => b.to_string(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            let mut options = Vec::new();
            if let Some(opts) = entry.get("options").and_then(Value::as_array) {
                for item in opts {
                    // Grouped select options: `{ group, name, options: [...] }`
                    if let Some(nested) = item.get("options").and_then(Value::as_array) {
                        for sub in nested {
                            if let Some(choice) = parse_config_choice(sub) {
                                options.push(choice);
                            }
                        }
                    } else if let Some(choice) = parse_config_choice(item) {
                        options.push(choice);
                    }
                }
            }
            Some(AgyConfigOption {
                id,
                name,
                category,
                option_type,
                current_value,
                options,
            })
        })
        .collect()
}

fn parse_config_choice(item: &Value) -> Option<AgyConfigOptionChoice> {
    let value = str_field(item, "value")?;
    let name = str_field(item, "name").unwrap_or_else(|| value.clone());
    let description = str_field(item, "description");
    let supports_image = parse_agy_supports_image(item);
    Some(AgyConfigOptionChoice {
        value,
        name,
        description,
        supports_image,
    })
}

fn parse_agy_supports_image(val: &Value) -> Option<bool> {
    if let Some(arr) = val
        .get("inputModalities")
        .or_else(|| val.get("input_modalities"))
        .or_else(|| val.get("input"))
        .and_then(Value::as_array)
        && !arr.is_empty()
    {
        return Some(arr.iter().any(|entry| {
            entry
                .as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("image"))
        }));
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

fn parse_prompt_usage(raw: &Value) -> Option<AgyPromptUsage> {
    if !raw.is_object() {
        return None;
    }
    let usage = AgyPromptUsage {
        input_tokens: raw.get("inputTokens").and_then(Value::as_u64),
        output_tokens: raw.get("outputTokens").and_then(Value::as_u64),
        cached_read_tokens: raw.get("cachedReadTokens").and_then(Value::as_u64),
        cached_write_tokens: raw.get("cachedWriteTokens").and_then(Value::as_u64),
        thought_tokens: raw.get("thoughtTokens").and_then(Value::as_u64),
        total_tokens: raw.get("totalTokens").and_then(Value::as_u64),
    };
    if usage == AgyPromptUsage::default() {
        None
    } else {
        Some(usage)
    }
}

/// Parses an ACP `session/update` payload into a strongly typed [`AgySessionUpdate`].
pub fn parse_session_update(raw: &Value) -> Option<AgySessionUpdate> {
    let kind = str_field(raw, "sessionUpdate")?;
    match kind.as_str() {
        "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
            let content = raw.get("content")?;
            if str_field(content, "type").as_deref() != Some("text") {
                return None;
            }
            let text = content
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let message_id = str_field(raw, "messageId")
                .or_else(|| str_field(raw, "message_id"))
                .or_else(|| str_field(content, "messageId"))
                .or_else(|| str_field(content, "message_id"));
            match kind.as_str() {
                "user_message_chunk" => Some(AgySessionUpdate::UserText { text, message_id }),
                "agent_message_chunk" => Some(AgySessionUpdate::AgentText { text, message_id }),
                _ => Some(AgySessionUpdate::AgentThought { text, message_id }),
            }
        }
        "tool_call" | "tool_call_update" => {
            let tool_call_id = str_field(raw, "toolCallId").unwrap_or_default();
            if tool_call_id.is_empty() {
                return None;
            }
            let is_start = kind == "tool_call";
            let name = str_field(raw, "name").or_else(|| {
                if is_start {
                    str_field(raw, "title").or_else(|| Some("Tool".to_string()))
                } else {
                    None
                }
            });
            let title = str_field(raw, "title");
            let tool_kind = str_field(raw, "kind");
            let status = str_field(raw, "status");
            let args = raw
                .get("args")
                .or_else(|| raw.get("rawInput"))
                .filter(|v| !v.is_null())
                .cloned();
            let raw_output = raw.get("rawOutput").filter(|v| !v.is_null()).cloned();
            let content = raw
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let locations = raw
                .get("locations")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|loc| str_field(loc, "path"))
                        .collect()
                })
                .unwrap_or_default();
            let payload = AgyToolCallUpdate {
                tool_call_id,
                name,
                title,
                kind: tool_kind,
                status,
                args,
                raw_output,
                content,
                locations,
            };
            if is_start {
                Some(AgySessionUpdate::ToolCall(payload))
            } else {
                Some(AgySessionUpdate::ToolUpdate(payload))
            }
        }
        "usage_update" => {
            let used = raw.get("used").and_then(Value::as_u64)?;
            let size = raw.get("size").and_then(Value::as_u64)?;
            Some(AgySessionUpdate::UsageContext { used, size })
        }
        "config_option_update" => {
            let config_options = parse_config_options(raw.get("configOptions"));
            Some(AgySessionUpdate::ConfigUpdate { config_options })
        }
        "current_mode_update" => {
            let current_mode_id = str_field(raw, "currentModeId")?;
            Some(AgySessionUpdate::ModeUpdate { current_mode_id })
        }
        "session_info_update" => {
            let title = str_field(raw, "title");
            Some(AgySessionUpdate::SessionInfo { title })
        }
        "plan" => {
            let entries = parse_plan_entries_from_value(raw);
            Some(AgySessionUpdate::Plan { entries })
        }
        "available_commands_update" => {
            let commands = parse_available_commands_from_value(raw);
            Some(AgySessionUpdate::AvailableCommands { commands })
        }
        other => Some(AgySessionUpdate::Other {
            kind: other.to_string(),
            raw: raw.clone(),
        }),
    }
}

fn parse_available_commands_from_value(raw: &Value) -> Vec<AgySlashCommand> {
    let Some(arr) = raw
        .get("availableCommands")
        .or_else(|| raw.get("available_commands"))
        .or_else(|| raw.get("commands"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut parsed = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(name) = str_field(item, "name").or_else(|| str_field(item, "command")) else {
            continue;
        };
        let description = str_field(item, "description").unwrap_or_default();
        let input_hint = item
            .get("input")
            .and_then(|inp| str_field(inp, "hint"))
            .or_else(|| str_field(item, "inputHint"))
            .or_else(|| str_field(item, "input_hint"));
        parsed.push(AgySlashCommand::new(name, description, input_hint));
    }
    normalize_agy_slash_commands(parsed)
}

/// Returns `true` when an ACP `tool_call`/`tool_call_update` represents agy's native
/// `update_steps` checklist tool (observed on live `agy.EXE v1.5.30`, `V3-12`).
pub fn is_agy_plan_tool_call(tool: &AgyToolCallUpdate) -> bool {
    let by_name = tool
        .name
        .as_deref()
        .is_some_and(|n| compact_tool_name(n) == "updatesteps");
    if by_name {
        return true;
    }
    tool.title.as_deref().is_some_and(|t| {
        let lower = t.trim().to_ascii_lowercase();
        lower == "run update_steps" || compact_tool_name(&lower) == "updatesteps"
    })
}

/// Extracts plan entries from an `update_steps` ACP tool frame (`args.steps` / `args.entries`, `V3-12`).
pub fn extract_agy_plan_from_tool_call(tool: &AgyToolCallUpdate) -> Option<Vec<AgyPlanEntry>> {
    if !is_agy_plan_tool_call(tool) {
        return None;
    }
    let args = tool.args.as_ref()?;
    let entries = parse_plan_entries_from_value(args);
    (!entries.is_empty()).then_some(entries)
}

fn parse_plan_entries_from_value(raw: &Value) -> Vec<AgyPlanEntry> {
    if let Some(s) = raw.as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(s)
    {
        return parse_plan_entries_from_value(&parsed);
    }
    let Some(arr) = raw
        .get("entries")
        .or_else(|| raw.get("steps"))
        .and_then(Value::as_array)
    else {
        for wrapper in ["input", "arguments", "params", "parameters"] {
            if let Some(inner) = raw.get(wrapper) {
                let nested = parse_plan_entries_from_value(inner);
                if !nested.is_empty() {
                    return nested;
                }
            }
        }
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let content = str_field(item, "content")
                .or_else(|| str_field(item, "title"))
                .or_else(|| str_field(item, "text"))?;
            let status = str_field(item, "status")
                .map(|s| AgyPlanStepStatus::parse_wire(&s))
                .unwrap_or(AgyPlanStepStatus::Pending);
            let priority = str_field(item, "priority");
            Some(AgyPlanEntry {
                content,
                status,
                priority,
            })
        })
        .collect()
}

fn parse_permission_request(request_id: &Value, params: &Value) -> AgyPermissionRequest {
    let session_id = str_field(params, "sessionId").unwrap_or_default();
    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
    let tool_call_id = str_field(tool_call, "toolCallId");
    let tool_title = str_field(tool_call, "title");
    let tool_name = str_field(tool_call, "name")
        .or_else(|| tool_title.clone())
        .unwrap_or_else(|| "Tool".to_string());
    let tool_kind = str_field(tool_call, "kind");
    let input = tool_call
        .get("args")
        .or_else(|| tool_call.get("rawInput"))
        .filter(|v| !v.is_null());
    let content = tool_call
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let command = extract_command_line(input);
    let cwd = extract_cwd(input);
    let diff_files = extract_acp_diff_files(&content, false);
    let body_text = extract_content_body_text(&content);
    let description = if let Some(ref cmd) = command {
        Some(cmd.clone())
    } else if !body_text.trim().is_empty() {
        Some(body_text.chars().take(4000).collect())
    } else {
        input.and_then(|v| {
            let s = serde_json::to_string(v).ok()?;
            (!s.is_empty() && s != "{}").then(|| s.chars().take(4000).collect())
        })
    };

    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|opt| {
                    let option_id = str_field(opt, "optionId")?;
                    let name = str_field(opt, "name").unwrap_or_else(|| option_id.clone());
                    let kind = str_field(opt, "kind").unwrap_or_else(|| "allow_once".to_string());
                    Some(AgyPermissionOption {
                        option_id,
                        name,
                        kind,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    AgyPermissionRequest {
        request_id: request_id.clone(),
        request_key: next_agy_server_request_key(),
        session_id,
        tool_call_id,
        tool_name,
        tool_title,
        tool_kind,
        command,
        cwd,
        description,
        diff_files,
        options,
    }
}

fn parse_elicitation_request(request_id: &Value, params: &Value) -> AgyElicitationRequest {
    let session_id = str_field(params, "sessionId").unwrap_or_default();
    let tool_call_id = str_field(params, "toolCallId");
    let mode = str_field(params, "mode").unwrap_or_else(|| "form".to_string());
    let message = str_field(params, "message").unwrap_or_default();
    let url = str_field(params, "url");
    let schema = params.get("requestedSchema").unwrap_or(&Value::Null);
    let title = str_field(schema, "title")
        .or_else(|| (!message.trim().is_empty()).then(|| message.clone()))
        .unwrap_or_else(|| "agy 结构化提问".to_string());

    let required_set: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut fields = Vec::new();
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (key, prop) in props {
            if let Some(base) = key.strip_suffix("_other")
                && props.contains_key(base)
            {
                continue;
            }
            let multi_select = str_field(prop, "type").as_deref() == Some("array");
            let choices_container = if multi_select {
                prop.get("items").unwrap_or(&Value::Null)
            } else {
                prop
            };
            let variants = choices_container
                .get("oneOf")
                .or_else(|| choices_container.get("anyOf"))
                .or_else(|| choices_container.get("enum"))
                .and_then(Value::as_array);
            let options: Vec<AgyElicitationOption> = variants
                .map(|arr| {
                    arr.iter()
                        .filter_map(|variant| {
                            if let Some(s) = variant.as_str() {
                                return Some(AgyElicitationOption {
                                    const_value: s.to_string(),
                                    label: s.to_string(),
                                    description: None,
                                });
                            }
                            let const_val = str_field(variant, "const")
                                .or_else(|| str_field(variant, "value"))?;
                            let label =
                                str_field(variant, "title").unwrap_or_else(|| const_val.clone());
                            let description = str_field(variant, "description");
                            Some(AgyElicitationOption {
                                const_value: const_val,
                                label,
                                description,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let other_key_name = format!("{key}_other");
            let other_key = props.contains_key(&other_key_name).then_some(other_key_name);
            let prompt = str_field(prop, "title")
                .or_else(|| str_field(prop, "description"))
                .or_else(|| (!message.trim().is_empty()).then(|| message.clone()))
                .unwrap_or_else(|| key.clone());
            let is_secret = str_field(prop, "format").as_deref() == Some("password");
            let optional = !required_set.iter().any(|r| r == key);

            fields.push(AgyElicitationField {
                key: key.clone(),
                other_key,
                prompt,
                multi_select,
                is_secret,
                optional,
                options,
            });
        }
    }

    AgyElicitationRequest {
        request_id: request_id.clone(),
        request_key: next_agy_server_request_key(),
        session_id,
        tool_call_id,
        mode,
        title,
        message,
        url,
        fields,
    }
}

fn str_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn compact_tool_name(name: &str) -> String {
    let base = name
        .rsplit_once(':')
        .map(|(_, r)| r)
        .or_else(|| name.rsplit_once('.').map(|(_, r)| r))
        .unwrap_or(name);
    base.chars()
        .filter(|c| *c != '_' && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_command_tool_name(compact: &str) -> bool {
    matches!(
        compact,
        "runcommand" | "bash" | "exec" | "terminal" | "run" | "shell" | "powershell" | "command"
    )
}

fn is_file_mutating_tool_name(compact: &str) -> bool {
    matches!(
        compact,
        "writetofile"
            | "writefile"
            | "write"
            | "replacefilecontent"
            | "multireplacefilecontent"
            | "replacecontent"
            | "replace"
            | "editfile"
            | "edit"
            | "sedfile"
            | "patch"
    )
}

fn is_read_tool_name(compact: &str) -> bool {
    matches!(
        compact,
        "readfile"
            | "read"
            | "viewfile"
            | "grepsearch"
            | "grep"
            | "findbyname"
            | "find"
            | "listdir"
            | "ls"
            | "glob"
    )
}

fn extract_nested_str(value: Option<&Value>, keys: &[&str], depth: u8) -> Option<String> {
    if depth > 6 {
        return None;
    }
    let val = value?;
    if let Some(s) = val.as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(s)
    {
        return extract_nested_str(Some(&parsed), keys, depth + 1);
    }
    let obj = val.as_object()?;
    for key in keys {
        if let Some(s) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    for wrapper in ["input", "arguments", "params", "parameters"] {
        if let Some(inner) = obj.get(wrapper)
            && let Some(found) = extract_nested_str(Some(inner), keys, depth + 1)
        {
            return Some(found);
        }
    }
    None
}

fn extract_command_line(args: Option<&Value>) -> Option<String> {
    extract_nested_str(
        args,
        &[
            "CommandLine",
            "commandLine",
            "command_line",
            "command",
            "cmd",
            "script",
        ],
        0,
    )
}

fn extract_cwd(args: Option<&Value>) -> Option<String> {
    extract_nested_str(args, &["Cwd", "cwd", "workingDirectory", "working_directory"], 0)
}

fn extract_target_path(args: Option<&Value>) -> Option<String> {
    extract_nested_str(
        args,
        &[
            "TargetFile",
            "targetFile",
            "target_file",
            "AbsolutePath",
            "absolutePath",
            "absolute_path",
            "Path",
            "path",
            "filePath",
            "file_path",
            "file",
        ],
        0,
    )
}

fn extract_content_body_text(content: &[Value]) -> String {
    let mut parts = Vec::new();
    for entry in content {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let block = if obj.get("type").and_then(Value::as_str) == Some("content") {
            obj.get("content").and_then(Value::as_object)
        } else {
            Some(obj)
        };
        if let Some(text) = block
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parts.push(text.to_string());
        }
    }
    parts.join("\n")
}

pub(crate) fn extract_tool_output_text(raw_output: Option<&Value>, content: &[Value]) -> String {
    if let Some(raw) = raw_output {
        if let Some(s) = raw.as_str() {
            return s.to_string();
        }
        if !raw.is_null() {
            return serde_json::to_string_pretty(raw).unwrap_or_default();
        }
    }
    extract_content_body_text(content)
}

fn extract_acp_diff_files(content: &[Value], confirmed: bool) -> Vec<UnifiedDiffFile> {
    let mut out = Vec::new();
    for entry in content {
        if str_field(entry, "type").as_deref() != Some("diff") {
            continue;
        }
        let Some(path) = str_field(entry, "path") else {
            continue;
        };
        if let Some(raw_diff) = str_field(entry, "diff") {
            out.push(UnifiedDiffFile::from_unified_diff(path, &raw_diff, confirmed));
            continue;
        }
        let old_text = entry.get("oldText").and_then(Value::as_str);
        let new_text = entry.get("newText").and_then(Value::as_str);
        match (old_text, new_text) {
            (None, Some(new)) => {
                out.push(UnifiedDiffFile::from_whole_file_change(path, new, true, confirmed));
            }
            (Some(old), None) => {
                out.push(UnifiedDiffFile::from_whole_file_change(path, old, false, confirmed));
            }
            (Some(old), Some(new)) => {
                let unified = build_unified_diff(old, new);
                if !unified.is_empty() {
                    out.push(UnifiedDiffFile::from_unified_diff(path, &unified, confirmed));
                }
            }
            (None, None) => {}
        }
    }
    out
}

const UNIFIED_DIFF_CONTEXT_LINES: usize = 3;
/// Caps Myers O(ND) search depth so pathological full-file rewrites degrade safely
/// without unbounded trace memory allocation (`WO-011`).
const MYERS_MAX_EDIT_DISTANCE: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineDiffOp {
    Equal,
    Delete,
    Insert,
}

enum DiffEntry<'a> {
    Equal {
        old_idx: usize,
        new_idx: usize,
        text: &'a str,
    },
    Delete {
        old_idx: usize,
        text: &'a str,
    },
    Insert {
        new_idx: usize,
        text: &'a str,
    },
}

fn normalize_diff_newlines(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\r') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Computes a shortest line-level edit script via Myers O(ND) algorithm with a bounded
/// edit-distance guard (`MYERS_MAX_EDIT_DISTANCE`).
fn compute_myers_line_ops(old_lines: &[&str], new_lines: &[&str]) -> Vec<LineDiffOp> {
    let n = old_lines.len();
    let m = new_lines.len();
    if n == 0 {
        return vec![LineDiffOp::Insert; m];
    }
    if m == 0 {
        return vec![LineDiffOp::Delete; n];
    }

    let max_d = (n + m).min(MYERS_MAX_EDIT_DISTANCE);
    let offset = max_d as isize;
    let mut v = vec![0usize; 2 * max_d + 1];
    // Compact trace: for each edit depth `d`, stores only the `d + 1` active diagonals
    // `k = -d, -d + 2, ..., d` so trace memory stays O(D^2) for the actual edit distance D.
    let mut trace: Vec<Vec<usize>> = Vec::new();
    let mut found_d: Option<usize> = None;

    for d in 0..=max_d {
        let d_isize = d as isize;
        let mut hit = false;
        let mut k = -d_isize;
        while k <= d_isize {
            let mut x = if d == 0 {
                0
            } else if k == -d_isize
                || (k != d_isize
                    && v[(offset + k - 1) as usize] < v[(offset + k + 1) as usize])
            {
                v[(offset + k + 1) as usize]
            } else {
                v[(offset + k - 1) as usize] + 1
            };
            let mut y = (x as isize - k) as usize;
            while x < n && y < m && old_lines[x] == new_lines[y] {
                x += 1;
                y += 1;
            }
            v[(offset + k) as usize] = x;
            if x == n && y == m {
                hit = true;
                break;
            }
            k += 2;
        }

        if hit {
            found_d = Some(d);
            break;
        }

        let mut snapshot = Vec::with_capacity(d + 1);
        let mut sk = -d_isize;
        while sk <= d_isize {
            snapshot.push(v[(offset + sk) as usize]);
            sk += 2;
        }
        trace.push(snapshot);
    }

    let Some(final_d) = found_d else {
        // Edit distance exceeds `MYERS_MAX_EDIT_DISTANCE`: degrade safely to a single
        // delete-then-insert block for the trimmed middle window.
        let mut fallback = Vec::with_capacity(n + m);
        fallback.resize(n, LineDiffOp::Delete);
        fallback.resize(n + m, LineDiffOp::Insert);
        return fallback;
    };

    let mut ops_rev = Vec::with_capacity(n + m);
    let mut x = n;
    let mut y = m;

    for step in (1..=final_d).rev() {
        let prev = &trace[step - 1];
        let prev_d = (step - 1) as isize;
        let get_prev = |diag: isize| -> usize { prev[((diag + prev_d) / 2) as usize] };

        let k = x as isize - y as isize;
        let step_isize = step as isize;
        let prev_k = if k == -step_isize
            || (k != step_isize && get_prev(k - 1) < get_prev(k + 1))
        {
            k + 1
        } else {
            k - 1
        };
        let prev_x = get_prev(prev_k);
        let prev_y = (prev_x as isize - prev_k) as usize;

        while x > prev_x && y > prev_y {
            ops_rev.push(LineDiffOp::Equal);
            x -= 1;
            y -= 1;
        }
        if x == prev_x {
            ops_rev.push(LineDiffOp::Insert);
        } else {
            ops_rev.push(LineDiffOp::Delete);
        }
        x = prev_x;
        y = prev_y;
    }

    while x > 0 && y > 0 {
        ops_rev.push(LineDiffOp::Equal);
        x -= 1;
        y -= 1;
    }
    debug_assert_eq!(x, 0);
    debug_assert_eq!(y, 0);

    ops_rev.reverse();
    ops_rev
}

/// Builds a multi-hunk unified diff with 3 context lines (merging adjacent/overlapping hunks)
/// after normalizing `\r\n` / `\r` line endings. Returns an empty string when line contents match.
fn build_unified_diff(old_text: &str, new_text: &str) -> String {
    let old_norm = normalize_diff_newlines(old_text);
    let new_norm = normalize_diff_newlines(new_text);
    let old_lines: Vec<&str> = old_norm.lines().collect();
    let new_lines: Vec<&str> = new_norm.lines().collect();

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    if old_end == prefix && new_end == prefix {
        return String::new();
    }

    let mid_ops = compute_myers_line_ops(&old_lines[prefix..old_end], &new_lines[prefix..new_end]);
    let suffix_len = old_lines.len() - old_end;

    let mut entries: Vec<DiffEntry<'_>> =
        Vec::with_capacity(prefix + mid_ops.len() + suffix_len);
    for (idx, &text) in old_lines.iter().enumerate().take(prefix) {
        entries.push(DiffEntry::Equal {
            old_idx: idx,
            new_idx: idx,
            text,
        });
    }

    // Emit middle edit script while normalizing each contiguous change run to Deletions first,
    // then Insertions, for standard unified diff readability.
    let mut old_cursor = prefix;
    let mut new_cursor = prefix;
    let mut pending_deletes: Vec<DiffEntry<'_>> = Vec::new();
    let mut pending_inserts: Vec<DiffEntry<'_>> = Vec::new();
    fn flush_pending<'a>(
        entries: &mut Vec<DiffEntry<'a>>,
        deletes: &mut Vec<DiffEntry<'a>>,
        inserts: &mut Vec<DiffEntry<'a>>,
    ) {
        entries.append(deletes);
        entries.append(inserts);
    }

    for op in mid_ops {
        match op {
            LineDiffOp::Equal => {
                flush_pending(&mut entries, &mut pending_deletes, &mut pending_inserts);
                entries.push(DiffEntry::Equal {
                    old_idx: old_cursor,
                    new_idx: new_cursor,
                    text: old_lines[old_cursor],
                });
                old_cursor += 1;
                new_cursor += 1;
            }
            LineDiffOp::Delete => {
                pending_deletes.push(DiffEntry::Delete {
                    old_idx: old_cursor,
                    text: old_lines[old_cursor],
                });
                old_cursor += 1;
            }
            LineDiffOp::Insert => {
                pending_inserts.push(DiffEntry::Insert {
                    new_idx: new_cursor,
                    text: new_lines[new_cursor],
                });
                new_cursor += 1;
            }
        }
    }
    flush_pending(&mut entries, &mut pending_deletes, &mut pending_inserts);

    for (offset_idx, &text) in old_lines[old_end..].iter().enumerate() {
        entries.push(DiffEntry::Equal {
            old_idx: old_end + offset_idx,
            new_idx: new_end + offset_idx,
            text,
        });
    }

    // Collect contiguous changed entry ranges and expand each by `UNIFIED_DIFF_CONTEXT_LINES`,
    // merging overlapping or directly adjacent hunk windows.
    let mut hunk_ranges: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < entries.len() {
        if matches!(entries[idx], DiffEntry::Equal { .. }) {
            idx += 1;
            continue;
        }
        let change_start = idx;
        while idx < entries.len() && !matches!(entries[idx], DiffEntry::Equal { .. }) {
            idx += 1;
        }
        let change_end = idx;
        let win_start = change_start.saturating_sub(UNIFIED_DIFF_CONTEXT_LINES);
        let win_end = (change_end + UNIFIED_DIFF_CONTEXT_LINES).min(entries.len());

        if let Some(last) = hunk_ranges.last_mut()
            && win_start <= last.1
        {
            last.1 = last.1.max(win_end);
        } else {
            hunk_ranges.push((win_start, win_end));
        }
    }

    if hunk_ranges.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    for (hunk_ix, (win_start, win_end)) in hunk_ranges.into_iter().enumerate() {
        let slice = &entries[win_start..win_end];
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        let mut first_old: Option<usize> = None;
        let mut first_new: Option<usize> = None;

        for entry in slice {
            match *entry {
                DiffEntry::Equal {
                    old_idx, new_idx, ..
                } => {
                    if first_old.is_none() {
                        first_old = Some(old_idx + 1);
                    }
                    if first_new.is_none() {
                        first_new = Some(new_idx + 1);
                    }
                    old_count += 1;
                    new_count += 1;
                }
                DiffEntry::Delete { old_idx, .. } => {
                    if first_old.is_none() {
                        first_old = Some(old_idx + 1);
                    }
                    old_count += 1;
                }
                DiffEntry::Insert { new_idx, .. } => {
                    if first_new.is_none() {
                        first_new = Some(new_idx + 1);
                    }
                    new_count += 1;
                }
            }
        }

        let old_start = first_old.unwrap_or(0);
        let new_start = first_new.unwrap_or(0);
        if hunk_ix > 0 {
            out.push('\n');
        }
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!("@@ -{old_start},{old_count} +{new_start},{new_count} @@"),
        );
        for entry in slice {
            out.push('\n');
            match *entry {
                DiffEntry::Equal { text, .. } => {
                    out.push(' ');
                    out.push_str(text);
                }
                DiffEntry::Delete { text, .. } => {
                    out.push('-');
                    out.push_str(text);
                }
                DiffEntry::Insert { text, .. } => {
                    out.push('+');
                    out.push_str(text);
                }
            }
        }
    }

    out
}

#[cfg(test)]
pub(crate) mod test_fixture {
    use super::*;

    /// Reusable Node.js Fake `agy acp --stdio` subprocess fixture (`M3-01` & `M3-02`).
    ///
    /// Supports:
    /// - `initialize` (protocolVersion=1, agentCapabilities.loadSession=true)
    /// - `session/new` & `session/load` (restoring persisted `sessionId` + optional history replay)
    /// - `session/set_mode` & `session/set_config_option` (updating model/thought_level + emitting updates)
    /// - `session/prompt` (including concurrent steering while a prompt is in flight!)
    /// - `session/cancel` (JSON-RPC notification aborting in-flight prompts with `stopReason: "cancelled"`)
    /// - `session/update` notifications: `agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
    ///   `tool_call_update` (with `diff` content), `usage_update`, `config_option_update`,
    ///   `current_mode_update`, `session_info_update`
    /// - Bidirectional server requests: `session/request_permission`, `elicitation/create`
    ///   (single-select, multi-select, text), unknown method (asserting `-32601`), reused peer
    ///   JSON-RPC request IDs across cold restarts, and simulated mid-interaction crash
    /// - Optional grandchild process inside the same Windows Job Object to prove zero-survivor teardown.
    pub const FAKE_AGY_ACP_NODE_SCRIPT: &str = r#"
const fs = require('fs');
const path = require('path');
const readline = require('readline');
const { spawn } = require('child_process');

const stateDir = process.env.FAKE_AGY_STATE_DIR || process.cwd();
const spawnGrandchild = process.env.FAKE_AGY_SPAWN_GRANDCHILD === '1';
const exitDelayMs = Number(process.env.FAKE_AGY_EXIT_DELAY_MS || '0') || 0;
const loadReplayCount = Math.max(1, Number(process.env.FAKE_AGY_LOAD_REPLAY_COUNT || '1') || 1);
const loadInterleaveEvents = process.env.FAKE_AGY_LOAD_INTERLEAVE_EVENTS === '1';
const loadModeOverride = (process.env.FAKE_AGY_LOAD_MODE || '').trim();
const logPath = path.join(stateDir, 'agy-wire.log');
fs.mkdirSync(stateDir, { recursive: true });

let grandchild = null;
if (spawnGrandchild) {
  grandchild = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], {
    stdio: 'ignore',
    windowsHide: true,
  });
}

function log(obj) {
  fs.appendFileSync(logPath, JSON.stringify(obj) + '\n', 'utf8');
}

function writeMsg(obj) {
  process.stdout.write(JSON.stringify(obj) + '\n');
}

let sessionId = null;
let currentMode = 'default';
let currentModel = 'gemini-4-neon';
let currentThought = 'high';
let serverReqSeq = 0;
let activePrompts = []; // Array<{ id, cancelled, timer }>
let pendingServerCallbacks = new Map(); // id -> (msg) => void
let promptReplyCount = new Map(); // id -> count

function makeConfigOptions() {
  return [
    {
      id: 'model',
      name: 'Model',
      category: 'model',
      type: 'select',
      currentValue: currentModel,
      options: [
        { value: 'gemini-4-neon', name: 'Gemini 4 Neon' },
        { value: 'gemini-4-hydrogen', name: 'Gemini 4 Hydrogen' },
      ],
    },
    {
      id: 'thought_level',
      name: 'Thought Level',
      type: 'select',
      currentValue: currentThought,
      options: [
        { value: 'low', name: 'Low' },
        { value: 'medium', name: 'Medium' },
        { value: 'high', name: 'High' },
        { value: 'xhigh', name: 'XHigh' },
      ],
    },
  ];
}

function sendUpdate(update) {
  writeMsg({
    jsonrpc: '2.0',
    method: 'session/update',
    params: { sessionId, update },
  });
}

function sendServerRequest(method, params, explicitId) {
  const id = explicitId !== undefined ? explicitId : ++serverReqSeq;
  return new Promise((resolve) => {
    pendingServerCallbacks.set(String(id), (msg) => {
      log({ event: 'server_request_reply', id, method, msg });
      resolve(msg);
    });
    writeMsg({ jsonrpc: '2.0', id, method, params });
  });
}

function finishPrompt(entry, stopReason, usage) {
  if (entry.done) return;
  entry.done = true;
  if (entry.timer) clearTimeout(entry.timer);
  activePrompts = activePrompts.filter((p) => p !== entry);
  writeMsg({
    jsonrpc: '2.0',
    id: entry.id,
    result: Object.assign({ stopReason }, usage ? { usage } : {}),
  });
}

function cancelAllActivePrompts() {
  const copy = activePrompts.slice();
  for (const p of copy) {
    p.cancelled = true;
    finishPrompt(p, 'cancelled', null);
  }
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });

rl.on('line', async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch {
    return;
  }
  log({ event: 'recv', msg });

  // Response to a Server -> Client bidirectional request
  if (msg.method === undefined && msg.id !== undefined) {
    const key = String(msg.id);
    const seen = (promptReplyCount.get(key) || 0) + 1;
    promptReplyCount.set(key, seen);
    log({ event: 'client_reply_count', id: msg.id, count: seen, msg });
    const cb = pendingServerCallbacks.get(key);
    if (cb) {
      pendingServerCallbacks.delete(key);
      cb(msg);
    }
    return;
  }

  const method = msg.method;
  const params = msg.params || {};

  if (method === 'initialize') {
    writeMsg({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        protocolVersion: 1,
        agentInfo: { name: 'Fake agy ACP', version: '1.5.30-fake' },
        agentCapabilities: {
          loadSession: true,
          sessionCapabilities: { load: {}, resume: {}, close: {} },
        },
      },
    });
    return;
  }

  if (method === 'session/new') {
    sessionId = 'agy-sess-' + Date.now() + '-' + Math.floor(Math.random() * 10000);
    writeMsg({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        sessionId,
        models: {
          currentModelId: currentModel,
          availableModels: [
            { modelId: 'gemini-4-neon', name: 'Gemini 4 Neon' },
            { modelId: 'gemini-4-hydrogen', name: 'Gemini 4 Hydrogen' },
          ],
        },
        modes: {
          currentModeId: currentMode,
          availableModes: [
            { id: 'default', name: 'Default', description: 'Ask before edits and commands.' },
            { id: 'accept-edits', name: 'Accept edits', description: 'Approve workspace file edits automatically.' },
            { id: 'auto', name: 'Auto', description: 'Approve edits and safe commands automatically.' },
            { id: 'plan', name: 'Plan', description: 'Plan carefully before executing a task.' },
          ],
        },
        configOptions: makeConfigOptions(),
      },
    });
    return;
  }

  if (method === 'session/load') {
    sessionId = params.sessionId;
    // Simulate ACP history replay chunks during session/load (must not duplicate in SQLite
    // and must not deadlock/drop events even when > 1024 frames are replayed).
    if (loadReplayCount === 1 && !loadInterleaveEvents) {
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: '[replayed history]' },
      });
    } else {
      for (let i = 0; i < loadReplayCount; i++) {
        if (i % 5 === 0) {
          sendUpdate({
            sessionUpdate: 'user_message_chunk',
            content: { type: 'text', text: `[replayed history user ${i}]` },
          });
        } else if (i % 5 === 1) {
          sendUpdate({
            sessionUpdate: 'agent_thought_chunk',
            content: { type: 'text', text: `[replayed history thought ${i}]` },
          });
        } else if (i % 5 === 2) {
          sendUpdate({
            sessionUpdate: 'tool_call',
            toolCallId: `replay-tool-${i}`,
            name: 'read_file',
            title: `Replayed read ${i}`,
            kind: 'read',
            status: 'in_progress',
          });
        } else if (i % 5 === 3) {
          sendUpdate({
            sessionUpdate: 'tool_call_update',
            toolCallId: `replay-tool-${i - 1}`,
            status: 'completed',
            rawOutput: `[replayed history tool output ${i}]`,
          });
        } else {
          sendUpdate({
            sessionUpdate: 'agent_message_chunk',
            content: { type: 'text', text: `[replayed history ${i}]` },
          });
        }

        if (loadInterleaveEvents) {
          if (i === 100) {
            sendUpdate({
              sessionUpdate: 'available_commands_update',
              availableCommands: [
                { name: 'plan', description: 'Enter plan mode', input: { hint: '[goal]' } },
                { name: 'compact', description: 'Compact session context' },
                { name: 'review', description: 'Review current diff and tests' },
                { name: 'swarm', description: 'Launch multi-agent swarm' },
                { name: 'teamwork', description: 'Start multi-agent teamwork' },
                { name: 'run-workflow', description: 'Run python workflow orchestration' },
                { name: 'boost', description: 'Deep multi-perspective boost mode' },
              ],
            });
          } else if (i === 600) {
            sendUpdate({
              sessionUpdate: 'plan',
              entries: [
                { content: 'Drain session/load replay', status: 'in_progress' },
                { content: 'Deliver interleaved controls', status: 'pending' },
              ],
            });
          } else if (i === 1100) {
            // Fire-and-forget bidirectional permission request (must NOT block session/load response)
            void sendServerRequest(
              'session/request_permission',
              {
                sessionId,
                toolCall: {
                  toolCallId: 'call-load-perm-701',
                  name: 'run_command',
                  title: 'Approve resumed command',
                  kind: 'execute',
                  args: { CommandLine: 'cargo test --lib' },
                },
                options: [
                  { optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' },
                  { optionId: 'reject-once', name: 'Reject', kind: 'reject_once' },
                ],
              },
              701
            );
          } else if (i === 1500) {
            sendUpdate({ sessionUpdate: 'session_info_update', title: '冷续超长回放核验' });
            sendUpdate({ sessionUpdate: 'usage_update', used: 9000, size: 1000000 });
          } else if (i === 1900) {
            void sendServerRequest(
              'elicitation/create',
              {
                sessionId,
                mode: 'form',
                message: 'Confirm resumed deployment target',
                requestedSchema: {
                  type: 'object',
                  title: 'Resumed Target',
                  properties: {
                    env: {
                      type: 'string',
                      title: 'Select environment',
                      oneOf: [
                        { const: 'staging', title: 'Staging' },
                        { const: 'prod', title: 'Production' },
                      ],
                    },
                  },
                  required: ['env'],
                },
              },
              702
            );
          } else if (i === 2300) {
            currentMode = 'plan';
            sendUpdate({ sessionUpdate: 'current_mode_update', currentModeId: 'plan' });
            sendUpdate({ sessionUpdate: 'config_option_update', configOptions: makeConfigOptions() });
          }
        }
      }
    }
    if (loadModeOverride) {
      currentMode = loadModeOverride;
    }
    writeMsg({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        modes: {
          currentModeId: currentMode,
          availableModes: [
            { id: 'default', name: 'Default', description: 'Ask before edits and commands.' },
            { id: 'accept-edits', name: 'Accept edits', description: 'Approve workspace file edits automatically.' },
            { id: 'auto', name: 'Auto', description: 'Approve edits and safe commands automatically.' },
            { id: 'plan', name: 'Plan', description: 'Plan carefully before executing a task.' },
          ],
        },
        configOptions: makeConfigOptions(),
      },
    });
    return;
  }

  if (method === 'session/set_mode') {
    const requested = String((params && params.modeId) || '').trim();
    const allowed = ['default', 'accept-edits', 'auto', 'plan'];
    if (!allowed.includes(requested)) {
      writeMsg({
        jsonrpc: '2.0',
        id: msg.id,
        error: { code: -32602, message: 'unsupported modeId: ' + requested },
      });
      return;
    }
    currentMode = requested;
    log({ event: 'session_set_mode', sessionId: params.sessionId, modeId: currentMode });
    sendUpdate({ sessionUpdate: 'current_mode_update', currentModeId: currentMode });
    writeMsg({ jsonrpc: '2.0', id: msg.id, result: {} });
    return;
  }

  if (method === 'session/set_config_option') {
    if (params.configId === 'model') currentModel = String(params.value);
    if (params.configId === 'thought_level') currentThought = String(params.value);
    const updated = makeConfigOptions();
    sendUpdate({ sessionUpdate: 'config_option_update', configOptions: updated });
    writeMsg({ jsonrpc: '2.0', id: msg.id, result: { configOptions: updated } });
    return;
  }

  if (method === 'session/cancel') {
    log({ event: 'session_cancel', sessionId: params.sessionId });
    cancelAllActivePrompts();
    return;
  }

  if (method === 'session/prompt') {
    const promptText = ((params.prompt && params.prompt[0] && params.prompt[0].text) || '').trim();
    const entry = { id: msg.id, cancelled: false, done: false, timer: null };

    // Concurrent steering prompt while a primary prompt is in flight
    if (activePrompts.length > 0 && promptText.startsWith('STEER:')) {
      activePrompts.push(entry);
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: ` [steered:${promptText.slice(6)}]` },
      });
      // Resolve both primary and steer prompts cleanly
      const copy = activePrompts.slice();
      for (const p of copy) {
        finishPrompt(p, 'end_turn', { inputTokens: 120, outputTokens: 45, totalTokens: 165 });
      }
      return;
    }

    activePrompts.push(entry);

    if (promptText === 'WAIT_FOR_STEER') {
      sendUpdate({
        sessionUpdate: 'agent_thought_chunk',
        content: { type: 'text', text: 'Working on slow task...' },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Initial partial output' },
      });
      // Stay open until STEER:... or session/cancel arrives
      return;
    }

    if (promptText === 'FULL_PROJECTION') {
      sendUpdate({ sessionUpdate: 'session_info_update', title: 'ACP 投影验证会话' });
      sendUpdate({ sessionUpdate: 'current_mode_update', currentModeId: 'plan' });
      sendUpdate({ sessionUpdate: 'config_option_update', configOptions: makeConfigOptions() });
      sendUpdate({
        sessionUpdate: 'agent_thought_chunk',
        content: { type: 'text', text: 'Step 1: inspect files. ' },
      });
      sendUpdate({
        sessionUpdate: 'agent_thought_chunk',
        content: { type: 'text', text: 'Step 2: apply edit.' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-1',
        name: 'edit_file',
        title: 'Edit src/main.rs',
        kind: 'edit',
        status: 'in_progress',
        rawInput: { target_file: 'src/main.rs' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-1',
        status: 'completed',
        content: [
          {
            type: 'diff',
            path: 'src/main.rs',
            oldText: 'fn main() {\n    println!("old");\n}',
            newText: 'fn main() {\n    println!("new");\n}',
          },
        ],
      });
      sendUpdate({
        sessionUpdate: 'usage_update',
        used: 12800,
        size: 1000000,
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Hello ' },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: `from agy (${currentModel}/${currentThought})!` },
      });
      finishPrompt(entry, 'end_turn', { inputTokens: 100, outputTokens: 20, totalTokens: 120 });
      return;
    }

    if (promptText === 'PERMISSION_AND_ELICIT_AND_UNKNOWN') {
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-perm-1',
        name: 'run_command',
        title: 'Run cargo check',
        kind: 'execute',
        status: 'pending',
        args: { CommandLine: 'cargo check', Cwd: 'D:\\demo' },
      });
      // 1. Unknown bidirectional request (must immediately get JSON-RPC -32601)
      const unknownResp = await sendServerRequest('custom/unsupported_probe', { sessionId }, 901);
      log({ event: 'unknown_resp', unknownResp });

      // 2. Permission request (reuse fixed peer id 101 to verify restart uniqueness!)
      const permResp = await sendServerRequest(
        'session/request_permission',
        {
          sessionId,
          toolCall: {
            toolCallId: 'call-perm-1',
            name: 'run_command',
            title: 'Run cargo check',
            kind: 'execute',
            args: { CommandLine: 'cargo check', Cwd: 'D:\\demo' },
          },
          options: [
            { optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' },
            { optionId: 'allow-session', name: 'Allow session', kind: 'allow_session' },
            { optionId: 'reject-once', name: 'Reject', kind: 'reject_once' },
          ],
        },
        101
      );
      if (entry.cancelled) return;

      // 3. Elicitation single-select + multi-select + free-text
      const elicitSingle = await sendServerRequest(
        'elicitation/create',
        {
          sessionId,
          toolCallId: 'call-perm-1',
          mode: 'form',
          message: 'Choose target profile',
          requestedSchema: {
            type: 'object',
            title: 'Build Profile',
            properties: {
              profile: {
                type: 'string',
                title: 'Select build profile',
                oneOf: [
                  { const: 'debug', title: 'Debug', description: 'Fast compile' },
                  { const: 'release', title: 'Release', description: 'Optimized binary' },
                ],
              },
              profile_other: { type: 'string' },
            },
            required: ['profile'],
          },
        },
        102
      );
      if (entry.cancelled) return;

      const elicitMulti = await sendServerRequest(
        'elicitation/create',
        {
          sessionId,
          mode: 'form',
          message: 'Select features to enable',
          requestedSchema: {
            type: 'object',
            title: 'Feature Flags',
            properties: {
              features: {
                type: 'array',
                title: 'Pick one or more features',
                items: {
                  oneOf: [
                    { const: 'telemetry', title: 'Telemetry' },
                    { const: 'cache', title: 'Cache' },
                  ],
                },
              },
            },
          },
        },
        103
      );
      if (entry.cancelled) return;

      const elicitText = await sendServerRequest(
        'elicitation/create',
        {
          sessionId,
          mode: 'form',
          message: 'Enter release tag',
          requestedSchema: {
            type: 'object',
            title: 'Release Tag',
            properties: {
              tag: { type: 'string', title: 'Version tag' },
            },
            required: ['tag'],
          },
        },
        104
      );
      if (entry.cancelled) return;

      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-perm-1',
        status: 'completed',
        rawOutput: 'check ok',
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: {
          type: 'text',
          text:
            'RESOLVED:' +
            JSON.stringify({
              unknownCode: unknownResp && unknownResp.error && unknownResp.error.code,
              perm: permResp && permResp.result,
              single: elicitSingle && elicitSingle.result,
              multi: elicitMulti && elicitMulti.result,
              text: elicitText && elicitText.result,
            }),
        },
      });
      finishPrompt(entry, 'end_turn', null);
      return;
    }

    if (promptText === 'REUSED_PEER_ID_PERM') {
      // Intentionally reuse peer request id 101 across turns / cold restarts!
      const permResp = await sendServerRequest(
        'session/request_permission',
        {
          sessionId,
          toolCall: {
            toolCallId: 'call-1',
            name: 'run_command',
            title: 'Reused Peer ID Command',
            kind: 'execute',
            args: { CommandLine: 'echo reused' },
          },
          options: [
            { optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' },
            { optionId: 'reject-once', name: 'Reject', kind: 'reject_once' },
          ],
        },
        101
      );
      if (entry.cancelled) return;
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: {
          type: 'text',
          text: 'REUSED_DONE:' + JSON.stringify(permResp && permResp.result),
        },
      });
      finishPrompt(entry, 'end_turn', null);
      return;
    }

    if (promptText === 'HOLD_PENDING_FOR_CANCEL') {
      await sendServerRequest(
        'session/request_permission',
        {
          sessionId,
          toolCall: {
            toolCallId: 'call-cancel-1',
            name: 'run_command',
            title: 'Dangerous command',
            kind: 'execute',
            args: { CommandLine: 'rm -rf temp' },
          },
          options: [
            { optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' },
            { optionId: 'reject-once', name: 'Reject', kind: 'reject_once' },
          ],
        },
        201
      );
      return;
    }

    if (promptText === 'CRASH_WHILE_PENDING') {
      // Emit permission request then crash immediately after a short delay
      writeMsg({
        jsonrpc: '2.0',
        id: 301,
        method: 'session/request_permission',
        params: {
          sessionId,
          toolCall: {
            toolCallId: 'call-crash-1',
            name: 'run_command',
            title: 'Crashing tool',
            kind: 'execute',
            args: { CommandLine: 'crash-me' },
          },
          options: [{ optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' }],
        },
      });
      setTimeout(() => {
        process.stderr.write('simulated fatal agy crash\n');
        process.exit(42);
      }, 150);
      return;
    }

    if (promptText === 'STREAM_HOLD_FOR_STOP') {
      sendUpdate({
        sessionUpdate: 'agent_thought_chunk',
        content: { type: 'text', text: 'Inspecting reclaim state before stop.' },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Partial agy streamed reply before StopTurn' },
      });
      // Stay open until session/cancel arrives
      return;
    }

    if (promptText === 'SPAWN_BG_AND_DAEMON_AND_CRON') {
      // 1. Finite run_command background task (MUST be tracked)
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-bg-cmd',
        name: 'run_command',
        title: 'Run long cargo test',
        kind: 'execute',
        status: 'in_progress',
        args: { CommandLine: 'cargo test --long', IsDaemon: false },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-bg-cmd',
        status: 'completed',
        rawOutput: `Tool is running as a background task with task id: ${sessionId}/task-1`,
      });
      // 2. Persistent daemon run_command (MUST be excluded)
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-daemon-cmd',
        name: 'run_command',
        title: 'Start dev server daemon',
        kind: 'execute',
        status: 'in_progress',
        args: { CommandLine: 'npm run dev', IsDaemon: true },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-daemon-cmd',
        status: 'completed',
        rawOutput: `Tool is running as a background task with task id: ${sessionId}/task-2`,
      });
      // 3. One-shot schedule timer (MUST be tracked)
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-oneshot-sched',
        name: 'schedule',
        title: 'One-shot 30s check',
        kind: 'other',
        status: 'in_progress',
        args: { DurationSeconds: 30, Prompt: 'Check test status' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-oneshot-sched',
        status: 'completed',
        rawOutput: `Tool is running as a background task with task id: ${sessionId}/task-3`,
      });
      // 4. Recurring cron schedule (MUST be excluded)
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-cron-sched',
        name: 'schedule',
        title: 'Periodic cron watcher',
        kind: 'other',
        status: 'in_progress',
        args: { CronExpression: '*/5 * * * *', Prompt: 'Periodic poll' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-cron-sched',
        status: 'completed',
        rawOutput: `Tool is running as a background task with task id: ${sessionId}/task-4`,
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Foreground turn ended while background tasks continue.' },
      });
      finishPrompt(entry, 'end_turn', { inputTokens: 30, outputTokens: 20, totalTokens: 50 });
      return;
    }

    if (promptText.startsWith('KILL_BG_TASK:')) {
      const targetTaskId = promptText.slice('KILL_BG_TASK:'.length).trim();
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-kill-task',
        name: 'manage_task',
        title: 'Kill background task',
        kind: 'other',
        status: 'in_progress',
        args: { Action: 'kill', TaskId: targetTaskId },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-kill-task',
        status: 'completed',
        rawOutput: `Killed task ${targetTaskId}`,
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: `Cancelled ${targetTaskId}` },
      });
      finishPrompt(entry, 'end_turn', null);
      return;
    }

    if (promptText.startsWith('SPAWN_SUBAGENT:')) {
      const subId = promptText.slice('SPAWN_SUBAGENT:'.length).trim();
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-subagent-' + subId,
        name: 'invoke_subagent',
        title: 'Spawn research subagent',
        kind: 'other',
        status: 'in_progress',
        args: { TypeName: 'research', Role: 'Background Auditor', Prompt: 'Audit modules' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-subagent-' + subId,
        status: 'completed',
        rawOutput: { conversationId: subId, status: 'started' },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: `Spawned subagent ${subId}` },
      });
      finishPrompt(entry, 'end_turn', null);
      return;
    }

    if (promptText === 'PLAN_UPDATES') {
      sendUpdate({
        sessionUpdate: 'plan',
        entries: [
          { content: '核实协议字段', status: 'completed', priority: 'high' },
          { content: '实现核心解析', status: 'in_progress', priority: 'medium' },
          { content: '核对冷续逻辑', status: 'pending', priority: 'low' },
        ],
      });
      sendUpdate({
        sessionUpdate: 'plan',
        entries: [
          { content: '核实协议字段', status: 'completed', priority: 'high' },
          { content: '实现核心解析', status: 'completed', priority: 'medium' },
          { content: '核对冷续逻辑', status: 'in_progress', priority: 'high' },
        ],
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'PLAN_UPDATES_DONE' },
      });
      finishPrompt(entry, 'end_turn', { inputTokens: 20, outputTokens: 10, totalTokens: 30 });
      return;
    }

    if (promptText === 'UPDATE_STEPS_PLAN') {
      // Mirrors live `agy.EXE v1.5.30` wire capture: update_steps emitted via tool_call/tool_call_update.
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-plan-1',
        name: 'update_steps',
        kind: 'other',
        title: 'Run update_steps',
        status: 'in_progress',
        args: {
          steps: [
            { title: '步骤一：检查协议', status: 'in_progress' },
            { title: '步骤二：解析字段', status: 'pending' },
            { title: '步骤三：输出结论', status: 'pending' },
          ],
        },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-plan-1',
        name: 'update_steps',
        kind: 'other',
        title: 'Run update_steps',
        status: 'completed',
        args: {
          steps: [
            { title: '步骤一：检查协议', status: 'in_progress' },
            { title: '步骤二：解析字段', status: 'pending' },
            { title: '步骤三：输出结论', status: 'pending' },
          ],
        },
      });
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-plan-2',
        name: 'update_steps',
        kind: 'other',
        title: 'Run update_steps',
        status: 'completed',
        args: {
          steps: [
            { title: '步骤一：检查协议', status: 'done' },
            { title: '步骤二：解析字段', status: 'in_progress' },
            { title: '步骤三：输出结论', status: 'pending' },
          ],
        },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'UPDATE_STEPS_PLAN_DONE' },
      });
      finishPrompt(entry, 'end_turn', { inputTokens: 22, outputTokens: 12, totalTokens: 34 });
      return;
    }

    // Default echo reply
    sendUpdate({
      sessionUpdate: 'agent_message_chunk',
      content: { type: 'text', text: `AGY_ECHO(${sessionId}): ${promptText}` },
    });
    finishPrompt(entry, 'end_turn', { inputTokens: 10, outputTokens: 12, totalTokens: 22 });
  }
});

rl.on('close', () => {
  const finishExit = () => {
    if (grandchild) {
      try { grandchild.kill(); } catch {}
    }
    process.exit(0);
  };
  if (exitDelayMs > 0) {
    setTimeout(finishExit, exitDelayMs);
  } else {
    finishExit();
  }
});
"#;

    /// Writes the Fake agy ACP Node.js script under `state_dir` and returns `(AgyLaunchConfig, wire_log_path)`.
    pub fn create_fake_agy_launch_config(
        state_dir: &Path,
        cwd: &Path,
        spawn_grandchild: bool,
    ) -> (AgyLaunchConfig, PathBuf) {
        std::fs::create_dir_all(state_dir).expect("create fake agy state dir");
        let script_path = state_dir.join("fake-agy-acp.cjs");
        std::fs::write(&script_path, FAKE_AGY_ACP_NODE_SCRIPT).expect("write fake agy script");
        let log_path = state_dir.join("agy-wire.log");
        let cfg = AgyLaunchConfig {
            program: PathBuf::from("node"),
            args: vec![script_path.to_string_lossy().into_owned()],
            cwd: Some(cwd.to_path_buf()),
            env: vec![
                (
                    "FAKE_AGY_STATE_DIR".to_string(),
                    state_dir.to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_AGY_SPAWN_GRANDCHILD".to_string(),
                    if spawn_grandchild { "1" } else { "0" }.to_string(),
                ),
            ],
        };
        (cfg, log_path)
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixture::create_fake_agy_launch_config;
    use super::*;
    use crate::process::{ProcessTreeSampler, discover_agy_binary_detailed};

    #[test]
    fn agy_acp_client_covers_all_methods_updates_steer_cancel_and_zero_job_survivors() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-agy-client-e2e-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let ws = dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let (cfg, _log_path) = create_fake_agy_launch_config(&dir, &ws, true);

        let mut client = AgyClient::spawn(&cfg).expect("spawn fake agy acp");
        let job = client.job().expect("Job Object handle");
        let root_pid = client.root_pid().expect("root pid");

        let init = client.initialize().expect("initialize");
        assert_eq!(init.protocol_version, 1);
        assert!(init.supports_load_session);

        let opened = client
            .session_new(&ws.to_string_lossy(), &[])
            .expect("session/new");
        let sid = opened.session_id.clone();
        assert!(!sid.is_empty());

        // set_mode & set_config_option
        client.session_set_mode(&sid, "auto").expect("set_mode");
        let updated_cfg = client
            .session_set_config_option(&sid, "model", "gemini-4-hydrogen")
            .expect("set_config_option model");
        assert_eq!(
            updated_cfg
                .iter()
                .find(|c| c.id == "model")
                .map(|c| c.current_value.as_str()),
            Some("gemini-4-hydrogen")
        );
        let _ = client
            .session_set_config_option(&sid, "thought_level", "xhigh")
            .expect("set_config_option thought_level");

        // Concurrent steer while prompt is active
        let p1 = client
            .session_prompt_async(&sid, "WAIT_FOR_STEER")
            .expect("prompt 1");
        let mut saw_partial = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_partial {
            if let Ok(AgyEvent::SessionUpdate {
                update: AgySessionUpdate::AgentText { text, .. },
                ..
            }) = client.event_receiver().recv_timeout(Duration::from_millis(200))
                && text.contains("Initial partial")
            {
                saw_partial = true;
            }
        }
        assert!(saw_partial, "must receive streaming chunk before steering");

        let p2 = client
            .session_prompt_async(&sid, "STEER:focus-now")
            .expect("concurrent steer prompt");
        let mut completed_ids = Vec::new();
        let mut saw_steered_text = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && completed_ids.len() < 2 {
            match client.event_receiver().recv_timeout(Duration::from_millis(200)) {
                Ok(AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::AgentText { text, .. },
                    ..
                }) if text.contains("[steered:focus-now]") => {
                    saw_steered_text = true;
                }
                Ok(AgyEvent::PromptCompleted { request_id, .. }) => {
                    completed_ids.push(request_id);
                }
                _ => {}
            }
        }
        assert!(saw_steered_text, "steer update must stream back");
        assert!(completed_ids.contains(&p1) && completed_ids.contains(&p2));

        // session/cancel notification aborts an in-flight prompt cleanly
        let p3 = client
            .session_prompt_async(&sid, "WAIT_FOR_STEER")
            .expect("prompt 3");
        client.session_cancel(&sid).expect("session/cancel");
        let mut saw_cancelled = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_cancelled {
            if let Ok(AgyEvent::PromptCompleted {
                request_id,
                stop_reason,
                ..
            }) = client.event_receiver().recv_timeout(Duration::from_millis(200))
                && request_id == p3
            {
                assert_eq!(stop_reason, "cancelled");
                saw_cancelled = true;
            }
        }
        assert!(saw_cancelled, "session/cancel must settle prompt as cancelled");

        // Verify Job Object tracks root + grandchild and drains to 0 on shutdown
        let alive_before = job.alive_pids().expect("alive pids before shutdown");
        assert!(alive_before.contains(&root_pid));
        client.shutdown(Duration::from_secs(5)).expect("shutdown");
        assert!(
            job.alive_pids().unwrap().is_empty(),
            "Job Object must have zero surviving child processes after shutdown"
        );

        // Cold resume via `session/load` on a brand-new process
        let mut client2 = AgyClient::spawn(&cfg).expect("spawn second fake agy acp");
        client2.initialize().expect("init 2");
        let loaded = client2
            .session_load(&sid, &ws.to_string_lossy(), &[])
            .expect("session/load");
        assert_eq!(loaded.session_id, sid);
        client2.shutdown(Duration::from_secs(5)).expect("shutdown 2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v3_08_session_load_concurrently_drains_2500_replay_and_over_1024_control_frames_preserving_events()
    {
        use std::io::{BufRead as _, BufReader, Write as _};

        let (c2s_read, c2s_write) = std::io::pipe().expect("create c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("create s2c pipe");

        let received_replies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let received_replies_srv = Arc::clone(&received_replies);

        let server_thread = thread::spawn(move || {
            let mut reader = BufReader::new(c2s_read);
            let mut writer = s2c_write;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                if v.get("method").is_none() && v.get("id").is_some() {
                    received_replies_srv.lock().unwrap().push(v);
                    line.clear();
                    continue;
                }
                let id = v.get("id").cloned().unwrap_or(Value::Null);
                let method = v.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "session/load" {
                    let sid = v
                        .get("params")
                        .and_then(|p| p.get("sessionId"))
                        .and_then(Value::as_str)
                        .unwrap_or("sess-v308")
                        .to_string();

                    let send_update = |w: &mut std::io::PipeWriter, update: Value| {
                        let msg = json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": { "sessionId": sid, "update": update },
                        });
                        writeln!(w, "{msg}").unwrap();
                    };

                    // Blast 2,500 historical replay frames (> DEFAULT_EVENT_QUEUE_CAPACITY = 1024)
                    // interleaved with control/catalog/plan/permission/elicitation events AND
                    // 1,200 retained `usage_update` control frames (> 1024) to verify concurrent drain!
                    for i in 0..2500usize {
                        match i % 5 {
                            0 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "user_message_chunk",
                                    "content": { "type": "text", "text": format!("replay-user-{i}") }
                                }),
                            ),
                            1 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "agent_thought_chunk",
                                    "content": { "type": "text", "text": format!("replay-thought-{i}") }
                                }),
                            ),
                            2 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": format!("replay-tc-{i}"),
                                    "name": "read_file",
                                    "status": "in_progress"
                                }),
                            ),
                            3 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "tool_call_update",
                                    "toolCallId": format!("replay-tc-{}", i - 1),
                                    "status": "completed",
                                    "rawOutput": format!("replay-out-{i}")
                                }),
                            ),
                            _ => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": format!("replay-agent-{i}") }
                                }),
                            ),
                        }

                        if i < 1200 {
                            send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "usage_update",
                                    "used": (i + 1) as u64,
                                    "size": 1_000_000u64
                                }),
                            );
                        }

                        match i {
                            50 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "available_commands_update",
                                    "availableCommands": [{ "name": "plan" }, { "name": "compact" }]
                                }),
                            ),
                            700 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "plan",
                                    "entries": [{ "content": "Verify concurrent drain", "status": "in_progress" }]
                                }),
                            ),
                            1300 => {
                                writeln!(
                                    writer,
                                    "{}",
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": 501,
                                        "method": "session/request_permission",
                                        "params": {
                                            "sessionId": sid,
                                            "toolCall": {
                                                "toolCallId": "call-501",
                                                "name": "run_command",
                                                "kind": "execute",
                                                "args": { "CommandLine": "cargo test" }
                                            },
                                            "options": [
                                                { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }
                                            ]
                                        }
                                    })
                                )
                                .unwrap();
                            }
                            1800 => {
                                writeln!(
                                    writer,
                                    "{}",
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": 502,
                                        "method": "elicitation/create",
                                        "params": {
                                            "sessionId": sid,
                                            "mode": "form",
                                            "message": "Pick branch",
                                            "requestedSchema": {
                                                "type": "object",
                                                "title": "Branch",
                                                "properties": {
                                                    "branch": { "type": "string", "title": "Branch name" }
                                                }
                                            }
                                        }
                                    })
                                )
                                .unwrap();
                            }
                            2100 => {
                                send_update(
                                    &mut writer,
                                    json!({
                                        "sessionUpdate": "current_mode_update",
                                        "currentModeId": "plan"
                                    }),
                                );
                                send_update(
                                    &mut writer,
                                    json!({
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": [{
                                            "id": "model",
                                            "name": "Model",
                                            "category": "model",
                                            "type": "select",
                                            "currentValue": "gemini-4-hydrogen",
                                            "options": [{ "value": "gemini-4-hydrogen", "name": "Gemini 4 Hydrogen" }]
                                        }]
                                    }),
                                );
                                send_update(
                                    &mut writer,
                                    json!({
                                        "sessionUpdate": "session_info_update",
                                        "title": "Preserved Title"
                                    }),
                                );
                            }
                            _ => {}
                        }
                    }

                    // Send final `session/load` JSON-RPC response
                    writeln!(
                        writer,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "modes": { "currentModeId": "default", "availableModes": [] },
                                "configOptions": []
                            }
                        })
                    )
                    .unwrap();

                    // Immediately send a post-load live frame right after response (must NOT be dropped!)
                    send_update(
                        &mut writer,
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "LIVE_AFTER_LOAD" }
                        }),
                    );
                    writer.flush().unwrap();
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        let started = Instant::now();
        let loaded = client
            .session_load("sess-v308", "D:\\ws", &[])
            .expect("session/load with 2500 replay + 1200 control frames must not timeout or deadlock");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "concurrent session/load drain should finish quickly, took {:?}",
            started.elapsed()
        );
        assert_eq!(loaded.session_id, "sess-v308");

        // Collect all events: retained during session/load + any immediately following on event_rx
        let mut all_events = loaded.retained_events;
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < drain_deadline {
            let has_live = all_events.iter().any(|ev| {
                matches!(
                    ev,
                    AgyEvent::SessionUpdate {
                        update: AgySessionUpdate::AgentText { text, .. },
                        ..
                    } if text == "LIVE_AFTER_LOAD"
                )
            });
            if has_live {
                break;
            }
            if let Ok(ev) = client.event_receiver().recv_timeout(Duration::from_millis(50)) {
                all_events.push(ev);
            }
        }

        // 1. ZERO historical replay frames may leak through!
        let leaked_replay = all_events.iter().any(|ev| match ev {
            AgyEvent::SessionUpdate { update, .. } => match update {
                AgySessionUpdate::UserText { text, .. }
                | AgySessionUpdate::AgentThought { text, .. } => text.starts_with("replay-"),
                AgySessionUpdate::AgentText { text, .. } => text.starts_with("replay-"),
                AgySessionUpdate::ToolCall(tc) | AgySessionUpdate::ToolUpdate(tc) => {
                    tc.tool_call_id.starts_with("replay-tc-")
                }
                _ => false,
            },
            _ => false,
        });
        assert!(!leaked_replay, "zero historical replay frames may leak after session/load");

        // 2. ALL 1,200 retained usage_update control frames (> 1024 channel capacity!) preserved!
        let usage_count = all_events
            .iter()
            .filter(|ev| {
                matches!(
                    ev,
                    AgyEvent::SessionUpdate {
                        update: AgySessionUpdate::UsageContext { .. },
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            usage_count, 1200,
            "all 1200 retained usage_update control frames (> 1024 capacity) must be preserved"
        );

        // 3. AvailableCommands, Plan, ModeUpdate, ConfigUpdate, SessionInfo, PermissionRequested, ElicitationRequested ALL preserved!
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::AvailableCommands { commands },
                ..
            } if commands.iter().any(|c| c.name == "plan")
                && commands.iter().any(|c| c.name == "compact")
        )));
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::Plan { entries },
                ..
            } if !entries.is_empty()
        )));
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::ModeUpdate { current_mode_id },
                ..
            } if current_mode_id == "plan"
        )));
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::ConfigUpdate { config_options },
                ..
            } if config_options.iter().any(|c| c.current_value == "gemini-4-hydrogen")
        )));
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::SessionInfo { title: Some(t) },
                ..
            } if t == "Preserved Title"
        )));

        let perm_req = all_events
            .iter()
            .find_map(|ev| match ev {
                AgyEvent::PermissionRequested(req) => Some(req.clone()),
                _ => None,
            })
            .expect("PermissionRequested during session/load must be preserved");
        let elicit_req = all_events
            .iter()
            .find_map(|ev| match ev {
                AgyEvent::ElicitationRequested(req) => Some(req.clone()),
                _ => None,
            })
            .expect("ElicitationRequested during session/load must be preserved");

        // 4. Post-load live frame MUST NOT be swallowed!
        assert!(
            all_events.iter().any(|ev| matches!(
                ev,
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::AgentText { text, .. },
                    ..
                } if text == "LIVE_AFTER_LOAD"
            )),
            "live event emitted right after session/load response must be preserved"
        );

        // 5. Preserved bidirectional requests remain live and answerable on wire!
        assert!(
            client
                .reply_server_request(
                    &perm_req.request_key,
                    perm_req.build_response(&InteractionResolution::Approved { note: None }),
                )
                .expect("reply permission")
        );
        assert!(
            client
                .reply_server_request(
                    &elicit_req.request_key,
                    elicit_req.build_response(&InteractionResolution::Submitted {
                        selected_options: Vec::new(),
                        free_text: Some("wo/046".into()),
                    }),
                )
                .expect("reply elicitation")
        );

        let reply_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < reply_deadline {
            if received_replies.lock().unwrap().len() >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let replies = received_replies.lock().unwrap().clone();
        assert_eq!(replies.len(), 2, "both preserved server requests must receive wire replies");

        client.shutdown(Duration::from_secs(2)).expect("shutdown");
        let _ = server_thread.join();
    }

    #[test]
    fn v3_12_parse_plan_frame_and_update_steps_tool_fallback() {
        // 1. Standard ACP `sessionUpdate: "plan"` must parse into `AgySessionUpdate::Plan` (never `Other`)
        //    and MUST NOT be classified as a historical replay frame.
        let standard_raw = json!({
            "sessionUpdate": "plan",
            "entries": [
                { "content": "抓包核实", "status": "completed", "priority": "high" },
                { "content": "实现计划进度条", "status": "in_progress", "priority": "medium" },
                { "content": "回归全仓单测", "status": "pending", "priority": "low" }
            ]
        });
        let parsed = parse_session_update(&standard_raw).expect("parse standard plan");
        assert!(!parsed.is_historical_replay_frame());
        match parsed {
            AgySessionUpdate::Plan { entries } => {
                assert_eq!(entries.len(), 3);
                assert_eq!(entries[0].content, "抓包核实");
                assert_eq!(entries[0].status, AgyPlanStepStatus::Completed);
                assert_eq!(entries[0].priority.as_deref(), Some("high"));
                assert_eq!(entries[1].status, AgyPlanStepStatus::InProgress);
                assert_eq!(entries[2].status, AgyPlanStepStatus::Pending);
            }
            other => panic!("expected AgySessionUpdate::Plan, got {other:?}"),
        }

        // 2. Real `agy.EXE v1.5.30` wire capture: `update_steps` arrives as `tool_call` with `args.steps`
        //    using `done` / `in_progress` / `pending` / `skipped` / `failed`.
        let tool_raw = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_1825613581821790261",
            "name": "update_steps",
            "kind": "other",
            "title": "Run update_steps",
            "status": "completed",
            "args": {
                "steps": [
                    { "status": "done", "title": "步骤一：检查协议" },
                    { "status": "in_progress", "title": "步骤二：解析字段" },
                    { "status": "pending", "title": "步骤三：输出结论" },
                    { "status": "skipped", "title": "可选步骤" },
                    { "status": "failed", "title": "失败步骤" }
                ]
            }
        });
        let tool_update = match parse_session_update(&tool_raw).expect("parse update_steps tool") {
            AgySessionUpdate::ToolCall(tc) => tc,
            other => panic!("expected ToolCall, got {other:?}"),
        };
        assert!(is_agy_plan_tool_call(&tool_update));
        let entries =
            extract_agy_plan_from_tool_call(&tool_update).expect("extract update_steps plan");
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].content, "步骤一：检查协议");
        assert_eq!(entries[0].status, AgyPlanStepStatus::Completed);
        assert_eq!(entries[1].status, AgyPlanStepStatus::InProgress);
        assert_eq!(entries[2].status, AgyPlanStepStatus::Pending);
        assert_eq!(entries[3].status, AgyPlanStepStatus::Skipped);
        assert_eq!(entries[4].status, AgyPlanStepStatus::Failed);

        // Non-plan tool calls must never be hijacked.
        let normal_tool = AgyToolCallUpdate {
            tool_call_id: "call-cmd".into(),
            name: Some("run_command".into()),
            title: Some("Run cargo test".into()),
            kind: Some("execute".into()),
            status: Some("completed".into()),
            args: Some(json!({ "CommandLine": "cargo test" })),
            raw_output: None,
            content: Vec::new(),
            locations: Vec::new(),
        };
        assert!(!is_agy_plan_tool_call(&normal_tool));
        assert!(extract_agy_plan_from_tool_call(&normal_tool).is_none());
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn live_agy_acp_handshake_and_clean_job_exit() {
        let discovered = discover_agy_binary_detailed(None)
            .expect("local agy.EXE must be discovered on this Windows host");
        println!(
            "[LIVE-AGY-PROBE] discovered agy binary: {} (source={})",
            discovered.path.display(),
            discovered.source.as_str()
        );

        let cfg = AgyLaunchConfig::for_binary(discovered.path);
        let mut client = AgyClient::spawn(&cfg).expect("spawn real agy.EXE acp --stdio");
        let root_pid = client.root_pid().expect("root pid");
        let job = client.job().expect("Job Object handle");

        let init = client.initialize().expect("real agy ACP initialize");
        println!(
            "[LIVE-AGY-PROBE] initialize OK: protocolVersion={} agent={:?} version={:?} loadSession={} resumeSession={}",
            init.protocol_version,
            init.agent_name,
            init.agent_version,
            init.supports_load_session,
            init.supports_resume_session
        );
        assert_eq!(init.protocol_version, 1);

        let alive_before = job.alive_pids().expect("query active Job PIDs");
        let mut sampler = ProcessTreeSampler::new();
        let telemetry_active = sampler
            .sample(Some(root_pid), &alive_before)
            .expect("sample active agy process tree memory");
        println!(
            "[LIVE-AGY-PROBE] active Job PIDs={:?} | app_pws={:.2} MiB | agy_pws={:.2} MiB | other_children_pws={:.2} MiB | total={:.2} MiB | peak={:.2} MiB | skipped={}",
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
            .expect("graceful/Job shutdown of real agy.EXE");
        let alive_after = job.alive_pids().expect("query post-shutdown Job PIDs");
        let telemetry_after = sampler
            .sample(None, &alive_after)
            .expect("sample post-shutdown process tree memory");
        println!(
            "[LIVE-AGY-PROBE] post-shutdown Job PIDs={:?} (count={}) | app_pws={:.2} MiB | peak_retained={:.2} MiB",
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
    fn v3_10_parse_available_commands_update_and_non_replay_flag() {
        let frame = serde_json::json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                { "name": "/plan", "description": "Enter plan mode", "input": { "hint": "[goal]" } },
                { "name": "compact", "description": "Compact context" },
                { "name": "PLAN", "description": "Duplicate case-insensitive" },
                { "name": "swarm", "description": "Multi-agent swarm" },
                { "name": "   ", "description": "Empty ignored" }
            ]
        });
        let update = parse_session_update(&frame).expect("must parse available_commands_update");
        assert!(
            !update.is_historical_replay_frame(),
            "AvailableCommands must NEVER be treated as a historical replay frame during session/load"
        );
        match update {
            AgySessionUpdate::AvailableCommands { commands } => {
                assert_eq!(commands.len(), 3);
                assert_eq!(commands[0].name, "plan");
                assert_eq!(commands[0].description, "Enter plan mode");
                assert_eq!(commands[0].input_hint.as_deref(), Some("[goal]"));
                assert_eq!(commands[1].name, "compact");
                assert_eq!(commands[2].name, "swarm");
                assert!(commands[2].is_folded_by_default());
                assert!(!commands[0].is_folded_by_default());
            }
            other => panic!("expected AgySessionUpdate::AvailableCommands, got {other:?}"),
        }
    }

    #[test]
    fn v3_19_agy_message_id_extraction_capabilities_and_session_fork_protocol() {
        use std::io::{BufRead, BufReader, Write};

        // 1. Parse `messageId` from `agent_message_chunk` / `user_message_chunk`.
        let chunk = serde_json::json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": "acp-msg-101",
            "content": { "type": "text", "text": "hello fork" }
        });
        match parse_session_update(&chunk).expect("parsed agent_message_chunk") {
            AgySessionUpdate::AgentText { text, message_id } => {
                assert_eq!(text, "hello fork");
                assert_eq!(message_id.as_deref(), Some("acp-msg-101"));
            }
            other => panic!("unexpected update: {other:?}"),
        }

        // 2. Full ACP initialize + session/fork with messageId + unsupported method error.
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let seen_fork_params = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen_srv = Arc::clone(&seen_fork_params);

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
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "agy-mock", "version": "1.6.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "fork": {} }
                                }
                            }
                        }),
                    ),
                    "session/fork" => {
                        seen_srv.lock().unwrap().push(msg["params"].clone());
                        if msg["params"]["sessionId"] == "agy-unsupported" {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": { "code": -32601, "message": "Method not found: session/fork" }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": "agy-forked-88",
                                        "models": { "currentModelId": "gemini-4-neon", "availableModels": [] }
                                    }
                                }),
                            );
                        }
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        let init = client.initialize().expect("initialize");
        assert_eq!(init.supports_fork_session, Some(true));

        let forked = client
            .session_fork("agy-src-1", "D:\\repo", Some("acp-msg-101"), &[], None)
            .expect("session/fork succeeds");
        assert_eq!(forked.session_id, "agy-forked-88");

        let err = client
            .session_fork("agy-unsupported", "D:\\repo", None, &[], None)
            .expect_err("method not found");
        assert!(is_agy_fork_unsupported_error(&err));

        let captured = seen_fork_params.lock().unwrap().clone();
        assert_eq!(captured[0]["sessionId"], "agy-src-1");
        assert_eq!(captured[0]["messageId"], "acp-msg-101");

        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();
    }

    #[test]
    fn wo061_agy_launch_config_omits_skip_permissions_by_default_and_adds_on_opt_in() {
        let cfg = AgyLaunchConfig::for_binary(PathBuf::from("agy.EXE"));
        assert_eq!(cfg.args, vec!["acp".to_string(), "--stdio".to_string()]);
        assert!(!cfg.has_skip_permissions());
        assert!(
            cfg.env
                .iter()
                .any(|(k, v)| k == AGY_CLI_DISABLE_AUTO_UPDATE_ENV && v == "true"),
            "default launch config must inject AGY_CLI_DISABLE_AUTO_UPDATE=true, got {:?}",
            cfg.env
        );
        let default_cmd = build_spawn_command(&cfg);
        let default_args: Vec<String> = default_cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(
            !default_args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions"),
            "default spawn command must NOT include --dangerously-skip-permissions, got {default_args:?}"
        );

        let opted_in = cfg.clone().with_skip_permissions(true);
        assert_eq!(
            opted_in.args,
            vec![
                "acp".to_string(),
                "--stdio".to_string(),
                "--dangerously-skip-permissions".to_string(),
            ]
        );
        assert!(opted_in.has_skip_permissions());
        let opted_cmd = build_spawn_command(&opted_in);
        let opted_args: Vec<String> = opted_cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(
            opted_args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions"),
            "opted-in spawn command must include --dangerously-skip-permissions, got {opted_args:?}"
        );

        let dedup = opted_in.clone().with_skip_permissions(true);
        assert_eq!(
            dedup
                .args
                .iter()
                .filter(|a| a.as_str() == "--dangerously-skip-permissions")
                .count(),
            1
        );
        let stripped = opted_in.with_skip_permissions(false);
        assert!(
            !stripped
                .args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
        );
        assert!(!stripped.has_skip_permissions());
    }

    #[test]
    fn wo089_agy_windows_env_hygiene_dedup_and_probe_timeout() {
        // 1. Case-insensitive normalization strips alternate-case auto-update flags,
        //    injects canonical AGY_CLI_DISABLE_AUTO_UPDATE=true, and deduplicates case variants.
        let normalized = normalize_agy_launch_env(
            &[
                ("agy_cli_disable_auto_update".to_string(), "false".to_string()),
                ("Agy_Cli_Disable_Auto_Update".to_string(), "0".to_string()),
                ("CUSTOM_TOKEN".to_string(), "old".to_string()),
                ("custom_token".to_string(), "new".to_string()),
            ],
            true,
        );
        assert_eq!(
            normalized
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV))
                .collect::<Vec<_>>(),
            vec![&(
                AGY_CLI_DISABLE_AUTO_UPDATE_ENV.to_string(),
                "true".to_string()
            )],
            "canonical AGY_CLI_DISABLE_AUTO_UPDATE=true must not be shadowed by alternate-case keys"
        );
        assert_eq!(
            normalized
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("CUSTOM_TOKEN"))
                .collect::<Vec<_>>(),
            vec![&("custom_token".to_string(), "new".to_string())],
            "same-name case variants must be deduplicated (last-write-wins)"
        );

        // 2. Inherited Windows alternate-case collision cleanup drops colliding inherited keys
        //    and foreign CODEXHOST_* keys while preserving canonical uppercase and other vars.
        let mut cmd = Command::new("agy.EXE");
        let inherited = vec![
            (
                std::ffi::OsString::from("agy_cli_disable_auto_update"),
                std::ffi::OsString::from("false"),
            ),
            (
                std::ffi::OsString::from("KEEP_VAR"),
                std::ffi::OsString::from("ok"),
            ),
            (
                std::ffi::OsString::from("CODEXHOST_TOKEN"),
                std::ffi::OsString::from("strip-me"),
            ),
        ];
        apply_windows_case_variant_dedup(&mut cmd, &normalized, inherited);
        apply_sanitized_harness_env(&mut cmd, &normalized);
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(
            envs.iter().any(|(k, v)| k == AGY_CLI_DISABLE_AUTO_UPDATE_ENV
                && v.as_deref() == Some("true")),
            "expected canonical AGY_CLI_DISABLE_AUTO_UPDATE=true in command env: {envs:?}"
        );
        assert!(
            !envs.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV)
                    && k != AGY_CLI_DISABLE_AUTO_UPDATE_ENV
                    && v.is_some()
            }),
            "alternate-case inherited key must be removed: {envs:?}"
        );
        assert!(
            envs.iter()
                .any(|(k, v)| k == "KEEP_VAR" && v.as_deref() == Some("ok")),
            "unrelated inherited vars must be preserved: {envs:?}"
        );
        assert!(
            !envs
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("CODEXHOST_TOKEN") && v.is_some()),
            "CODEXHOST_* must remain stripped: {envs:?}"
        );

        // 3. Windows probe and initialize timeouts must be relaxed to >= 15s.
        assert!(agy_probe_timeout_for_platform(true) >= Duration::from_secs(15));
        assert_eq!(agy_probe_timeout_for_platform(false), Duration::from_secs(5));
        assert!(DEFAULT_INITIALIZE_TIMEOUT >= Duration::from_secs(15));
        #[cfg(windows)]
        assert!(DEFAULT_PROBE_TIMEOUT >= Duration::from_secs(15));
    }

    #[test]
    fn wo089_permission_request_selects_allow_once_then_allow_always() {
        let base = |options: Vec<AgyPermissionOption>| AgyPermissionRequest {
            request_id: json!(1),
            request_key: "k-1".into(),
            session_id: "s-1".into(),
            tool_call_id: None,
            tool_name: "run_command".into(),
            tool_title: None,
            tool_kind: Some("execute".into()),
            command: Some("echo hi".into()),
            cwd: None,
            description: None,
            diff_files: Vec::new(),
            options,
        };

        let prefer_once = base(vec![
            AgyPermissionOption {
                option_id: "always-1".into(),
                name: "Allow always".into(),
                kind: "allow_always".into(),
            },
            AgyPermissionOption {
                option_id: "once-1".into(),
                name: "Allow once".into(),
                kind: "allow_once".into(),
            },
        ]);
        assert_eq!(prefer_once.select_auto_allow_option_id(), Some("once-1"));

        let fallback_always = base(vec![
            AgyPermissionOption {
                option_id: "reject-1".into(),
                name: "Reject".into(),
                kind: "reject_once".into(),
            },
            AgyPermissionOption {
                option_id: "always-1".into(),
                name: "Allow always".into(),
                kind: "allow_always".into(),
            },
        ]);
        assert_eq!(
            fallback_always.select_auto_allow_option_id(),
            Some("always-1")
        );

        let none_matching = base(vec![
            AgyPermissionOption {
                option_id: "session-1".into(),
                name: "Allow session".into(),
                kind: "allow_session".into(),
            },
            AgyPermissionOption {
                option_id: "reject-1".into(),
                name: "Reject".into(),
                kind: "reject_once".into(),
            },
        ]);
        assert_eq!(none_matching.select_auto_allow_option_id(), None);
    }

    #[test]
    fn wo002_session_set_mode_skips_rpc_when_skip_permissions_not_in_acp_catalog_and_forwards_when_native()
    {
        use std::io::{BufRead, BufReader, Write};

        use crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS;

        // Case 1: ACP server only advertises the 4 native modes (`default`, `accept-edits`, `auto`, `plan`).
        // Selecting `dangerously-skip-permissions` MUST NOT send `session/set_mode` RPC and MUST succeed.
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let seen_set_modes = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen_set_modes);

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
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "agy-mock", "version": "1.6.0" },
                                "agentCapabilities": { "loadSession": true }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-wo002-1",
                                "models": { "currentModelId": "gemini-4-neon", "availableModels": [] },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "accept-edits", "name": "Accept edits" },
                                        { "id": "auto", "name": "Auto" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                }
                            }
                        }),
                    ),
                    "session/set_mode" => {
                        let requested = msg["params"]["modeId"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        seen_srv.lock().unwrap().push(requested.clone());
                        if matches!(
                            requested.as_str(),
                            "default" | "accept-edits" | "auto" | "plan"
                        ) {
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                            );
                        } else {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": { "code": -32602, "message": format!("unsupported modeId: {requested}") }
                                }),
                            );
                        }
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        client.initialize().expect("initialize");
        let open = client.session_new("D:\\repo", &[]).expect("session/new");
        assert_eq!(open.session_id, "agy-wo002-1");

        // Local `--dangerously-skip-permissions` must not hit ACP RPC when not in `availableModes`.
        client
            .session_set_mode(&open.session_id, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
            .expect("skip-permissions mode must succeed without ACP error");
        client
            .session_set_mode(&open.session_id, "--dangerously-skip-permissions")
            .expect("CLI-flag alias must also succeed without ACP error");
        assert!(
            seen_set_modes.lock().unwrap().is_empty(),
            "non-native dangerously-skip-permissions must not send session/set_mode RPC"
        );

        // Native modes and unsupported bogus modes still route to ACP as before.
        client
            .session_set_mode(&open.session_id, "plan")
            .expect("native plan mode succeeds");
        let bogus_err = client
            .session_set_mode(&open.session_id, "bogus-mode")
            .expect_err("bogus mode must still fail via ACP");
        assert_eq!(bogus_err.rpc_code, Some(-32602));
        assert_eq!(
            *seen_set_modes.lock().unwrap(),
            vec!["plan".to_string(), "bogus-mode".to_string()]
        );

        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();

        // Case 2: If an ACP server natively advertises `dangerously-skip-permissions`, forward it.
        let (c2s_read2, c2s_write2) = std::io::pipe().unwrap();
        let (s2c_read2, s2c_write2) = std::io::pipe().unwrap();
        let seen_native = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_native_srv = Arc::clone(&seen_native);

        let srv2 = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read2);
            let mut w = s2c_write2;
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
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "agy-mock-native", "version": "1.7.0" },
                                "agentCapabilities": { "loadSession": true }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-wo002-native",
                                "models": { "currentModelId": "gemini-4-neon", "availableModels": [] },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "dangerously-skip-permissions", "name": "Skip permissions" }
                                    ]
                                }
                            }
                        }),
                    ),
                    "session/set_mode" => {
                        seen_native_srv
                            .lock()
                            .unwrap()
                            .push(msg["params"]["modeId"].as_str().unwrap_or("").to_string());
                        send(
                            &mut w,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        let mut client2 = AgyClient::from_io(s2c_read2, c2s_write2);
        client2.initialize().expect("initialize2");
        let open2 = client2.session_new("D:\\repo", &[]).expect("session/new2");
        client2
            .session_set_mode(&open2.session_id, "--dangerously-skip-permissions")
            .expect("native dangerously-skip-permissions succeeds");
        assert_eq!(
            *seen_native.lock().unwrap(),
            vec![AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string()]
        );

        let _ = client2.shutdown(Duration::from_secs(2));
        let _ = srv2.join();
    }

    fn apply_unified_diff_to_lines(old_lines: &[String], parsed: &UnifiedDiffFile) -> Vec<String> {
        let mut result = Vec::new();
        let mut cursor_old_1based = 1usize;

        for hunk in &parsed.hunks {
            let hunk_start_old = hunk
                .lines
                .iter()
                .find_map(|line| line.old_line.map(|n| n as usize))
                .unwrap_or(cursor_old_1based);

            while cursor_old_1based < hunk_start_old {
                result.push(old_lines[cursor_old_1based - 1].clone());
                cursor_old_1based += 1;
            }

            for line in &hunk.lines {
                match line.kind {
                    crate::model::DiffLineKind::Context => {
                        assert_eq!(
                            old_lines[cursor_old_1based - 1], line.content,
                            "context line must match old file at line {cursor_old_1based}"
                        );
                        result.push(line.content.clone());
                        cursor_old_1based += 1;
                    }
                    crate::model::DiffLineKind::Removed => {
                        assert_eq!(
                            old_lines[cursor_old_1based - 1], line.content,
                            "removed line must match old file at line {cursor_old_1based}"
                        );
                        cursor_old_1based += 1;
                    }
                    crate::model::DiffLineKind::Added => {
                        result.push(line.content.clone());
                    }
                }
            }
        }

        while cursor_old_1based <= old_lines.len() {
            result.push(old_lines[cursor_old_1based - 1].clone());
            cursor_old_1based += 1;
        }
        result
    }

    #[test]
    fn wo011_unified_diff_head_and_tail_edits_emit_two_small_hunks() {
        let mut old_lines: Vec<String> = (0..1002).map(|i| format!("line-{i:04}")).collect();
        let mut new_lines = old_lines.clone();
        old_lines[0] = "head-old".to_string();
        new_lines[0] = "head-new".to_string();
        old_lines[1001] = "tail-old".to_string();
        new_lines[1001] = "tail-new".to_string();

        let old_text = old_lines.join("\n");
        let new_text = new_lines.join("\n");

        let unified = build_unified_diff(&old_text, &new_text);
        let parsed = UnifiedDiffFile::from_unified_diff("src/huge.rs", &unified, true);

        assert_eq!(parsed.hunks.len(), 2, "head+tail edit should yield 2 hunks");
        assert_eq!(parsed.additions, 2);
        assert_eq!(parsed.deletions, 2);
        assert_eq!(parsed.hunks[0].header, "@@ -1,4 +1,4 @@");
        assert_eq!(parsed.hunks[1].header, "@@ -999,4 +999,4 @@");
        assert_eq!(apply_unified_diff_to_lines(&old_lines, &parsed), new_lines);
    }

    #[test]
    fn wo011_unified_diff_normalizes_crlf_and_cr_without_false_changes() {
        let lf = "alpha\nbeta\ngamma\n";
        let crlf = "alpha\r\nbeta\r\ngamma\r\n";
        let cr = "alpha\rbeta\rgamma\r";

        assert!(build_unified_diff(lf, crlf).is_empty());
        assert!(build_unified_diff(crlf, lf).is_empty());
        assert!(build_unified_diff(lf, cr).is_empty());

        let extracted = extract_acp_diff_files(
            &[json!({
                "type": "diff",
                "path": "src/crlf.rs",
                "oldText": crlf,
                "newText": lf,
            })],
            true,
        );
        assert!(
            extracted.is_empty(),
            "CRLF-only difference must not create a false diff file entry"
        );

        let crlf_edited = "alpha\r\nbeta-changed\r\ngamma\r\n";
        let unified = build_unified_diff(lf, crlf_edited);
        let parsed = UnifiedDiffFile::from_unified_diff("src/crlf.rs", &unified, true);
        assert_eq!(parsed.hunks.len(), 1);
        assert_eq!(parsed.additions, 1);
        assert_eq!(parsed.deletions, 1);
    }

    #[test]
    fn wo011_unified_diff_merges_overlapping_and_adjacent_hunks() {
        let base: Vec<String> = (1..=20).map(|i| format!("row-{i}")).collect();

        // 6 unchanged lines between line 1 and line 8 -> windows [0..5] and [5..13] touch -> 1 hunk.
        let mut merged_new = base.clone();
        merged_new[0] = "row-1-mod".to_string();
        merged_new[7] = "row-8-mod".to_string();
        let merged_diff = build_unified_diff(&base.join("\n"), &merged_new.join("\n"));
        let merged = UnifiedDiffFile::from_unified_diff("src/merge.rs", &merged_diff, true);
        assert_eq!(merged.hunks.len(), 1);
        assert_eq!(merged.additions, 2);
        assert_eq!(merged.deletions, 2);
        assert_eq!(apply_unified_diff_to_lines(&base, &merged), merged_new);

        // 7 unchanged lines between line 1 and line 9 -> windows [0..5] and [6..14] stay separate -> 2 hunks.
        let mut split_new = base.clone();
        split_new[0] = "row-1-mod".to_string();
        split_new[8] = "row-9-mod".to_string();
        let split_diff = build_unified_diff(&base.join("\n"), &split_new.join("\n"));
        let split = UnifiedDiffFile::from_unified_diff("src/split.rs", &split_diff, true);
        assert_eq!(split.hunks.len(), 2);
        assert_eq!(split.additions, 2);
        assert_eq!(split.deletions, 2);
        assert_eq!(apply_unified_diff_to_lines(&base, &split), split_new);
    }

    #[test]
    fn wo011_unified_diff_handles_add_delete_identical_and_large_fallback() {
        // Pure addition (empty -> non-empty)
        let added_raw = build_unified_diff("", "one\ntwo\nthree\n");
        let added = UnifiedDiffFile::from_unified_diff("src/new.rs", &added_raw, true);
        assert_eq!(added.hunks.len(), 1);
        assert_eq!(added.hunks[0].header, "@@ -0,0 +1,3 @@");
        assert_eq!(added.additions, 3);
        assert_eq!(added.deletions, 0);
        assert_eq!(
            apply_unified_diff_to_lines(&[], &added),
            vec!["one".to_string(), "two".to_string(), "three".to_string()]
        );

        // Pure deletion (non-empty -> empty)
        let deleted_raw = build_unified_diff("one\ntwo\nthree\n", "");
        let deleted = UnifiedDiffFile::from_unified_diff("src/old.rs", &deleted_raw, true);
        assert_eq!(deleted.hunks.len(), 1);
        assert_eq!(deleted.hunks[0].header, "@@ -1,3 +0,0 @@");
        assert_eq!(deleted.additions, 0);
        assert_eq!(deleted.deletions, 3);
        assert!(
            apply_unified_diff_to_lines(
                &["one".to_string(), "two".to_string(), "three".to_string()],
                &deleted
            )
            .is_empty()
        );

        // Identical files (including empty == empty)
        assert!(build_unified_diff("", "").is_empty());
        assert!(build_unified_diff("same\nfile\n", "same\nfile\n").is_empty());

        // Pathological rewrite exceeding MYERS_MAX_EDIT_DISTANCE degrades cleanly and reconstructs exact output.
        let mut old_big = vec!["keep-top".to_string()];
        old_big.extend((0..1200).map(|i| format!("old-unique-{i}")));
        old_big.push("keep-bottom".to_string());

        let mut new_big = vec!["keep-top".to_string()];
        new_big.extend((0..1200).map(|i| format!("new-unique-{i}")));
        new_big.push("keep-bottom".to_string());

        let fallback_raw = build_unified_diff(&old_big.join("\n"), &new_big.join("\n"));
        let fallback = UnifiedDiffFile::from_unified_diff("src/rewrite.rs", &fallback_raw, true);
        assert_eq!(fallback.hunks.len(), 1);
        assert_eq!(fallback.additions, 1200);
        assert_eq!(fallback.deletions, 1200);
        assert_eq!(apply_unified_diff_to_lines(&old_big, &fallback), new_big);
    }
}
