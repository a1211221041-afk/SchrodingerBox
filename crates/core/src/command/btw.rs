//! Isolated, read-only `/btw` sidebar explanation execution channel (`WO-120B`).
//!
//! Hard invariants:
//! - **Zero main-session pollution**: NEVER writes SQLite `threads` / `transcript_items` and
//!   NEVER touches any active main-thread Codex / Pi / agy native session.
//! - **Read-only stateless execution**: spawns an ephemeral, non-interactive single-shot CLI
//!   process via [`ManagedProcessTree`] with sanitized environment, cooperative cancellation
//!   token, bounded stdout/stderr readers, and unified deadline cleanup.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::*;
use crate::harness::agy::AGY_CLI_DISABLE_AUTO_UPDATE_ENV;
use crate::harness::apply_sanitized_harness_env;
use crate::process::{
    ManagedProcessTree, discover_agy_binary, discover_codex_binary, discover_pi_binary,
};

/// Default wall-clock timeout for one isolated `/btw` side-explain invocation.
const BTW_EXPLAIN_TIMEOUT: Duration = Duration::from_secs(180);
/// Maximum stdout bytes accepted per `/btw` side-explain turn (4 MiB).
const MAX_BTW_STDOUT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum single stdout line bytes accepted before rejecting oversized output (512 KiB).
const MAX_BTW_LINE_BYTES: usize = 512 * 1024;
/// Maximum stderr bytes retained for diagnostic error reporting (64 KiB).
const MAX_BTW_STDERR_BYTES: usize = 64 * 1024;
/// Maximum UTF-8 byte length passed inline via `agy --print <prompt>` (safely under Windows 32K CreateProcess limit).
const MAX_AGY_CLI_PROMPT_BYTES: usize = 24 * 1024;

/// One collected excerpt item passed into [`build_btw_explain_prompt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtwPromptExcerpt {
    pub source_label: String,
    pub quote: String,
    pub question: Option<String>,
}

/// One prior turn inside an isolated `/btw` side-explain conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtwPromptHistoryTurn {
    pub is_assistant: bool,
    pub content: String,
}

/// Builds a self-contained, strictly read-only prompt for an isolated `/btw` side-explain turn.
///
/// Pure function: touches neither SQLite nor the filesystem. Embeds explicit read-only / no-tool
/// guardrails, optional frozen main-thread context snapshot, all collected excerpts (including
/// per-excerpt follow-up questions), prior side-session conversation history, and the current
/// user question.
pub fn build_btw_explain_prompt(
    items: &[BtwPromptExcerpt],
    user_question: &str,
    context_snapshot: &str,
    history: &[BtwPromptHistoryTurn],
) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("[SYSTEM / 独立只读侧栏解释 (/btw)]\n");
    out.push_str(
        "你正在为用户的独立侧边旁白解释会话（/btw）提供答疑，必须严格遵守以下只读约束：\n",
    );
    out.push_str("1. 仅作独立只读解释与答疑，绝对不执行任何写操作、不修改文件、不运行命令、不调用任何工具。\n");
    out.push_str("2. 本旁白会话与主会话完全隔离，不会写入主会话历史，也不要假设能改动主会话状态。\n");
    out.push_str(
        "3. 直接、清晰、凝练地回答；若有多个收集片段，请按编号 [1]、[2] 逐条解释，并在末尾给出简短总结结论。\n",
    );

    let snapshot_trimmed = context_snapshot.trim();
    if !snapshot_trimmed.is_empty() {
        out.push_str("\n<main_thread_context_snapshot>\n");
        out.push_str(snapshot_trimmed);
        out.push_str("\n</main_thread_context_snapshot>\n");
    }

    if !items.is_empty() {
        out.push_str("\n<collected_excerpts>\n");
        for (idx, item) in items.iter().enumerate() {
            let num = idx + 1;
            let source = item.source_label.trim();
            if source.is_empty() {
                out.push_str(&format!("[{num}]\n"));
            } else {
                out.push_str(&format!("[{num}] 来源：{source}\n"));
            }
            out.push_str("摘录：\n");
            out.push_str(item.quote.trim());
            out.push('\n');
            if let Some(q) = item.question.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                out.push_str("单条追问：");
                out.push_str(q);
                out.push('\n');
            }
            out.push('\n');
        }
        out.push_str("</collected_excerpts>\n");
    }

    if !history.is_empty() {
        out.push_str("\n<btw_side_session_history>\n");
        for turn in history {
            let text = turn.content.trim();
            if text.is_empty() {
                continue;
            }
            let role = if turn.is_assistant { "旁白助手" } else { "用户" };
            out.push_str(&format!("{role}：{text}\n"));
        }
        out.push_str("</btw_side_session_history>\n");
    }

    let question_trimmed = user_question.trim();
    out.push_str("\n<user_question>\n");
    if !question_trimmed.is_empty() {
        out.push_str(question_trimmed);
    } else if !items.is_empty() {
        out.push_str("请结合主会话上下文快照，逐条解释以上收集的片段并给出简明结论。");
    } else {
        out.push_str("请基于主会话上下文快照给出简明解释。");
    }
    out.push_str("\n</user_question>\n");
    out
}

pub(super) struct ActiveBtwTask {
    pub(super) thread_id: String,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) handle: JoinHandle<()>,
}

struct BtwCliSpec {
    program: PathBuf,
    args: Vec<String>,
    extra_env: Vec<(String, String)>,
    prompt_via_stdin: bool,
    parse_agy_stream_json: bool,
}

