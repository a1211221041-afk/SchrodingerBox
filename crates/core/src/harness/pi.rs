//! Pi (`pi --mode rpc`) NDJSON stdio protocol adapter, native JSONL v3 session-file validator,
//! and 4-type `extension_ui_request` interaction bridge (`M2-01` & `M2-02`).
//!
//! Aligned with `codex-host/packages/adapters/pi/src/{pi-rpc-session.ts,pi-session-file.ts}` and
//! `.workorders/001/TECH_BASELINES.md` §4.2:
//! - Spawns one isolated `pi --mode rpc` subprocess per session inside a Windows Job Object
//!   ([`ManagedProcessTree`]), optionally resuming an existing native session via `--session <file>`
//! - Runs independent reader, writer, and stderr-drain threads connected by bounded `flume`
//!   channels with anti-deadlock shutdown
//! - Supports all Pi RPC commands: `get_state`, `get_available_models`,
//!   `get_available_thinking_levels`, `get_entries`, `prompt`, `steer`, `abort`, `set_model`,
//!   `set_thinking_level`, and single-consume `extension_ui_response`
//! - Projects all streaming events: `agent_start`, `agent_end` / `agent_settled`, `message_update`
//!   (text + thinking deltas), `tool_execution_start|update|end`, `compaction_start|end` &
//!   `compaction.started|completed`, and blocking `extension_ui_request` (`select`, `confirm`,
//!   `input`, `editor`)
//! - Validates native JSONL v3 session headers (`type == "session"`, `version == 3`, non-empty
//!   `id`, normalized `cwd` match) before reusing a persisted session file.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flume::{Receiver, Sender, TrySendError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::harness::{HarnessError, apply_sanitized_harness_env};
use crate::model::{
    ApprovalDetail, ApprovalTargetKind, HarnessKind, InteractionCard, InteractionPayload,
    InteractionResolution, ModelOption, PendingInteractionKind, PendingInteractionRef,
    QuestionDetail, QuestionOption, ThinkingLevel, ToolCallRecord, ToolPayload, ToolStatus,
    UnifiedDiffFile,
};
use crate::process::{ManagedProcessTree, ProcessJob, discover_pi_binary};
use crate::theme::ToolCategory;

/// Bounded outbound NDJSON line queue capacity.
pub const DEFAULT_WRITER_QUEUE_CAPACITY: usize = 256;
/// Bounded inbound projected event queue capacity.
pub const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 1024;
/// Default RPC request timeout.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum byte length permitted for the JSONL v3 session header line (64 KiB cap).
pub const MAX_SESSION_HEADER_BYTES: usize = 64 * 1024;
/// Maximum byte length permitted for a single inbound Pi RPC NDJSON frame (4 MiB cap, `P-01`).
pub const MAX_NDJSON_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum prefix bytes retained from an oversized NDJSON frame for lifecycle header salvage (`P-01`).
pub const MAX_OVERSIZED_PREFIX_BYTES: usize = 4096;
/// Maximum number of concurrent pending `extension_ui_request` dialogs per Pi session (`P-01`).
pub const MAX_PENDING_DIALOGS: usize = 32;
/// Maximum single-dialog and aggregate pending byte budget for `extension_ui_request` dialogs (512 KiB, `P-01`).
pub const MAX_PENDING_DIALOG_BYTES: usize = 512 * 1024;
/// Stable diagnostic prefix emitted when Pi reports an unauthenticated/unknown model provider (`P-04`).
pub const PI_NOT_SIGNED_IN_PREFIX: &str = "[pi-not-signed-in]";
/// Default retry budget for post-`AgentEnd` `get_state` idle verification (`P-02`).
pub const PI_IDLE_CHECK_MAX_RETRIES: usize = 2;
/// Default delay between retries for post-`AgentEnd` `get_state` idle verification (`P-02`).
pub const PI_IDLE_CHECK_RETRY_DELAY: Duration = Duration::from_millis(100);
/// Short timeout for non-blocking background `get_session_stats` refreshes (`WO-093`, `B7`).
pub const PI_SESSION_STATS_TIMEOUT: Duration = Duration::from_secs(3);
/// Number of recent stderr lines retained for diagnostics without risking pipe deadlock.
const MAX_STDERR_LINES: usize = 32;

/// Process-wide monotonic sequence ensuring fallback Pi message IDs never collide across
/// concurrent `PiClient` instances or cold restarts within the same millisecond.
static PI_MESSAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Launch specification for a `pi --mode rpc` subprocess (real CLI or test fixture).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiLaunchConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

impl PiLaunchConfig {
    /// Builds the standard `pi --mode rpc` launch configuration for `binary_path`.
    pub fn for_binary(binary_path: PathBuf) -> Self {
        Self {
            program: binary_path,
            args: vec!["--mode".to_string(), "rpc".to_string()],
            cwd: None,
            env: vec![
                ("PI_SKIP_VERSION_CHECK".to_string(), "1".to_string()),
                ("PI_TELEMETRY".to_string(), "0".to_string()),
            ],
        }
    }

    /// Discovers the local `pi` binary via M2-01 precedence and builds its launch config.
    pub fn discover(override_path: Option<&Path>) -> Result<Self, HarnessError> {
        let path = discover_pi_binary(override_path).ok_or_else(|| {
            HarnessError::new(
                "未在本机找到 pi 可执行文件（请通过 --pi-path 或 WORKBENCH_PI_PATH 指定路径）",
            )
        })?;
        Ok(Self::for_binary(path))
    }

    /// Appends `--session <session_file>` to resume a native JSONL v3 session file.
    pub fn with_session_file(mut self, session_file: impl Into<PathBuf>) -> Self {
        let session_path = session_file.into();
        if !self.args.iter().any(|arg| arg == "--session") {
            self.args.push("--session".to_string());
            self.args.push(session_path.to_string_lossy().into_owned());
        }
        self
    }

    /// Sets the working directory for the spawned Pi RPC process.
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Inserts or replaces an environment variable passed to the spawned Pi RPC process.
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

    /// Merges multiple environment variables into this Pi launch configuration.
    pub fn with_env_vars(mut self, vars: &[(String, String)]) -> Self {
        for (k, v) in vars {
            self = self.with_env(k.clone(), v.clone());
        }
        self
    }

    /// Appends `--append-system-prompt <prompt>` when `prompt` is non-empty (`WO-031`).
    pub fn with_append_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        let prompt = prompt.into();
        let trimmed = prompt.trim();
        if !trimmed.is_empty() {
            self.args.push("--append-system-prompt".to_string());
            self.args.push(trimmed.to_string());
        }
        self
    }
}

/// Validated header parsed from line 1 of a native Pi JSONL v3 session file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiSessionHeader {
    pub session_type: String,
    pub version: u64,
    pub id: String,
    pub cwd: String,
    pub timestamp: Option<String>,
}

/// Validation failure returned by [`parse_and_validate_pi_session_header`] and [`inspect_pi_session_file`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiSessionHeaderError {
    Io(String),
    EmptyFile,
    HeaderTooLarge { max_bytes: usize },
    InvalidJson(String),
    InvalidType { actual: Option<String> },
    UnsupportedVersion { actual: Option<u64> },
    MissingId,
    MissingCwd,
    SessionIdMismatch { expected: String, actual: String },
    CwdMismatch { expected: String, actual: String },
}

impl fmt::Display for PiSessionHeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "读取 Pi 会话文件失败：{err}"),
            Self::EmptyFile => write!(f, "Pi 会话文件为空，缺少 JSONL v3 首行头"),
            Self::HeaderTooLarge { max_bytes } => {
                write!(f, "Pi 会话首行超出上限（>{max_bytes} 字节）")
            }
            Self::InvalidJson(err) => write!(f, "Pi 会话首行不是合法 JSON 对象：{err}"),
            Self::InvalidType { actual } => write!(
                f,
                "Pi 会话首行 type 必须为 \"session\"，实际为 {:?}",
                actual.as_deref().unwrap_or("<missing>")
            ),
            Self::UnsupportedVersion { actual } => write!(
                f,
                "Pi 会话首行 version 必须为 3，实际为 {:?}",
                actual
            ),
            Self::MissingId => write!(f, "Pi 会话首行缺少非空 id 字段"),
            Self::MissingCwd => write!(f, "Pi 会话首行缺少非空 cwd 字段"),
            Self::SessionIdMismatch { expected, actual } => write!(
                f,
                "Pi 会话文件头 id 与原记录不一致（期望：{expected}，实际：{actual}）"
            ),
            Self::CwdMismatch { expected, actual } => write!(
                f,
                "Pi 会话文件 cwd 与当前工作区不一致（期望：{expected}，实际：{actual}）"
            ),
        }
    }
}

impl std::error::Error for PiSessionHeaderError {}

/// Normalizes a local filesystem path for deterministic cross-spelling `cwd` comparison
/// (handles `\\?\` verbatim prefixes, `/` vs `\`, trailing separators, `.` / `..`, and
/// case-insensitivity on Windows).
pub fn normalize_cwd_for_comparison(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let resolved = std::fs::canonicalize(Path::new(trimmed))
        .ok()
        .map(|p| strip_windows_verbatim_prefix(&p.to_string_lossy()))
        .unwrap_or_else(|| lexical_normalize_path(trimmed));

    finalize_normalized_path(&resolved)
}

fn strip_windows_verbatim_prefix(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

fn lexical_normalize_path(raw: &str) -> String {
    let cleaned = strip_windows_verbatim_prefix(raw.trim());
    let unified = if cfg!(windows) {
        cleaned.replace('/', "\\")
    } else {
        cleaned.replace('\\', "/")
    };

    let mut stack: Vec<String> = Vec::new();
    let mut prefix_part: Option<String> = None;
    let mut has_root = false;

    for comp in Path::new(&unified).components() {
        match comp {
            Component::Prefix(p) => {
                prefix_part = Some(p.as_os_str().to_string_lossy().into_owned());
            }
            Component::RootDir => {
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = stack.pop();
            }
            Component::Normal(seg) => {
                stack.push(seg.to_string_lossy().into_owned());
            }
        }
    }

    let sep = if cfg!(windows) { "\\" } else { "/" };
    let mut out = String::new();
    if let Some(prefix) = prefix_part {
        out.push_str(&prefix);
    }
    if has_root {
        out.push_str(sep);
    }
    out.push_str(&stack.join(sep));
    out
}

fn finalize_normalized_path(raw: &str) -> String {
    let stripped = strip_windows_verbatim_prefix(raw.trim());
    let unified = if cfg!(windows) {
        stripped.replace('/', "\\")
    } else {
        stripped
    };

    let without_trailing = unified.trim_end_matches(['\\', '/']);
    let preserved = if without_trailing.is_empty() {
        if cfg!(windows) {
            "\\".to_string()
        } else {
            "/".to_string()
        }
    } else if without_trailing.len() == 2 && without_trailing.ends_with(':') {
        format!("{without_trailing}\\")
    } else {
        without_trailing.to_string()
    };

    if cfg!(windows) {
        preserved.to_lowercase()
    } else {
        preserved
    }
}

/// Parses and validates the raw first line of a Pi JSONL v3 session file.
pub fn parse_pi_session_header_line(
    first_line: &str,
) -> Result<PiSessionHeader, PiSessionHeaderError> {
    let trimmed = first_line
        .trim_start_matches('\u{feff}')
        .trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return Err(PiSessionHeaderError::EmptyFile);
    }
    if trimmed.len() > MAX_SESSION_HEADER_BYTES {
        return Err(PiSessionHeaderError::HeaderTooLarge {
            max_bytes: MAX_SESSION_HEADER_BYTES,
        });
    }

    let value: Value = serde_json::from_str(trimmed)
        .map_err(|err| PiSessionHeaderError::InvalidJson(err.to_string()))?;
    let Some(obj) = value.as_object() else {
        return Err(PiSessionHeaderError::InvalidJson(
            "root value is not a JSON object".to_string(),
        ));
    };

    let session_type = obj.get("type").and_then(Value::as_str).map(str::to_string);
    if session_type.as_deref() != Some("session") {
        return Err(PiSessionHeaderError::InvalidType {
            actual: session_type,
        });
    }

    let version = obj.get("version").and_then(Value::as_u64);
    if version != Some(3) {
        return Err(PiSessionHeaderError::UnsupportedVersion { actual: version });
    }

    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(PiSessionHeaderError::MissingId)?
        .to_string();

    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(PiSessionHeaderError::MissingCwd)?
        .to_string();

    let timestamp = obj
        .get("timestamp")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok(PiSessionHeader {
        session_type: "session".to_string(),
        version: 3,
        id,
        cwd,
        timestamp,
    })
}

/// Reads line 1 of `session_file` under the 64 KiB cap and validates its JSONL v3 schema.
pub fn read_pi_session_header(session_file: &Path) -> Result<PiSessionHeader, PiSessionHeaderError> {
    let file =
        File::open(session_file).map_err(|err| PiSessionHeaderError::Io(err.to_string()))?;
    let mut reader = BufReader::new(file.take((MAX_SESSION_HEADER_BYTES + 2) as u64));
    let mut first_line = String::new();
    let bytes = reader
        .read_line(&mut first_line)
        .map_err(|err| PiSessionHeaderError::Io(err.to_string()))?;
    if bytes == 0 {
        return Err(PiSessionHeaderError::EmptyFile);
    }
    if bytes > MAX_SESSION_HEADER_BYTES && !first_line.ends_with('\n') {
        return Err(PiSessionHeaderError::HeaderTooLarge {
            max_bytes: MAX_SESSION_HEADER_BYTES,
        });
    }
    parse_pi_session_header_line(&first_line)
}

/// Validates line 1 of a native Pi JSONL v3 session file (`type == "session"`, `version == 3`,
/// non-empty `id`, and normalized `cwd` equality when `expected_cwd` is supplied).
pub fn parse_and_validate_pi_session_header(
    session_file: &Path,
    expected_cwd: Option<&str>,
) -> Result<PiSessionHeader, PiSessionHeaderError> {
    let header = read_pi_session_header(session_file)?;
    if let Some(expected) = expected_cwd
        && !expected.trim().is_empty()
    {
        let norm_expected = normalize_cwd_for_comparison(expected);
        let norm_actual = normalize_cwd_for_comparison(&header.cwd);
        if norm_expected != norm_actual {
            return Err(PiSessionHeaderError::CwdMismatch {
                expected: expected.to_string(),
                actual: header.cwd,
            });
        }
    }
    Ok(header)
}

/// Extracted model & thinking-level configuration from an empty (message-free) native Pi JSONL v3
/// session file (`M2-03`), aligned with `codex-host/packages/adapters/pi/src/pi-empty-session.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiEmptySessionConfig {
    /// `(provider, model_id)` recorded by the latest `model_change` entry, if present.
    pub model: Option<(String, String)>,
    /// Thinking level recorded by the latest `thinking_level_change` entry, if present.
    pub thinking_level: Option<String>,
}

impl PiEmptySessionConfig {
    /// Canonical `provider/model_id` workbench reference for `self.model`.
    pub fn model_ref(&self) -> Option<String> {
        self.model.as_ref().map(|(provider, id)| {
            if provider.trim().is_empty() || id.contains('/') {
                id.clone()
            } else {
                format!("{}/{}", provider.trim(), id.trim())
            }
        })
    }
}

/// Complete inspection snapshot of a native Pi JSONL v3 session file (`M2-03`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiSessionFileInspection {
    pub header: PiSessionHeader,
    /// `true` iff the session file has zero `type == "message"` entries (no user/assistant messages).
    pub is_empty_session: bool,
    /// Total count of `type == "message"` entries observed in the file.
    pub message_entry_count: usize,
    /// Latest `model_change` / `thinking_level_change` captured in a linear, message-free v3 session.
    /// `None` for non-empty or branched sessions, which retain Pi's own native restore behavior.
    pub empty_config: Option<PiEmptySessionConfig>,
}

/// Validates a native Pi JSONL v3 session file's header (`id` & normalized `cwd`) and scans its
/// entries to determine whether it is an empty (message-free) session and extract any persisted
/// `model_change` / `thinking_level_change` configuration (`M2-03`).
pub fn inspect_pi_session_file(
    session_file: &Path,
    expected_session_id: Option<&str>,
    expected_cwd: Option<&str>,
) -> Result<PiSessionFileInspection, PiSessionHeaderError> {
    let header = parse_and_validate_pi_session_header(session_file, expected_cwd)?;
    if let Some(expected_id) = expected_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && header.id != expected_id
    {
        return Err(PiSessionHeaderError::SessionIdMismatch {
            expected: expected_id.to_string(),
            actual: header.id,
        });
    }

    let file =
        File::open(session_file).map_err(|err| PiSessionHeaderError::Io(err.to_string()))?;
    let reader = BufReader::new(file);

    let mut message_entry_count = 0usize;
    let mut linear_empty_eligible = true;
    let mut previous_id: Option<String> = None;
    let mut model: Option<(String, String)> = None;
    let mut thinking_level: Option<String> = None;

    for (line_idx, line_res) in reader.lines().enumerate() {
        let line = line_res.map_err(|err| PiSessionHeaderError::Io(err.to_string()))?;
        if line_idx == 0 {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            linear_empty_eligible = false;
            continue;
        };
        let Some(obj) = value.as_object() else {
            linear_empty_eligible = false;
            continue;
        };
        let entry_type = obj.get("type").and_then(Value::as_str);
        if entry_type == Some("message") {
            message_entry_count = message_entry_count.saturating_add(1);
            linear_empty_eligible = false;
            continue;
        }

        if !linear_empty_eligible {
            continue;
        }

        let Some(entry_id) = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            linear_empty_eligible = false;
            continue;
        };
        let parent_id = match obj.get("parentId") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                linear_empty_eligible = false;
                continue;
            }
        };
        if parent_id != previous_id.as_deref() {
            linear_empty_eligible = false;
            continue;
        }
        previous_id = Some(entry_id.to_string());

        match entry_type {
            Some("model_change") => {
                let provider = obj
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let model_id = obj
                    .get("modelId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let (Some(p), Some(m)) = (provider, model_id) {
                    model = Some((p.to_string(), m.to_string()));
                }
            }
            Some("thinking_level_change") => {
                if let Some(level) = obj
                    .get("thinkingLevel")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    thinking_level = Some(level.to_string());
                }
            }
            _ => {}
        }
    }

    let is_empty_session = message_entry_count == 0;
    let empty_config =
        if is_empty_session && linear_empty_eligible && (model.is_some() || thinking_level.is_some())
        {
            Some(PiEmptySessionConfig {
                model,
                thinking_level,
            })
        } else {
            None
        };

    Ok(PiSessionFileInspection {
        header,
        is_empty_session,
        message_entry_count,
        empty_config,
    })
}

/// Convenience helper returning the restorable [`PiEmptySessionConfig`] for a linear, message-free
/// Pi JSONL v3 session file (`Ok(None)` for non-empty, branched, or unconfigured sessions).
pub fn read_pi_empty_session_config(
    session_file: &Path,
) -> Result<Option<PiEmptySessionConfig>, PiSessionHeaderError> {
    Ok(inspect_pi_session_file(session_file, None, None)?.empty_config)
}

/// One model entry returned by Pi `get_available_models` or `get_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiNativeModel {
    pub provider: String,
    pub id: String,
    pub name: Option<String>,
    pub reasoning: bool,
    pub api: Option<String>,
    pub context_window: Option<u64>,
    #[serde(default)]
    pub supports_image: Option<bool>,
}

/// Base64-encoded image entry sent in Pi RPC `prompt` / `steer` `images` array (`V3-14`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiImageContent {
    pub mime_type: String,
    pub data_base64: String,
}

/// Builds the Pi RPC `images` array (`{ type: "image", data, mimeType }`).
pub fn build_pi_images_payload(images: &[PiImageContent]) -> Result<Vec<Value>, HarnessError> {
    let mut out = Vec::with_capacity(images.len());
    for img in images {
        let mime = img.mime_type.trim();
        if mime.is_empty() || img.data_base64.is_empty() {
            return Err(HarnessError::new("Pi 图像载荷缺少 mimeType 或 base64 数据"));
        }
        out.push(json!({
            "type": "image",
            "data": img.data_base64,
            "mimeType": mime,
        }));
    }
    Ok(out)
}

impl PiNativeModel {
    /// Canonical `provider/modelId` reference used across Pi sessions and SQLite `model_id`.
    pub fn model_ref(&self) -> String {
        if self.provider.trim().is_empty() || self.id.contains('/') {
            self.id.clone()
        } else {
            format!("{}/{}", self.provider.trim(), self.id.trim())
        }
    }

    pub fn to_model_option(&self) -> ModelOption {
        let model_ref = self.model_ref();
        let label = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.id.clone());
        ModelOption {
            id: model_ref,
            label,
            harness: HarnessKind::Pi,
            context_window_tokens: self.context_window,
            supports_image: self.supports_image,
            supported_thinking_levels: Vec::new(),
        }
    }
}

