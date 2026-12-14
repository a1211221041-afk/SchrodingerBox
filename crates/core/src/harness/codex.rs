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
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use flume::{Receiver, Sender, TrySendError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::harness::{
    HarnessError, JSONRPC_METHOD_NOT_FOUND, ServerRequestHandler, ServerRequestResponse,
};
use crate::model::{
    HarnessKind, ModelOption, ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem,
    UnifiedDiffFile,
};
use crate::process::{JobError, ManagedProcessTree, ProcessJob, discover_codex_binary};
use crate::theme::ToolCategory;

/// Bounded outbound JSON-RPC line queue capacity.
pub const DEFAULT_WRITER_QUEUE_CAPACITY: usize = 256;
/// Bounded inbound projected event queue capacity.
pub const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 1024;
/// Default RPC request timeout.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Number of recent stderr lines retained for diagnostics without risking pipe deadlock.
const MAX_STDERR_LINES: usize = 32;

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
        }
    }
}

/// Paginated response returned by `model/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelListResult {
    pub data: Vec<CodexModelInfo>,
    pub next_cursor: Option<String>,
}

/// Parameters for `thread/start`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadStartRequest {
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub approval_policy: Option<String>,
    pub sandbox: Option<String>,
}

/// Response returned by `thread/start`.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadStartResult {
    pub thread_id: String,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub reasoning_effort: Option<String>,
    pub raw: Value,
}

/// Parameters for `thread/resume`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadResumeRequest {
    pub thread_id: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub exclude_turns: bool,
}

/// Response returned by `thread/resume`.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadResumeResult {
    pub thread_id: String,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub reasoning_effort: Option<String>,
    pub raw: Value,
}

/// Parameters for `turn/start`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnStartRequest {
    pub thread_id: String,
    pub input_text: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub cwd: Option<String>,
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
    fn from_wire(raw: &str) -> Self {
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
            Self::UserMessage { id }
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
                        command.clone()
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
    },
    Warning {
        thread_id: Option<String>,
        message: String,
    },
    ServerRequestRejected {
        request_id: Value,
        method: String,
        reason: String,
    },
    TransportClosed {
        reason: String,
        recent_stderr: Vec<String>,
    },
}

type PendingRpcMap = Arc<Mutex<HashMap<i64, Sender<Result<Value, HarnessError>>>>>;

enum WriterCommand {
    Line(String),
    Shutdown,
}