fn is_windows_batch_shim(program: &Path) -> bool {
    program
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

/// Bounds a `/btw` prompt to `max_bytes` UTF-8 bytes while strictly preserving the leading
/// read-only system guardrail and the full trailing `<user_question>...</user_question>` block.
///
/// Trimming priority when `prompt.len() > max_bytes`:
/// 1. Drop oldest turns from `<btw_side_session_history>` first.
/// 2. If still over budget, truncate the middle snapshot / excerpts section within the remaining
///    byte budget while keeping both the system guardrail header and full `<user_question>`.
fn bound_btw_prompt_preserving_question(prompt: &str, max_bytes: usize) -> String {
    if prompt.len() <= max_bytes {
        return prompt.to_string();
    }
    let Some(q_idx) = prompt
        .rfind("\n<user_question>\n")
        .or_else(|| prompt.rfind("<user_question>"))
    else {
        return truncate_utf8_bytes(prompt, max_bytes).0.to_string();
    };

    let prefix = &prompt[..q_idx];
    let question_block = &prompt[q_idx..];

    if question_block.len() >= max_bytes {
        return truncate_utf8_bytes(question_block, max_bytes).0.to_string();
    }

    let prefix_budget = max_bytes - question_block.len();

    // Step 1: Drop oldest turns from `<btw_side_session_history>` before touching excerpts/snapshot.
    let trimmed_prefix = trim_oldest_btw_history(prefix, prefix_budget);
    if trimmed_prefix.len() <= prefix_budget {
        let mut out = String::with_capacity(trimmed_prefix.len() + question_block.len());
        out.push_str(&trimmed_prefix);
        out.push_str(question_block);
        return out;
    }

    // Step 2: Preserve the leading system guardrail (up to first `\n<`) and allocate any
    // remaining budget to middle context/excerpts before re-attaching full `<user_question>`.
    let marker = "\n…（上下文或摘录已按命令行预算截断）\n";
    let (system_header, middle) = match trimmed_prefix.find("\n<") {
        Some(idx) => (&trimmed_prefix[..idx], &trimmed_prefix[idx..]),
        None => ("", trimmed_prefix.as_str()),
    };

    let mut out = String::with_capacity(max_bytes);
    if !system_header.is_empty() && system_header.len() <= prefix_budget {
        out.push_str(system_header);
        let rem = prefix_budget - system_header.len();
        if rem > marker.len() && !middle.is_empty() {
            let keep = rem - marker.len();
            let (slice, _) = truncate_utf8_bytes(middle, keep);
            out.push_str(slice);
            out.push_str(marker);
        }
    } else if prefix_budget > marker.len() {
        let keep = prefix_budget - marker.len();
        let (slice, _) = truncate_utf8_bytes(&trimmed_prefix, keep);
        out.push_str(slice);
        out.push_str(marker);
    } else {
        let (slice, _) = truncate_utf8_bytes(&trimmed_prefix, prefix_budget);
        out.push_str(slice);
    }
    out.push_str(question_block);
    debug_assert!(out.len() <= max_bytes);
    out
}

fn trim_oldest_btw_history(prefix: &str, max_prefix_bytes: usize) -> String {
    if prefix.len() <= max_prefix_bytes {
        return prefix.to_string();
    }
    const OPEN: &str = "\n<btw_side_session_history>\n";
    const CLOSE: &str = "</btw_side_session_history>\n";
    let Some(open_pos) = prefix.rfind(OPEN) else {
        return prefix.to_string();
    };
    let body_start = open_pos + OPEN.len();
    let Some(rel_close) = prefix[body_start..].find(CLOSE) else {
        return prefix.to_string();
    };
    let body_end = body_start + rel_close;
    let before = &prefix[..open_pos];
    let after = &prefix[body_end + CLOSE.len()..];
    let body = &prefix[body_start..body_end];

    let lines: Vec<&str> = body.lines().collect();
    for drop_count in 1..=lines.len() {
        let kept = &lines[drop_count..];
        let candidate = if kept.is_empty() {
            format!("{before}{after}")
        } else {
            format!("{before}{OPEN}{}\n{CLOSE}{after}", kept.join("\n"))
        };
        if candidate.len() <= max_prefix_bytes || drop_count == lines.len() {
            return candidate;
        }
    }
    format!("{before}{after}")
}

/// Validates an optional CLI `--model` identifier against option/shell injection characters
/// (aligned with `watch.rs` watchdog judge guardrails).
fn validate_btw_model_id(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(model) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if model.starts_with('-')
        || model.contains(['\0', '\r', '\n', '&', '|', '<', '>', '%', '^', '!', '"'])
    {
        return Err("无效的模型标识（不能以 - 开头或包含特殊控制字符）".to_string());
    }
    Ok(Some(model.to_string()))
}

fn resolve_btw_cli_spec(
    harness: HarnessKind,
    model_id: Option<&str>,
    prompt: &str,
    codex_mode: &CoreCodexMode,
    pi_mode: &CorePiMode,
    agy_mode: &CoreAgyMode,
) -> Result<BtwCliSpec, String> {
    let model = validate_btw_model_id(model_id)?;
    match harness {
        HarnessKind::Codex => {
            let (program, extra_env) = match codex_mode {
                CoreCodexMode::Disabled => {
                    return Err("Codex 引擎未启用，无法发起独立旁白解释".to_string());
                }
                CoreCodexMode::AutoDiscover { override_path } => {
                    let bin = discover_codex_binary(override_path.as_deref()).ok_or_else(|| {
                        "未在本机找到 codex 可执行文件，无法发起旁白解释".to_string()
                    })?;
                    (bin, Vec::new())
                }
                CoreCodexMode::CustomLaunch(cfg) => (cfg.program.clone(), cfg.env.clone()),
            };
            let mut args = vec![
                "exec".to_string(),
                "--ephemeral".to_string(),
                "--skip-git-repo-check".to_string(),
                "--sandbox".to_string(),
                "read-only".to_string(),
                "-c".to_string(),
                "mcp_servers={}".to_string(),
                "--color".to_string(),
                "never".to_string(),
            ];
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m);
            }
            args.push("-".to_string());
            Ok(BtwCliSpec {
                program,
                args,
                extra_env,
                prompt_via_stdin: true,
                parse_agy_stream_json: false,
            })
        }
        HarnessKind::Pi => {
            let (program, mut extra_env) = match pi_mode {
                CorePiMode::Disabled => {
                    return Err("Pi 引擎未启用，无法发起独立旁白解释".to_string());
                }
                CorePiMode::AutoDiscover { override_path } => {
                    let bin = discover_pi_binary(override_path.as_deref()).ok_or_else(|| {
                        "未在本机找到 pi 可执行文件，无法发起旁白解释".to_string()
                    })?;
                    (bin, Vec::new())
                }
                CorePiMode::CustomLaunch(cfg) => (cfg.program.clone(), cfg.env.clone()),
            };
            if !extra_env.iter().any(|(k, _)| k == "PI_SKIP_VERSION_CHECK") {
                extra_env.push(("PI_SKIP_VERSION_CHECK".to_string(), "1".to_string()));
            }
            if !extra_env.iter().any(|(k, _)| k == "PI_TELEMETRY") {
                extra_env.push(("PI_TELEMETRY".to_string(), "0".to_string()));
            }
            let mut args = vec![
                "--print".to_string(),
                "--no-session".to_string(),
                "--no-tools".to_string(),
                "--no-mcp".to_string(),
                "--no-extensions".to_string(),
                "--no-skills".to_string(),
                "--no-context-files".to_string(),
                "--no-prompt-templates".to_string(),
            ];
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m);
            }
            Ok(BtwCliSpec {
                program,
                args,
                extra_env,
                prompt_via_stdin: true,
                parse_agy_stream_json: false,
            })
        }
        HarnessKind::Agy => {
            let (program, mut extra_env) = match agy_mode {
                CoreAgyMode::Disabled => {
                    return Err("agy 引擎未启用，无法发起独立旁白解释".to_string());
                }
                CoreAgyMode::AutoDiscover { override_path } => {
                    let bin = discover_agy_binary(override_path.as_deref()).ok_or_else(|| {
                        "未在本机找到 agy 可执行文件，无法发起旁白解释".to_string()
                    })?;
                    (bin, Vec::new())
                }
                CoreAgyMode::CustomLaunch(cfg) => (cfg.program.clone(), cfg.env.clone()),
            };
            // Never pass arbitrary multi-line prompts via argv into a Windows `.cmd`/`.bat` shim,
            // where cmd.exe performs secondary `%VAR%` / `&` / `|` / newline parsing.
            if is_windows_batch_shim(&program) {
                return Err(
                    "agy 旁白解释不支持通过 .cmd/.bat 批处理脚本传递提示词参数，请使用原生 agy.EXE"
                        .to_string(),
                );
            }
            if !extra_env
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV))
            {
                extra_env.push((
                    AGY_CLI_DISABLE_AUTO_UPDATE_ENV.to_string(),
                    "true".to_string(),
                ));
            }
            let mut args = vec![
                "--mode".to_string(),
                "plan".to_string(),
                "--sandbox".to_string(),
                "--no-server".to_string(),
                "--disable-slash-commands".to_string(),
                "--print-timeout".to_string(),
                "170s".to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
            ];
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m);
            }
            let bounded_prompt =
                bound_btw_prompt_preserving_question(prompt, MAX_AGY_CLI_PROMPT_BYTES);
            args.push("--print".to_string());
            args.push(bounded_prompt);
            Ok(BtwCliSpec {
                program,
                args,
                extra_env,
                prompt_via_stdin: false,
                parse_agy_stream_json: true,
            })
        }
    }
}