/// Resolves a workbench model identifier (`provider/modelId` or bare `modelId`, including bare IDs
/// containing `/` such as `group/deepseek-flash`) against Pi's live model catalog into
/// `(provider, modelId)` suitable for Pi's `set_model` RPC command (`V3-04`, `WO-023`).
///
/// Never guesses fallback providers (`anthropic`/`openai`/`google`/`default`):
/// - When `catalog` is non-empty, first rejects malformed leading/trailing `/` inputs, then tries
///   an exact `provider/id` match (Priority 1), and finally falls back to bare `m.id` / canonical
///   `m.model_ref()` matching (Priority 2); otherwise returns `None`.
/// - When `catalog` is empty, only explicit `provider/id` references with both segments non-empty
///   are accepted; bare model IDs return `None`.
pub fn split_pi_model_ref(model_ref: &str, catalog: &[PiNativeModel]) -> Option<(String, String)> {
    let trimmed = model_ref.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !catalog.is_empty() {
        if let Some((provider, id)) = trimmed.split_once('/') {
            let p = provider.trim();
            let mid = id.trim();
            if p.is_empty() || mid.is_empty() || mid.ends_with('/') {
                return None;
            }
            if let Some(found) = catalog.iter().find(|m| {
                m.provider.trim().eq_ignore_ascii_case(p) && m.id.trim().eq_ignore_ascii_case(mid)
            }) {
                return Some((found.provider.clone(), found.id.clone()));
            }
        }
        return catalog
            .iter()
            .find(|m| {
                m.id.eq_ignore_ascii_case(trimmed) || m.model_ref().eq_ignore_ascii_case(trimmed)
            })
            .map(|found| (found.provider.clone(), found.id.clone()));
    }
    if let Some((provider, id)) = trimmed.split_once('/')
        && !provider.trim().is_empty()
        && !id.trim().is_empty()
    {
        return Some((provider.trim().to_string(), id.trim().to_string()));
    }
    None
}

/// Strictly validates a requested Pi [`ThinkingLevel`] against the live thinking-level catalog and
/// model reasoning capability (`V3-04`), returning the Pi wire string or an explicit error.
pub fn validate_pi_thinking_level(
    catalog: &[PiNativeModel],
    available_levels: &[ThinkingLevel],
    requested_model: Option<&str>,
    level: ThinkingLevel,
) -> Result<&'static str, HarnessError> {
    if !available_levels.is_empty() && !available_levels.contains(&level) {
        let supported: Vec<&str> = available_levels.iter().map(|l| l.code()).collect();
        return Err(HarnessError::new(format!(
            "Pi 当前会话不支持思考档位 '{}'（支持列表：[{}]）",
            level.code(),
            supported.join(", ")
        )));
    }
    if level != ThinkingLevel::Off
        && let Some(model_ref) = requested_model.map(str::trim).filter(|s| !s.is_empty())
        && let Some((provider, id)) = split_pi_model_ref(model_ref, catalog)
        && let Some(found) = catalog.iter().find(|m| {
            m.provider.eq_ignore_ascii_case(&provider) && m.id.eq_ignore_ascii_case(&id)
        })
        && !found.reasoning
    {
        return Err(HarnessError::new(format!(
            "Pi 模型 '{}' 不支持思考模式（无法启用思考档位 '{}'）",
            found.model_ref(),
            level.code()
        )));
    }
    Ok(crate::harness::pi_thinking_level_str(level))
}

/// Optional context-window telemetry reported inside Pi `get_state` or `get_session_stats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiContextUsage {
    pub tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub percent: Option<u8>,
}

impl PiContextUsage {
    /// Returns `true` when every reported numeric measurement is zero or absent
    /// (an unmeasured zero-usage payload that must not overwrite prior valid metrics, `P-03`).
    pub fn is_all_zero_measurement(&self) -> bool {
        self.tokens.unwrap_or(0) == 0
            && self.context_window.unwrap_or(0) == 0
            && self.percent.unwrap_or(0) == 0
    }

    /// Returns a positive (`> 0`) measured token count, ignoring zero/absent placeholders.
    pub fn measured_tokens(&self) -> Option<u64> {
        self.tokens.filter(|&t| t > 0)
    }

    /// Returns a positive (`> 0`) measured context window size, ignoring zero/absent placeholders.
    pub fn measured_window(&self) -> Option<u64> {
        self.context_window.filter(|&w| w > 0)
    }
}

/// Snapshot returned by Pi `get_session_stats` (`P-03`).
#[derive(Debug, Clone, PartialEq)]
pub struct PiSessionStats {
    pub context_usage: Option<PiContextUsage>,
    pub raw: Value,
}

/// Snapshot returned by Pi `get_state`.
#[derive(Debug, Clone, PartialEq)]
pub struct PiSessionState {
    pub session_id: String,
    pub session_file: Option<String>,
    pub model: Option<PiNativeModel>,
    pub thinking_level: Option<String>,
    pub is_streaming: bool,
    pub is_compacting: bool,
    pub pending_message_count: usize,
    pub message_count: Option<u64>,
    pub context_usage: Option<PiContextUsage>,
    pub raw: Value,
}

impl PiSessionState {
    /// Returns `true` when Pi reports no active streaming, no active compaction,
    /// and zero pending queued messages (`P-02`).
    pub fn is_idle(&self) -> bool {
        !self.is_streaming && !self.is_compacting && self.pending_message_count == 0
    }

    /// Returns `true` when Pi `get_state` indicates no authenticated model provider is active:
    /// `state.model.provider` is `"unknown"` (ASCII case-insensitive) or empty, or raw
    /// `state.raw["model"]` is an object whose `provider` is `"unknown"` / empty / missing (`P-04`).
    ///
    /// When `model` is completely omitted from `get_state`, minimal/legacy responses are not
    /// misclassified as unauthenticated.
    pub fn is_not_signed_in(&self) -> bool {
        if let Some(ref model) = self.model {
            let provider = model.provider.trim();
            return provider.is_empty() || provider.eq_ignore_ascii_case("unknown");
        }
        if let Some(raw_model) = self.raw.get("model").and_then(Value::as_object) {
            let provider = raw_model
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            return provider.is_empty() || provider.eq_ignore_ascii_case("unknown");
        }
        false
    }
}

/// Outcome of a bounded `get_state` idle verification scheduled after `AgentEnd` (`P-02`).
#[derive(Debug, Clone, PartialEq)]
pub enum PiIdleCheckOutcome {
    /// Pi confirmed `!is_streaming && !is_compacting && pending_message_count == 0`.
    Idle(PiSessionState),
    /// Pi reported `is_compacting == true`; caller must wait for `CompactionCompleted`.
    Compacting(PiSessionState),
    /// Pi remained busy (`is_streaming` or `pending_message_count > 0`) after bounded retries.
    StillBusy(PiSessionState),
    /// `get_state` failed after bounded retries.
    Failed(String),
}

/// Per-session pending turn settlement metadata awaiting `get_state` idle confirmation (`P-02`).
#[derive(Debug, Clone)]
pub(crate) struct PiSettlingTurn {
    pub revision: u64,
    pub turn_token: Option<u64>,
    pub stop_reason: Option<String>,
    pub error_message: Option<String>,
    pub authoritative_text: Option<String>,
    pub authoritative_thinking: Option<String>,
    pub waiting_compaction: bool,
}

/// Result of attempting to salvage lifecycle headers from an oversized NDJSON frame prefix (`P-01`).
#[derive(Debug, Clone, PartialEq)]
pub struct OversizedFrameSalvage {
    pub frame_type: Option<String>,
    pub head: Option<Value>,
    pub content_lost: bool,
}

/// Snapshot returned by Pi `get_entries`.
#[derive(Debug, Clone, PartialEq)]
pub struct PiSessionHistory {
    pub entries: Vec<Value>,
    pub leaf_id: Option<String>,
}

/// Result returned by native Pi `clone` RPC (`V3-19`).
#[derive(Debug, Clone, PartialEq)]
pub struct PiCloneResult {
    pub cancelled: bool,
    pub session_id: Option<String>,
    pub session_file: Option<String>,
    pub raw: Value,
}

/// Result returned by native Pi `fork` RPC (`V3-19`).
#[derive(Debug, Clone, PartialEq)]
pub struct PiForkResult {
    pub text: Option<String>,
    pub cancelled: bool,
    pub session_id: Option<String>,
    pub session_file: Option<String>,
    pub raw: Value,
}

/// Returns `true` when a Pi `clone`/`fork` error indicates native branching is unavailable for
/// this runtime or session state (triggering explicit `ForkMode::ExcerptFallback`).
pub fn is_pi_fork_unsupported_error(err: &HarnessError) -> bool {
    let lower = err.message.to_ascii_lowercase();
    lower.contains("unknown command")
        || lower.contains("cannot clone")
        || lower.contains("no current entry")
        || lower.contains("cannot fork")
        || lower.contains("not found")
        || lower.contains("unsupported")
}

/// Result returned by Pi `steer`.
#[derive(Debug, Clone, PartialEq)]
pub struct PiSteerResult {
    pub disposition: Option<String>,
    pub raw: Value,
}

/// Compaction terminal outcome reported by Pi `compaction_end` / `compaction.completed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiCompactionOutcome {
    Completed,
    Aborted,
    Failed,
}

/// Four blocking `extension_ui_request` dialog methods supported by Pi RPC (`M2-02`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiExtensionUiMethod {
    Select { options: Vec<String> },
    Confirm { message: String },
    Input { placeholder: Option<String> },
    Editor { prefill: Option<String> },
}

/// Blocking Pi `extension_ui_request` awaiting a single `extension_ui_response` write-back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiExtensionUiRequest {
    pub id: String,
    pub title: String,
    pub timeout_ms: Option<u64>,
    pub method: PiExtensionUiMethod,
}

impl PiExtensionUiRequest {
    /// Default workbench `InteractionCard.id` derived from this Pi UI request's peer `id`.
    pub fn interaction_id(&self) -> String {
        format!("pi-ui-{}", self.id)
    }

    /// Projects this Pi `extension_ui_request` onto the unified workbench [`InteractionCard`]
    /// and left-sidebar [`PendingInteractionRef`] using the default peer-derived ID.
    pub fn to_interaction_card(&self) -> (InteractionCard, PendingInteractionRef) {
        self.to_interaction_card_with_id(self.interaction_id())
    }