/// Non-blocking line-delimited JSON-RPC 2.0 stdio client for `codex app-server --stdio`.
pub struct CodexClient {
    process: Option<ManagedProcessTree>,
    writer_tx: Option<Sender<WriterCommand>>,
    event_rx: Receiver<CodexEvent>,
    pending: PendingRpcMap,
    next_id: AtomicI64,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl CodexClient {
    /// Spawns `codex app-server --stdio` (or a custom test binary) inside a Windows Job Object
    /// and starts independent stdio reader, writer, and stderr drain threads.
    pub fn spawn(
        config: &CodexLaunchConfig,
        server_request_handler: Option<ServerRequestHandler>,
    ) -> Result<Self, HarnessError> {
        let mut cmd = Command::new(&config.program);
        cmd.args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(ref cwd) = config.cwd {
            cmd.current_dir(cwd);
        }
        for (k, v) in &config.env {
            cmd.env(k, v);
        }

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
        let (writer_tx, writer_rx) = flume::bounded::<WriterCommand>(DEFAULT_WRITER_QUEUE_CAPACITY);
        let (event_tx, event_rx) = flume::bounded::<CodexEvent>(DEFAULT_EVENT_QUEUE_CAPACITY);
        let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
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
            .expect("failed to spawn codex-stdio-writer thread");

        let reader_pending = Arc::clone(&pending);
        let reader_writer_tx = writer_tx.clone();
        let reader_stderr = Arc::clone(&stderr_lines);
        let reader_thread = thread::Builder::new()
            .name("codex-stdio-reader".to_string())
            .spawn(move || {
                run_reader_loop(
                    reader,
                    reader_pending,
                    reader_writer_tx,
                    event_tx,
                    reader_stderr,
                    server_request_handler,
                );
            })
            .expect("failed to spawn codex-stdio-reader thread");

        Self {
            process,
            writer_tx: Some(writer_tx),
            event_rx,
            pending,
            next_id: AtomicI64::new(1),
            stderr_lines,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
            stderr_thread,
        }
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
                "experimentalApi": false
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
        let mut params = serde_json::Map::new();
        if let Some(ref cwd) = req.cwd {
            params.insert("cwd".to_string(), Value::String(cwd.clone()));
        }
        if let Some(ref model) = req.model {
            params.insert("model".to_string(), Value::String(model.clone()));
        }
        if let Some(ref policy) = req.approval_policy {
            params.insert("approvalPolicy".to_string(), Value::String(policy.clone()));
        }
        if let Some(ref sandbox) = req.sandbox {
            params.insert("sandbox".to_string(), Value::String(sandbox.clone()));
        }

        let value = self.request("thread/start", Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
        let thread_id = value
            .get("thread")
            .and_then(|t| str_field(t, "id"))
            .ok_or_else(|| {
                HarnessError::new(format!("thread/start response missing thread.id: {value}"))
            })?;
        Ok(ThreadStartResult {
            thread_id,
            model: str_field(&value, "model"),
            cwd: str_field(&value, "cwd"),
            reasoning_effort: str_field(&value, "reasoningEffort"),
            raw: value,
        })
    }

    /// Resumes an existing Codex thread by its persisted `native_session_id` (`thread/resume`).
    pub fn thread_resume(
        &self,
        req: &ThreadResumeRequest,
    ) -> Result<ThreadResumeResult, HarnessError> {
        let mut params = serde_json::Map::new();
        params.insert("threadId".to_string(), Value::String(req.thread_id.clone()));
        params.insert("excludeTurns".to_string(), Value::Bool(req.exclude_turns));
        if let Some(ref cwd) = req.cwd {
            params.insert("cwd".to_string(), Value::String(cwd.clone()));
        }
        if let Some(ref model) = req.model {
            params.insert("model".to_string(), Value::String(model.clone()));
        }

        let value = self.request("thread/resume", Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
        let thread_id = value
            .get("thread")
            .and_then(|t| str_field(t, "id"))
            .unwrap_or_else(|| req.thread_id.clone());
        Ok(ThreadResumeResult {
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

    /// Starts a new turn on `req.thread_id` (`turn/start`) carrying text input, model, and effort.
    pub fn turn_start(&self, req: &TurnStartRequest) -> Result<TurnStartResult, HarnessError> {
        let mut params = serde_json::Map::new();
        params.insert("threadId".to_string(), Value::String(req.thread_id.clone()));
        params.insert(
            "input".to_string(),
            json!([{
                "type": "text",
                "text": req.input_text,
                "text_elements": []
            }]),
        );
        if let Some(ref model) = req.model {
            params.insert("model".to_string(), Value::String(model.clone()));
        }
        if let Some(ref effort) = req.effort {
            params.insert("effort".to_string(), Value::String(effort.clone()));
        }
        if let Some(ref cwd) = req.cwd {
            params.insert("cwd".to_string(), Value::String(cwd.clone()));
        }

        let value = self.request("turn/start", Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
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
    /// verifies zero surviving PIDs, and joins all stdio threads.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<(), HarnessError> {
        // Signal the writer thread explicitly so it drops `stdin` immediately (even while the
        // reader thread still holds a clone of `writer_tx` for server-request replies).
        if let Some(tx) = self.writer_tx.take() {
            let _ = tx.send_timeout(WriterCommand::Shutdown, Duration::from_millis(200));
        }

        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }

        let mut proc_err: Option<HarnessError> = None;
        if let Some(ref mut tree) = self.process {
            let grace = timeout.min(Duration::from_millis(400));
            if let Err(err) = tree.shutdown_gracefully_or_terminate(grace, timeout) {
                proc_err = Some(HarnessError::new(format!(
                    "shutting down codex process tree failed: {err}"
                )));
            }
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

fn run_reader_loop<R: Read>(
    reader: R,
    pending: PendingRpcMap,
    writer_tx: Sender<WriterCommand>,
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
            let reply = if let Some(ref handler) = server_request_handler {
                handler(&request_id, method_name, &params)
            } else {
                let reason = format!(
                    "server request '{method_name}' is not supported by this workbench version"
                );
                send_event_nonblocking(
                    &event_tx,
                    CodexEvent::ServerRequestRejected {
                        request_id: request_id.clone(),
                        method: method_name.to_string(),
                        reason: reason.clone(),
                    },
                );
                ServerRequestResponse::Error {
                    code: JSONRPC_METHOD_NOT_FOUND,
                    message: reason,
                    data: None,
                }
            };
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
            if let Ok(encoded) = serde_json::to_string(&wire_reply) {
                let _ = writer_tx.try_send(WriterCommand::Line(encoded));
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
                    let msg = err_val
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown JSON-RPC error")
                        .to_string();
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
                send_event_nonblocking(&event_tx, event);
            }
        }
    }

    // Fail any in-flight callers immediately when transport terminates.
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
    send_event_nonblocking(
        &event_tx,
        CodexEvent::TransportClosed {
            reason: close_reason,
            recent_stderr,
        },
    );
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
        "turn/diff/updated" => Some(CodexEvent::TurnDiffUpdated {
            thread_id: str_field(params, "threadId")?,
            turn_id: str_field(params, "turnId").unwrap_or_default(),
            diff: str_field(params, "diff").unwrap_or_default(),
        }),
        "thread/tokenUsage/updated" => {
            let thread_id = str_field(params, "threadId")?;
            let turn_id = str_field(params, "turnId").unwrap_or_default();
            let usage = params.get("tokenUsage")?;
            let last_total = usage
                .get("last")
                .and_then(|l| l.get("totalTokens"))
                .and_then(Value::as_i64)
                .and_then(|v| u64::try_from(v).ok());
            let last_input = usage
                .get("last")
                .and_then(|l| l.get("inputTokens"))
                .and_then(Value::as_i64)
                .and_then(|v| u64::try_from(v).ok());
            let total_tokens = usage
                .get("total")
                .and_then(|t| t.get("totalTokens"))
                .and_then(Value::as_i64)
                .and_then(|v| u64::try_from(v).ok());
            let context_used_tokens = last_total
                .filter(|&v| v > 0)
                .or_else(|| last_input.filter(|&v| v > 0))
                .or(total_tokens);
            let context_window_tokens = usage
                .get("modelContextWindow")
                .and_then(Value::as_i64)
                .and_then(|v| u64::try_from(v).ok());
            Some(CodexEvent::TokenUsageUpdated {
                thread_id,
                turn_id,
                context_used_tokens,
                total_tokens,
                context_window_tokens,
            })
        }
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
            Some(CodexEvent::Error {
                thread_id,
                turn_id,
                message,
                will_retry,
            })
        }
        "warning" => Some(CodexEvent::Warning {
            thread_id: str_field(params, "threadId"),
            message: str_field(params, "message")?,
        }),
        _ => None,
    }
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

    Some(CodexModelInfo {
        id,
        model,
        display_name,
        description,
        default_reasoning_effort,
        supported_reasoning_efforts,
        is_default,
        hidden,
    })
}

fn parse_thread_item(val: &Value) -> Option<CodexThreadItem> {
    let id = str_field(val, "id")?;
    let item_type = str_field(val, "type")?;

    match item_type.as_str() {
        "userMessage" => Some(CodexThreadItem::UserMessage { id }),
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
            let changes = val
                .get("changes")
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
                .unwrap_or_default();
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
                                    "method": "item/commandExecution/requestApproval",
                                    "params": { "threadId": "codex-thr-100" }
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
            })
            .expect("thread/resume");
        assert_eq!(resumed.thread_id, "codex-thr-100");

        let read_val = client.thread_read("codex-thr-100", false).expect("thread/read");
        assert_eq!(read_val["thread"]["id"], "codex-thr-100");

        let turn1 = client
            .turn_start(&TurnStartRequest {
                thread_id: "codex-thr-100".to_string(),
                input_text: "run tests".to_string(),
                model: Some("gpt-5.3-codex".to_string()),
                effort: Some("high".to_string()),
                cwd: Some(r"D:\Projects\demo".to_string()),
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
        assert!(collected.iter().any(|e| matches!(e, CodexEvent::ServerRequestRejected { method, .. } if method == "item/commandExecution/requestApproval")));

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
                model: Some("gpt-5.3-codex".to_string()),
                effort: Some("high".to_string()),
                cwd: None,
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
}