fn build_btw_command(spec: &BtwCliSpec, cwd: Option<&Path>) -> Command {
    // Always spawn `spec.program` directly (never hand-wrap `cmd.exe /c`) so Rust std's built-in
    // BatBadBut escaping and validation stay active on Windows batch shims (such as `pi.cmd`).
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);

    if spec.prompt_via_stdin {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(dir) = cwd.filter(|p| p.is_dir()) {
        cmd.current_dir(dir);
    } else {
        cmd.current_dir(std::env::temp_dir());
    }
    apply_sanitized_harness_env(&mut cmd, &spec.extra_env);
    // Explicitly scrub all session-control environment variables after `extra_env` so isolated
    // `/btw` processes can never access main-session control pipes or bearer tokens.
    cmd.env_remove(ENV_SB_CONTROL_PIPE)
        .env_remove(ENV_SB_SESSION_TOKEN)
        .env_remove(ENV_SB_CLI_PATH)
        .env_remove(ENV_SB_PARENT_PID)
        .env_remove(ENV_WORKBENCH_CONTROL_PIPE)
        .env_remove(ENV_WORKBENCH_SESSION_TOKEN)
        .env_remove(ENV_WORKBENCH_CLI_PATH)
        .env_remove(ENV_WORKBENCH_PARENT_PID);
    cmd
}