    /// Projects this Pi `extension_ui_request` onto the unified workbench [`InteractionCard`]
    /// and left-sidebar [`PendingInteractionRef`] using an explicit locally unique `interaction_id`
    /// (preventing SQLite `UNIQUE(thread_id, item_id)` collisions when a peer reuses `req.id`
    /// across turns or restarts while preserving `self.id` for `extension_ui_response` write-back).
    pub fn to_interaction_card_with_id(
        &self,
        interaction_id: String,
    ) -> (InteractionCard, PendingInteractionRef) {
        match &self.method {
            PiExtensionUiMethod::Confirm { message } => {
                let title = if self.title.trim().is_empty() {
                    "Pi 确认请求".to_string()
                } else {
                    self.title.clone()
                };
                let summary = if !message.trim().is_empty() {
                    message.lines().next().unwrap_or(&title).trim().to_string()
                } else {
                    title.clone()
                };
                let card = InteractionCard {
                    id: interaction_id.clone(),
                    related_tool_id: None,
                    title,
                    summary: summary.clone(),
                    payload: InteractionPayload::Approval(ApprovalDetail {
                        target: ApprovalTargetKind::Confirm,
                        command: None,
                        cwd: None,
                        diff_files: Vec::new(),
                        reason: (!message.trim().is_empty()).then(|| message.clone()),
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
            PiExtensionUiMethod::Select { options } => {
                let title = if self.title.trim().is_empty() {
                    "Pi 选择请求".to_string()
                } else {
                    self.title.clone()
                };
                let q_options: Vec<QuestionOption> = options
                    .iter()
                    .enumerate()
                    .map(|(idx, label)| QuestionOption {
                        id: format!("opt-{idx}"),
                        label: label.clone(),
                        description: None,
                    })
                    .collect();
                let card = InteractionCard {
                    id: interaction_id.clone(),
                    related_tool_id: None,
                    title: title.clone(),
                    summary: title.clone(),
                    payload: InteractionPayload::Question(QuestionDetail {
                        prompt: title.clone(),
                        multi_select: false,
                        options: q_options,
                        allow_free_text: false,
                        multiline: false,
                        free_text_placeholder: None,
                        draft_selected: Vec::new(),
                        draft_free_text: String::new(),
                        ..Default::default()
                    }),
                    resolution: None,
                };
                let pending = PendingInteractionRef {
                    id: interaction_id,
                    kind: PendingInteractionKind::Question,
                    summary: title,
                };
                (card, pending)
            }
            PiExtensionUiMethod::Input { placeholder } => {
                let title = if self.title.trim().is_empty() {
                    "Pi 文本输入请求".to_string()
                } else {
                    self.title.clone()
                };
                let card = InteractionCard {
                    id: interaction_id.clone(),
                    related_tool_id: None,
                    title: title.clone(),
                    summary: title.clone(),
                    payload: InteractionPayload::Question(QuestionDetail {
                        prompt: title.clone(),
                        multi_select: false,
                        options: Vec::new(),
                        allow_free_text: true,
                        multiline: false,
                        free_text_placeholder: placeholder
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| Some("输入回复内容…".to_string())),
                        draft_selected: Vec::new(),
                        draft_free_text: String::new(),
                        ..Default::default()
                    }),
                    resolution: None,
                };
                let pending = PendingInteractionRef {
                    id: interaction_id,
                    kind: PendingInteractionKind::Question,
                    summary: title,
                };
                (card, pending)
            }
            PiExtensionUiMethod::Editor { prefill } => {
                let title = if self.title.trim().is_empty() {
                    "Pi 多行编辑请求".to_string()
                } else {
                    self.title.clone()
                };
                let card = InteractionCard {
                    id: interaction_id.clone(),
                    related_tool_id: None,
                    title: title.clone(),
                    summary: title.clone(),
                    payload: InteractionPayload::Question(QuestionDetail {
                        prompt: title.clone(),
                        multi_select: false,
                        options: Vec::new(),
                        allow_free_text: true,
                        multiline: true,
                        free_text_placeholder: Some("编辑多行文本内容…".to_string()),
                        draft_selected: Vec::new(),
                        draft_free_text: prefill.clone().unwrap_or_default(),
                        ..Default::default()
                    }),
                    resolution: None,
                };
                let pending = PendingInteractionRef {
                    id: interaction_id,
                    kind: PendingInteractionKind::Question,
                    summary: title,
                };
                (card, pending)
            }
        }
    }

    /// Translates a workbench [`InteractionResolution`] into the exact Pi `extension_ui_response`
    /// payload required by Pi RPC.
    pub fn build_response(&self, resolution: &InteractionResolution) -> PiExtensionUiResponse {
        match &self.method {
            PiExtensionUiMethod::Confirm { .. } => match resolution {
                InteractionResolution::Approved { .. } => PiExtensionUiResponse::Confirmed {
                    id: self.id.clone(),
                    confirmed: true,
                },
                InteractionResolution::Rejected { .. } => PiExtensionUiResponse::Confirmed {
                    id: self.id.clone(),
                    confirmed: false,
                },
                InteractionResolution::Cancelled
                | InteractionResolution::Settled { .. }
                | InteractionResolution::Submitted { .. }
                | InteractionResolution::SubmittedMulti { .. } => {
                    PiExtensionUiResponse::Cancelled { id: self.id.clone() }
                }
            },
            PiExtensionUiMethod::Select { options } => match resolution {
                InteractionResolution::Submitted {
                    selected_options,
                    free_text,
                } => {
                    let chosen = selected_options
                        .first()
                        .and_then(|opt_id| {
                            opt_id
                                .strip_prefix("opt-")
                                .and_then(|n| n.parse::<usize>().ok())
                                .and_then(|idx| options.get(idx))
                                .cloned()
                                .or_else(|| Some(opt_id.clone()))
                        })
                        .or_else(|| {
                            free_text
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                    match chosen {
                        Some(value) => PiExtensionUiResponse::Value {
                            id: self.id.clone(),
                            value,
                        },
                        None => PiExtensionUiResponse::Cancelled { id: self.id.clone() },
                    }
                }
                InteractionResolution::Cancelled
                | InteractionResolution::Settled { .. }
                | InteractionResolution::SubmittedMulti { .. }
                | InteractionResolution::Approved { .. }
                | InteractionResolution::Rejected { .. } => {
                    PiExtensionUiResponse::Cancelled { id: self.id.clone() }
                }
            },
            PiExtensionUiMethod::Input { .. } | PiExtensionUiMethod::Editor { .. } => {
                match resolution {
                    InteractionResolution::Submitted {
                        free_text: Some(text),
                        ..
                    } => PiExtensionUiResponse::Value {
                        id: self.id.clone(),
                        value: text.clone(),
                    },
                    _ => PiExtensionUiResponse::Cancelled { id: self.id.clone() },
                }
            }
        }
    }

    /// Builds the cancellation `extension_ui_response` used during abort / teardown.
    pub fn build_cancel_response(&self) -> PiExtensionUiResponse {
        PiExtensionUiResponse::Cancelled {
            id: self.id.clone(),
        }
    }
}

/// Outbound `extension_ui_response` frame written back to Pi over NDJSON stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiExtensionUiResponse {
    Value { id: String, value: String },
    Confirmed { id: String, confirmed: bool },
    Cancelled { id: String },
}

impl PiExtensionUiResponse {
    pub fn id(&self) -> &str {
        match self {
            Self::Value { id, .. } | Self::Confirmed { id, .. } | Self::Cancelled { id } => {
                id.as_str()
            }
        }
    }

    pub fn to_wire_json(&self) -> Value {
        match self {
            Self::Value { id, value } => json!({
                "type": "extension_ui_response",
                "id": id,
                "value": value,
            }),
            Self::Confirmed { id, confirmed } => json!({
                "type": "extension_ui_response",
                "id": id,
                "confirmed": confirmed,
            }),
            Self::Cancelled { id } => json!({
                "type": "extension_ui_response",
                "id": id,
                "cancelled": true,
            }),
        }
    }
}

/// Typed inbound NDJSON events emitted by [`PiClient`].
#[derive(Debug, Clone, PartialEq)]
pub enum PiEvent {
    AgentStart,
    AgentEnd {
        stop_reason: Option<String>,
        error_message: Option<String>,
        authoritative_text: Option<String>,
        authoritative_thinking: Option<String>,
    },
    MessageStart {
        message_id: String,
    },
    TextDelta {
        message_id: String,
        delta: String,
    },
    TextEnd {
        message_id: String,
        content: Option<String>,
    },
    ThinkingDelta {
        message_id: String,
        delta: String,
    },
    ThinkingEnd {
        message_id: String,
        content: Option<String>,
    },
    MessageEnd {
        message_id: String,
        stop_reason: Option<String>,
        error_message: Option<String>,
        text: Option<String>,
        thinking: Option<String>,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: Option<String>,
        output: String,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result_text: String,
        diff_files: Vec<UnifiedDiffFile>,
        is_error: bool,
    },
    CompactionStarted {
        reason: Option<String>,
    },
    CompactionCompleted {
        outcome: PiCompactionOutcome,
        summary: Option<String>,
        error_message: Option<String>,
        tokens_before: Option<u64>,
        estimated_tokens_after: Option<u64>,
    },
    /// Turn-level boundary emitted on `turn_end` carrying optional non-zero usage tokens (`P-03`).
    TurnEnd {
        usage_tokens: Option<u64>,
    },
    /// Internal signal emitted after `set_model` succeeds so the command worker can read back
    /// `get_session_stats` and refresh the active context window (`P-03`).
    ModelChanged {
        provider: String,
        model_id: String,
        model: Option<PiNativeModel>,
    },
    /// Emitted when an inbound NDJSON frame exceeded [`MAX_NDJSON_FRAME_BYTES`] and its body had
    /// to be discarded after best-effort lifecycle header salvage (`P-01`).
    OversizedFrameSkipped {
        frame_type: Option<String>,
        total_bytes: usize,
        content_lost: bool,
    },
    /// One-shot per-turn warning emitted when an `extension_ui_request` exceeded dialog count or
    /// byte quotas and was immediately auto-cancelled (`P-01`).
    ExtensionUiLimitExceeded {
        dialog_id: String,
        reason: String,
    },
    /// Result of a bounded `get_state` idle verification scheduled after `AgentEnd` (`P-02`).
    IdleCheckResolved {
        revision: u64,
        outcome: PiIdleCheckOutcome,
    },
    /// Result of a non-blocking background `get_session_stats` refresh (`WO-093`, `B7`).
    SessionStatsResolved {
        revision: u64,
        stats: Option<PiSessionStats>,
        fallback_usage_tokens: Option<u64>,
        fallback_window_tokens: Option<u64>,
        fallback_context_usage: Option<PiContextUsage>,
    },
    ExtensionUiRequest(PiExtensionUiRequest),
    ExtensionUiNotify {
        message: String,
        level: Option<String>,
    },
    Error {
        message: String,
    },
    TransportClosed {
        reason: String,
        recent_stderr: Vec<String>,
    },
}

/// Projects a Pi tool execution invocation into the unified workbench [`ToolCallRecord`].
pub fn build_pi_tool_call_record(
    tool_call_id: &str,
    tool_name: &str,
    args: &Value,
    status: ToolStatus,
    output_text: &str,
    diff_files: Vec<UnifiedDiffFile>,
    duration_ms: Option<u64>,
) -> ToolCallRecord {
    let lower = tool_name.trim().to_ascii_lowercase();
    let path_arg = str_field(args, "path")
        .or_else(|| str_field(args, "file_path"))
        .or_else(|| str_field(args, "filePath"));
    let cmd_arg = str_field(args, "command").or_else(|| str_field(args, "cmd"));

    if matches!(lower.as_str(), "bash" | "exec" | "shell" | "run_command") || cmd_arg.is_some() {
        let command = cmd_arg.unwrap_or_else(|| tool_name.to_string());
        let line_count = (!output_text.is_empty()).then(|| output_text.lines().count());
        return ToolCallRecord {
            id: tool_call_id.to_string(),
            category: ToolCategory::Exec,
            tool_name: tool_name.to_string(),
            summary: crate::model::sanitize_single_line_summary(&command),
            status,
            line_count,
            duration_ms,
            payload: ToolPayload::Command {
                command,
                output: output_text.to_string(),
                exit_code: match status {
                    ToolStatus::Succeeded => Some(0),
                    ToolStatus::Failed => Some(1),
                    ToolStatus::Running => None,
                },
                cwd: str_field(args, "cwd"),
            },
            expanded: false,
        };
    }

    if matches!(lower.as_str(), "edit" | "write" | "patch" | "multi_edit") || !diff_files.is_empty()
    {
        let summary = if let Some(first) = diff_files.first() {
            if diff_files.len() > 1 {
                format!("{} 等 {} 个文件", first.path, diff_files.len())
            } else {
                first.path.clone()
            }
        } else if let Some(ref path) = path_arg {
            path.clone()
        } else {
            format!("Pi {tool_name}")
        };
        let payload = if !diff_files.is_empty() {
            ToolPayload::Diff { files: diff_files }
        } else {
            let detail = if !output_text.is_empty() {
                output_text.to_string()
            } else {
                serde_json::to_string_pretty(args).unwrap_or_default()
            };
            ToolPayload::Text { detail }
        };
        return ToolCallRecord {
            id: tool_call_id.to_string(),
            category: ToolCategory::Edit,
            tool_name: tool_name.to_string(),
            summary,
            status,
            line_count: None,
            duration_ms,
            payload,
            expanded: false,
        };
    }

    if matches!(
        lower.as_str(),
        "read" | "grep" | "find" | "ls" | "glob" | "search"
    ) {
        let target = path_arg
            .or_else(|| str_field(args, "pattern"))
            .or_else(|| str_field(args, "query"))
            .unwrap_or_else(|| tool_name.to_string());
        let line_count = (!output_text.is_empty()).then(|| output_text.lines().count());
        return ToolCallRecord {
            id: tool_call_id.to_string(),
            category: ToolCategory::Read,
            tool_name: tool_name.to_string(),
            summary: target.clone(),
            status,
            line_count,
            duration_ms,
            payload: ToolPayload::ReadResult {
                path: target,
                line_range: None,
                preview: output_text.to_string(),
            },
            expanded: false,
        };
    }

    let category = if lower.contains("web") || lower.contains("fetch") || lower.contains("http") {
        ToolCategory::Web
    } else {
        ToolCategory::Agent
    };
    let detail = if !output_text.is_empty() {
        output_text.to_string()
    } else if !args.is_null() {
        serde_json::to_string_pretty(args).unwrap_or_default()
    } else {
        String::new()
    };
    let line_count = (!detail.is_empty()).then(|| detail.lines().count());
    ToolCallRecord {
        id: tool_call_id.to_string(),
        category,
        tool_name: tool_name.to_string(),
        summary: path_arg.unwrap_or_else(|| tool_name.to_string()),
        status,
        line_count,
        duration_ms,
        payload: ToolPayload::Text { detail },
        expanded: false,
    }
}

type PendingRpcMap = Arc<Mutex<HashMap<String, Sender<Result<Value, HarnessError>>>>>;

#[derive(Default)]
struct PendingExtensionUiState {
    entries: HashMap<String, (PiExtensionUiRequest, usize)>,
    total_bytes: usize,
    limit_warned_in_turn: bool,
}

type PendingExtensionUiMap = Arc<Mutex<PendingExtensionUiState>>;

enum WriterCommand {
    Line(String),
    Shutdown,
}

#[derive(Clone)]
struct PiRpcCore {
    writer_tx: Arc<Mutex<Option<Sender<WriterCommand>>>>,
    pending_rpc: PendingRpcMap,
    next_id: Arc<AtomicI64>,
}

impl PiRpcCore {
    /// Spawns a non-blocking `get_session_stats` refresh on a background thread with a short
    /// timeout (3s), guarded by `turn_revision` and `shutdown_flag` so slow/unresponsive Pi
    /// runtimes never stall the `CoreWorker` main loop (`WO-093`, `B7`).
    pub(crate) fn schedule_session_stats_refresh(
        &self,
        revision: u64,
        fallback_usage_tokens: Option<u64>,
        fallback_window_tokens: Option<u64>,
        fallback_context_usage: Option<PiContextUsage>,
    ) {
        let rpc = self.rpc.clone();
        let event_tx = self.event_tx.clone();
        let turn_revision = Arc::clone(&self.turn_revision);
        let shutdown_flag = Arc::clone(&self.shutdown_flag);

        let _ = thread::Builder::new()
            .name("pi-session-stats".to_string())
            .spawn(move || {
                let is_still_current = || {
                    !shutdown_flag.load(Ordering::SeqCst)
                        && turn_revision.load(Ordering::SeqCst) == revision
                };
                if !is_still_current() {
                    return;
                }
                let stats = rpc
                    .get_session_stats_with_timeout(PI_SESSION_STATS_TIMEOUT)
                    .ok();
                if !is_still_current() {
                    return;
                }
                push_event(
                    &event_tx,
                    PiEvent::SessionStatsResolved {
                        revision,
                        stats,
                        fallback_usage_tokens,
                        fallback_window_tokens,
                        fallback_context_usage,
                    },
                );
            });
    }

    fn send_raw_line(&self, line: String) -> Result<(), HarnessError> {
        let tx = self
            .writer_tx
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| HarnessError::new("Pi RPC 写入通道已关闭"))?;
        tx.send_timeout(WriterCommand::Line(line), Duration::from_secs(5))
            .map_err(|err| HarnessError::new(format!("写入 Pi RPC 指令失败：{err}")))
    }

    fn try_send_raw_line(&self, line: String) {
        if let Some(tx) = self.writer_tx.lock().ok().and_then(|g| g.clone()) {
            let _ = tx.send_timeout(WriterCommand::Line(line), Duration::from_millis(100));
        }
    }

    fn request(
        &self,
        command: &str,
        mut payload: serde_json::Map<String, Value>,
        timeout: Duration,
    ) -> Result<Value, HarnessError> {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("wb-pi-{seq}");
        let (resp_tx, resp_rx) = flume::bounded::<Result<Value, HarnessError>>(1);
        {
            let mut map = self
                .pending_rpc
                .lock()
                .map_err(|_| HarnessError::new("Pi RPC pending map poisoned"))?;
            map.insert(id.clone(), resp_tx);
        }

        payload.insert("id".to_string(), Value::String(id.clone()));
        payload.insert("type".to_string(), Value::String(command.to_string()));
        let serialized = serde_json::to_string(&Value::Object(payload))
            .map_err(|err| HarnessError::new(format!("序列化 Pi RPC 指令失败：{err}")))?;

        if let Err(err) = self.send_raw_line(serialized) {
            if let Ok(mut map) = self.pending_rpc.lock() {
                map.remove(&id);
            }
            return Err(err);
        }

        match resp_rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(err) => {
                if let Ok(mut map) = self.pending_rpc.lock() {
                    map.remove(&id);
                }
                Err(HarnessError::new(format!(
                    "Pi RPC 指令 `{command}` 等待响应超时或连接中断：{err}"
                )))
            }
        }
    }

    fn get_state_with_timeout(&self, timeout: Duration) -> Result<PiSessionState, HarnessError> {
        let data = self.request("get_state", serde_json::Map::new(), timeout)?;
        Ok(parse_pi_session_state(data))
    }

    fn get_session_stats_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<PiSessionStats, HarnessError> {
        let data = self.request("get_session_stats", serde_json::Map::new(), timeout)?;
        let context_usage = data
            .get("contextUsage")
            .or_else(|| data.get("context_usage"))
            .and_then(parse_context_usage)
            .or_else(|| parse_context_usage(&data));
        Ok(PiSessionStats {
            context_usage,
            raw: data,
        })
    }
}

/// Non-blocking line-delimited NDJSON RPC stdio client for one `pi --mode rpc` session.
pub struct PiClient {
    process: Option<ManagedProcessTree>,
    rpc: PiRpcCore,
    event_tx: Sender<PiEvent>,
    event_rx: Receiver<PiEvent>,
    pending_extension_ui: PendingExtensionUiMap,
    turn_revision: Arc<AtomicU64>,
    settling_state: Arc<Mutex<Option<PiSettlingTurn>>>,
    compacted_tokens_after: Arc<Mutex<Option<u64>>>,
    shutdown_flag: Arc<AtomicBool>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl PiClient {
    /// Spawns a dedicated `pi --mode rpc` subprocess inside a Windows Job Object
    /// and starts independent stdio reader, writer, and stderr drain threads.
    pub fn spawn(config: &PiLaunchConfig) -> Result<Self, HarnessError> {
        let mut cmd = build_spawn_command(config);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut tree = ManagedProcessTree::spawn(&mut cmd)
            .map_err(|err| HarnessError::new(format!("启动 Pi RPC 进程失败：{err}")))?;
        let (stdin, stdout, stderr) = tree.take_stdio();
        let stdin = stdin.ok_or_else(|| HarnessError::new("failed to capture pi stdin"))?;
        let stdout = stdout.ok_or_else(|| HarnessError::new("failed to capture pi stdout"))?;

        Ok(Self::from_streams(Some(tree), stdout, stdin, stderr))
    }

    /// Constructs a [`PiClient`] over arbitrary `Read` + `Write` streams for deterministic tests.
    pub fn from_io<R, W>(reader: R, writer: W) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::from_streams(None, reader, writer, None::<std::io::Empty>)
    }

    fn from_streams<R, W, E>(
        process: Option<ManagedProcessTree>,
        reader: R,
        writer: W,
        stderr: Option<E>,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
        E: Read + Send + 'static,
    {
        let (writer_tx, writer_rx) = flume::bounded::<WriterCommand>(DEFAULT_WRITER_QUEUE_CAPACITY);
        let (event_tx, event_rx) = flume::bounded::<PiEvent>(DEFAULT_EVENT_QUEUE_CAPACITY);
        let pending_rpc: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_extension_ui: PendingExtensionUiMap =
            Arc::new(Mutex::new(PendingExtensionUiState::default()));
        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));
        let rpc = PiRpcCore {
            writer_tx: Arc::new(Mutex::new(Some(writer_tx))),
            pending_rpc: Arc::clone(&pending_rpc),
            next_id: Arc::new(AtomicI64::new(1)),
        };

        let stderr_thread = stderr.map(|err_stream| {
            let buf_ref = Arc::clone(&stderr_lines);
            thread::Builder::new()
                .name("pi-rpc-stderr".to_string())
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
                .expect("failed to spawn pi-rpc-stderr thread")
        });

        let writer_thread = thread::Builder::new()
            .name("pi-rpc-writer".to_string())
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
            .expect("failed to spawn pi-rpc-writer thread");

        let reader_rpc = rpc.clone();
        let reader_pending_ui = Arc::clone(&pending_extension_ui);
        let reader_event_tx = event_tx.clone();
        let reader_stderr = Arc::clone(&stderr_lines);
        let reader_thread = thread::Builder::new()
            .name("pi-rpc-reader".to_string())
            .spawn(move || {
                run_reader_loop(
                    reader,
                    reader_rpc,
                    reader_pending_ui,
                    reader_event_tx,
                    reader_stderr,
                );
            })
            .expect("failed to spawn pi-rpc-reader thread");

        Self {
            process,
            rpc,
            event_tx,
            event_rx,
            pending_extension_ui,
            turn_revision: Arc::new(AtomicU64::new(1)),
            settling_state: Arc::new(Mutex::new(None)),
            compacted_tokens_after: Arc::new(Mutex::new(None)),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            stderr_lines,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
            stderr_thread,
        }
    }

    pub fn event_receiver(&self) -> &Receiver<PiEvent> {
        &self.event_rx
    }

    pub fn root_pid(&self) -> Option<u32> {
        self.process.as_ref().map(ManagedProcessTree::root_pid)
    }

    pub fn alive_pids(&self) -> Vec<u32> {
        self.process
            .as_ref()
            .and_then(|p| p.alive_pids().ok())
            .unwrap_or_default()
    }

    pub fn alive_pids_result(&self) -> Result<Vec<u32>, crate::process::JobError> {
        match self.process.as_ref() {
            Some(p) => p.alive_pids(),
            None => Ok(Vec::new()),
        }
    }

    pub fn job(&self) -> Option<Arc<ProcessJob>> {
        self.process.as_ref().map(ManagedProcessTree::job)
    }

    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr_lines
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn pending_interaction_count(&self) -> usize {
        self.pending_extension_ui
            .lock()
            .map(|g| g.entries.len())
            .unwrap_or(0)
    }

    pub fn pending_interaction_bytes(&self) -> usize {
        self.pending_extension_ui
            .lock()
            .map(|g| g.total_bytes)
            .unwrap_or(0)
    }

    pub fn pending_interaction_ids(&self) -> Vec<String> {
        self.pending_extension_ui
            .lock()
            .map(|g| g.entries.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn current_revision(&self) -> u64 {
        self.turn_revision.load(Ordering::SeqCst)
    }

    /// Advances the turn revision and drops any pending settling state so stale idle-check
    /// callbacks cannot clobber a newly started or aborted turn (`P-02`).
    pub(crate) fn bump_revision(&self) -> u64 {
        let rev = self.turn_revision.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut slot) = self.settling_state.lock() {
            *slot = None;
        }
        rev
    }

    /// Advances the turn revision while retaining any active settling state (used when compaction
    /// starts or completes during settling so older in-flight `get_state` replies are invalidated).
    pub(crate) fn bump_revision_keeping_settling(&self, waiting_compaction: bool) -> Option<u64> {
        let mut slot = self.settling_state.lock().ok()?;
        let settling = slot.as_mut()?;
        let rev = self.turn_revision.fetch_add(1, Ordering::SeqCst) + 1;
        settling.revision = rev;
        settling.waiting_compaction = waiting_compaction;
        Some(rev)
    }

    pub(crate) fn begin_settling(&self, mut settling: PiSettlingTurn) -> u64 {
        let rev = self.turn_revision.fetch_add(1, Ordering::SeqCst) + 1;
        settling.revision = rev;
        if let Ok(mut slot) = self.settling_state.lock() {
            *slot = Some(settling);
        }
        rev
    }

    pub(crate) fn settling_state(&self) -> Option<PiSettlingTurn> {
        self.settling_state.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn take_settling_if_revision(&self, revision: u64) -> Option<PiSettlingTurn> {
        if self.current_revision() != revision {
            return None;
        }
        let mut slot = self.settling_state.lock().ok()?;
        if slot.as_ref().is_some_and(|s| s.revision == revision) {
            slot.take()
        } else {
            None
        }
    }

    pub(crate) fn mark_settling_waiting_compaction(&self, revision: u64) {
        if let Ok(mut slot) = self.settling_state.lock()
            && let Some(ref mut settling) = *slot
            && settling.revision == revision
        {
            settling.waiting_compaction = true;
        }
    }

    pub(crate) fn set_compacted_tokens_after(&self, tokens: Option<u64>) {
        if let Ok(mut slot) = self.compacted_tokens_after.lock() {
            *slot = tokens;
        }
    }

    pub(crate) fn compacted_tokens_after(&self) -> Option<u64> {
        self.compacted_tokens_after.lock().ok().and_then(|g| *g)
    }

    pub(crate) fn take_compacted_tokens_after(&self) -> Option<u64> {
        self.compacted_tokens_after
            .lock()
            .ok()
            .and_then(|mut g| g.take())
    }

    /// Spawns a non-blocking bounded `get_state` idle verification task that retries up to
    /// `max_retries` times with `retry_delay` spacing and self-cancels whenever `turn_revision`
    /// advances or the client shuts down (`P-02`).
    pub(crate) fn schedule_idle_check(
        &self,
        revision: u64,
        max_retries: usize,
        retry_delay: Duration,
    ) {
        let rpc = self.rpc.clone();
        let event_tx = self.event_tx.clone();
        let turn_revision = Arc::clone(&self.turn_revision);
        let shutdown_flag = Arc::clone(&self.shutdown_flag);

        let _ = thread::Builder::new()
            .name("pi-idle-check".to_string())
            .spawn(move || {
                let is_still_current = || {
                    !shutdown_flag.load(Ordering::SeqCst)
                        && turn_revision.load(Ordering::SeqCst) == revision
                };

                for attempt in 0..=max_retries {
                    if !is_still_current() {
                        return;
                    }
                    let res = rpc.get_state_with_timeout(Duration::from_secs(5));
                    if !is_still_current() {
                        return;
                    }
                    match res {
                        Ok(state) if state.is_idle() => {
                            push_event(
                                &event_tx,
                                PiEvent::IdleCheckResolved {
                                    revision,
                                    outcome: PiIdleCheckOutcome::Idle(state),
                                },
                            );
                            return;
                        }
                        Ok(state) if state.is_compacting => {
                            push_event(
                                &event_tx,
                                PiEvent::IdleCheckResolved {
                                    revision,
                                    outcome: PiIdleCheckOutcome::Compacting(state),
                                },
                            );
                            return;
                        }
                        Ok(state) => {
                            if attempt == max_retries {
                                push_event(
                                    &event_tx,
                                    PiEvent::IdleCheckResolved {
                                        revision,
                                        outcome: PiIdleCheckOutcome::StillBusy(state),
                                    },
                                );
                                return;
                            }
                        }
                        Err(err) => {
                            if attempt == max_retries {
                                push_event(
                                    &event_tx,
                                    PiEvent::IdleCheckResolved {
                                        revision,
                                        outcome: PiIdleCheckOutcome::Failed(err.message),
                                    },
                                );
                                return;
                            }
                        }
                    }

                    let deadline = Instant::now() + retry_delay;
                    while Instant::now() < deadline {
                        if !is_still_current() {
                            return;
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        thread::sleep(rem.min(Duration::from_millis(10)));
                    }
                }
            });
    }

    /// Spawns a non-blocking `get_session_stats` refresh on a background thread with a short
    /// timeout (3s), guarded by `turn_revision` and `shutdown_flag` so slow/unresponsive Pi
    /// runtimes never stall the `CoreWorker` main loop (`WO-093`, `B7`).
    pub(crate) fn schedule_session_stats_refresh(
        &self,
        revision: u64,
        fallback_usage_tokens: Option<u64>,
        fallback_window_tokens: Option<u64>,
        fallback_context_usage: Option<PiContextUsage>,
    ) {
        let rpc = self.rpc.clone();
        let event_tx = self.event_tx.clone();
        let turn_revision = Arc::clone(&self.turn_revision);
        let shutdown_flag = Arc::clone(&self.shutdown_flag);

        let _ = thread::Builder::new()
            .name("pi-session-stats".to_string())
            .spawn(move || {
                let is_still_current = || {
                    !shutdown_flag.load(Ordering::SeqCst)
                        && turn_revision.load(Ordering::SeqCst) == revision
                };
                if !is_still_current() {
                    return;
                }
                let stats = rpc
                    .get_session_stats_with_timeout(PI_SESSION_STATS_TIMEOUT)
                    .ok();
                if !is_still_current() {
                    return;
                }
                push_event(
                    &event_tx,
                    PiEvent::SessionStatsResolved {
                        revision,
                        stats,
                        fallback_usage_tokens,
                        fallback_window_tokens,
                        fallback_context_usage,
                    },
                );
            });
    }

    fn send_raw_line(&self, line: String) -> Result<(), HarnessError> {
        self.rpc.send_raw_line(line)
    }

    /// Sends one NDJSON RPC command (`{"id": "...", "type": command, ...}`) and waits for its
    /// matching `{"type": "response", "id": "..."}` frame.
    pub fn request(
        &self,
        command: &str,
        payload: serde_json::Map<String, Value>,
        timeout: Duration,
    ) -> Result<Value, HarnessError> {
        self.rpc.request(command, payload, timeout)
    }

    /// Queries the live session state (`get_state`).
    pub fn get_state(&self) -> Result<PiSessionState, HarnessError> {
        self.rpc.get_state_with_timeout(DEFAULT_RPC_TIMEOUT)
    }

    /// Queries live session statistics (`get_session_stats`) including context-window usage (`P-03`).
    pub fn get_session_stats(&self) -> Result<PiSessionStats, HarnessError> {
        self.rpc
            .get_session_stats_with_timeout(DEFAULT_RPC_TIMEOUT)
    }

    /// Fetches all models exposed by the Pi runtime (`get_available_models`).
    pub fn get_available_models(&self) -> Result<Vec<PiNativeModel>, HarnessError> {
        let data = self.request(
            "get_available_models",
            serde_json::Map::new(),
            DEFAULT_RPC_TIMEOUT,
        )?;
        let models = data
            .get("models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(parse_pi_native_model)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(models)
    }

    /// Fetches available thinking levels (`get_available_thinking_levels`).
    ///
    /// Returns `Ok(None)` when the Pi runtime predates this command (`Unknown command`).
    pub fn get_available_thinking_levels(&self) -> Result<Option<Vec<String>>, HarnessError> {
        match self.request(
            "get_available_thinking_levels",
            serde_json::Map::new(),
            DEFAULT_RPC_TIMEOUT,
        ) {
            Ok(data) => {
                let levels = data
                    .get("levels")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Ok(Some(levels))
            }
            Err(err)
                if err
                    .message
                    .to_ascii_lowercase()
                    .contains("unknown command") =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// Reads the live session entry tree (`get_entries`).
    pub fn get_entries(&self) -> Result<PiSessionHistory, HarnessError> {
        let data = self.request("get_entries", serde_json::Map::new(), DEFAULT_RPC_TIMEOUT)?;
        let entries = data
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let leaf_id = str_field(&data, "leafId");
        Ok(PiSessionHistory { entries, leaf_id })
    }

    /// Clones the currently loaded active branch into a brand-new Pi JSONL v3 session file via
    /// native `clone` RPC (`V3-19`), then queries `get_state` to resolve the newly created
    /// `sessionId` and `sessionFile` without modifying the original JSONL file.
    pub fn clone_session(&self) -> Result<PiCloneResult, HarnessError> {
        let data = self.request("clone", serde_json::Map::new(), DEFAULT_RPC_TIMEOUT)?;
        let cancelled = data
            .get("cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if cancelled {
            return Ok(PiCloneResult {
                cancelled: true,
                session_id: None,
                session_file: None,
                raw: data,
            });
        }
        let state = self.get_state()?;
        let session_id = (!state.session_id.trim().is_empty()).then_some(state.session_id);
        Ok(PiCloneResult {
            cancelled: false,
            session_id,
            session_file: state.session_file,
            raw: data,
        })
    }

    /// Forks from a specific user message `entryId` on the active branch via native Pi `fork` RPC
    /// (`V3-19`), then queries `get_state` to resolve the newly created `sessionId` and
    /// `sessionFile` without modifying the original JSONL file.
    pub fn fork_session(&self, entry_id: &str) -> Result<PiForkResult, HarnessError> {
        let trimmed = entry_id.trim();
        if trimmed.is_empty() {
            return Err(HarnessError::new("Pi fork 需要非空的 entryId"));
        }
        let mut payload = serde_json::Map::new();
        payload.insert("entryId".to_string(), Value::String(trimmed.to_string()));
        let data = self.request("fork", payload, DEFAULT_RPC_TIMEOUT)?;
        let cancelled = data
            .get("cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = str_field(&data, "text");
        if cancelled {
            return Ok(PiForkResult {
                text,
                cancelled: true,
                session_id: None,
                session_file: None,
                raw: data,
            });
        }
        let state = self.get_state()?;
        let session_id = (!state.session_id.trim().is_empty()).then_some(state.session_id);
        Ok(PiForkResult {
            text,
            cancelled: false,
            session_id,
            session_file: state.session_file,
            raw: data,
        })
    }

    /// Starts a new prompt turn (`prompt`).
    pub fn prompt(&self, message: &str) -> Result<(), HarnessError> {
        self.prompt_with_images(message, &[])
    }

    /// Starts a new prompt turn (`prompt`) with optional Pi RPC `images` payload (`V3-14`).
    pub fn prompt_with_images(
        &self,
        message: &str,
        images: &[PiImageContent],
    ) -> Result<(), HarnessError> {
        if message.trim().is_empty() && images.is_empty() {
            return Err(HarnessError::new("Pi prompt 不能为空（既无正文也无图片附件）"));
        }
        let mut payload = serde_json::Map::new();
        payload.insert("message".to_string(), Value::String(message.to_string()));
        if !images.is_empty() {
            payload.insert(
                "images".to_string(),
                Value::Array(build_pi_images_payload(images)?),
            );
        }
        self.bump_revision();
        let _ = self.request("prompt", payload, DEFAULT_RPC_TIMEOUT)?;
        Ok(())
    }

    /// Injects a steering message into an active turn (`steer`).
    pub fn steer(&self, message: &str) -> Result<PiSteerResult, HarnessError> {
        self.steer_with_images(message, &[])
    }

    /// Injects a steering message with optional Pi RPC `images` payload into an active turn (`V3-14`).
    pub fn steer_with_images(
        &self,
        message: &str,
        images: &[PiImageContent],
    ) -> Result<PiSteerResult, HarnessError> {
        if message.trim().is_empty() && images.is_empty() {
            return Err(HarnessError::new("Pi steer 消息不能为空（既无正文也无图片附件）"));
        }
        let mut payload = serde_json::Map::new();
        payload.insert("message".to_string(), Value::String(message.to_string()));
        if !images.is_empty() {
            payload.insert(
                "images".to_string(),
                Value::Array(build_pi_images_payload(images)?),
            );
        }
        self.bump_revision();
        let data = self.request("steer", payload, DEFAULT_RPC_TIMEOUT)?;
        let disposition = str_field(&data, "disposition");
        Ok(PiSteerResult {
            disposition,
            raw: data,
        })
    }

    /// Aborts the currently executing turn (`abort`).
    pub fn abort(&self) -> Result<(), HarnessError> {
        self.bump_revision();
        let _ = self.request("abort", serde_json::Map::new(), Duration::from_secs(10))?;
        Ok(())
    }

    /// Switches the active model (`set_model`).
    pub fn set_model(
        &self,
        provider: &str,
        model_id: &str,
    ) -> Result<Option<PiNativeModel>, HarnessError> {
        let mut payload = serde_json::Map::new();
        payload.insert("provider".to_string(), Value::String(provider.to_string()));
        payload.insert("modelId".to_string(), Value::String(model_id.to_string()));
        let data = self.request("set_model", payload, DEFAULT_RPC_TIMEOUT)?;
        let parsed =
            parse_pi_native_model(&data).or_else(|| data.get("model").and_then(parse_pi_native_model));
        push_event(
            &self.event_tx,
            PiEvent::ModelChanged {
                provider: provider.to_string(),
                model_id: model_id.to_string(),
                model: parsed.clone(),
            },
        );
        Ok(parsed)
    }

    /// Switches the active thinking level (`set_thinking_level`).
    pub fn set_thinking_level(&self, level: &str) -> Result<(), HarnessError> {
        let mut payload = serde_json::Map::new();
        payload.insert("level".to_string(), Value::String(level.to_string()));
        let _ = self.request("set_thinking_level", payload, DEFAULT_RPC_TIMEOUT)?;
        Ok(())
    }

    /// Atomically consumes a pending `extension_ui_request` by `response.id()` and writes its
    /// `extension_ui_response` NDJSON frame strictly once.
    ///
    /// Returns `Ok(true)` if the response was written, or `Ok(false)` if the request was already
    /// answered/cancelled/settled (preventing duplicate wire replies).
    pub fn respond_extension_ui(
        &self,
        response: PiExtensionUiResponse,
    ) -> Result<bool, HarnessError> {
        let removed = {
            let mut state = self
                .pending_extension_ui
                .lock()
                .map_err(|_| HarnessError::new("Pi pending_extension_ui lock poisoned"))?;
            let removed = state.entries.remove(response.id());
            if let Some((_, bytes)) = &removed {
                state.total_bytes = state.total_bytes.saturating_sub(*bytes);
            }
            removed
        };
        if removed.is_none() {
            return Ok(false);
        }

        let serialized = serde_json::to_string(&response.to_wire_json())
            .map_err(|err| HarnessError::new(format!("序列化 extension_ui_response 失败：{err}")))?;
        self.send_raw_line(serialized)?;
        Ok(true)
    }

    /// Atomically drains every outstanding blocking `extension_ui_request` and writes a single
    /// `cancelled: true` response for each (used on `StopTurn` / `abort`, turn end, and graceful shutdown).
    pub fn cancel_all_pending_extension_ui(&self) -> Vec<String> {
        let drained: Vec<PiExtensionUiRequest> = {
            let Ok(mut state) = self.pending_extension_ui.lock() else {
                return Vec::new();
            };
            state.total_bytes = 0;
            state.limit_warned_in_turn = false;
            state.entries.drain().map(|(_, (req, _))| req).collect()
        };
        let mut cancelled_ids = Vec::with_capacity(drained.len());
        for req in drained {
            let wire = req.build_cancel_response().to_wire_json();
            if let Ok(line) = serde_json::to_string(&wire) {
                let _ = self.send_raw_line(line);
            }
            cancelled_ids.push(req.id);
        }
        cancelled_ids
    }

    /// Clears pending extension UI entries without writing to stdin (e.g. after transport EOF).
    pub fn clear_pending_extension_ui(&self) -> usize {
        self.pending_extension_ui
            .lock()
            .map(|mut state| {
                let n = state.entries.len();
                state.entries.clear();
                state.total_bytes = 0;
                state.limit_warned_in_turn = false;
                n
            })
            .unwrap_or(0)
    }

    /// Gracefully cancels pending UI requests, closes stdin, tears down the Windows Job Object
    /// process tree with zero survivors, and joins all stdio threads without writer deadlock.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<(), HarnessError> {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.bump_revision();
        let _ = self.cancel_all_pending_extension_ui();

        let taken_tx = self
            .rpc
            .writer_tx
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(tx) = taken_tx {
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
                tree.terminate_and_wait(timeout)
            };
            if let Err(err) = res {
                proc_err = Some(HarnessError::new(format!(
                    "终止 Pi RPC Job Object 进程树失败：{err}"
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

        if let Some(err) = proc_err {
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for PiClient {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_secs(2));
    }
}

pub(crate) fn build_spawn_command(config: &PiLaunchConfig) -> Command {
    let mut cmd = {
        #[cfg(windows)]
        {
            let is_batch_shim = config
                .program
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
                });
            if is_batch_shim {
                let mut cmd = Command::new("cmd.exe");
                cmd.arg("/d")
                    .arg("/v:off")
                    .arg("/c")
                    .arg(&config.program)
                    .args(&config.args);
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
    apply_sanitized_harness_env(&mut cmd, &config.env);
    cmd
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BoundedLine {
    Eof,
    Complete(String),
    Oversized {
        prefix: String,
        total_bytes: usize,
    },
}

/// Reads one newline-delimited frame under a strict byte ceiling (`max_bytes`).
///
/// When a single line exceeds `max_bytes`, the large buffer is dropped immediately (retaining at
/// most `prefix_cap` leading bytes for lifecycle header salvage) and all remaining bytes up to the
/// next `\n` or EOF are safely drained without OOM or stalling subsequent lines (`P-01`).
pub(crate) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    prefix_cap: usize,
) -> std::io::Result<BoundedLine> {
    let mut buf: Vec<u8> = Vec::new();
    let mut oversized = false;
    let mut total_bytes: usize = 0;

    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            if total_bytes == 0 {
                return Ok(BoundedLine::Eof);
            }
            if oversized {
                return Ok(BoundedLine::Oversized {
                    prefix: String::from_utf8_lossy(&buf).into_owned(),
                    total_bytes,
                });
            }
            return Ok(BoundedLine::Complete(
                String::from_utf8_lossy(&buf).into_owned(),
            ));
        }

        let newline_pos = available.iter().position(|&b| b == b'\n');
        let chunk_len = newline_pos.map_or(available.len(), |pos| pos + 1);
        let chunk = &available[..chunk_len];
        total_bytes = total_bytes.saturating_add(chunk_len);

        if !oversized {
            if buf.len().saturating_add(chunk_len) <= max_bytes {
                buf.extend_from_slice(chunk);
            } else {
                oversized = true;
                if buf.len() < prefix_cap {
                    let need = prefix_cap - buf.len();
                    let take = need.min(chunk.len());
                    buf.extend_from_slice(&chunk[..take]);
                } else if buf.len() > prefix_cap {
                    buf.truncate(prefix_cap);
                }
                buf.shrink_to_fit();
            }
        }

        reader.consume(chunk_len);

        if newline_pos.is_some() {
            if oversized {
                return Ok(BoundedLine::Oversized {
                    prefix: String::from_utf8_lossy(&buf).into_owned(),
                    total_bytes,
                });
            }
            return Ok(BoundedLine::Complete(
                String::from_utf8_lossy(&buf).into_owned(),
            ));
        }
    }
}

/// Extracts a JSON string value for `"key": "..."` from a potentially truncated JSON prefix.
fn extract_json_string_field_in_prefix(prefix: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let bytes = prefix.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = prefix[search_from..].find(&needle) {
        let mut idx = search_from + rel + needle.len();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b':' {
            search_from = search_from + rel + needle.len();
            continue;
        }
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b'"' {
            return None;
        }
        idx += 1;
        let start = idx;
        let mut escaped = false;
        let mut has_escape = false;
        while idx < bytes.len() {
            let b = bytes[idx];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
                has_escape = true;
            } else if b == b'"' {
                let raw_slice = &prefix[start..idx];
                if !has_escape {
                    return Some(raw_slice.to_string());
                }
                let quoted = format!("\"{raw_slice}\"");
                if let Ok(decoded) = serde_json::from_str::<String>(&quoted) {
                    return Some(decoded);
                }
                return Some(raw_slice.to_string());
            }
            idx += 1;
        }
        return None;
    }
    None
}

/// Extracts a JSON boolean value for `"key": true|false` from a potentially truncated JSON prefix.
fn extract_json_bool_field_in_prefix(prefix: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\"");
    let bytes = prefix.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = prefix[search_from..].find(&needle) {
        let mut idx = search_from + rel + needle.len();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b':' {
            search_from = search_from + rel + needle.len();
            continue;
        }
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        let rest = &prefix[idx..];
        if rest.starts_with("true")
            && rest
                .as_bytes()
                .get(4)
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
        {
            return Some(true);
        }
        if rest.starts_with("false")
            && rest
                .as_bytes()
                .get(5)
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
        {
            return Some(false);
        }
        return None;
    }
    None
}

/// Attempts to salvage lifecycle headers from the leading prefix of an oversized Pi NDJSON frame
/// (`P-01`), preserving tool/message/turn/agent/compaction lifecycle transitions while marking
/// `content_lost = true` so the UI can notify the user that oversized content was skipped.
pub fn salvage_oversized_pi_frame(prefix: &str) -> OversizedFrameSalvage {
    let trimmed = prefix.trim_start();
    let frame_type = extract_json_string_field_in_prefix(trimmed, "type");
    let Some(ref ft) = frame_type else {
        return OversizedFrameSalvage {
            frame_type: None,
            head: None,
            content_lost: true,
        };
    };

    let head = match ft.as_str() {
        "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
            let tool_call_id = extract_json_string_field_in_prefix(trimmed, "toolCallId")
                .or_else(|| extract_json_string_field_in_prefix(trimmed, "id"));
            let tool_name = extract_json_string_field_in_prefix(trimmed, "toolName")
                .or_else(|| extract_json_string_field_in_prefix(trimmed, "name"));
            match (tool_call_id, tool_name) {
                (Some(call_id), Some(name)) => {
                    let mut map = serde_json::Map::new();
                    map.insert("type".to_string(), Value::String(ft.clone()));
                    map.insert("toolCallId".to_string(), Value::String(call_id));
                    map.insert("toolName".to_string(), Value::String(name));
                    if ft == "tool_execution_end" {
                        let is_err = extract_json_bool_field_in_prefix(trimmed, "isError")
                            .unwrap_or(false);
                        map.insert("isError".to_string(), Value::Bool(is_err));
                    }
                    Some(Value::Object(map))
                }
                _ => None,
            }
        }
        "message_start" | "message_end" => {
            let role = extract_json_string_field_in_prefix(trimmed, "role")
                .unwrap_or_else(|| "assistant".to_string());
            let mut msg = serde_json::Map::new();
            msg.insert("role".to_string(), Value::String(role));
            if let Some(id) = extract_json_string_field_in_prefix(trimmed, "id")
                .or_else(|| extract_json_string_field_in_prefix(trimmed, "responseId"))
            {
                msg.insert("id".to_string(), Value::String(id));
            }
            if ft == "message_end" {
                if let Some(stop_reason) =
                    extract_json_string_field_in_prefix(trimmed, "stopReason")
                {
                    msg.insert("stopReason".to_string(), Value::String(stop_reason));
                }
                if let Some(err_msg) =
                    extract_json_string_field_in_prefix(trimmed, "errorMessage")
                {
                    msg.insert("errorMessage".to_string(), Value::String(err_msg));
                }
                msg.insert("content".to_string(), Value::Array(Vec::new()));
            }
            Some(json!({
                "type": ft,
                "message": Value::Object(msg),
            }))
        }
        "turn_end" | "agent_end" | "agent_settled" => Some(json!({ "type": ft })),
        "compaction_end" | "compaction.completed" | "auto_compaction_end" => {
            let mut map = serde_json::Map::new();
            map.insert("type".to_string(), Value::String(ft.clone()));
            if let Some(outcome) = extract_json_string_field_in_prefix(trimmed, "outcome") {
                map.insert("outcome".to_string(), Value::String(outcome));
            }
            if let Some(aborted) = extract_json_bool_field_in_prefix(trimmed, "aborted") {
                map.insert("aborted".to_string(), Value::Bool(aborted));
            }
            Some(Value::Object(map))
        }
        "auto_retry_end" => {
            let success = extract_json_bool_field_in_prefix(trimmed, "success").unwrap_or(false);
            Some(json!({ "type": ft, "success": success }))
        }
        _ => None,
    };

    OversizedFrameSalvage {
        frame_type,
        head,
        content_lost: true,
    }
}

fn send_dialog_cancelled_and_warn(
    rpc: &PiRpcCore,
    pending_extension_ui: &PendingExtensionUiMap,
    event_tx: &Sender<PiEvent>,
    raw_id: Value,
    dialog_id_str: String,
    reason: String,
) {
    let cancel_frame = json!({
        "type": "extension_ui_response",
        "id": raw_id,
        "cancelled": true,
    });
    if let Ok(line) = serde_json::to_string(&cancel_frame) {
        rpc.try_send_raw_line(line);
    }

    let should_warn = pending_extension_ui
        .lock()
        .ok()
        .map(|mut guard| {
            if guard.limit_warned_in_turn {
                false
            } else {
                guard.limit_warned_in_turn = true;
                true
            }
        })
        .unwrap_or(true);
    if should_warn {
        push_event(
            event_tx,
            PiEvent::ExtensionUiLimitExceeded {
                dialog_id: dialog_id_str,
                reason,
            },
        );
    }
}

fn run_reader_loop<R: Read>(
    reader: R,
    rpc: PiRpcCore,
    pending_extension_ui: PendingExtensionUiMap,
    event_tx: Sender<PiEvent>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
) {
    run_reader_loop_with_max_frame_bytes(
        reader,
        rpc,
        pending_extension_ui,
        event_tx,
        stderr_lines,
        MAX_NDJSON_FRAME_BYTES,
    );
}

fn run_reader_loop_with_max_frame_bytes<R: Read>(
    reader: R,
    rpc: PiRpcCore,
    pending_extension_ui: PendingExtensionUiMap,
    event_tx: Sender<PiEvent>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    max_frame_bytes: usize,
) {
    let mut br = BufReader::new(reader);
    let mut state = ReaderProjectionState::default();

    let close_reason = loop {
        match read_bounded_line(&mut br, max_frame_bytes, MAX_OVERSIZED_PREFIX_BYTES) {
            Ok(BoundedLine::Eof) => break "Pi RPC stdout reached EOF".to_string(),
            Ok(BoundedLine::Complete(line)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let raw_frame_bytes = trimmed.len();
                let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                handle_inbound_frame(
                    value,
                    raw_frame_bytes,
                    &rpc,
                    &pending_extension_ui,
                    &event_tx,
                    &mut state,
                );
            }
            Ok(BoundedLine::Oversized {
                prefix,
                total_bytes,
            }) => {
                let salvage = salvage_oversized_pi_frame(&prefix);
                match salvage.frame_type.as_deref() {
                    Some("response") => {
                        if let Some(id) = extract_json_string_field_in_prefix(&prefix, "id") {
                            let sender = rpc
                                .pending_rpc
                                .lock()
                                .ok()
                                .and_then(|mut map| map.remove(&id));
                            if let Some(tx) = sender {
                                let _ = tx.send(Err(HarnessError::new(format!(
                                    "Pi RPC 响应帧过大（{total_bytes} 字节，超出上限 {max_frame_bytes} 字节），已安全跳过"
                                ))));
                            }
                        }
                    }
                    Some("extension_ui_request") => {
                        let method = extract_json_string_field_in_prefix(&prefix, "method");
                        let is_decoration = method.as_deref().is_some_and(is_decoration_ui_method);
                        if !is_decoration
                            && let Some(id) = extract_json_string_field_in_prefix(&prefix, "id")
                        {
                            send_dialog_cancelled_and_warn(
                                &rpc,
                                &pending_extension_ui,
                                &event_tx,
                                Value::String(id.clone()),
                                id,
                                format!(
                                    "单条扩展对话框过大（{total_bytes} 字节，超出 {MAX_PENDING_DIALOG_BYTES} 字节上限），已自动取消"
                                ),
                            );
                        }
                    }
                    _ => {
                        if let Some(head) = salvage.head {
                            handle_inbound_frame(
                                head,
                                prefix.len(),
                                &rpc,
                                &pending_extension_ui,
                                &event_tx,
                                &mut state,
                            );
                        }
                    }
                }
                push_event(
                    &event_tx,
                    PiEvent::OversizedFrameSkipped {
                        frame_type: salvage.frame_type,
                        total_bytes,
                        content_lost: salvage.content_lost,
                    },
                );
            }
            Err(err) => break format!("Pi RPC stdout read error: {err}"),
        }
    };

    if let Ok(mut map) = rpc.pending_rpc.lock() {
        for (_, tx) in map.drain() {
            let _ = tx.send(Err(HarnessError::new(format!(
                "Pi RPC 连接已关闭：{close_reason}"
            ))));
        }
    }
    if let Ok(mut ui_state) = pending_extension_ui.lock() {
        ui_state.entries.clear();
        ui_state.total_bytes = 0;
        ui_state.limit_warned_in_turn = false;
    }

    let recent_stderr = stderr_lines
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default();
    let _ = event_tx.send(PiEvent::TransportClosed {
        reason: close_reason,
        recent_stderr,
    });
}

fn is_decoration_ui_method(method: &str) -> bool {
    matches!(
        method,
        "notify" | "setStatus" | "setWidget" | "setTitle" | "setEditorText" | "set_editor_text"
    )
}

#[derive(Default)]
struct ReaderProjectionState {
    active_message_id: Option<String>,
    tool_args_by_id: HashMap<String, Value>,
    tool_names_by_id: HashMap<String, String>,
}

impl ReaderProjectionState {
    fn next_message_id(&mut self, explicit: Option<String>) -> String {
        if let Some(id) = explicit.filter(|s| !s.trim().is_empty()) {
            self.active_message_id = Some(id.clone());
            return id;
        }
        let epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let seq = PI_MESSAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("pi-msg-{epoch_ms:x}-{seq}");
        self.active_message_id = Some(id.clone());
        id
    }

    fn current_or_next_message_id(&mut self) -> String {
        if let Some(ref existing) = self.active_message_id {
            existing.clone()
        } else {
            self.next_message_id(None)
        }
    }
}

fn handle_inbound_frame(
    value: Value,
    raw_frame_bytes: usize,
    rpc: &PiRpcCore,
    pending_extension_ui: &PendingExtensionUiMap,
    event_tx: &Sender<PiEvent>,
    state: &mut ReaderProjectionState,
) {
    let Some(frame_type) = str_field(&value, "type") else {
        return;
    };

    if frame_type == "response" {
        if let Some(id) = str_field(&value, "id") {
            let sender = rpc
                .pending_rpc
                .lock()
                .ok()
                .and_then(|mut map| map.remove(&id));
            if let Some(tx) = sender {
                let success = value
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if success {
                    let data = value.get("data").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(data));
                } else {
                    let err_msg = str_field(&value, "error")
                        .unwrap_or_else(|| "Pi RPC command failed".to_string());
                    let _ = tx.send(Err(HarnessError::new(err_msg)));
                }
            }
        }
        return;
    }

    match frame_type.as_str() {
        "agent_start" => {
            state.active_message_id = None;
            if let Ok(mut ui_state) = pending_extension_ui.lock() {
                ui_state.limit_warned_in_turn = false;
            }
            push_event(event_tx, PiEvent::AgentStart);
        }
        "agent_end" | "agent_settled" => {
            let (stop_reason, error_message, auth_text, auth_thinking) =
                extract_agent_end_summary(&value);
            state.active_message_id = None;
            state.tool_args_by_id.clear();
            state.tool_names_by_id.clear();
            push_event(
                event_tx,
                PiEvent::AgentEnd {
                    stop_reason,
                    error_message,
                    authoritative_text: auth_text,
                    authoritative_thinking: auth_thinking,
                },
            );
        }
        "message_start" => {
            let msg = value.get("message");
            let role = msg.and_then(|m| str_field(m, "role"));
            if role.as_deref() == Some("assistant") || role.is_none() {
                let explicit_id = msg
                    .and_then(|m| str_field(m, "id").or_else(|| str_field(m, "responseId")));
                let message_id = state.next_message_id(explicit_id);
                push_event(event_tx, PiEvent::MessageStart { message_id });
            }
        }
        "message_update" => {
            let Some(evt) = value.get("assistantMessageEvent") else {
                return;
            };
            let Some(evt_type) = str_field(evt, "type") else {
                return;
            };
            let message_id = state.current_or_next_message_id();
            match evt_type.as_str() {
                "text_delta" | "text" | "content_block_delta" => {
                    if let Some(delta) = extract_delta_text(evt) {
                        push_event(event_tx, PiEvent::TextDelta { message_id, delta });
                    }
                }
                "text_end" => {
                    let content = str_field(evt, "content").or_else(|| str_field(evt, "text"));
                    push_event(event_tx, PiEvent::TextEnd { message_id, content });
                }
                "thinking_delta" | "reasoning_delta" | "thought_delta" | "thinking"
                | "reasoning" => {
                    if let Some(delta) = extract_thinking_delta(evt) {
                        push_event(event_tx, PiEvent::ThinkingDelta { message_id, delta });
                    }
                }
                "thinking_end" | "reasoning_end" | "thought_end" => {
                    let content =
                        str_field(evt, "content").or_else(|| str_field(evt, "thinking"));
                    push_event(event_tx, PiEvent::ThinkingEnd { message_id, content });
                }
                "error" => {
                    let msg = evt
                        .get("error")
                        .and_then(|e| str_field(e, "errorMessage").or_else(|| str_field(e, "message")))
                        .or_else(|| str_field(evt, "errorMessage"))
                        .or_else(|| str_field(evt, "message"))
                        .unwrap_or_else(|| "Pi 流式响应发生错误".to_string());
                    push_event(event_tx, PiEvent::Error { message: msg });
                }
                _ => {}
            }
        }
        "message_end" | "turn_end" => {
            let msg = value.get("message");
            if let Some(msg) = msg {
                let role = str_field(msg, "role");
                if role.as_deref() == Some("assistant") || role.is_none() {
                    let message_id = state.current_or_next_message_id();
                    let stop_reason = str_field(msg, "stopReason");
                    let error_message = str_field(msg, "errorMessage");
                    let (text, thinking) = extract_assistant_message_blocks(msg);
                    push_event(
                        event_tx,
                        PiEvent::MessageEnd {
                            message_id,
                            stop_reason,
                            error_message,
                            text,
                            thinking,
                        },
                    );
                }
            }
            if frame_type == "turn_end" {
                let usage_tokens = value
                    .get("usage")
                    .and_then(parse_pi_message_usage_total)
                    .or_else(|| {
                        msg.and_then(|m| m.get("usage"))
                            .and_then(parse_pi_message_usage_total)
                    });
                push_event(event_tx, PiEvent::TurnEnd { usage_tokens });
            }
        }
        "tool_execution_start" => {
            let tool_call_id = str_field(&value, "toolCallId")
                .or_else(|| str_field(&value, "id"))
                .unwrap_or_else(|| "pi-tool-unknown".to_string());
            let tool_name = str_field(&value, "toolName")
                .or_else(|| str_field(&value, "name"))
                .unwrap_or_else(|| "tool".to_string());
            let args = value.get("args").cloned().unwrap_or(Value::Null);
            state
                .tool_args_by_id
                .insert(tool_call_id.clone(), args.clone());
            state
                .tool_names_by_id
                .insert(tool_call_id.clone(), tool_name.clone());
            push_event(
                event_tx,
                PiEvent::ToolExecutionStart {
                    tool_call_id,
                    tool_name,
                    args,
                },
            );
        }
        "tool_execution_update" => {
            let tool_call_id = str_field(&value, "toolCallId")
                .or_else(|| str_field(&value, "id"))
                .unwrap_or_else(|| "pi-tool-unknown".to_string());
            let tool_name = str_field(&value, "toolName")
                .or_else(|| state.tool_names_by_id.get(&tool_call_id).cloned());
            let output = value
                .get("partialResult")
                .or_else(|| value.get("result"))
                .map(extract_tool_output_text)
                .unwrap_or_default();
            push_event(
                event_tx,
                PiEvent::ToolExecutionUpdate {
                    tool_call_id,
                    tool_name,
                    output,
                },
            );
        }
        "tool_execution_end" => {
            let tool_call_id = str_field(&value, "toolCallId")
                .or_else(|| str_field(&value, "id"))
                .unwrap_or_else(|| "pi-tool-unknown".to_string());
            let tool_name = str_field(&value, "toolName")
                .or_else(|| state.tool_names_by_id.remove(&tool_call_id))
                .unwrap_or_else(|| "tool".to_string());
            let args = state
                .tool_args_by_id
                .remove(&tool_call_id)
                .unwrap_or(Value::Null);
            let is_error = value
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result_val = value.get("result").unwrap_or(&Value::Null);
            let result_text = extract_tool_output_text(result_val);
            let diff_files = extract_pi_tool_diff_files(&tool_name, &args, result_val, !is_error);
            push_event(
                event_tx,
                PiEvent::ToolExecutionEnd {
                    tool_call_id,
                    tool_name,
                    result_text,
                    diff_files,
                    is_error,
                },
            );
        }
        "compaction_start" | "compaction.started" | "auto_compaction_start" => {
            let reason = str_field(&value, "reason");
            push_event(event_tx, PiEvent::CompactionStarted { reason });
        }
        "compaction_end" | "compaction.completed" | "auto_compaction_end" => {
            let outcome = match str_field(&value, "outcome").as_deref() {
                Some("aborted") => PiCompactionOutcome::Aborted,
                Some("failed") | Some("error") => PiCompactionOutcome::Failed,
                Some("completed") | Some("ok") => PiCompactionOutcome::Completed,
                _ => {
                    if value.get("aborted").and_then(Value::as_bool) == Some(true) {
                        PiCompactionOutcome::Aborted
                    } else if str_field(&value, "errorMessage").is_some() {
                        PiCompactionOutcome::Failed
                    } else {
                        PiCompactionOutcome::Completed
                    }
                }
            };
            let result_obj = value.get("result");
            let summary = result_obj
                .and_then(|r| str_field(r, "summary"))
                .or_else(|| str_field(&value, "summary"));
            let error_message = str_field(&value, "errorMessage")
                .or_else(|| str_field(&value, "error"));
            let tokens_before = result_obj
                .and_then(|r| u64_field(r, "tokensBefore").or_else(|| u64_field(r, "tokens_before")))
                .or_else(|| {
                    u64_field(&value, "tokensBefore").or_else(|| u64_field(&value, "tokens_before"))
                });
            let estimated_tokens_after = result_obj
                .and_then(|r| {
                    u64_field(r, "estimatedTokensAfter")
                        .or_else(|| u64_field(r, "estimated_tokens_after"))
                        .or_else(|| u64_field(r, "tokensAfter"))
                })
                .or_else(|| {
                    u64_field(&value, "estimatedTokensAfter")
                        .or_else(|| u64_field(&value, "estimated_tokens_after"))
                        .or_else(|| u64_field(&value, "tokensAfter"))
                });
            push_event(
                event_tx,
                PiEvent::CompactionCompleted {
                    outcome,
                    summary,
                    error_message,
                    tokens_before,
                    estimated_tokens_after,
                },
            );
        }
        "extension_ui_request" => {
            let Some(method) = str_field(&value, "method") else {
                return;
            };
            if method == "notify" {
                let message = str_field(&value, "message")
                    .or_else(|| str_field(&value, "title"))
                    .unwrap_or_default();
                if !message.is_empty() {
                    let level = str_field(&value, "notifyType").or_else(|| str_field(&value, "level"));
                    push_event(event_tx, PiEvent::ExtensionUiNotify { message, level });
                }
                return;
            }
            if is_decoration_ui_method(&method) {
                return;
            }
            let raw_id_val = value.get("id").cloned();
            let id_str = raw_id_val.as_ref().and_then(value_id_to_string);
            if raw_frame_bytes > MAX_PENDING_DIALOG_BYTES {
                if let (Some(raw_id), Some(dialog_id)) = (raw_id_val, id_str) {
                    send_dialog_cancelled_and_warn(
                        rpc,
                        pending_extension_ui,
                        event_tx,
                        raw_id,
                        dialog_id,
                        format!(
                            "单条扩展对话框过大（{raw_frame_bytes} 字节，超出 {MAX_PENDING_DIALOG_BYTES} 字节上限），已自动取消"
                        ),
                    );
                }
                return;
            }
            let Some(req) = parse_blocking_extension_ui_request(&value, &method) else {
                if let Some(raw_id) = raw_id_val
                    && let Ok(line) = serde_json::to_string(&json!({
                        "type": "extension_ui_response",
                        "id": raw_id,
                        "cancelled": true,
                    }))
                {
                    rpc.try_send_raw_line(line);
                }
                return;
            };
            let rejection_reason: Option<String> = {
                match pending_extension_ui.lock() {
                    Ok(mut ui_state) => {
                        if ui_state.entries.contains_key(&req.id) {
                            Some(format!("扩展对话框 ID `{}` 重复挂起，已自动取消", req.id))
                        } else if ui_state.entries.len() >= MAX_PENDING_DIALOGS {
                            Some(format!(
                                "挂起扩展对话框数量已达上限（{MAX_PENDING_DIALOGS} 个），新请求已自动取消"
                            ))
                        } else if ui_state.total_bytes.saturating_add(raw_frame_bytes)
                            > MAX_PENDING_DIALOG_BYTES
                        {
                            Some(format!(
                                "挂起扩展对话框总字节数超出上限（{MAX_PENDING_DIALOG_BYTES} 字节），新请求已自动取消"
                            ))
                        } else {
                            // Register BEFORE emitting event so caller can respond immediately without race.
                            ui_state.total_bytes =
                                ui_state.total_bytes.saturating_add(raw_frame_bytes);
                            ui_state
                                .entries
                                .insert(req.id.clone(), (req.clone(), raw_frame_bytes));
                            None
                        }
                    }
                    Err(_) => Some("Pi pending_extension_ui 锁异常，已自动取消".to_string()),
                }
            };
            if let Some(reason) = rejection_reason {
                let raw_id = raw_id_val.unwrap_or_else(|| Value::String(req.id.clone()));
                send_dialog_cancelled_and_warn(
                    rpc,
                    pending_extension_ui,
                    event_tx,
                    raw_id,
                    req.id,
                    reason,
                );
                return;
            }
            push_event(event_tx, PiEvent::ExtensionUiRequest(req));
        }
        "extension_error" | "error" => {
            let message = str_field(&value, "error")
                .or_else(|| str_field(&value, "message"))
                .unwrap_or_else(|| "Pi 运行时报告未知错误".to_string());
            push_event(event_tx, PiEvent::Error { message });
        }
        _ => {}
    }
}

fn push_event(event_tx: &Sender<PiEvent>, event: PiEvent) {
    match event_tx.try_send(event) {
        Ok(()) => {}
        Err(TrySendError::Full(ev)) => {
            let _ = event_tx.send(ev);
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

fn value_id_to_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_blocking_extension_ui_request(
    value: &Value,
    method: &str,
) -> Option<PiExtensionUiRequest> {
    let id = value.get("id").and_then(value_id_to_string)?;
    let title = str_field(value, "title").unwrap_or_default();
    let timeout_ms = value.get("timeout").and_then(Value::as_u64);
    let parsed_method = match method {
        "select" => {
            let options = value
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            item.as_str()
                                .map(str::to_string)
                                .or_else(|| str_field(item, "label"))
                                .or_else(|| str_field(item, "value"))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            PiExtensionUiMethod::Select { options }
        }
        "confirm" => {
            let message = str_field(value, "message").unwrap_or_default();
            PiExtensionUiMethod::Confirm { message }
        }
        "input" => {
            let placeholder = str_field(value, "placeholder");
            PiExtensionUiMethod::Input { placeholder }
        }
        "editor" => {
            let prefill = str_field(value, "prefill");
            PiExtensionUiMethod::Editor { prefill }
        }
        _ => return None,
    };

    Some(PiExtensionUiRequest {
        id,
        title,
        timeout_ms,
        method: parsed_method,
    })
}

fn parse_pi_native_model(val: &Value) -> Option<PiNativeModel> {
    let obj = val.as_object()?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let provider = obj
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let reasoning = obj
        .get("reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let api = obj
        .get("api")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let context_window = obj
        .get("contextWindow")
        .or_else(|| obj.get("context_window"))
        .and_then(Value::as_u64);
    let supports_image = if let Some(arr) = obj
        .get("input")
        .or_else(|| obj.get("inputModalities"))
        .or_else(|| obj.get("input_modalities"))
        .and_then(Value::as_array)
        && !arr.is_empty()
    {
        Some(arr.iter().any(|entry| {
            entry
                .as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("image"))
        }))
    } else {
        obj.get("supportsImage")
            .or_else(|| obj.get("supports_image"))
            .or_else(|| obj.get("supportsVision"))
            .or_else(|| obj.get("supports_vision"))
            .and_then(Value::as_bool)
    };

    Some(PiNativeModel {
        provider,
        id,
        name,
        reasoning,
        api,
        context_window,
        supports_image,
    })
}

fn parse_pi_session_state(data: Value) -> PiSessionState {
    let session_id = str_field(&data, "sessionId").unwrap_or_default();
    let session_file = str_field(&data, "sessionFile");
    let model = data.get("model").and_then(parse_pi_native_model);
    let thinking_level = str_field(&data, "thinkingLevel");
    let is_streaming = data
        .get("isStreaming")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_compacting = data
        .get("isCompacting")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pending_message_count = data
        .get("pendingMessageCount")
        .or_else(|| data.get("pending_message_count"))
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0);
    let message_count = data.get("messageCount").and_then(Value::as_u64);
    let context_usage = data
        .get("contextUsage")
        .or_else(|| data.get("context_usage"))
        .and_then(parse_context_usage);

    PiSessionState {
        session_id,
        session_file,
        model,
        thinking_level,
        is_streaming,
        is_compacting,
        pending_message_count,
        message_count,
        context_usage,
        raw: data,
    }
}

/// Sums `{ input, output, cacheRead, cacheWrite }` from a Pi message/turn usage object;
/// returns `None` when all fields are zero or absent (`P-03`: all-zero usage is not a measurement).
pub(crate) fn parse_pi_message_usage_total(val: &Value) -> Option<u64> {
    if !val.is_object() {
        return None;
    }
    let input = u64_field(val, "input").unwrap_or(0);
    let output = u64_field(val, "output").unwrap_or(0);
    let cache_read = u64_field(val, "cacheRead")
        .or_else(|| u64_field(val, "cache_read"))
        .unwrap_or(0);
    let cache_write = u64_field(val, "cacheWrite")
        .or_else(|| u64_field(val, "cache_write"))
        .unwrap_or(0);
    let total = input
        .saturating_add(output)
        .saturating_add(cache_read)
        .saturating_add(cache_write);
    (total > 0).then_some(total)
}

fn u64_field(val: &Value, key: &str) -> Option<u64> {
    val.get(key).and_then(Value::as_u64)
}

fn parse_context_usage(val: &Value) -> Option<PiContextUsage> {
    let obj = val.as_object()?;
    let tokens = obj.get("tokens").and_then(Value::as_u64);
    let context_window = obj
        .get("contextWindow")
        .or_else(|| obj.get("context_window"))
        .and_then(Value::as_u64);
    let percent = obj
        .get("percent")
        .and_then(Value::as_f64)
        .map(|p| p.round().clamp(0.0, 100.0) as u8);
    if tokens.is_none() && context_window.is_none() && percent.is_none() {
        return None;
    }
    Some(PiContextUsage {
        tokens,
        context_window,
        percent,
    })
}

fn extract_delta_text(evt: &Value) -> Option<String> {
    evt.get("delta")
        .and_then(|d| {
            d.as_str()
                .map(str::to_string)
                .or_else(|| d.get("text").and_then(Value::as_str).map(str::to_string))
        })
        .or_else(|| evt.get("text").and_then(Value::as_str).map(str::to_string))
        .filter(|s| !s.is_empty())
}

fn extract_thinking_delta(evt: &Value) -> Option<String> {
    evt.get("delta")
        .and_then(|d| {
            d.as_str()
                .map(str::to_string)
                .or_else(|| d.get("thinking").and_then(Value::as_str).map(str::to_string))
                .or_else(|| d.get("text").and_then(Value::as_str).map(str::to_string))
        })
        .or_else(|| {
            evt.get("thinking")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            evt.get("reasoning")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| evt.get("text").and_then(Value::as_str).map(str::to_string))
        .filter(|s| !s.is_empty())
}

fn extract_assistant_message_blocks(msg: &Value) -> (Option<String>, Option<String>) {
    let mut text_parts = Vec::new();
    let mut thinking_parts = Vec::new();
    match msg.get("content") {
        Some(Value::String(s)) if !s.is_empty() => text_parts.push(s.clone()),
        Some(Value::Array(arr)) => {
            for block in arr {
                let kind = str_field(block, "type").unwrap_or_default();
                match kind.as_str() {
                    "text" | "output_text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            text_parts.push(t.to_string());
                        }
                    }
                    "thinking" | "reasoning" | "thought" => {
                        if let Some(t) = block
                            .get("thinking")
                            .or_else(|| block.get("text"))
                            .and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            thinking_parts.push(t.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    let text = (!text_parts.is_empty()).then(|| text_parts.join(""));
    let thinking = (!thinking_parts.is_empty()).then(|| thinking_parts.join("\n"));
    (text, thinking)
}

fn extract_agent_end_summary(
    value: &Value,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let Some(messages) = value.get("messages").and_then(Value::as_array) else {
        return (
            str_field(value, "stopReason"),
            str_field(value, "errorMessage"),
            None,
            None,
        );
    };
    let last_assistant = messages
        .iter()
        .rev()
        .find(|m| str_field(m, "role").as_deref() == Some("assistant"));
    let Some(msg) = last_assistant else {
        return (None, None, None, None);
    };
    let stop_reason = str_field(msg, "stopReason");
    let error_message = str_field(msg, "errorMessage");
    let (text, thinking) = extract_assistant_message_blocks(msg);
    (stop_reason, error_message, text, thinking)
}

fn extract_tool_output_text(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            if let Some(content) = map.get("content") {
                match content {
                    Value::String(s) => return s.clone(),
                    Value::Array(arr) => {
                        let parts: Vec<&str> = arr
                            .iter()
                            .filter_map(|item| {
                                item.as_str().or_else(|| {
                                    item.get("text")
                                        .and_then(Value::as_str)
                                        .or_else(|| item.get("value").and_then(Value::as_str))
                                })
                            })
                            .collect();
                        if !parts.is_empty() {
                            return parts.join("\n");
                        }
                    }
                    _ => {}
                }
            }
            if let Some(output) = map.get("output").and_then(Value::as_str) {
                return output.to_string();
            }
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                return text.to_string();
            }
            serde_json::to_string_pretty(val).unwrap_or_default()
        }
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

fn extract_pi_tool_diff_files(
    tool_name: &str,
    args: &Value,
    result_val: &Value,
    confirmed: bool,
) -> Vec<UnifiedDiffFile> {
    let path_arg = str_field(args, "path")
        .or_else(|| str_field(args, "file_path"))
        .or_else(|| str_field(args, "filePath"));

    let diff_str = result_val
        .get("details")
        .and_then(|d| str_field(d, "diff"))
        .or_else(|| str_field(result_val, "diff"));

    if let Some(raw_diff) = diff_str {
        let multi = UnifiedDiffFile::parse_multi_file_unified_diff(&raw_diff, confirmed);
        if !multi.is_empty() {
            return multi;
        }
        if let Some(path) = path_arg.clone() {
            let parsed = UnifiedDiffFile::from_unified_diff(path, &raw_diff, confirmed);
            if !parsed.hunks.is_empty() || parsed.additions > 0 || parsed.deletions > 0 {
                return vec![parsed];
            }
        }
    }

    let lower = tool_name.trim().to_ascii_lowercase();
    if lower == "write"
        && let Some(path) = path_arg
        && let Some(content) = args.get("content").and_then(Value::as_str)
    {
        return vec![UnifiedDiffFile::from_whole_file_change(
            path, content, true, confirmed,
        )];
    }

    Vec::new()
}

fn str_field(val: &Value, key: &str) -> Option<String> {
    val.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Shared Fake Pi RPC Node.js subprocess fixture for deterministic real-stdio + Windows Job Object
/// tests across `pi.rs` and `command.rs`.
#[cfg(test)]
pub(crate) mod test_fixture {
    use super::*;

    const FAKE_PI_RPC_SCRIPT: &str = r#"
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';

const args = process.argv.slice(2);
let sessionFile = null;
const appendSystemPrompts = [];
for (let i = 0; i < args.length; i++) {
  if (args[i] === '--session' && args[i + 1]) {
    sessionFile = args[i + 1];
    i++;
  } else if (args[i] === '--append-system-prompt' && args[i + 1]) {
    appendSystemPrompts.push(args[i + 1]);
    i++;
  }
}

const stateDir = process.env.FAKE_PI_STATE_DIR || process.cwd();
const sessionCwd = process.env.FAKE_PI_SESSION_CWD || process.cwd();
const unknownThinkingLevels = process.env.FAKE_PI_UNKNOWN_THINKING_LEVELS === '1';
const overrideSessionId = process.env.FAKE_PI_OVERRIDE_SESSION_ID || '';
const exitDelayMs = Number(process.env.FAKE_PI_EXIT_DELAY_MS || '0') || 0;
const spawnGrandchild = process.env.FAKE_PI_SPAWN_GRANDCHILD === '1';
const logFile = process.env.FAKE_PI_LOG_FILE || path.join(stateDir, 'pi-rpc-log.jsonl');

fs.mkdirSync(stateDir, { recursive: true });
try {
  fs.appendFileSync(
    logFile,
    JSON.stringify({ event: 'startup', argv: args, appendSystemPrompts }) + '\n',
    'utf8',
  );
} catch {}

let grandchild = null;
if (spawnGrandchild) {
  grandchild = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], {
    stdio: 'ignore',
    windowsHide: true,
  });
}

let sessionId = 'pi-sess-' + process.pid + '-' + Date.now();
let entries = [];
let leafId = null;

if (sessionFile && fs.existsSync(sessionFile)) {
  const lines = fs.readFileSync(sessionFile, 'utf8').split(/\r?\n/).filter(Boolean);
  if (lines.length > 0) {
    const header = JSON.parse(lines[0]);
    if (header.id) sessionId = header.id;
  }
  for (let i = 1; i < lines.length; i++) {
    try {
      const entry = JSON.parse(lines[i]);
      entries.push(entry);
      if (entry.id) leafId = entry.id;
    } catch {}
  }
} else {
  if (!sessionFile) {
    sessionFile = path.join(stateDir, sessionId + '.jsonl');
  }
  fs.mkdirSync(path.dirname(sessionFile), { recursive: true });
  const header = {
    type: 'session',
    version: 3,
    id: sessionId,
    timestamp: new Date().toISOString(),
    cwd: sessionCwd,
  };
  fs.writeFileSync(sessionFile, JSON.stringify(header) + '\n', 'utf8');
}

const models = [
  {
    provider: 'anthropic',
    id: 'claude-sonnet-4',
    name: 'Claude Sonnet 4',
    reasoning: true,
    api: 'anthropic-messages',
    contextWindow: 200000,
  },
  {
    provider: 'openai',
    id: 'gpt-5.3-codex',
    name: 'GPT-5.3 Codex (Pi)',
    reasoning: true,
    api: 'openai-responses',
    contextWindow: 200000,
  },
];

let currentModel = { ...models[0] };
let currentThinking = 'high';

// Real Pi restores saved model/thinking for non-empty sessions, whereas empty (message-free)
// v3 sessions restart at global defaults until explicitly restored via set_model/set_thinking_level.
const hasAnyMessageEntry = entries.some((e) => e && e.type === 'message');
if (hasAnyMessageEntry) {
  for (const entry of entries) {
    if (entry.type === 'model_change' && entry.provider && entry.modelId) {
      const found = models.find((m) => m.provider === entry.provider && m.id === entry.modelId);
      currentModel = found || {
        provider: entry.provider,
        id: entry.modelId,
        name: entry.modelId,
        reasoning: true,
        api: 'anthropic-messages',
        contextWindow: 200000,
      };
    } else if (entry.type === 'thinking_level_change' && entry.thinkingLevel) {
      currentThinking = entry.thinkingLevel;
    }
  }
}

let isStreaming = false;
let pendingUiResolve = null;
let pendingSlowAbortResolve = null;
let aborted = false;

function writeFrame(obj) {
  process.stdout.write(JSON.stringify(obj) + '\n');
}

function logWire(obj) {
  try {
    fs.appendFileSync(logFile, JSON.stringify(obj) + '\n', 'utf8');
  } catch {}
}

function appendEntry(entry) {
  entries.push(entry);
  leafId = entry.id;
  fs.appendFileSync(sessionFile, JSON.stringify(entry) + '\n', 'utf8');
}

function respond(id, command, success, dataOrError) {
  if (success) {
    writeFrame({ type: 'response', id, command, success: true, data: dataOrError });
  } else {
    writeFrame({ type: 'response', id, command, success: false, error: dataOrError });
  }
}

function waitForUiResponse(reqId) {
  return new Promise((resolve) => {
    pendingUiResolve = (resp) => {
      if (resp && resp.id === reqId) {
        pendingUiResolve = null;
        resolve(resp);
      }
    };
  });
}

async function runScenario(message) {
  isStreaming = true;
  aborted = false;
  const userEntryId = 'ent-u-' + (entries.length + 1);
  appendEntry({ type: 'message', id: userEntryId, parentId: leafId, message: { role: 'user', content: message } });

  writeFrame({ type: 'agent_start' });

  if (message.includes('NO_MSG_ID')) {
    writeFrame({ type: 'message_start', message: { role: 'assistant' } });
    const think = '思考:' + message;
    const reply = '回复:' + message;
    writeFrame({
      type: 'message_update',
      assistantMessageEvent: { type: 'thinking_delta', delta: think },
    });
    writeFrame({
      type: 'message_update',
      assistantMessageEvent: { type: 'thinking_end', content: think },
    });
    writeFrame({
      type: 'message_update',
      assistantMessageEvent: { type: 'text_delta', delta: reply },
    });
    writeFrame({
      type: 'message_update',
      assistantMessageEvent: { type: 'text_end', content: reply },
    });
    writeFrame({
      type: 'message_end',
      message: {
        role: 'assistant',
        stopReason: 'stop',
        content: [
          { type: 'thinking', thinking: think },
          { type: 'text', text: reply },
        ],
      },
    });
    appendEntry({
      type: 'message',
      id: 'ent-a-' + (entries.length + 1),
      parentId: leafId,
      message: { role: 'assistant', content: [{ type: 'text', text: reply }] },
    });
    isStreaming = false;
    writeFrame({
      type: 'agent_end',
      messages: [
        {
          role: 'assistant',
          stopReason: 'stop',
          content: [
            { type: 'thinking', thinking: think },
            { type: 'text', text: reply },
          ],
        },
      ],
    });
    return;
  }

  writeFrame({ type: 'message_start', message: { role: 'assistant', id: 'asst-' + Date.now() } });

  if (message.includes('REPEAT_UI_ID')) {
    writeFrame({
      type: 'extension_ui_request',
      id: 'ui-1',
      method: 'confirm',
      title: '固定对端 ID 确认',
      message: '请确认 ' + message,
    });
    const r = await waitForUiResponse('ui-1');
    const reply = `UI确认(${message}): confirmed=${r.confirmed}`;
    writeFrame({
      type: 'message_update',
      assistantMessageEvent: { type: 'text_delta', delta: reply },
    });
    writeFrame({
      type: 'message_end',
      message: { role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text: reply }] },
    });
    appendEntry({
      type: 'message',
      id: 'ent-a-' + (entries.length + 1),
      parentId: leafId,
      message: { role: 'assistant', content: [{ type: 'text', text: reply }] },
    });
    isStreaming = false;
    writeFrame({
      type: 'agent_end',
      messages: [{ role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text: reply }] }],
    });
    return;
  }

  if (message.includes('CRASH_ON_UI')) {
    writeFrame({
      type: 'extension_ui_request',
      id: 'ui-crash-confirm',
      method: 'confirm',
      title: '危险操作确认',
      message: '进程即将意外退出以验证自动结清',
    });
    setTimeout(() => process.exit(42), 120);
    return;
  }

  if (message.includes('SLOW_ABORT_LATE_END')) {
    writeFrame({
      type: 'message_update',
      assistantMessageEvent: { type: 'text_delta', delta: '慢速回合进行中，等待中止…' },
    });
    await new Promise((resolve) => {
      pendingSlowAbortResolve = resolve;
    });
    pendingSlowAbortResolve = null;
    // Emit the stale aborted turn's `agent_end` AFTER a short delay so a follow-up prompt
    // submitted immediately after `StopTurn` is already registered in `active_pi_turns`.
    setTimeout(() => {
      writeFrame({
        type: 'agent_end',
        messages: [
          {
            role: 'assistant',
            stopReason: 'aborted',
            content: [{ type: 'text', text: '旧回合迟到的中止收尾。' }],
          },
        ],
      });
    }, 120);
    isStreaming = false;
    return;
  }

  if (message.includes('WAIT_UI_RECLAIM_BLOCK')) {
    writeFrame({
      type: 'extension_ui_request',
      id: 'ui-reclaim-block-confirm',
      method: 'confirm',
      title: '空闲回收门禁测试确认',
      message: '挂起期间自动与手动空闲回收均必须被拦截',
    });
    const resp = await waitForUiResponse('ui-reclaim-block-confirm');
    const reply = `门禁放行后完成: confirmed=${resp.confirmed}`;
    writeFrame({
      type: 'message_update',
      assistantMessageEvent: { type: 'text_delta', delta: reply },
    });
    writeFrame({
      type: 'message_end',
      message: { role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text: reply }] },
    });
    appendEntry({
      type: 'message',
      id: 'ent-a-' + (entries.length + 1),
      parentId: leafId,
      message: { role: 'assistant', content: [{ type: 'text', text: reply }] },
    });
    isStreaming = false;
    writeFrame({
      type: 'agent_end',
      messages: [{ role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text: reply }] }],
    });
    return;
  }

  if (message.includes('WAIT_ABORT_UI')) {
    writeFrame({
      type: 'message_update',
      assistantMessageEvent: { type: 'text_delta', delta: '等待人工审批前已输出半句…' },
    });
    writeFrame({
      type: 'extension_ui_request',
      id: 'ui-abort-confirm',
      method: 'confirm',
      title: '等待中断的确认卡片',
      message: '请点击停止回合以验证 abort 自动结清',
    });
    const resp = await waitForUiResponse('ui-abort-confirm');
    isStreaming = false;
    writeFrame({
      type: 'agent_end',
      messages: [{ role: 'assistant', stopReason: aborted || resp.cancelled ? 'aborted' : 'stop', content: [{ type: 'text', text: '已中断。' }] }],
    });
    return;
  }

  if (message.includes('ALL_FOUR_UI')) {
    writeFrame({
      type: 'extension_ui_request',
      id: 'ui-1-confirm',
      method: 'confirm',
      title: '执行迁移确认',
      message: '是否允许写入 Schema v3 迁移？',
    });
    const r1 = await waitForUiResponse('ui-1-confirm');

    writeFrame({
      type: 'extension_ui_request',
      id: 'ui-2-select',
      method: 'select',
      title: '选择发布通道',
      options: ['canary', 'stable'],
    });
    const r2 = await waitForUiResponse('ui-2-select');

    writeFrame({
      type: 'extension_ui_request',
      id: 'ui-3-input',
      method: 'input',
      title: '输入工单编号',
      placeholder: '例如 012',
    });
    const r3 = await waitForUiResponse('ui-3-input');

    writeFrame({
      type: 'extension_ui_request',
      id: 'ui-4-editor',
      method: 'editor',
      title: '编辑多行发布说明',
      prefill: 'line1\nline2',
    });
    const r4 = await waitForUiResponse('ui-4-editor');

    const summary = `UI完成: confirm=${r1.confirmed}, select=${r2.value}, input=${r3.value}, editor=${JSON.stringify(r4.value)}`;
    writeFrame({
      type: 'message_update',
      assistantMessageEvent: { type: 'text_delta', delta: summary },
    });
    writeFrame({
      type: 'message_end',
      message: { role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text: summary }] },
    });
    const asstEntryId = 'ent-a-' + (entries.length + 1);
    appendEntry({ type: 'message', id: asstEntryId, parentId: leafId, message: { role: 'assistant', content: [{ type: 'text', text: summary }] } });
    isStreaming = false;
    writeFrame({
      type: 'agent_end',
      messages: [{ role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text: summary }] }],
    });
    return;
  }

  if (message.includes('DELAYED_FOLLOWUP')) {
    await new Promise((resolve) => setTimeout(resolve, 220));
  }

  // Default full streaming + thinking + tool + compaction scenario
  writeFrame({
    type: 'message_update',
    assistantMessageEvent: { type: 'thinking_delta', delta: '分析 Pi RPC 协议状态…' },
  });
  writeFrame({
    type: 'message_update',
    assistantMessageEvent: { type: 'thinking_end', content: '分析 Pi RPC 协议状态…' },
  });

  if (message.includes('WITH_TOOLS')) {
    writeFrame({
      type: 'tool_execution_start',
      toolCallId: 'tc-bash-1',
      toolName: 'bash',
      args: { command: 'echo pi-rpc-ok', cwd: sessionCwd },
    });
    writeFrame({
      type: 'tool_execution_update',
      toolCallId: 'tc-bash-1',
      toolName: 'bash',
      partialResult: { content: [{ type: 'text', text: 'pi-rpc-running\n' }] },
    });
    writeFrame({
      type: 'tool_execution_end',
      toolCallId: 'tc-bash-1',
      toolName: 'bash',
      isError: false,
      result: { content: [{ type: 'text', text: 'pi-rpc-ok\n' }] },
    });

    writeFrame({
      type: 'tool_execution_start',
      toolCallId: 'tc-edit-1',
      toolName: 'edit',
      args: { path: 'src/pi_demo.rs' },
    });
    writeFrame({
      type: 'tool_execution_end',
      toolCallId: 'tc-edit-1',
      toolName: 'edit',
      isError: false,
      result: {
        content: [{ type: 'text', text: 'Edited src/pi_demo.rs' }],
        details: { diff: '@@ -1,1 +1,2 @@\n fn main() {}\n+// pi edit\n' },
      },
    });

    writeFrame({ type: 'compaction.started', reason: 'threshold' });
    writeFrame({
      type: 'compaction.completed',
      outcome: 'completed',
      summary: '已压缩 12 条早期上下文',
      result: {
        summary: '已压缩 12 条早期上下文',
        tokensBefore: 18000,
        estimatedTokensAfter: 4200,
      },
    });
  }

  const reply = `Pi(${currentModel.provider}/${currentModel.id}|${currentThinking}) 收到：${message}`;
  const mid = Math.max(1, Math.floor(reply.length / 2));
  writeFrame({
    type: 'message_update',
    assistantMessageEvent: { type: 'text_delta', delta: reply.slice(0, mid) },
  });
  writeFrame({
    type: 'message_update',
    assistantMessageEvent: { type: 'text_delta', delta: reply.slice(mid) },
  });
  writeFrame({
    type: 'message_update',
    assistantMessageEvent: { type: 'text_end', content: reply },
  });
  writeFrame({
    type: 'message_end',
    message: {
      role: 'assistant',
      stopReason: 'stop',
      content: [
        { type: 'thinking', thinking: '分析 Pi RPC 协议状态…' },
        { type: 'text', text: reply },
      ],
    },
  });
  const asstEntryId = 'ent-a-' + (entries.length + 1);
  appendEntry({ type: 'message', id: asstEntryId, parentId: leafId, message: { role: 'assistant', content: [{ type: 'text', text: reply }] } });
  isStreaming = false;
  writeFrame({
    type: 'agent_end',
    messages: [{ role: 'assistant', stopReason: 'stop', content: [{ type: 'text', text: reply }] }],
  });
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', (raw) => {
  const trimmed = raw.trim();
  if (!trimmed) return;
  let frame;
  try {
    frame = JSON.parse(trimmed);
  } catch {
    return;
  }
  logWire(frame);

  if (frame.type === 'extension_ui_response') {
    if (pendingUiResolve) pendingUiResolve(frame);
    return;
  }

  const id = frame.id || '';
  switch (frame.type) {
    case 'get_state':
      respond(id, 'get_state', true, {
        sessionId: overrideSessionId || sessionId,
        sessionFile,
        model: currentModel,
        thinkingLevel: currentThinking,
        isStreaming,
        isCompacting: false,
        pendingMessageCount: 0,
        messageCount: entries.filter((e) => e && e.type === 'message').length,
        contextUsage: { tokens: 12400, contextWindow: currentModel.contextWindow, percent: 6 },
      });
      break;
    case 'get_session_stats':
      respond(id, 'get_session_stats', true, {
        contextUsage: { tokens: 12400, contextWindow: currentModel.contextWindow, percent: 6 },
      });
      break;
    case 'get_available_models':
      respond(id, 'get_available_models', true, { models });
      break;
    case 'get_available_thinking_levels':
      if (unknownThinkingLevels) {
        respond(id, 'get_available_thinking_levels', false, 'Unknown command: get_available_thinking_levels');
      } else {
        respond(id, 'get_available_thinking_levels', true, { levels: ['off', 'low', 'medium', 'high', 'xhigh'] });
      }
      break;
    case 'get_entries':
      respond(id, 'get_entries', true, { entries, leafId });
      break;
    case 'set_model': {
      const found = models.find((m) => m.provider === frame.provider && m.id === frame.modelId);
      currentModel = found || {
        provider: frame.provider || 'anthropic',
        id: frame.modelId || 'claude-sonnet-4',
        name: frame.modelId || 'claude-sonnet-4',
        reasoning: true,
        api: 'anthropic-messages',
        contextWindow: 200000,
      };
      appendEntry({
        type: 'model_change',
        id: 'ent-m-' + (entries.length + 1),
        parentId: leafId,
        provider: currentModel.provider,
        modelId: currentModel.id,
      });
      respond(id, 'set_model', true, currentModel);
      break;
    }
    case 'set_thinking_level':
      currentThinking = frame.level || 'high';
      appendEntry({
        type: 'thinking_level_change',
        id: 'ent-t-' + (entries.length + 1),
        parentId: leafId,
        thinkingLevel: currentThinking,
      });
      respond(id, 'set_thinking_level', true, { level: currentThinking });
      break;
    case 'prompt':
      respond(id, 'prompt', true, {});
      runScenario(String(frame.message || ''));
      break;
    case 'steer':
      respond(id, 'steer', true, { disposition: 'queued', message: frame.message });
      break;
    case 'abort':
      aborted = true;
      respond(id, 'abort', true, {});
      if (pendingUiResolve) {
        const fn = pendingUiResolve;
        pendingUiResolve = null;
        fn({ id: 'ui-abort-confirm', cancelled: true });
      }
      if (pendingSlowAbortResolve) {
        const fn = pendingSlowAbortResolve;
        pendingSlowAbortResolve = null;
        fn();
      }
      break;
    default:
      respond(id, frame.type || 'unknown', false, 'Unknown command: ' + frame.type);
  }
});