/// Extracts streaming assistant text deltas from `agy --print --output-format stream-json` JSONL
/// output, falling back gracefully to raw plain-text lines when non-JSON output is emitted.
fn extract_agy_stream_json_delta(raw_line: &str, saw_json_event: &mut bool) -> Option<String> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.starts_with('{') {
        if *saw_json_event {
            return None;
        }
        return Some(raw_line.to_string());
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        if *saw_json_event {
            return None;
        }
        return Some(raw_line.to_string());
    };
    *saw_json_event = true;

    let event = val
        .get("event")
        .or_else(|| val.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    // Common streaming delta frames:
    // - { "event": "text_delta" / "message_delta" / "content_delta", "delta": "..." }
    // - { "event": "assistant" / "message", "text": "..." / "content": "..." }
    if let Some(delta) = val.get("delta").and_then(Value::as_str)
        && !delta.is_empty()
    {
        return Some(delta.to_string());
    }
    if let Some(delta_text) = val
        .get("delta")
        .and_then(|d| d.get("text"))
        .and_then(Value::as_str)
        && !delta_text.is_empty()
    {
        return Some(delta_text.to_string());
    }
    if matches!(
        event,
        "text" | "text_delta" | "agent_message_chunk" | "assistant_delta" | "output"
    ) && let Some(text) = val
        .get("text")
        .or_else(|| val.get("content"))
        .and_then(Value::as_str)
        && !text.is_empty()
    {
        return Some(text.to_string());
    }
    if event == "message" || event == "assistant" {
        if let Some(text) = val
            .get("text")
            .or_else(|| val.get("content"))
            .and_then(Value::as_str)
            && !text.is_empty()
        {
            return Some(text.to_string());
        }
        if let Some(parts) = val.get("content").and_then(Value::as_array) {
            let mut joined = String::new();
            for part in parts {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    joined.push_str(t);
                }
            }
            if !joined.is_empty() {
                return Some(joined);
            }
        }
    }
    None
}

/// Extracts final fallback text from an `agy --output-format stream-json` result frame if no
/// incremental delta frames were observed.
fn extract_agy_result_fallback(raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val = serde_json::from_str::<Value>(trimmed).ok()?;
    let event = val
        .get("event")
        .or_else(|| val.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event != "result" && event != "final" {
        return None;
    }
    val.get("result")
        .and_then(|r| {
            r.as_str()
                .or_else(|| r.get("text").and_then(Value::as_str))
                .or_else(|| r.get("output").and_then(Value::as_str))
                .or_else(|| r.get("response").and_then(Value::as_str))
        })
        .or_else(|| val.get("text").and_then(Value::as_str))
        .or_else(|| val.get("response").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn terminate_btw_tree_bounded(tree: &mut ManagedProcessTree, timeout: Duration) {
    let _ = tree.job().terminate(1);
    let deadline = Instant::now() + timeout;
    loop {
        let _ = tree.try_wait();
        let empty = tree
            .alive_pids()
            .map(|pids| pids.is_empty())
            .unwrap_or(false);
        if empty || Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

enum BtwStdoutChunk {
    Text(String),
    LimitExceeded,
    Eof,
}

#[allow(clippy::too_many_arguments)]
fn run_btw_side_explain_worker(
    request_id: String,
    thread_id: String,
    workspace_path: Option<String>,
    harness: HarnessKind,
    model_id: Option<String>,
    prompt: String,
    codex_mode: CoreCodexMode,
    pi_mode: CorePiMode,
    agy_mode: CoreAgyMode,
    cancel: Arc<AtomicBool>,
    async_tx: Sender<WorkerAsyncResult>,
) {
    let emit_finished = |ok: bool, error: Option<String>| {
        let _ = async_tx.send_timeout(
            WorkerAsyncResult::BtwExplainFinished {
                request_id: request_id.clone(),
                thread_id: thread_id.clone(),
                ok,
                error,
            },
            Duration::from_secs(2),
        );
    };

    if cancel.load(Ordering::Acquire) {
        emit_finished(false, Some("旁白解释已取消".to_string()));
        return;
    }

    let spec = match resolve_btw_cli_spec(
        harness,
        model_id.as_deref(),
        &prompt,
        &codex_mode,
        &pi_mode,
        &agy_mode,
    ) {
        Ok(spec) => spec,
        Err(err) => {
            emit_finished(false, Some(err));
            return;
        }
    };

    let cwd = workspace_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut cmd = build_btw_command(&spec, cwd.as_deref());

    let mut tree = match ManagedProcessTree::spawn(&mut cmd) {
        Ok(tree) => tree,
        Err(err) => {
            emit_finished(
                false,
                Some(format!("启动 {} 旁白解释进程失败：{err}", harness.label())),
            );
            return;
        }
    };

    let (stdin_pipe, stdout_pipe, stderr_pipe) = tree.take_stdio();
    if spec.prompt_via_stdin
        && let Some(mut stdin) = stdin_pipe
    {
        let prompt_bytes = prompt.into_bytes();
        let _ = thread::Builder::new()
            .name("btw-explain-stdin".to_string())
            .spawn(move || {
                let _ = stdin.write_all(&prompt_bytes);
                let _ = stdin.flush();
                drop(stdin);
            });
    }

    let (stdout_tx, stdout_rx) = mpsc::channel::<BtwStdoutChunk>();
    let _ = thread::Builder::new()
        .name("btw-explain-stdout".to_string())
        .spawn(move || {
            let Some(pipe) = stdout_pipe else {
                let _ = stdout_tx.send(BtwStdoutChunk::Eof);
                return;
            };
            let mut reader = BufReader::new(pipe.take((MAX_BTW_STDOUT_BYTES + 1) as u64));
            let mut total = 0usize;
            let mut raw_buf = Vec::new();
            loop {
                raw_buf.clear();
                match reader.read_until(b'\n', &mut raw_buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        total = total.saturating_add(n);
                        if n > MAX_BTW_LINE_BYTES || total > MAX_BTW_STDOUT_BYTES {
                            let _ = stdout_tx.send(BtwStdoutChunk::LimitExceeded);
                            return;
                        }
                        let text = String::from_utf8_lossy(&raw_buf).into_owned();
                        if stdout_tx.send(BtwStdoutChunk::Text(text)).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = stdout_tx.send(BtwStdoutChunk::Eof);
        });

    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    let _ = thread::Builder::new()
        .name("btw-explain-stderr".to_string())
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stderr_pipe {
                let _ = pipe.take(MAX_BTW_STDERR_BYTES as u64).read_to_end(&mut buf);
            }
            let _ = stderr_tx.send(String::from_utf8_lossy(&buf).into_owned());
        });

    let deadline = Instant::now() + BTW_EXPLAIN_TIMEOUT;
    let mut emitted_any_delta = false;
    let mut saw_agy_json = false;
    let mut agy_fallback_result: Option<String> = None;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut limit_exceeded = false;

    loop {
        if cancel.load(Ordering::Acquire) {
            cancelled = true;
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            break;
        }
        let wait = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(25));
        match stdout_rx.recv_timeout(wait) {
            Ok(BtwStdoutChunk::Text(raw_line)) => {
                let delta_opt = if spec.parse_agy_stream_json {
                    if agy_fallback_result.is_none() {
                        agy_fallback_result = extract_agy_result_fallback(&raw_line);
                    }
                    extract_agy_stream_json_delta(&raw_line, &mut saw_agy_json)
                } else {
                    Some(raw_line)
                };
                if let Some(delta) = delta_opt
                    && !delta.is_empty()
                {
                    if !delta.trim().is_empty() {
                        emitted_any_delta = true;
                    }
                    if async_tx
                        .send_timeout(
                            WorkerAsyncResult::BtwExplainDelta {
                                request_id: request_id.clone(),
                                thread_id: thread_id.clone(),
                                delta,
                            },
                            Duration::from_secs(1),
                        )
                        .is_err()
                    {
                        cancelled = true;
                        break;
                    }
                }
            }
            Ok(BtwStdoutChunk::LimitExceeded) => {
                limit_exceeded = true;
                break;
            }
            Ok(BtwStdoutChunk::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }

    if !cancelled
        && !timed_out
        && !limit_exceeded
        && !emitted_any_delta
        && let Some(fallback) = agy_fallback_result
    {
        emitted_any_delta = true;
        let _ = async_tx.send_timeout(
            WorkerAsyncResult::BtwExplainDelta {
                request_id: request_id.clone(),
                thread_id: thread_id.clone(),
                delta: fallback,
            },
            Duration::from_secs(1),
        );
    }

    let mut exit_success = false;
    let mut exit_code: Option<i32> = None;
    if !cancelled && !timed_out && !limit_exceeded {
        let grace_deadline = deadline.min(Instant::now() + Duration::from_millis(500));
        while Instant::now() < grace_deadline && !cancel.load(Ordering::Acquire) {
            match tree.try_wait() {
                Ok(Some(status)) => {
                    exit_success = status.success();
                    exit_code = status.code();
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(15)),
                Err(_) => break,
            }
        }
    }

    if tree.has_alive_processes() || cancelled || timed_out || limit_exceeded {
        terminate_btw_tree_bounded(&mut tree, Duration::from_millis(500));
    }

    if cancelled {
        emit_finished(false, Some("已停止旁白解释".to_string()));
        return;
    }
    if timed_out {
        emit_finished(
            false,
            Some(format!(
                "{} 旁白解释超时（{}s）",
                harness.label(),
                BTW_EXPLAIN_TIMEOUT.as_secs()
            )),
        );
        return;
    }
    if limit_exceeded {
        emit_finished(false, Some("旁白解释输出超过安全上限".to_string()));
        return;
    }

    if exit_success && emitted_any_delta {
        emit_finished(true, None);
    } else {
        let stderr_text = stderr_rx
            .recv_timeout(Duration::from_millis(150))
            .unwrap_or_default();
        let detail = stderr_text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .map(|l| truncate_utf8_bytes(l.trim(), 200).0.to_string())
            .filter(|s| !s.is_empty());
        let err_msg = if exit_success {
            format!("{} 侧边解释未返回有效内容，请重试", harness.label())
        } else {
            match (exit_code, detail) {
                (Some(code), Some(msg)) => {
                    format!("{} 旁白解释失败（退出码 {code}）：{msg}", harness.label())
                }
                (None, Some(msg)) => format!("{} 旁白解释失败：{msg}", harness.label()),
                (Some(code), None) => {
                    format!(
                        "{} 旁白解释异常退出（退出码 {code}），请重试",
                        harness.label()
                    )
                }
                (None, None) => format!("{} 旁白解释异常退出，请重试", harness.label()),
            }
        };
        emit_finished(false, Some(err_msg));
    }
}

impl CoreWorker {
    pub(super) fn prune_finished_btw_workers(&mut self) {
        let mut still_running = Vec::new();
        for handle in std::mem::take(&mut self.btw_finished_workers) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                still_running.push(handle);
            }
        }
        self.btw_finished_workers = still_running;
    }

    pub(super) fn handle_ask_btw_side_explain(
        &mut self,
        request_id: String,
        thread_id: String,
        workspace_path: Option<String>,
        harness: HarnessKind,
        model_id: Option<String>,
        prompt: String,
    ) {
        self.prune_finished_btw_workers();

        if request_id.trim().is_empty() || prompt.trim().is_empty() {
            self.emit(CoreEvent::BtwExplainFinished {
                request_id,
                thread_id,
                ok: false,
                error: Some("旁白解释请求缺少有效提问内容".to_string()),
            });
            return;
        }

        // Cancel any previous task reusing the exact same request_id defensively.
        if let Some(prev) = self.btw_tasks.remove(&request_id) {
            prev.cancel.store(true, Ordering::Release);
            self.btw_finished_workers.push(prev.handle);
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let async_tx = self.async_result_tx.clone();
        let codex_mode = self.codex_mode.clone();
        let pi_mode = self.pi_mode.clone();
        let agy_mode = self.agy_quota_mode.clone();
        let req_id_bg = request_id.clone();
        let tid_bg = thread_id.clone();

        match thread::Builder::new()
            .name(format!("btw-explain-{}", harness.code()))
            .spawn(move || {
                run_btw_side_explain_worker(
                    req_id_bg,
                    tid_bg,
                    workspace_path,
                    harness,
                    model_id,
                    prompt,
                    codex_mode,
                    pi_mode,
                    agy_mode,
                    cancel_bg,
                    async_tx,
                );
            }) {
            Ok(handle) => {
                self.btw_tasks.insert(
                    request_id,
                    ActiveBtwTask {
                        thread_id,
                        cancel,
                        handle,
                    },
                );
            }
            Err(err) => {
                self.emit(CoreEvent::BtwExplainFinished {
                    request_id,
                    thread_id,
                    ok: false,
                    error: Some(format!("启动旁白解释后台线程失败：{err}")),
                });
            }
        }
    }

    pub(super) fn handle_cancel_btw_side_explain(&mut self, request_id: String) {
        self.prune_finished_btw_workers();
        if let Some(task) = self.btw_tasks.remove(&request_id) {
            task.cancel.store(true, Ordering::Release);
            let thread_id = task.thread_id;
            self.btw_finished_workers.push(task.handle);
            self.emit(CoreEvent::BtwExplainFinished {
                request_id,
                thread_id,
                ok: false,
                error: Some("已停止旁白解释".to_string()),
            });
        }
    }

    pub(super) fn handle_btw_async_delta(
        &mut self,
        request_id: String,
        thread_id: String,
        delta: String,
    ) {
        if !self.btw_tasks.contains_key(&request_id) {
            return;
        }
        self.emit(CoreEvent::BtwExplainDelta {
            request_id,
            thread_id,
            delta,
        });
    }

    pub(super) fn handle_btw_async_finished(
        &mut self,
        request_id: String,
        thread_id: String,
        ok: bool,
        error: Option<String>,
    ) {
        let Some(task) = self.btw_tasks.remove(&request_id) else {
            // Already cancelled and finished event emitted.
            return;
        };
        if task.handle.is_finished() {
            let _ = task.handle.join();
        } else {
            self.btw_finished_workers.push(task.handle);
        }
        self.emit(CoreEvent::BtwExplainFinished {
            request_id,
            thread_id,
            ok,
            error,
        });
    }

    pub(super) fn shutdown_btw_tasks(&mut self) {
        for (_, task) in std::mem::take(&mut self.btw_tasks) {
            task.cancel.store(true, Ordering::Release);
            let _ = task.handle.join();
        }
        for handle in std::mem::take(&mut self.btw_finished_workers) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wo_120b_btw_prompt_builder_includes_excerpts_history_and_readonly_guard() {
        let items = vec![
            BtwPromptExcerpt {
                source_label: "助手 · 第 2 条".to_string(),
                quote: "push_stream_delta 会对未命中的 item 懒创建 TextViewState".to_string(),
                question: Some("归档线程迟到的 delta 也会触发吗？".to_string()),
            },
            BtwPromptExcerpt {
                source_label: "助手 · 第 4 条".to_string(),
                quote: "DisplayReplacement 表在重算前已冻结".to_string(),
                question: None,
            },
        ];
        let history = vec![
            BtwPromptHistoryTurn {
                is_assistant: false,
                content: "先帮我理清缓存淘汰条件".to_string(),
            },
            BtwPromptHistoryTurn {
                is_assistant: true,
                content: "淘汰只在 active_thread_id 变化时触发一次。".to_string(),
            },
        ];
        let snapshot = "[用户] WO-118 后切线程卡顿\n[助手] 根因是 push_stream_delta 懒创建了非活跃线程实体";
        let prompt = build_btw_explain_prompt(
            &items,
            "请结合 GPUI 实体生命周期解释，不要改代码",
            snapshot,
            &history,
        );

        // Read-only / isolation guardrails
        assert!(prompt.contains("仅作独立只读解释与答疑"));
        assert!(prompt.contains("不执行任何写操作"));
        assert!(prompt.contains("不调用任何工具"));
        assert!(prompt.contains("不会写入主会话历史"));

        // Main-thread context snapshot
        assert!(prompt.contains("<main_thread_context_snapshot>"));
        assert!(prompt.contains("WO-118 后切线程卡顿"));

        // Collected excerpts + per-item follow-up question
        assert!(prompt.contains("<collected_excerpts>"));
        assert!(prompt.contains("[1] 来源：助手 · 第 2 条"));
        assert!(prompt.contains("push_stream_delta 会对未命中的 item 懒创建 TextViewState"));
        assert!(prompt.contains("单条追问：归档线程迟到的 delta 也会触发吗？"));
        assert!(prompt.contains("[2] 来源：助手 · 第 4 条"));
        assert!(prompt.contains("DisplayReplacement 表在重算前已冻结"));

        // Prior side-session multi-turn history
        assert!(prompt.contains("<btw_side_session_history>"));
        assert!(prompt.contains("用户：先帮我理清缓存淘汰条件"));
        assert!(prompt.contains("旁白助手：淘汰只在 active_thread_id 变化时触发一次。"));

        // Current user question
        assert!(prompt.contains("<user_question>"));
        assert!(prompt.contains("请结合 GPUI 实体生命周期解释，不要改代码"));

        // Pure prompt builder & isolated runtime command must NOT touch SQLite threads/transcripts.
        let rt = CoreRuntime::spawn_in_memory(
            CoreRuntimeConfig::default().with_control_pipe(false),
        );
        rt.try_send(UiCommand::LoadInitialState {
            thread_page_size: 20,
        })
        .expect("load initial");
        let initial = loop {
            let ev = rt
                .recv_event_timeout(Duration::from_secs(3))
                .expect("initial event");
            if let CoreEvent::InitialStateLoaded(snap) = ev.event {
                break snap;
            }
        };
        let initial_thread_count = initial.threads_page.threads.len();

        rt.try_send(UiCommand::AskBtwSideExplain {
            request_id: "btw-req-readonly-check".to_string(),
            thread_id: "thr-main".to_string(),
            workspace_path: None,
            harness: HarnessKind::Codex,
            model_id: None,
            prompt,
        })
        .expect("send btw explain");

        // In default Disabled mode, gracefully fails without panicking or mutating SQLite.
        let finished = loop {
            let ev = rt
                .recv_event_timeout(Duration::from_secs(3))
                .expect("btw finished event");
            if let CoreEvent::BtwExplainFinished {
                request_id,
                ok,
                error,
                ..
            } = ev.event
            {
                assert_eq!(request_id, "btw-req-readonly-check");
                break (ok, error);
            }
        };
        assert!(!finished.0);
        assert!(finished.1.is_some());

        // Reload initial state and verify zero SQLite threads were created or modified.
        rt.try_send(UiCommand::LoadInitialState {
            thread_page_size: 20,
        })
        .expect("reload initial");
        let after = loop {
            let ev = rt
                .recv_event_timeout(Duration::from_secs(3))
                .expect("reload event");
            if let CoreEvent::InitialStateLoaded(snap) = ev.event {
                break snap;
            }
        };
        assert_eq!(after.threads_page.threads.len(), initial_thread_count);
        rt.shutdown();
    }

    #[test]
    fn wo_120b_btw_cli_specs_enforce_readonly_guardrails_and_reject_model_injection() {
        let codex_mode = CoreCodexMode::CustomLaunch(CodexLaunchConfig::for_binary(PathBuf::from(
            "codex.exe",
        )));
        let pi_mode =
            CorePiMode::CustomLaunch(PiLaunchConfig::for_binary(PathBuf::from("pi.cmd")));
        let agy_mode =
            CoreAgyMode::CustomLaunch(AgyLaunchConfig::for_binary(PathBuf::from("agy.EXE")));

        // B-1: agy passes strict plan/sandbox/no-server/disable-slash-commands/--print-timeout/--print <prompt> with stdin null.
        let agy_spec = resolve_btw_cli_spec(
            HarnessKind::Agy,
            Some("gemini-3-flash"),
            "explain snippet",
            &codex_mode,
            &pi_mode,
            &agy_mode,
        )
        .expect("agy spec");
        assert!(!agy_spec.prompt_via_stdin);
        assert!(agy_spec.parse_agy_stream_json);
        assert!(agy_spec.args.windows(2).any(|w| w == ["--mode", "plan"]));
        assert!(agy_spec.args.iter().any(|a| a == "--sandbox"));
        assert!(agy_spec.args.iter().any(|a| a == "--no-server"));
        assert!(agy_spec.args.iter().any(|a| a == "--disable-slash-commands"));
        assert!(
            agy_spec
                .args
                .windows(2)
                .any(|w| w == ["--print-timeout", "170s"])
        );
        assert!(
            agy_spec
                .args
                .windows(2)
                .any(|w| w == ["--output-format", "stream-json"])
        );
        assert!(
            agy_spec
                .args
                .windows(2)
                .any(|w| w == ["--print", "explain snippet"])
        );

        // B-2: codex disables MCP servers; pi disables tools/mcp/extensions/skills/context-files/prompt-templates.
        let codex_spec = resolve_btw_cli_spec(
            HarnessKind::Codex,
            Some("gpt-5.3-codex"),
            "explain snippet",
            &codex_mode,
            &pi_mode,
            &agy_mode,
        )
        .expect("codex spec");
        assert!(codex_spec.prompt_via_stdin);
        assert!(
            codex_spec
                .args
                .windows(2)
                .any(|w| w == ["-c", "mcp_servers={}"])
        );
        assert!(
            codex_spec
                .args
                .windows(2)
                .any(|w| w == ["--sandbox", "read-only"])
        );

        let pi_spec = resolve_btw_cli_spec(
            HarnessKind::Pi,
            Some("claude-sonnet-4-5"),
            "explain snippet",
            &codex_mode,
            &pi_mode,
            &agy_mode,
        )
        .expect("pi spec");
        assert!(pi_spec.prompt_via_stdin);
        for flag in [
            "--print",
            "--no-session",
            "--no-tools",
            "--no-mcp",
            "--no-extensions",
            "--no-skills",
            "--no-context-files",
            "--no-prompt-templates",
        ] {
            assert!(
                pi_spec.args.iter().any(|a| a == flag),
                "pi spec missing {flag}"
            );
        }

        // B-4: reject option injection and shell metacharacters in model_id.
        for bad_model in [
            "-c",
            "--dangerously-skip-permissions",
            "gpt&whoami",
            "gpt|calc",
            "gpt>out",
            "gpt<in",
            "gpt%PATH%",
            "gpt^x",
            "gpt!x",
            "gpt\"x",
            "gpt\nnext",
            "gpt\rnext",
        ] {
            assert!(
                resolve_btw_cli_spec(
                    HarnessKind::Codex,
                    Some(bad_model),
                    "p",
                    &codex_mode,
                    &pi_mode,
                    &agy_mode,
                )
                .is_err(),
                "must reject injected model_id: {bad_model:?}"
            );
        }
    }

    #[test]
    fn wo_120b_btw_agy_prompt_budget_preserves_user_question_and_rejects_batch_shim() {
        let codex_mode = CoreCodexMode::Disabled;
        let pi_mode = CorePiMode::Disabled;
        let agy_exe_mode =
            CoreAgyMode::CustomLaunch(AgyLaunchConfig::for_binary(PathBuf::from("agy.EXE")));

        // N-1: >30 KiB excerpts + multi-turn history + explicit <user_question>.
        let long_excerpt = "a".repeat(28 * 1024);
        let items = vec![BtwPromptExcerpt {
            source_label: "助手 · 第 9 条".to_string(),
            quote: long_excerpt,
            question: Some("这个超长摘录的重点是什么？".to_string()),
        }];
        let mut history = Vec::new();
        for idx in 0..20 {
            history.push(BtwPromptHistoryTurn {
                is_assistant: idx % 2 == 1,
                content: format!("HISTORY_TURN_{idx}: {}", "h".repeat(300)),
            });
        }
        let user_question =
            "MUST_KEEP_USER_QUESTION_9981：请结合主会话总结最终根因，不要修改代码。";
        let full_prompt =
            build_btw_explain_prompt(&items, user_question, "主会话尾部快照摘要", &history);
        assert!(
            full_prompt.len() > 30 * 1024,
            "fixture prompt must exceed 30 KiB"
        );

        let agy_spec = resolve_btw_cli_spec(
            HarnessKind::Agy,
            None,
            &full_prompt,
            &codex_mode,
            &pi_mode,
            &agy_exe_mode,
        )
        .expect("agy exe spec");
        let print_pos = agy_spec
            .args
            .iter()
            .position(|a| a == "--print")
            .expect("--print flag");
        let passed_prompt = agy_spec
            .args
            .get(print_pos + 1)
            .expect("--print prompt value");
        assert!(
            passed_prompt.len() <= MAX_AGY_CLI_PROMPT_BYTES,
            "agy --print prompt len {} exceeded budget {}",
            passed_prompt.len(),
            MAX_AGY_CLI_PROMPT_BYTES
        );
        assert!(passed_prompt.contains("[SYSTEM / 独立只读侧栏解释 (/btw)]"));
        assert!(passed_prompt.contains("<user_question>"));
        assert!(passed_prompt.contains(user_question));
        assert!(passed_prompt.contains("</user_question>"));

        // Also verify history-only trimming keeps newest turns when dropping oldest turns suffices.
        let moderate_prompt = build_btw_explain_prompt(
            &[BtwPromptExcerpt {
                source_label: "助手 · 第 1 条".to_string(),
                quote: "short excerpt".to_string(),
                question: None,
            }],
            user_question,
            "short snapshot",
            &history,
        );
        let history_budget = moderate_prompt.len() - 1200;
        let history_trimmed = bound_btw_prompt_preserving_question(&moderate_prompt, history_budget);
        assert!(history_trimmed.len() <= history_budget);
        assert!(!history_trimmed.contains("HISTORY_TURN_0:"));
        assert!(history_trimmed.contains("HISTORY_TURN_19:"));
        assert!(history_trimmed.contains(user_question));

        // N-2: Reject agy .cmd / .bat shims when passing prompt via argv, and never wrap cmd.exe.
        for shim in ["agy.cmd", "agy.BAT"] {
            let agy_shim_mode =
                CoreAgyMode::CustomLaunch(AgyLaunchConfig::for_binary(PathBuf::from(shim)));
            assert!(
                resolve_btw_cli_spec(
                    HarnessKind::Agy,
                    None,
                    "hello %PATH% & whoami",
                    &codex_mode,
                    &pi_mode,
                    &agy_shim_mode,
                )
                .is_err(),
                "must reject agy batch shim: {shim}"
            );
        }
        let cmd = build_btw_command(&agy_spec, None);
        assert_eq!(cmd.get_program(), std::ffi::OsStr::new("agy.EXE"));
    }
}