rl.on('close', () => {
  const finish = () => {
    if (grandchild && !grandchild.killed) {
      try { grandchild.kill(); } catch {}
    }
    process.exit(0);
  };
  if (exitDelayMs > 0) {
    setTimeout(finish, exitDelayMs);
  } else {
    finish();
  }
});
"#;

    /// Writes the fake Pi RPC Node.js script into `dir` and returns a [`PiLaunchConfig`]
    /// that executes it as a real OS child process over stdin/stdout inside a Windows Job Object.
    pub fn create_fake_pi_launch_config(
        dir: &Path,
        session_cwd: &Path,
        session_file: Option<&Path>,
        unknown_thinking_levels: bool,
    ) -> (PiLaunchConfig, PathBuf) {
        std::fs::create_dir_all(dir).expect("create fake pi dir");
        let script_path = dir.join("fake-pi-rpc.mjs");
        std::fs::write(&script_path, FAKE_PI_RPC_SCRIPT).expect("write fake pi script");
        let log_file = dir.join("wire-log.jsonl");

        let mut args = vec![
            script_path.to_string_lossy().into_owned(),
            "--mode".to_string(),
            "rpc".to_string(),
        ];
        if let Some(sf) = session_file {
            args.push("--session".to_string());
            args.push(sf.to_string_lossy().into_owned());
        }

        let mut env = vec![
            (
                "FAKE_PI_STATE_DIR".to_string(),
                dir.to_string_lossy().into_owned(),
            ),
            (
                "FAKE_PI_SESSION_CWD".to_string(),
                session_cwd.to_string_lossy().into_owned(),
            ),
            (
                "FAKE_PI_LOG_FILE".to_string(),
                log_file.to_string_lossy().into_owned(),
            ),
        ];
        if unknown_thinking_levels {
            env.push(("FAKE_PI_UNKNOWN_THINKING_LEVELS".to_string(), "1".to_string()));
        }

        (
            PiLaunchConfig {
                program: PathBuf::from("node"),
                args,
                cwd: Some(session_cwd.to_path_buf()),
                env,
            },
            log_file,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-pi-test-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn jsonl_v3_header_validator_accepts_valid_v3_and_rejects_malformed_or_mismatched_cwd() {
        let root = temp_dir("jsonl-v3");
        let workspace = root.join("DemoProject");
        std::fs::create_dir_all(&workspace).unwrap();

        // 1. Valid JSONL v3 header with mixed slash/case spelling matches normalized cwd.
        let valid_file = root.join("valid.jsonl");
        let slash_cwd = workspace.to_string_lossy().replace('\\', "/") + "/";
        std::fs::write(
            &valid_file,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-sess-01\",\"timestamp\":\"2026-12-14T10:00:00Z\",\"cwd\":\"{}\"}}\n{{\"type\":\"message\",\"id\":\"e1\"}}\n",
                slash_cwd.replace('\\', "\\\\")
            ),
        )
        .unwrap();

        let header = parse_and_validate_pi_session_header(
            &valid_file,
            Some(&workspace.to_string_lossy()),
        )
        .expect("valid v3 header should pass");
        assert_eq!(header.version, 3);
        assert_eq!(header.id, "pi-sess-01");

        // 2. Wrong cwd -> CwdMismatch
        let other_ws = root.join("OtherProject");
        std::fs::create_dir_all(&other_ws).unwrap();
        let err = parse_and_validate_pi_session_header(
            &valid_file,
            Some(&other_ws.to_string_lossy()),
        )
        .unwrap_err();
        assert!(matches!(err, PiSessionHeaderError::CwdMismatch { .. }));

        // 3. Wrong version (v2) -> UnsupportedVersion
        let v2_file = root.join("v2.jsonl");
        std::fs::write(
            &v2_file,
            r#"{"type":"session","version":2,"id":"old","cwd":"D:\\demo"}"#,
        )
        .unwrap();
        assert_eq!(
            parse_and_validate_pi_session_header(&v2_file, None).unwrap_err(),
            PiSessionHeaderError::UnsupportedVersion { actual: Some(2) }
        );

        // 4. Wrong type -> InvalidType
        let wrong_type = root.join("wrong-type.jsonl");
        std::fs::write(
            &wrong_type,
            r#"{"type":"message","version":3,"id":"x","cwd":"D:\\demo"}"#,
        )
        .unwrap();
        assert_eq!(
            parse_and_validate_pi_session_header(&wrong_type, None).unwrap_err(),
            PiSessionHeaderError::InvalidType {
                actual: Some("message".to_string())
            }
        );

        // 5. Missing/blank id -> MissingId
        let blank_id = root.join("blank-id.jsonl");
        std::fs::write(
            &blank_id,
            r#"{"type":"session","version":3,"id":"   ","cwd":"D:\\demo"}"#,
        )
        .unwrap();
        assert_eq!(
            parse_and_validate_pi_session_header(&blank_id, None).unwrap_err(),
            PiSessionHeaderError::MissingId
        );

        // 6. Missing cwd -> MissingCwd
        let missing_cwd = root.join("missing-cwd.jsonl");
        std::fs::write(&missing_cwd, r#"{"type":"session","version":3,"id":"s1"}"#).unwrap();
        assert_eq!(
            parse_and_validate_pi_session_header(&missing_cwd, None).unwrap_err(),
            PiSessionHeaderError::MissingCwd
        );

        // 7. Empty file & invalid JSON & oversized header
        let empty = root.join("empty.jsonl");
        std::fs::write(&empty, "").unwrap();
        assert_eq!(
            parse_and_validate_pi_session_header(&empty, None).unwrap_err(),
            PiSessionHeaderError::EmptyFile
        );

        let bad_json = root.join("bad.jsonl");
        std::fs::write(&bad_json, "{not-json}\n").unwrap();
        assert!(matches!(
            parse_and_validate_pi_session_header(&bad_json, None).unwrap_err(),
            PiSessionHeaderError::InvalidJson(_)
        ));

        let huge = root.join("huge.jsonl");
        let pad = "a".repeat(MAX_SESSION_HEADER_BYTES + 128);
        std::fs::write(
            &huge,
            format!(r#"{{"type":"session","version":3,"id":"{pad}","cwd":"D:\\demo"}}"#),
        )
        .unwrap();
        assert_eq!(
            parse_and_validate_pi_session_header(&huge, None).unwrap_err(),
            PiSessionHeaderError::HeaderTooLarge {
                max_bytes: MAX_SESSION_HEADER_BYTES
            }
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn real_stdio_job_object_fake_pi_rpc_covers_all_commands_streams_tools_and_4_ui_types() {
        let root = temp_dir("fake-pi-full");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let (cfg, log_file) = create_fake_pi_launch_config(&root, &workspace, None, false);
        let mut client = PiClient::spawn(&cfg).expect("spawn fake pi rpc under Job Object");
        let job = client.job().expect("Windows Job Object handle attached");
        assert!(client.root_pid().is_some());
        assert!(!client.alive_pids().is_empty());

        // 1. get_state + validate JSONL v3 session file written by Pi subprocess
        let state = client.get_state().expect("get_state");
        assert!(!state.session_id.is_empty());
        let session_file = state
            .session_file
            .clone()
            .expect("sessionFile reported by get_state");
        let header = parse_and_validate_pi_session_header(
            Path::new(&session_file),
            Some(&workspace.to_string_lossy()),
        )
        .expect("fake pi JSONL v3 session file validates");
        assert_eq!(header.id, state.session_id);
        assert_eq!(header.version, 3);

        // 2. get_available_models + get_available_thinking_levels
        let models = client.get_available_models().expect("get_available_models");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model_ref(), "anthropic/claude-sonnet-4");
        let levels = client
            .get_available_thinking_levels()
            .expect("get_available_thinking_levels")
            .expect("levels returned");
        assert!(levels.contains(&"xhigh".to_string()));

        // 3. set_model + set_thinking_level
        let switched = client
            .set_model("openai", "gpt-5.3-codex")
            .expect("set_model")
            .expect("switched model");
        assert_eq!(switched.model_ref(), "openai/gpt-5.3-codex");
        client
            .set_thinking_level("xhigh")
            .expect("set_thinking_level");

        // 4. prompt + steer + streaming text/thinking + bash/edit tools + compaction
        client
            .prompt("WITH_TOOLS 验证完整 Pi 链路")
            .expect("prompt");
        let steer = client.steer("补充一条转向指令").expect("steer");
        assert_eq!(steer.disposition.as_deref(), Some("queued"));

        let mut saw_start = false;
        let mut saw_thinking = String::new();
        let mut saw_text = String::new();
        let mut tool_starts = 0usize;
        let mut tool_updates = 0usize;
        let mut tool_ends = 0usize;
        let mut saw_edit_diff = false;
        let mut saw_compaction_start = false;
        let mut saw_compaction_end = false;
        let mut saw_end = false;

        let deadline = Instant::now() + Duration::from_secs(10);
        while !saw_end && Instant::now() < deadline {
            match client
                .event_receiver()
                .recv_timeout(Duration::from_millis(250))
            {
                Ok(PiEvent::AgentStart) => saw_start = true,
                Ok(PiEvent::ThinkingDelta { delta, .. }) => saw_thinking.push_str(&delta),
                Ok(PiEvent::TextDelta { delta, .. }) => saw_text.push_str(&delta),
                Ok(PiEvent::ToolExecutionStart { .. }) => tool_starts += 1,
                Ok(PiEvent::ToolExecutionUpdate { .. }) => tool_updates += 1,
                Ok(PiEvent::ToolExecutionEnd { diff_files, .. }) => {
                    tool_ends += 1;
                    if !diff_files.is_empty() {
                        saw_edit_diff = true;
                    }
                }
                Ok(PiEvent::CompactionStarted { .. }) => saw_compaction_start = true,
                Ok(PiEvent::CompactionCompleted {
                    outcome: PiCompactionOutcome::Completed,
                    ..
                }) => saw_compaction_end = true,
                Ok(PiEvent::AgentEnd { .. }) => saw_end = true,
                Ok(_) => {}
                Err(_) => continue,
            }
        }
        assert!(saw_start && saw_end, "expected agent_start and agent_end");
        assert!(saw_thinking.contains("Pi RPC"));
        assert!(saw_text.contains("openai/gpt-5.3-codex|xhigh"));
        assert_eq!(tool_starts, 2);
        assert_eq!(tool_updates, 1);
        assert_eq!(tool_ends, 2);
        assert!(saw_edit_diff);
        assert!(saw_compaction_start && saw_compaction_end);

        // 5. get_entries reflects persisted entries
        let history = client.get_entries().expect("get_entries");
        assert!(history.entries.len() >= 2);
        assert!(history.leaf_id.is_some());

        // 6. All 4 extension_ui_request types (confirm / select / input / editor) + atomic single reply
        client.prompt("ALL_FOUR_UI").expect("prompt 4 ui types");
        let mut ui_methods_seen = Vec::new();
        let mut final_ui_text = String::new();
        let ui_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < ui_deadline {
            match client
                .event_receiver()
                .recv_timeout(Duration::from_millis(250))
            {
                Ok(PiEvent::ExtensionUiRequest(req)) => {
                    let (card, pending) = req.to_interaction_card();
                    assert_eq!(card.id, pending.id);
                    let resolution = match &req.method {
                        PiExtensionUiMethod::Confirm { .. } => {
                            ui_methods_seen.push("confirm");
                            InteractionResolution::Approved { note: None }
                        }
                        PiExtensionUiMethod::Select { .. } => {
                            ui_methods_seen.push("select");
                            InteractionResolution::Submitted {
                                selected_options: vec!["opt-1".to_string()],
                                free_text: None,
                            }
                        }
                        PiExtensionUiMethod::Input { .. } => {
                            ui_methods_seen.push("input");
                            InteractionResolution::Submitted {
                                selected_options: Vec::new(),
                                free_text: Some("012".to_string()),
                            }
                        }
                        PiExtensionUiMethod::Editor { prefill } => {
                            ui_methods_seen.push("editor");
                            assert_eq!(prefill.as_deref(), Some("line1\nline2"));
                            InteractionResolution::Submitted {
                                selected_options: Vec::new(),
                                free_text: Some("line1\nline2\nline3".to_string()),
                            }
                        }
                    };
                    let resp = req.build_response(&resolution);
                    assert!(
                        client.respond_extension_ui(resp.clone()).expect("first reply"),
                        "first reply must be sent"
                    );
                    assert!(
                        !client.respond_extension_ui(resp).expect("duplicate reply"),
                        "second reply on same id must be suppressed atomically"
                    );
                }
                Ok(PiEvent::TextDelta { delta, .. }) => final_ui_text.push_str(&delta),
                Ok(PiEvent::AgentEnd { .. }) => break,
                Ok(_) => {}
                Err(_) => continue,
            }
        }
        assert_eq!(ui_methods_seen, vec!["confirm", "select", "input", "editor"]);
        assert!(final_ui_text.contains("confirm=true"));
        assert!(final_ui_text.contains("select=stable"));
        assert!(final_ui_text.contains("input=012"));
        assert!(final_ui_text.contains(r#"editor="line1\nline2\nline3""#));

        // Verify wire log contains exactly 4 extension_ui_response frames (no duplicates!)
        let log_content = std::fs::read_to_string(&log_file).unwrap();
        let ui_resp_count = log_content
            .lines()
            .filter(|l| l.contains(r#""type":"extension_ui_response""#))
            .count();
        assert_eq!(ui_resp_count, 4, "duplicate extension_ui_response leaked to wire");

        // 7. abort during active WAIT_ABORT_UI turn
        client.prompt("WAIT_ABORT_UI").expect("prompt wait abort");
        let abort_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < abort_deadline {
            if let Ok(PiEvent::ExtensionUiRequest(_)) = client
                .event_receiver()
                .recv_timeout(Duration::from_millis(200))
            {
                break;
            }
        }
        assert_eq!(client.pending_interaction_count(), 1);
        let cancelled = client.cancel_all_pending_extension_ui();
        assert_eq!(cancelled, vec!["ui-abort-confirm".to_string()]);
        client.abort().expect("abort command succeeds");
        let abort_end_deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_abort_end = false;
        while Instant::now() < abort_end_deadline {
            if let Ok(PiEvent::AgentEnd { .. }) = client
                .event_receiver()
                .recv_timeout(Duration::from_millis(200))
            {
                saw_abort_end = true;
                break;
            }
        }
        assert!(saw_abort_end);

        // 8. Shutdown tears down Windows Job Object with zero surviving PIDs.
        client
            .shutdown(Duration::from_secs(3))
            .expect("clean shutdown");
        assert!(
            job.alive_pids().expect("query job").is_empty(),
            "Job Object must have zero survivors after PiClient::shutdown"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn get_available_thinking_levels_gracefully_returns_none_when_command_unknown() {
        let root = temp_dir("pi-unknown-levels");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let (cfg, _) = create_fake_pi_launch_config(&root, &workspace, None, true);
        let mut client = PiClient::spawn(&cfg).expect("spawn fake pi");
        assert_eq!(
            client
                .get_available_thinking_levels()
                .expect("unknown command should not fail"),
            None
        );
        client.shutdown(Duration::from_secs(3)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inspect_pi_session_file_extracts_empty_session_config_and_enforces_session_id() {
        let root = temp_dir("jsonl-v3-empty-config");
        let workspace = root.join("EmptyWs");
        std::fs::create_dir_all(&workspace).unwrap();
        let ws_escaped = workspace.to_string_lossy().replace('\\', "\\\\");

        // 1. Linear empty session with model_change & thinking_level_change entries -> extracted.
        let empty_file = root.join("empty-configured.jsonl");
        std::fs::write(
            &empty_file,
            format!(
                concat!(
                    "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-empty-42\",\"cwd\":\"{}\"}}\n",
                    "{{\"type\":\"model_change\",\"id\":\"e1\",\"parentId\":null,\"provider\":\"anthropic\",\"modelId\":\"claude-sonnet-4\"}}\n",
                    "{{\"type\":\"thinking_level_change\",\"id\":\"e2\",\"parentId\":\"e1\",\"thinkingLevel\":\"medium\"}}\n",
                    "{{\"type\":\"model_change\",\"id\":\"e3\",\"parentId\":\"e2\",\"provider\":\"openai\",\"modelId\":\"gpt-5.3-codex\"}}\n",
                    "{{\"type\":\"thinking_level_change\",\"id\":\"e4\",\"parentId\":\"e3\",\"thinkingLevel\":\"xhigh\"}}\n",
                ),
                ws_escaped
            ),
        )
        .unwrap();

        let inspected = inspect_pi_session_file(
            &empty_file,
            Some("pi-empty-42"),
            Some(&workspace.to_string_lossy()),
        )
        .expect("valid empty v3 session");
        assert!(inspected.is_empty_session);
        assert_eq!(inspected.message_entry_count, 0);
        let cfg = inspected
            .empty_config
            .expect("empty session config must be extracted");
        assert_eq!(
            cfg.model,
            Some(("openai".to_string(), "gpt-5.3-codex".to_string()))
        );
        assert_eq!(cfg.model_ref().as_deref(), Some("openai/gpt-5.3-codex"));
        assert_eq!(cfg.thinking_level.as_deref(), Some("xhigh"));
        assert_eq!(
            read_pi_empty_session_config(&empty_file).unwrap(),
            Some(cfg)
        );

        // 2. Session ID mismatch rejected before spawning Pi.
        let err = inspect_pi_session_file(
            &empty_file,
            Some("pi-other-99"),
            Some(&workspace.to_string_lossy()),
        )
        .unwrap_err();
        assert_eq!(
            err,
            PiSessionHeaderError::SessionIdMismatch {
                expected: "pi-other-99".to_string(),
                actual: "pi-empty-42".to_string(),
            }
        );

        // 3. Non-empty session (contains a `message` entry) -> is_empty_session = false, empty_config = None.
        let nonempty_file = root.join("nonempty.jsonl");
        std::fs::write(
            &nonempty_file,
            format!(
                concat!(
                    "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-nonempty-1\",\"cwd\":\"{}\"}}\n",
                    "{{\"type\":\"model_change\",\"id\":\"e1\",\"parentId\":null,\"provider\":\"openai\",\"modelId\":\"gpt-5.3-codex\"}}\n",
                    "{{\"type\":\"message\",\"id\":\"e2\",\"parentId\":\"e1\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n",
                ),
                ws_escaped
            ),
        )
        .unwrap();
        let nonempty = inspect_pi_session_file(
            &nonempty_file,
            Some("pi-nonempty-1"),
            Some(&workspace.to_string_lossy()),
        )
        .expect("valid non-empty session");
        assert!(!nonempty.is_empty_session);
        assert_eq!(nonempty.message_entry_count, 1);
        assert!(nonempty.empty_config.is_none());

        // 4. Branched empty session (broken parentId chain) -> is_empty_session = true, empty_config = None.
        let branched_file = root.join("branched.jsonl");
        std::fs::write(
            &branched_file,
            format!(
                concat!(
                    "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-branch-1\",\"cwd\":\"{}\"}}\n",
                    "{{\"type\":\"model_change\",\"id\":\"e1\",\"parentId\":null,\"provider\":\"openai\",\"modelId\":\"gpt-5.3-codex\"}}\n",
                    "{{\"type\":\"thinking_level_change\",\"id\":\"e2\",\"parentId\":null,\"thinkingLevel\":\"low\"}}\n",
                ),
                ws_escaped
            ),
        )
        .unwrap();
        let branched = inspect_pi_session_file(&branched_file, None, None).unwrap();
        assert!(branched.is_empty_session);
        assert!(branched.empty_config.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn v3_04_pi_split_model_ref_never_guesses_fallback_and_validates_thinking_level() {
        let catalog = vec![
            PiNativeModel {
                provider: "anthropic".into(),
                id: "claude-sonnet-4".into(),
                name: Some("Claude Sonnet 4".into()),
                reasoning: true,
                api: None,
                context_window: Some(200_000),
                supports_image: Some(true),
            },
            PiNativeModel {
                provider: "openai".into(),
                id: "gpt-4o-mini".into(),
                name: Some("GPT-4o Mini".into()),
                reasoning: false,
                api: None,
                context_window: Some(128_000),
                supports_image: Some(true),
            },
        ];

        // Exact provider/id and bare catalog match succeed.
        assert_eq!(
            split_pi_model_ref("anthropic/claude-sonnet-4", &catalog),
            Some(("anthropic".into(), "claude-sonnet-4".into()))
        );
        assert_eq!(
            split_pi_model_ref("claude-sonnet-4", &catalog),
            Some(("anthropic".into(), "claude-sonnet-4".into()))
        );

        // Unknown models MUST return None (never guess anthropic/openai/google/default).
        for unknown in [
            "claude-does-not-exist",
            "gpt-99-fake",
            "gemini-99-fake",
            "mystery-local-model",
            "openai/nonexistent",
        ] {
            assert_eq!(
                split_pi_model_ref(unknown, &catalog),
                None,
                "unknown Pi model '{unknown}' must not fall back or guess provider"
            );
        }

        // Empty catalog rejects bare names (never guesses) and only accepts explicit provider/id.
        assert_eq!(split_pi_model_ref("claude-sonnet-4", &[]), None);
        assert_eq!(split_pi_model_ref("gpt-5", &[]), None);
        assert_eq!(split_pi_model_ref("gemini-4", &[]), None);
        assert_eq!(split_pi_model_ref("mystery", &[]), None);
        assert_eq!(
            split_pi_model_ref("custom/model-1", &[]),
            Some(("custom".into(), "model-1".into()))
        );

        // Thinking level validation rejects unsupported levels and non-reasoning models.
        let levels = vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::High];
        assert!(
            validate_pi_thinking_level(
                &catalog,
                &levels,
                Some("anthropic/claude-sonnet-4"),
                ThinkingLevel::Max
            )
            .is_err()
        );
        assert!(
            validate_pi_thinking_level(
                &catalog,
                &levels,
                Some("openai/gpt-4o-mini"),
                ThinkingLevel::High
            )
            .is_err()
        );
        assert_eq!(
            validate_pi_thinking_level(
                &catalog,
                &levels,
                Some("openai/gpt-4o-mini"),
                ThinkingLevel::Off
            )
            .unwrap(),
            "off"
        );
        assert_eq!(
            validate_pi_thinking_level(
                &catalog,
                &levels,
                Some("anthropic/claude-sonnet-4"),
                ThinkingLevel::High
            )
            .unwrap(),
            "high"
        );
    }

    #[test]
    fn wo_023_pi_split_model_ref_handles_slash_bare_id_precedence_and_thinking_validation() {
        let make_model = |provider: &str, id: &str, reasoning: bool| PiNativeModel {
            provider: provider.into(),
            id: id.into(),
            name: Some(id.into()),
            reasoning,
            api: None,
            context_window: Some(128_000),
            supports_image: Some(false),
        };

        // 1. Bare model ID containing `/` resolves via Priority 2 fallback; exact provider/id via Priority 1.
        let catalog = vec![make_model("magpie", "group/deepseek-flash", true)];
        assert_eq!(
            split_pi_model_ref("magpie/group/deepseek-flash", &catalog),
            Some(("magpie".into(), "group/deepseek-flash".into()))
        );
        assert_eq!(
            split_pi_model_ref("group/deepseek-flash", &catalog),
            Some(("magpie".into(), "group/deepseek-flash".into()))
        );
        assert_eq!(
            split_pi_model_ref("GROUP/DeepSeek-Flash", &catalog),
            Some(("magpie".into(), "group/deepseek-flash".into()))
        );
        assert_eq!(
            split_pi_model_ref("wrong/group/deepseek-flash", &catalog),
            None
        );
        assert_eq!(split_pi_model_ref("/group/deepseek-flash", &catalog), None);
        assert_eq!(split_pi_model_ref("group/deepseek-flash/", &catalog), None);
        assert_eq!(split_pi_model_ref("/foo", &catalog), None);
        assert_eq!(split_pi_model_ref("foo/", &catalog), None);

        // 2. Conflict precedence: exact `provider/id` takes precedence over bare slash-containing `m.id`
        // regardless of catalog ordering.
        let conflict_slash_first = vec![
            make_model("magpie", "group/deepseek-flash", true),
            make_model("group", "deepseek-flash", true),
        ];
        assert_eq!(
            split_pi_model_ref("group/deepseek-flash", &conflict_slash_first),
            Some(("group".into(), "deepseek-flash".into()))
        );
        assert_eq!(
            split_pi_model_ref("magpie/group/deepseek-flash", &conflict_slash_first),
            Some(("magpie".into(), "group/deepseek-flash".into()))
        );

        let conflict_exact_first = vec![
            make_model("group", "deepseek-flash", true),
            make_model("magpie", "group/deepseek-flash", true),
        ];
        assert_eq!(
            split_pi_model_ref("group/deepseek-flash", &conflict_exact_first),
            Some(("group".into(), "deepseek-flash".into()))
        );
        assert_eq!(
            split_pi_model_ref("magpie/group/deepseek-flash", &conflict_exact_first),
            Some(("magpie".into(), "group/deepseek-flash".into()))
        );

        // 3. `validate_pi_thinking_level` resolves slash-containing bare IDs & full refs and checks `reasoning`.
        let levels = vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::High];
        let reasoning_catalog = vec![
            make_model("magpie", "group/deepseek-flash", true),
            make_model("magpie", "group/deepseek-chat", false),
        ];
        assert_eq!(
            validate_pi_thinking_level(
                &reasoning_catalog,
                &levels,
                Some("group/deepseek-flash"),
                ThinkingLevel::High,
            )
            .unwrap(),
            "high"
        );
        assert_eq!(
            validate_pi_thinking_level(
                &reasoning_catalog,
                &levels,
                Some("magpie/group/deepseek-flash"),
                ThinkingLevel::High,
            )
            .unwrap(),
            "high"
        );
        assert!(
            validate_pi_thinking_level(
                &reasoning_catalog,
                &levels,
                Some("group/deepseek-chat"),
                ThinkingLevel::High,
            )
            .is_err()
        );
        assert!(
            validate_pi_thinking_level(
                &reasoning_catalog,
                &levels,
                Some("magpie/group/deepseek-chat"),
                ThinkingLevel::High,
            )
            .is_err()
        );
        assert_eq!(
            validate_pi_thinking_level(
                &reasoning_catalog,
                &levels,
                Some("group/deepseek-chat"),
                ThinkingLevel::Off,
            )
            .unwrap(),
            "off"
        );
    }

    #[test]
    fn v3_19_pi_clone_and_fork_rpc_protocol_and_unsupported_detection() {
        use std::io::{BufRead, BufReader, Write};

        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();

        let srv = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut current_sid = "pi-orig-1".to_string();
            let mut current_file = "D:\\pi\\orig.jsonl".to_string();
            let send = |w: &mut std::io::PipeWriter, val: Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let id = msg["id"].as_str().unwrap_or("").to_string();
                let cmd = msg["type"].as_str().unwrap_or("");
                match cmd {
                    "clone" => {
                        current_sid = "pi-cloned-2".to_string();
                        current_file = "D:\\pi\\cloned-2.jsonl".to_string();
                        send(
                            &mut w,
                            json!({
                                "id": id,
                                "type": "response",
                                "command": "clone",
                                "success": true,
                                "data": { "cancelled": false }
                            }),
                        );
                    }
                    "fork" => {
                        let entry_id = msg["entryId"].as_str().unwrap_or("");
                        if entry_id == "bad-entry" {
                            send(
                                &mut w,
                                json!({
                                    "id": id,
                                    "type": "response",
                                    "command": "fork",
                                    "success": false,
                                    "error": "Unknown command: fork"
                                }),
                            );
                        } else {
                            current_sid = "pi-forked-3".to_string();
                            current_file = "D:\\pi\\forked-3.jsonl".to_string();
                            send(
                                &mut w,
                                json!({
                                    "id": id,
                                    "type": "response",
                                    "command": "fork",
                                    "success": true,
                                    "data": { "text": "原问题文本", "cancelled": false }
                                }),
                            );
                        }
                    }
                    "get_state" => {
                        send(
                            &mut w,
                            json!({
                                "id": id,
                                "type": "response",
                                "command": "get_state",
                                "success": true,
                                "data": {
                                    "sessionId": current_sid,
                                    "sessionFile": current_file,
                                    "isStreaming": false,
                                    "isCompacting": false
                                }
                            }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        let mut client = PiClient::from_io(s2c_read, c2s_write);
        let cloned = client.clone_session().expect("Pi clone succeeds");
        assert!(!cloned.cancelled);
        assert_eq!(cloned.session_id.as_deref(), Some("pi-cloned-2"));
        assert_eq!(cloned.session_file.as_deref(), Some("D:\\pi\\cloned-2.jsonl"));

        let forked = client.fork_session("entry-10").expect("Pi fork succeeds");
        assert!(!forked.cancelled);
        assert_eq!(forked.text.as_deref(), Some("原问题文本"));
        assert_eq!(forked.session_id.as_deref(), Some("pi-forked-3"));
        assert_eq!(forked.session_file.as_deref(), Some("D:\\pi\\forked-3.jsonl"));

        let err = client.fork_session("bad-entry").expect_err("unknown command");
        assert!(is_pi_fork_unsupported_error(&err));

        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();
    }

    #[test]
    fn wo090_p01_bounded_line_reader_discards_oversized_without_stalling_and_salvages_headers() {
        use std::io::Cursor;

        // 1. Direct bounded-line reader check: oversized line is drained cleanly and next line stays intact.
        let oversized_tool_end = format!(
            "{{\"type\":\"tool_execution_end\",\"toolCallId\":\"tc-big\",\"toolName\":\"read\",\"isError\":false,\"result\":\"{}\"}}\n{{\"type\":\"agent_end\"}}\n",
            "x".repeat(8192)
        );
        let mut cursor = BufReader::new(Cursor::new(oversized_tool_end.into_bytes()));
        let first = read_bounded_line(&mut cursor, 512, 256).expect("read oversized line");
        match first {
            BoundedLine::Oversized {
                prefix,
                total_bytes,
            } => {
                assert!(total_bytes > 8192);
                assert!(prefix.len() <= 256);
                let salvage = salvage_oversized_pi_frame(&prefix);
                assert_eq!(salvage.frame_type.as_deref(), Some("tool_execution_end"));
                assert!(salvage.content_lost);
                let head = salvage.head.expect("salvaged tool_execution_end head");
                assert_eq!(head["type"], "tool_execution_end");
                assert_eq!(head["toolCallId"], "tc-big");
                assert_eq!(head["toolName"], "read");
                assert_eq!(head["isError"], false);
            }
            other => panic!("expected Oversized, got {other:?}"),
        }
        let second = read_bounded_line(&mut cursor, 512, 256).expect("read following line");
        assert_eq!(
            second,
            BoundedLine::Complete("{\"type\":\"agent_end\"}\n".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 512, 256).expect("eof"),
            BoundedLine::Eof
        );

        // 2. Salvage covers all required lifecycle event types and marks `content_lost = true`.
        let msg_start = salvage_oversized_pi_frame(
            r#"{"type":"message_start","message":{"role":"assistant","id":"m-1","padding":"..."#,
        );
        assert!(msg_start.content_lost);
        assert_eq!(msg_start.head.as_ref().unwrap()["type"], "message_start");
        assert_eq!(
            msg_start.head.as_ref().unwrap()["message"]["role"],
            "assistant"
        );

        let msg_end = salvage_oversized_pi_frame(
            r#"{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"..."#,
        );
        assert!(msg_end.content_lost);
        assert_eq!(msg_end.head.as_ref().unwrap()["type"], "message_end");
        assert_eq!(
            msg_end.head.as_ref().unwrap()["message"]["stopReason"],
            "stop"
        );

        for lifecycle in [
            "turn_end",
            "agent_end",
            "compaction_end",
            "auto_compaction_end",
        ] {
            let salvaged = salvage_oversized_pi_frame(&format!(
                "{{\"type\":\"{lifecycle}\",\"hugePayload\":\"aaaa"
            ));
            assert!(salvaged.content_lost);
            assert_eq!(salvaged.frame_type.as_deref(), Some(lifecycle));
            assert_eq!(salvaged.head.as_ref().unwrap()["type"], lifecycle);
        }

        // 3. End-to-end PiClient over pipe with a >4 MiB tool_execution_end frame followed by agent_end.
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let writer_handle = thread::spawn(move || {
            let _keep_read = c2s_read;
            let start = r#"{"type":"tool_execution_start","toolCallId":"tc-4m","toolName":"read","args":{"path":"big.bin"}}"#;
            let _ = writeln!(s2c_write, "{start}");
            let huge = "a".repeat(MAX_NDJSON_FRAME_BYTES + 4096);
            let _ = write!(
                s2c_write,
                "{{\"type\":\"tool_execution_end\",\"toolCallId\":\"tc-4m\",\"toolName\":\"read\",\"isError\":false,\"result\":\"{huge}\"}}\n"
            );
            let _ = writeln!(s2c_write, "{{\"type\":\"agent_end\"}}");
            let _ = s2c_write.flush();
        });

        let mut client = PiClient::from_io(s2c_read, c2s_write);
        let mut saw_tool_start = false;
        let mut saw_tool_end = false;
        let mut saw_oversized_lost = false;
        let mut saw_agent_end = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_agent_end {
            match client
                .event_receiver()
                .recv_timeout(Duration::from_millis(200))
            {
                Ok(PiEvent::ToolExecutionStart { tool_call_id, .. }) if tool_call_id == "tc-4m" => {
                    saw_tool_start = true;
                }
                Ok(PiEvent::ToolExecutionEnd {
                    tool_call_id,
                    is_error,
                    ..
                }) if tool_call_id == "tc-4m" => {
                    assert!(!is_error);
                    saw_tool_end = true;
                }
                Ok(PiEvent::OversizedFrameSkipped {
                    frame_type,
                    total_bytes,
                    content_lost,
                }) => {
                    assert_eq!(frame_type.as_deref(), Some("tool_execution_end"));
                    assert!(total_bytes > MAX_NDJSON_FRAME_BYTES);
                    assert!(content_lost);
                    saw_oversized_lost = true;
                }
                Ok(PiEvent::AgentEnd { .. }) => {
                    saw_agent_end = true;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(saw_tool_start && saw_tool_end && saw_oversized_lost && saw_agent_end);
        let _ = client.shutdown(Duration::from_secs(2));
        let _ = writer_handle.join();
    }

    #[test]
    fn wo090_p01_extension_ui_dialog_count_and_byte_caps_auto_cancel_with_one_shot_warning() {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();

        let received_cancels = Arc::new(Mutex::new(Vec::<String>::new()));
        let cancels_ref = Arc::clone(&received_cancels);
        let reader_srv = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(val) = serde_json::from_str::<Value>(line.trim())
                    && val.get("type").and_then(Value::as_str) == Some("extension_ui_response")
                    && val.get("cancelled").and_then(Value::as_bool) == Some(true)
                    && let Some(id) = val.get("id").and_then(Value::as_str)
                {
                    cancels_ref.lock().unwrap().push(id.to_string());
                }
                line.clear();
            }
        });

        let mut client = PiClient::from_io(s2c_read, c2s_write);

        // 1. Single dialog over 512 KiB must be auto-cancelled immediately and warn once.
        let huge_msg = "m".repeat(MAX_PENDING_DIALOG_BYTES + 128);
        let _ = writeln!(
            s2c_write,
            "{}",
            json!({
                "type": "extension_ui_request",
                "id": "dlg-huge-1",
                "method": "confirm",
                "title": "Huge",
                "message": huge_msg,
            })
        );
        let _ = writeln!(
            s2c_write,
            "{}",
            json!({
                "type": "extension_ui_request",
                "id": "dlg-huge-2",
                "method": "confirm",
                "title": "Huge 2",
                "message": huge_msg,
            })
        );
        // 2. Fill up to MAX_PENDING_DIALOGS (32), then send 2 overflow dialogs.
        for i in 0..(MAX_PENDING_DIALOGS + 2) {
            let _ = writeln!(
                s2c_write,
                "{}",
                json!({
                    "type": "extension_ui_request",
                    "id": format!("dlg-{i}"),
                    "method": "confirm",
                    "title": format!("T-{i}"),
                    "message": "ok",
                })
            );
        }
        let _ = s2c_write.flush();

        let mut ui_req_count = 0usize;
        let mut limit_warnings = 0usize;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && ui_req_count < MAX_PENDING_DIALOGS {
            match client
                .event_receiver()
                .recv_timeout(Duration::from_millis(150))
            {
                Ok(PiEvent::ExtensionUiRequest(_)) => ui_req_count += 1,
                Ok(PiEvent::ExtensionUiLimitExceeded { .. }) => limit_warnings += 1,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        // Drain any trailing events briefly to confirm no duplicate limit warning was emitted.
        while let Ok(ev) = client
            .event_receiver()
            .recv_timeout(Duration::from_millis(80))
        {
            if matches!(ev, PiEvent::ExtensionUiLimitExceeded { .. }) {
                limit_warnings += 1;
            }
        }

        assert_eq!(ui_req_count, MAX_PENDING_DIALOGS);
        assert_eq!(client.pending_interaction_count(), MAX_PENDING_DIALOGS);
        assert_eq!(
            limit_warnings, 1,
            "dialog quota overflow warning must be emitted only once per turn"
        );

        // Wait briefly for writer thread to flush the 4 auto-cancellations (2 huge + 2 count overflow).
        let cancel_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < cancel_deadline && received_cancels.lock().unwrap().len() < 4 {
            thread::sleep(Duration::from_millis(10));
        }
        {
            let cancels = received_cancels.lock().unwrap();
            assert!(cancels.contains(&"dlg-huge-1".to_string()));
            assert!(cancels.contains(&"dlg-huge-2".to_string()));
            assert!(cancels.contains(&format!("dlg-{MAX_PENDING_DIALOGS}")));
            assert!(cancels.contains(&format!("dlg-{}", MAX_PENDING_DIALOGS + 1)));
        }

        drop(s2c_write);
        let _ = client.shutdown(Duration::from_secs(2));
        let _ = reader_srv.join();
    }

    #[test]
    fn wo090_p02_p03_p04_state_pending_count_session_stats_compaction_tokens_and_login_detection() {
        // 1. PiSessionState::is_idle & is_not_signed_in checks.
        let busy_state = parse_pi_session_state(json!({
            "sessionId": "s-1",
            "isStreaming": false,
            "isCompacting": false,
            "pendingMessageCount": 2,
            "model": { "provider": "anthropic", "id": "claude-sonnet-4" }
        }));
        assert_eq!(busy_state.pending_message_count, 2);
        assert!(!busy_state.is_idle());
        assert!(!busy_state.is_not_signed_in());

        let idle_state = parse_pi_session_state(json!({
            "sessionId": "s-1",
            "isStreaming": false,
            "isCompacting": false,
            "model": { "provider": "anthropic", "id": "claude-sonnet-4" }
        }));
        assert_eq!(idle_state.pending_message_count, 0);
        assert!(idle_state.is_idle());

        let unknown_provider = parse_pi_session_state(json!({
            "sessionId": "s-2",
            "model": { "provider": "unknown", "id": "default" }
        }));
        assert!(unknown_provider.is_not_signed_in());

        let empty_provider = parse_pi_session_state(json!({
            "sessionId": "s-3",
            "model": { "provider": "", "id": "default" }
        }));
        assert!(empty_provider.is_not_signed_in());

        let omitted_model = parse_pi_session_state(json!({
            "sessionId": "s-4"
        }));
        assert!(!omitted_model.is_not_signed_in());

        // 2. PiContextUsage all-zero guard & message usage helper.
        let all_zero = PiContextUsage {
            tokens: Some(0),
            context_window: Some(0),
            percent: Some(0),
        };
        assert!(all_zero.is_all_zero_measurement());
        assert_eq!(all_zero.measured_tokens(), None);
        assert_eq!(all_zero.measured_window(), None);
        assert_eq!(
            parse_pi_message_usage_total(&json!({
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0
            })),
            None
        );
        assert_eq!(
            parse_pi_message_usage_total(&json!({
                "input": 100, "output": 50, "cacheRead": 25, "cacheWrite": 5
            })),
            Some(180)
        );

        // 3. `get_session_stats` RPC & `CompactionCompleted` tokens_before/estimated_tokens_after.
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let srv = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let id = msg["id"].as_str().unwrap_or("");
                let cmd = msg["type"].as_str().unwrap_or("");
                if cmd == "get_session_stats" {
                    let _ = writeln!(
                        s2c_write,
                        "{}",
                        json!({
                            "type": "response",
                            "id": id,
                            "command": "get_session_stats",
                            "success": true,
                            "data": {
                                "contextUsage": {
                                    "tokens": 34567,
                                    "contextWindow": 200000,
                                    "percent": 17.3
                                }
                            }
                        })
                    );
                    let _ = writeln!(
                        s2c_write,
                        "{}",
                        json!({
                            "type": "auto_compaction_end",
                            "result": {
                                "summary": "compacted",
                                "tokensBefore": 120000,
                                "estimatedTokensAfter": 14500
                            }
                        })
                    );
                    let _ = s2c_write.flush();
                }
                line.clear();
            }
        });

        let mut client = PiClient::from_io(s2c_read, c2s_write);
        let stats = client.get_session_stats().expect("get_session_stats");
        let usage = stats.context_usage.expect("contextUsage parsed");
        assert_eq!(usage.tokens, Some(34567));
        assert_eq!(usage.context_window, Some(200_000));
        assert_eq!(usage.percent, Some(17));

        let ev = client
            .event_receiver()
            .recv_timeout(Duration::from_secs(2))
            .expect("compaction completed event");
        match ev {
            PiEvent::CompactionCompleted {
                outcome,
                tokens_before,
                estimated_tokens_after,
                ..
            } => {
                assert_eq!(outcome, PiCompactionOutcome::Completed);
                assert_eq!(tokens_before, Some(120_000));
                assert_eq!(estimated_tokens_after, Some(14_500));
            }
            other => panic!("expected CompactionCompleted, got {other:?}"),
        }

        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();
    }
}
