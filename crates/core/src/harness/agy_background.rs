//! agy detached background task tracker, subagent tracker, native SQLite/transcript
//! state reader, and autonomous wake observer (`M3-03` & `M3-04`).
//!
//! Aligned with `agy-background-wake/packages/adapters/antigravity/src/{background-tasks.ts,wake-observer.ts,subagents.ts,native-db-fingerprint.ts}`
//! and `.workorders/001/TECH_BASELINES.md` §4.3:
//! - Detects finite detached background tasks spawned by foreground tools (`run_command` with
//!   `IsDaemon != true` and one-shot `schedule` with `DurationSeconds` and no `CronExpression`),
//!   while strictly excluding persistent daemons and recurring cron schedules;
//! - Tracks `manage_task(Action=kill)` immediate cancellation, `invoke_subagent` spawned
//!   subagents, and `manage_subagents(Action=kill|kill_all)`;
//! - Provides a read-only native state interface ([`AgyNativeStateReader`]) backed by real
//!   `conversation_summaries.db`, `<sessionId>.db` (plus `-wal`/`-shm` fingerprinting),
//!   `.system_generated/logs/transcript.jsonl`, and `.system_generated/tasks/task-<N>.log`,
//!   while supporting custom test readers and temporary home directories;
//! - Observes fingerprint changes after foreground `session/prompt` finishes, streaming task logs
//!   and idempotently publishing task settlements (`finished` / `cancelled`) and autonomous wake
//!   assistant replies.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::agy::compact_tool_name;
use crate::harness::local_sessions::{
    BoundedLineError, MAX_JSONL_LINE_BYTES, agy_transcript_text, hydrate_agy_steps,
    read_bounded_line,
};
use crate::lifecycle::BackgroundTasksState;

const TASK_LOG_READ_CHUNK_BYTES: usize = 64 * 1024;
const TASK_OUTPUT_LIMIT_BYTES: usize = 64 * 1024;
const SPAWN_MARKER_LOWER: &str = "tool is running as a background task with task id:";
const STILL_RUNNING_NOTICE_PREFIX_LOWER: &str = "background command is still running";
const RESTART_NOTICE_MARKER_LOWER: &str =
    "[notice] all your subagents and background tasks have been stopped due to server restart";

/// Default observation lease window waiting for an autonomous wake turn after a finite
/// background task or subagent settles (`wake-observer.ts` `EXPECT_WAKE_WAIT_MS`).
pub const DEFAULT_AGY_WAKE_EXPECT_TIMEOUT: Duration = Duration::from_secs(90);
/// Default poll interval for detached task log / native transcript fingerprint polling.
pub const DEFAULT_AGY_WAKE_POLL_INTERVAL: Duration = Duration::from_millis(750);

/// Native conversation run status read from `conversation_summaries.db`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AgyNativeStatus {
    /// Confirmed `CASCADE_RUN_STATUS_IDLE`.
    Idle,
    /// Confirmed `CASCADE_RUN_STATUS_RUNNING`.
    Running,
    /// DB missing, unreadable, locked, row absent, or unrecognized status string -> MUST keep alive.
    #[default]
    Unknown,
}

impl AgyNativeStatus {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Unknown => "unknown",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "IDLE（已空闲）",
            Self::Running => "RUNNING（运行中）",
            Self::Unknown => "UNKNOWN（状态未知 · 强制保活）",
        }
    }
}

/// Native subagent status verified against `parent_conversation_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyNativeSubagentStatus {
    Running,
    Completed,
    Foreign,
    Unknown,
}

/// Detected finite detached background task parsed from a foreground tool's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedAgyBackgroundTask {
    pub task_id: String,
    pub session_id: String,
    pub task_number: String,
}

/// Detected subagent spawned by `invoke_subagent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedAgySubagent {
    pub subagent_id: String,
    pub role: Option<String>,
    pub description: String,
}

/// Subagent cancellation extracted from `manage_subagents(Action=kill|kill_all)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KilledAgySubagents {
    Specific(Vec<String>),
    All,
}

/// Terminal outcome kind parsed from a native `SYSTEM_MESSAGE` background task settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackgroundTaskSettlementKind {
    Finished,
    Cancelled,
}

impl BackgroundTaskSettlementKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Parsed settlement for one detached background task from native `transcript.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyBackgroundTaskSettlement {
    pub task_id: String,
    pub task_number: String,
    pub step_index: u64,
    pub kind: BackgroundTaskSettlementKind,
    pub exit_code: Option<i32>,
    pub result_text: String,
}

/// Non-terminal `[Message]` emitted by a background task (`sender=<sid>/task-<N>`),
/// such as a one-shot `schedule(DurationSeconds)` timer firing with `content=<Prompt>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyBackgroundTaskMessage {
    pub task_id: String,
    pub task_number: String,
    pub step_index: u64,
    pub content: String,
}

/// Autonomous wake assistant reply parsed from native `transcript.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyWakeReply {
    pub step_index: u64,
    pub content: String,
    pub thinking: Option<String>,
}

/// Snapshot extracted from one native `transcript.jsonl` read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgyNativeTranscriptSnapshot {
    pub fingerprint: Option<String>,
    pub settlements: Vec<AgyBackgroundTaskSettlement>,
    pub task_messages: Vec<AgyBackgroundTaskMessage>,
    pub latest_server_restart_step: Option<u64>,
    pub wake_replies: Vec<AgyWakeReply>,
    pub max_step_index: Option<u64>,
}

/// Validates an agy native session/conversation ID (`^[a-zA-Z0-9][a-zA-Z0-9_-]*$`).
pub fn is_valid_native_session_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn unwrap_args_object(value: Option<&Value>, depth: u8) -> Option<serde_json::Map<String, Value>> {
    if depth > 6 {
        return None;
    }
    let val = value?;
    if let Some(s) = val.as_str() {
        let parsed = serde_json::from_str::<Value>(s).ok()?;
        return unwrap_args_object(Some(&parsed), depth + 1);
    }
    let obj = val.as_object()?;
    for wrapper in ["input", "arguments", "params", "parameters"] {
        if let Some(inner) = obj.get(wrapper)
            && let Some(unwrapped) = unwrap_args_object(Some(inner), depth + 1)
        {
            return Some(unwrapped);
        }
    }
    Some(obj.clone())
}

fn read_arg<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(val) = obj.get(*key)
            && !val.is_null()
        {
            return Some(val);
        }
    }
    None
}

fn is_truthy_flag(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Bool(true)) => true,
        Some(Value::String(s)) => s.trim().eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn has_non_empty_str(val: Option<&Value>) -> bool {
    matches!(val, Some(Value::String(s)) if !s.trim().is_empty())
}

fn has_finite_duration(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Number(n)) => n.as_f64().is_some_and(f64::is_finite),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            !trimmed.is_empty() && trimmed.parse::<f64>().is_ok_and(f64::is_finite)
        }
        _ => false,
    }
}

/// Extracts `<sessionId>/task-<N>` from the start of `s`, returning `(task_id, session_id, task_number, consumed_len)`.
fn parse_task_id_prefix(s: &str) -> Option<(String, String, String, usize)> {
    let bytes = s.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len()
        && (bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_' || bytes[idx] == b'-')
    {
        idx += 1;
    }
    if idx == 0 {
        return None;
    }
    let session_id = &s[..idx];
    if !is_valid_native_session_id(session_id) {
        return None;
    }
    let rest = &s[idx..];
    if rest.len() < 6 || !rest[..6].eq_ignore_ascii_case("/task-") {
        return None;
    }
    let digits_start = idx + 6;
    let mut digits_end = digits_start;
    while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
        digits_end += 1;
    }
    if digits_end == digits_start {
        return None;
    }
    let task_number = &s[digits_start..digits_end];
    let task_id = format!("{session_id}/task-{task_number}");
    Some((
        task_id,
        session_id.to_string(),
        task_number.to_string(),
        digits_end,
    ))
}

/// Detects whether a completed foreground agy tool spawned a finite native background task.
///
/// Strictly excludes persistent daemon commands (`IsDaemon == true`) and recurring cron schedules
/// (`CronExpression` non-empty) so they never block idle session reclaim indefinitely.
pub fn detect_agy_background_task(
    tool_name: &str,
    kind: Option<&str>,
    args: Option<&Value>,
    output: &str,
    native_session_id: Option<&str>,
) -> Option<DetectedAgyBackgroundTask> {
    if output.is_empty() {
        return None;
    }
    let lower = output.to_ascii_lowercase();
    let marker_pos = lower.find(SPAWN_MARKER_LOWER)?;
    let after_marker = output[marker_pos + SPAWN_MARKER_LOWER.len()..].trim_start();
    let (task_id, session_id, task_number, _) = parse_task_id_prefix(after_marker)?;

    if let Some(expected_sid) = native_session_id
        && !expected_sid.trim().is_empty()
        && session_id != expected_sid
    {
        return None;
    }

    let unwrapped = unwrap_args_object(args, 0).unwrap_or_default();
    if is_truthy_flag(read_arg(&unwrapped, &["IsDaemon", "isDaemon", "is_daemon"])) {
        return None;
    }

    let compact = compact_tool_name(tool_name);
    if compact == "schedule" {
        if has_non_empty_str(read_arg(
            &unwrapped,
            &["CronExpression", "cronExpression", "cron_expression"],
        )) {
            return None;
        }
        if !has_finite_duration(read_arg(
            &unwrapped,
            &["DurationSeconds", "durationSeconds", "duration_seconds"],
        )) {
            return None;
        }
        return Some(DetectedAgyBackgroundTask {
            task_id,
            session_id,
            task_number,
        });
    }

    let is_command_tool = compact == "runcommand" || kind == Some("execute");
    if is_command_tool {
        return Some(DetectedAgyBackgroundTask {
            task_id,
            session_id,
            task_number,
        });
    }

    None
}

/// Extracts the cancelled background `TaskId` from a completed `manage_task(Action="kill")` call.
pub fn extract_killed_background_task_id(tool_name: &str, args: Option<&Value>) -> Option<String> {
    if compact_tool_name(tool_name) != "managetask" {
        return None;
    }
    let unwrapped = unwrap_args_object(args, 0)?;
    let action = read_arg(&unwrapped, &["Action", "action"]).and_then(Value::as_str)?;
    if !action.trim().eq_ignore_ascii_case("kill") {
        return None;
    }
    let task_id = read_arg(&unwrapped, &["TaskId", "taskId", "task_id"])
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(task_id.to_string())
}

/// Detects whether a completed `manage_task(Action="list")` call reported that no background tasks
/// are currently running, enabling fallback reconciliation of stale tracked tasks.
pub fn is_manage_task_list_empty(
    tool_name: &str,
    args: Option<&Value>,
    output: &str,
) -> bool {
    if compact_tool_name(tool_name) != "managetask" {
        return false;
    }
    let Some(unwrapped) = unwrap_args_object(args, 0) else {
        return false;
    };
    let Some(action) = read_arg(&unwrapped, &["Action", "action"]).and_then(Value::as_str) else {
        return false;
    };
    if !action.trim().eq_ignore_ascii_case("list") {
        return false;
    }
    let lower = output.to_ascii_lowercase();
    lower.contains("no background tasks")
        || lower.contains("no active background tasks")
        || lower.contains("no running background tasks")
        || lower.contains("no running tasks")
}

fn find_uuid_in_text(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() < 36 {
        return None;
    }
    for i in 0..=bytes.len() - 36 {
        let slice = &bytes[i..i + 36];
        let is_hex_group = |range: std::ops::Range<usize>| {
            slice[range].iter().all(u8::is_ascii_hexdigit)
        };
        if slice[8] == b'-'
            && slice[13] == b'-'
            && slice[18] == b'-'
            && slice[23] == b'-'
            && is_hex_group(0..8)
            && is_hex_group(9..13)
            && is_hex_group(14..18)
            && is_hex_group(19..23)
            && is_hex_group(24..36)
        {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let after_ok = i + 36 == bytes.len() || !bytes[i + 36].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return Some(text[i..i + 36].to_string());
            }
        }
    }
    None
}

fn extract_id_from_value(val: Option<&Value>, keys: &[&str]) -> Option<String> {
    let obj = unwrap_args_object(val, 0)?;
    for key in keys {
        if let Some(s) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if is_valid_native_session_id(s) {
                return Some(s.to_string());
            }
            if let Some(uuid) = find_uuid_in_text(s) {
                return Some(uuid);
            }
        }
    }
    None
}

fn first_non_empty_str<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    None
}

/// Detects an asynchronously spawned agy subagent from `invoke_subagent`.
pub fn detect_agy_subagent_spawn(
    tool_name: &str,
    title: Option<&str>,
    args: Option<&Value>,
    raw_output: Option<&Value>,
    output_text: &str,
) -> Option<DetectedAgySubagent> {
    if compact_tool_name(tool_name) != "invokesubagent" {
        return None;
    }

    const OUTPUT_ID_KEYS: &[&str] = &[
        "conversationId",
        "conversation_id",
        "subagentId",
        "subagent_id",
        "agentId",
        "agent_id",
        "sessionId",
        "session_id",
        "cascadeId",
        "cascade_id",
    ];
    const INPUT_ID_KEYS: &[&str] = &[
        "ConversationId",
        "conversationId",
        "conversation_id",
        "SubagentId",
        "subagentId",
        "subagent_id",
        "AgentId",
        "agentId",
        "agent_id",
        "SessionId",
        "sessionId",
        "session_id",
        "CascadeId",
        "cascadeId",
        "cascade_id",
    ];

    let subagent_id = extract_id_from_value(raw_output, OUTPUT_ID_KEYS)
        .or_else(|| {
            // Try parsing `output_text` as JSON in case raw_output was stringified or placed in content
            serde_json::from_str::<Value>(output_text)
                .ok()
                .and_then(|v| extract_id_from_value(Some(&v), OUTPUT_ID_KEYS))
        })
        .or_else(|| find_uuid_in_text(output_text))
        .or_else(|| {
            // Support key=value or "conversationId: <id>" text formats
            let lower = output_text.to_ascii_lowercase();
            for needle in ["conversationid:", "conversation_id:", "subagent_id:", "conversationid=", "subagent_id="] {
                if let Some(pos) = lower.find(needle) {
                    let rest = output_text[pos + needle.len()..]
                        .trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
                    let token: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                        .collect();
                    if is_valid_native_session_id(&token) {
                        return Some(token);
                    }
                }
            }
            None
        })
        .or_else(|| extract_id_from_value(args, INPUT_ID_KEYS))?;

    let input_obj = unwrap_args_object(args, 0).unwrap_or_default();
    let role = first_non_empty_str(
        &input_obj,
        &["Role", "role", "TypeName", "typeName", "type_name"],
    )
    .map(str::to_string);
    let description = first_non_empty_str(&input_obj, &["Role", "role", "Description", "description"])
        .map(str::to_string)
        .or_else(|| {
            title
                .map(str::trim)
                .filter(|t| !t.is_empty() && compact_tool_name(t) != "invokesubagent")
                .map(str::to_string)
        })
        .or_else(|| {
            first_non_empty_str(&input_obj, &["Prompt", "prompt", "Task", "task"]).map(|p| {
                p.lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or(p)
                    .trim()
                    .chars()
                    .take(80)
                    .collect()
            })
        })
        .or_else(|| role.clone())
        .unwrap_or_else(|| "agy 子代理".to_string());

    Some(DetectedAgySubagent {
        subagent_id,
        role,
        description,
    })
}

/// Extracts killed subagent IDs from `manage_subagents(Action="kill" | "kill_all")`.
pub fn extract_killed_subagents(tool_name: &str, args: Option<&Value>) -> Option<KilledAgySubagents> {
    if compact_tool_name(tool_name) != "managesubagents" {
        return None;
    }
    let unwrapped = unwrap_args_object(args, 0)?;
    let action = read_arg(&unwrapped, &["Action", "action"])
        .and_then(Value::as_str)?
        .trim();
    if action.eq_ignore_ascii_case("kill_all") {
        return Some(KilledAgySubagents::All);
    }
    if !action.eq_ignore_ascii_case("kill") {
        return None;
    }
    let mut ids = Vec::new();
    if let Some(arr) = read_arg(
        &unwrapped,
        &["ConversationIds", "conversationIds", "conversation_ids"],
    )
    .and_then(Value::as_array)
    {
        for entry in arr {
            if let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                ids.push(s.to_string());
            }
        }
    }
    if ids.is_empty()
        && let Some(single) = read_arg(
            &unwrapped,
            &["ConversationId", "conversationId", "SubagentId", "subagent_id"],
        )
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ids.push(single.to_string());
    }
    (!ids.is_empty()).then_some(KilledAgySubagents::Specific(ids))
}

fn find_sender_task_id(block: &str) -> Option<(String, String)> {
    let lower = block.to_ascii_lowercase();
    let mut search_start = 0usize;
    while let Some(rel) = lower[search_start..].find("sender=") {
        let pos = search_start + rel;
        let boundary_ok = pos == 0 || !block.as_bytes()[pos - 1].is_ascii_alphanumeric();
        if boundary_ok {
            let after = &block[pos + "sender=".len()..];
            if let Some((task_id, _, task_number, _)) = parse_task_id_prefix(after) {
                return Some((task_id, task_number));
            }
        }
        search_start = pos + "sender=".len();
    }
    None
}

fn extract_exit_code(result_text: &str) -> Option<i32> {
    let lower = result_text.to_ascii_lowercase();
    let needle = "command exited with code ";
    let pos = lower.find(needle)?;
    let rest = &result_text[pos + needle.len()..];
    let mut end = 0usize;
    let bytes = rest.as_bytes();
    if bytes.first() == Some(&b'-') {
        end = 1;
    }
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == 0 || (end == 1 && bytes[0] == b'-') {
        return None;
    }
    rest[..end].parse::<i32>().ok()
}

fn parse_settlement_block(block: &str) -> Option<(String, String, BackgroundTaskSettlementKind, String)> {
    let sender = find_sender_task_id(block);
    let lower = block.to_ascii_lowercase();

    let patterns: &[(&str, BackgroundTaskSettlementKind)] = &[
        ("finished with result:", BackgroundTaskSettlementKind::Finished),
        ("was cancelled with result:", BackgroundTaskSettlementKind::Cancelled),
        ("was canceled with result:", BackgroundTaskSettlementKind::Cancelled),
    ];

    let mut matched: Option<(usize, usize, BackgroundTaskSettlementKind)> = None;
    for &(pat, kind) in patterns {
        if let Some(pos) = lower.find(pat)
            && matched.is_none_or(|(prev_pos, _, _)| pos < prev_pos)
        {
            matched = Some((pos, pat.len(), kind));
        }
    }
    let (status_pos, pat_len, kind) = matched?;

    // Check for optional `Task id "<sid>/task-<N>" ` immediately preceding status phrase.
    let prefix = block[..status_pos].trim_end();
    let prefix_lower = prefix.to_ascii_lowercase();
    let body_task = prefix_lower.rfind("task id ").and_then(|tid_pos| {
        let after = prefix[tid_pos + "task id ".len()..]
            .trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
        let (task_id, _, task_number, consumed) = parse_task_id_prefix(after)?;
        let trailing = after[consumed..]
            .trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
        trailing.is_empty().then_some((task_id, task_number))
    });

    if let (Some((s_id, _)), Some((b_id, _))) = (&sender, &body_task)
        && s_id != b_id
    {
        return None;
    }
    let (task_id, task_number) = sender.or(body_task)?;

    let raw_after = &block[status_pos + pat_len..];
    let cut = raw_after
        .to_ascii_lowercase()
        .find("</system_message>")
        .unwrap_or(raw_after.len());
    let result_text = raw_after[..cut].trim().to_string();

    Some((task_id, task_number, kind, result_text))
}

fn extract_message_content(block: &str) -> String {
    let lower = block.to_ascii_lowercase();
    let mut search_start = 0usize;
    while let Some(rel) = lower[search_start..].find("content=") {
        let pos = search_start + rel;
        let boundary_ok = pos == 0 || !block.as_bytes()[pos - 1].is_ascii_alphanumeric();
        if boundary_ok {
            let raw_after = &block[pos + "content=".len()..];
            let cut = raw_after
                .to_ascii_lowercase()
                .find("</system_message>")
                .unwrap_or(raw_after.len());
            return raw_after[..cut].trim().to_string();
        }
        search_start = pos + "content=".len();
    }
    let cut = lower.find("</system_message>").unwrap_or(block.len());
    block[..cut].trim().to_string()
}

fn parse_task_message_block(block: &str) -> Option<(String, String, String)> {
    let (task_id, task_number) = find_sender_task_id(block)?;
    let content = extract_message_content(block);
    // `run_command` with `NotificationTimeoutSeconds` emits intermediate progress reminders
    // (`Background command is still running after 300s: ...`), which are NOT terminal settlements.
    if content
        .to_ascii_lowercase()
        .starts_with(STILL_RUNNING_NOTICE_PREFIX_LOWER)
    {
        return None;
    }
    Some((task_id, task_number, content))
}

fn parse_background_task_system_message(
    entry: &Value,
    expected_session_id: Option<&str>,
) -> (Vec<AgyBackgroundTaskSettlement>, Vec<AgyBackgroundTaskMessage>) {
    if entry.get("type").and_then(Value::as_str) != Some("SYSTEM_MESSAGE") {
        return (Vec::new(), Vec::new());
    }
    if let Some(status) = entry.get("status").and_then(Value::as_str)
        && status != "DONE"
    {
        return (Vec::new(), Vec::new());
    }
    let Some(step_index) = entry.get("step_index").and_then(Value::as_u64) else {
        return (Vec::new(), Vec::new());
    };
    let Some(content) = entry
        .get("content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return (Vec::new(), Vec::new());
    };

    // Split on `[Message] ` boundaries while keeping each message block intact.
    let mut blocks: Vec<&str> = Vec::new();
    let mut start = 0usize;
    for (idx, _) in content.match_indices("[Message]") {
        if idx > start {
            blocks.push(&content[start..idx]);
        }
        start = idx;
    }
    blocks.push(&content[start..]);

    let expected_prefix = expected_session_id.map(|sid| format!("{sid}/task-"));
    let mut settlements = Vec::new();
    let mut task_messages = Vec::new();
    for block in blocks {
        if let Some((task_id, task_number, kind, result_text)) = parse_settlement_block(block) {
            if let Some(ref prefix) = expected_prefix
                && !task_id.starts_with(prefix.as_str())
            {
                continue;
            }
            let exit_code = extract_exit_code(&result_text);
            settlements.push(AgyBackgroundTaskSettlement {
                task_id,
                task_number,
                step_index,
                kind,
                exit_code,
                result_text,
            });
            continue;
        }
        if let Some((task_id, task_number, msg_content)) = parse_task_message_block(block) {
            if let Some(ref prefix) = expected_prefix
                && !task_id.starts_with(prefix.as_str())
            {
                continue;
            }
            task_messages.push(AgyBackgroundTaskMessage {
                task_id,
                task_number,
                step_index,
                content: msg_content,
            });
        }
    }
    (settlements, task_messages)
}

/// Parses background task settlement events (`finished` / `cancelled`) from a native
/// `transcript.jsonl` `SYSTEM_MESSAGE` entry.
pub fn parse_background_task_settlements(
    entry: &Value,
    expected_session_id: Option<&str>,
) -> Vec<AgyBackgroundTaskSettlement> {
    parse_background_task_system_message(entry, expected_session_id).0
}

fn is_server_restart_notice(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("SYSTEM_MESSAGE")
        && entry
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|c| c.to_ascii_lowercase().contains(RESTART_NOTICE_MARKER_LOWER))
}

/// Parses an entire `transcript.jsonl` string into deduplicated step order, extracting both
/// background task settlements and autonomous wake assistant replies (those `PLANNER_RESPONSE`
/// steps occurring after a `SYSTEM_MESSAGE` wake trigger and before the next `USER_INPUT`).
pub fn parse_native_transcript_jsonl(
    content: &str,
    expected_session_id: Option<&str>,
) -> AgyNativeTranscriptSnapshot {
    parse_native_transcript(content.as_bytes(), expected_session_id, None).unwrap_or_default()
}

fn parse_native_transcript(
    mut reader: impl BufRead,
    expected_session_id: Option<&str>,
    path: Option<&Path>,
) -> std::io::Result<AgyNativeTranscriptSnapshot> {
    let mut by_step: BTreeMap<u64, Value> = BTreeMap::new();
    let mut buf = Vec::new();
    loop {
        let line = match read_bounded_line(&mut reader, &mut buf, MAX_JSONL_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(BoundedLineError::TooLong) => continue,
            Err(BoundedLineError::Io(err)) => return Err(err),
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if !val.is_object() {
            continue;
        }
        if let Some(step_index) = val.get("step_index").and_then(Value::as_u64) {
            by_step.insert(step_index, val);
        }
    }

    let mut settlements = Vec::new();
    let mut task_messages = Vec::new();
    let mut latest_server_restart_step = None;
    let mut wake_steps = Vec::new();
    let mut in_autonomous_wake = false;
    let max_step_index = by_step.keys().next_back().copied();

    for (step_index, entry) in by_step {
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        match entry_type {
            "USER_INPUT" => {
                in_autonomous_wake = false;
            }
            "SYSTEM_MESSAGE" => {
                if is_server_restart_notice(&entry) {
                    latest_server_restart_step = Some(step_index);
                    in_autonomous_wake = false;
                    continue;
                }
                let (parsed_settlements, parsed_messages) =
                    parse_background_task_system_message(&entry, expected_session_id);
                let triggers_wake = parsed_settlements.is_empty()
                    || parsed_settlements
                        .iter()
                        .any(|s| s.kind == BackgroundTaskSettlementKind::Finished);
                settlements.extend(parsed_settlements);
                task_messages.extend(parsed_messages);
                if triggers_wake {
                    in_autonomous_wake = true;
                }
            }
            "PLANNER_RESPONSE" => {
                if !in_autonomous_wake {
                    continue;
                }
                if let Some(status) = entry.get("status").and_then(Value::as_str)
                    && status != "DONE"
                {
                    continue;
                }
                wake_steps.push((step_index, entry));
            }
            _ => {}
        }
    }

    if let Some(path) = path {
        hydrate_agy_steps(path, wake_steps.iter_mut().map(|(_, entry)| entry));
    }
    let wake_replies = wake_steps
        .into_iter()
        .filter_map(|(step_index, entry)| {
            Some(AgyWakeReply {
                step_index,
                content: agy_transcript_text(&entry, "content")?.to_string(),
                thinking: agy_transcript_text(&entry, "thinking").map(str::to_string),
            })
        })
        .collect();

    Ok(AgyNativeTranscriptSnapshot {
        fingerprint: None,
        settlements,
        task_messages,
        latest_server_restart_step,
        wake_replies,
        max_step_index,
    })
}

/// Resolves the default home directory agy uses for `~/.gemini/antigravity-cli`.
pub fn default_agy_home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE")
            && !profile.is_empty()
        {
            return PathBuf::from(profile);
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    PathBuf::from(".")
}

/// Read-only abstraction over agy's native SQLite databases and brain log files (`M3-03`/`M3-04`).
///
/// Defaults to [`FsAgyNativeStateReader`], which reads `<home>/.gemini/antigravity-cli` strictly
/// read-only. Tests may either point [`FsAgyNativeStateReader`] at a temporary directory with real
/// SQLite/JSONL files or inject a custom implementation.
pub trait AgyNativeStateReader: Send + Sync {
    /// Reads the native status of `native_session_id` from `conversation_summaries.db`.
    /// Must return [`AgyNativeStatus::Unknown`] whenever the DB is absent, locked, unreadable,
    /// missing the row, or holds an unrecognized status value.
    fn read_conversation_status(&self, native_session_id: &str) -> AgyNativeStatus;

    /// Reads subagent status and verifies `parent_conversation_id == parent_session_id`.
    fn read_subagent_status(
        &self,
        parent_session_id: &str,
        subagent_id: &str,
    ) -> AgyNativeSubagentStatus;

    /// Lightweight change fingerprint across `transcript.jsonl` and `<session_id>.db` (+ `-wal`/`-shm`).
    fn read_session_fingerprint(&self, native_session_id: &str) -> Option<String>;

    /// Reads incremental UTF-8 output from `.system_generated/tasks/task-<N>.log` starting at `offset`.
    fn read_task_log_delta(
        &self,
        native_session_id: &str,
        task_number: &str,
        offset: u64,
    ) -> Option<(String, u64)>;

    /// Reads and parses `.system_generated/logs/transcript.jsonl` settlements and autonomous wake replies.
    fn read_transcript_snapshot(
        &self,
        native_session_id: &str,
    ) -> Option<AgyNativeTranscriptSnapshot>;
}

/// Real filesystem + read-only SQLite implementation of [`AgyNativeStateReader`].
#[derive(Debug, Clone)]
pub struct FsAgyNativeStateReader {
    home_dir: PathBuf,
}

impl FsAgyNativeStateReader {
    pub fn new(override_home: Option<PathBuf>) -> Self {
        Self {
            home_dir: override_home.unwrap_or_else(default_agy_home_dir),
        }
    }

    pub fn with_home(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: home_dir.into(),
        }
    }

    pub fn cli_root(&self) -> PathBuf {
        self.home_dir.join(".gemini").join("antigravity-cli")
    }

    pub fn conversation_summaries_db_path(&self) -> PathBuf {
        self.cli_root().join("conversation_summaries.db")
    }

    pub fn conversation_db_path(&self, native_session_id: &str) -> PathBuf {
        self.cli_root()
            .join("conversations")
            .join(format!("{native_session_id}.db"))
    }

    pub fn transcript_jsonl_path(&self, native_session_id: &str) -> PathBuf {
        self.cli_root()
            .join("brain")
            .join(native_session_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl")
    }

    pub fn task_log_path(&self, native_session_id: &str, task_number: &str) -> PathBuf {
        self.cli_root()
            .join("brain")
            .join(native_session_id)
            .join(".system_generated")
            .join("tasks")
            .join(format!("task-{task_number}.log"))
    }
}

fn read_file_part_fingerprint(path: &Path, header_offset: u64, header_len: usize) -> String {
    let Ok(meta) = std::fs::metadata(path) else {
        return "missing".to_string();
    };
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let mut head_hex = String::new();
    if header_len > 0 && size > header_offset
        && let Ok(mut file) = File::open(path)
        && file.seek(SeekFrom::Start(header_offset)).is_ok()
    {
        let mut buf = vec![0u8; header_len];
        if let Ok(n) = file.read(&mut buf) {
            for b in &buf[..n] {
                use std::fmt::Write as _;
                let _ = write!(head_hex, "{b:02x}");
            }
        }
    }
    format!("{size}:{mtime_ns}:{head_hex}")
}

fn open_readonly_sqlite(path: &Path) -> Option<Connection> {
    if !path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(50));
    Some(conn)
}

impl AgyNativeStateReader for FsAgyNativeStateReader {
    fn read_conversation_status(&self, native_session_id: &str) -> AgyNativeStatus {
        if !is_valid_native_session_id(native_session_id) {
            return AgyNativeStatus::Unknown;
        }
        let db_path = self.conversation_summaries_db_path();
        let Some(conn) = open_readonly_sqlite(&db_path) else {
            return AgyNativeStatus::Unknown;
        };
        let status: Option<Option<String>> = conn
            .query_row(
                "SELECT status FROM conversation_summaries WHERE conversation_id = ?1",
                params![native_session_id],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten();
        match status.flatten().as_deref() {
            Some("CASCADE_RUN_STATUS_IDLE") => AgyNativeStatus::Idle,
            Some("CASCADE_RUN_STATUS_RUNNING") => AgyNativeStatus::Running,
            _ => AgyNativeStatus::Unknown,
        }
    }

    fn read_subagent_status(
        &self,
        parent_session_id: &str,
        subagent_id: &str,
    ) -> AgyNativeSubagentStatus {
        if !is_valid_native_session_id(parent_session_id)
            || !is_valid_native_session_id(subagent_id)
        {
            return AgyNativeSubagentStatus::Unknown;
        }
        let db_path = self.conversation_summaries_db_path();
        let Some(conn) = open_readonly_sqlite(&db_path) else {
            return AgyNativeSubagentStatus::Unknown;
        };
        let row: Option<(Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT status, parent_conversation_id FROM conversation_summaries WHERE conversation_id = ?1",
                params![subagent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((status, parent)) = row else {
            return AgyNativeSubagentStatus::Unknown;
        };
        if parent.as_deref() != Some(parent_session_id) {
            return AgyNativeSubagentStatus::Foreign;
        }
        match status.as_deref() {
            Some("CASCADE_RUN_STATUS_RUNNING") => AgyNativeSubagentStatus::Running,
            Some("CASCADE_RUN_STATUS_IDLE") => AgyNativeSubagentStatus::Completed,
            _ => AgyNativeSubagentStatus::Unknown,
        }
    }

    fn read_session_fingerprint(&self, native_session_id: &str) -> Option<String> {
        if !is_valid_native_session_id(native_session_id) {
            return None;
        }
        let transcript = self.transcript_jsonl_path(native_session_id);
        let db_path = self.conversation_db_path(native_session_id);
        let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
        let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));

        let t_part = read_file_part_fingerprint(&transcript, 0, 0);
        let db_part = read_file_part_fingerprint(&db_path, 24, 4);
        let wal_part = read_file_part_fingerprint(&wal_path, 0, 32);
        let shm_part = read_file_part_fingerprint(&shm_path, 0, 48);

        Some(format!("t={t_part}|db={db_part}|wal={wal_part}|shm={shm_part}"))
    }

    fn read_task_log_delta(
        &self,
        native_session_id: &str,
        task_number: &str,
        offset: u64,
    ) -> Option<(String, u64)> {
        if !is_valid_native_session_id(native_session_id)
            || task_number.is_empty()
            || !task_number.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let path = self.task_log_path(native_session_id, task_number);
        let mut file = File::open(path).ok()?;
        let len = file.metadata().ok()?.len();
        let effective_offset = if len < offset { 0 } else { offset };
        if len == effective_offset {
            return None;
        }
        file.seek(SeekFrom::Start(effective_offset)).ok()?;
        let to_read = (len - effective_offset).min(TASK_LOG_READ_CHUNK_BYTES as u64) as usize;
        let mut buf = vec![0u8; to_read];
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        buf.truncate(n);
        let text = String::from_utf8_lossy(&buf).into_owned();
        Some((text, effective_offset + n as u64))
    }

    fn read_transcript_snapshot(
        &self,
        native_session_id: &str,
    ) -> Option<AgyNativeTranscriptSnapshot> {
        if !is_valid_native_session_id(native_session_id) {
            return None;
        }
        let path = self.transcript_jsonl_path(native_session_id);
        let file = File::open(&path).ok()?;
        let mut snap =
            parse_native_transcript(BufReader::new(file), Some(native_session_id), Some(&path))
                .ok()?;
        snap.fingerprint = self.read_session_fingerprint(native_session_id);
        Some(snap)
    }
}

/// One detached finite background task tracked while the foreground agy turn may have ended.
#[derive(Debug, Clone)]
pub struct TrackedBackgroundTask {
    pub task_id: String,
    pub task_number: String,
    pub tool_item_id: String,
    pub tool_name: String,
    pub summary: String,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub is_command: bool,
    pub log_offset: u64,
    pub accumulated_output: String,
    pub started_at: Instant,
}

/// One asynchronously running agy subagent tracked until native completion or cancellation.
#[derive(Debug, Clone)]
pub struct TrackedSubagent {
    pub subagent_id: String,
    pub tool_item_id: String,
    pub description: String,
    pub role: Option<String>,
    pub started_at: Instant,
}

/// Tracks finite detached background tasks and running subagents for one agy session (`M3-03`).
#[derive(Debug, Default)]
pub struct AgyBackgroundTracker {
    active_tasks: BTreeMap<String, TrackedBackgroundTask>,
    settled_task_ids: HashSet<String>,
    running_subagents: BTreeMap<String, TrackedSubagent>,
    settled_subagent_ids: HashSet<String>,
}

impl AgyBackgroundTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a newly detected finite detached background task unless already active or settled.
    pub fn track_task(&mut self, task: TrackedBackgroundTask) -> bool {
        if self.active_tasks.contains_key(&task.task_id)
            || self.settled_task_ids.contains(&task.task_id)
        {
            return false;
        }
        self.active_tasks.insert(task.task_id.clone(), task);
        true
    }

    /// Immediately removes and settles a tracked background task cancelled by `manage_task(kill)`.
    pub fn kill_task(&mut self, task_id: &str) -> Option<TrackedBackgroundTask> {
        self.settled_task_ids.insert(task_id.to_string());
        self.active_tasks.remove(task_id)
    }

    /// Marks `task_id` settled from native `transcript.jsonl`, returning its tracked metadata if active.
    pub fn settle_task(&mut self, task_id: &str) -> Option<TrackedBackgroundTask> {
        self.settled_task_ids.insert(task_id.to_string());
        self.active_tasks.remove(task_id)
    }

    /// Removes and settles all active background tasks (e.g. when `manage_task(list)` confirms
    /// no running tasks or when a server restart notice arrives).
    pub fn clear_all_tasks(&mut self) -> Vec<TrackedBackgroundTask> {
        let removed: Vec<TrackedBackgroundTask> =
            std::mem::take(&mut self.active_tasks).into_values().collect();
        for task in &removed {
            self.settled_task_ids.insert(task.task_id.clone());
        }
        removed
    }

    /// Removes and settles all active background tasks and running subagents after a server restart.
    pub fn clear_all_for_restart(&mut self) -> (Vec<TrackedBackgroundTask>, Vec<TrackedSubagent>) {
        let tasks = self.clear_all_tasks();
        let subagents = self.kill_subagents(&KilledAgySubagents::All);
        (tasks, subagents)
    }

    /// Registers a newly spawned subagent unless already tracked or settled.
    pub fn track_subagent(&mut self, subagent: TrackedSubagent) -> bool {
        if self.running_subagents.contains_key(&subagent.subagent_id)
            || self.settled_subagent_ids.contains(&subagent.subagent_id)
        {
            return false;
        }
        self.running_subagents
            .insert(subagent.subagent_id.clone(), subagent);
        true
    }

    /// Marks `subagent_id` settled (completed/interrupted), returning its metadata if active.
    pub fn settle_subagent(&mut self, subagent_id: &str) -> Option<TrackedSubagent> {
        self.settled_subagent_ids.insert(subagent_id.to_string());
        self.running_subagents.remove(subagent_id)
    }

    /// Removes subagents targeted by `manage_subagents(Action=kill|kill_all)`.
    pub fn kill_subagents(&mut self, target: &KilledAgySubagents) -> Vec<TrackedSubagent> {
        match target {
            KilledAgySubagents::All => {
                let removed: Vec<TrackedSubagent> =
                    std::mem::take(&mut self.running_subagents).into_values().collect();
                for sub in &removed {
                    self.settled_subagent_ids.insert(sub.subagent_id.clone());
                }
                removed
            }
            KilledAgySubagents::Specific(ids) => {
                let mut removed = Vec::new();
                for id in ids {
                    if let Some(sub) = self.settle_subagent(id) {
                        removed.push(sub);
                    }
                }
                removed
            }
        }
    }

    pub fn active_task_count(&self) -> usize {
        self.active_tasks.len()
    }

    pub fn running_subagent_count(&self) -> usize {
        self.running_subagents.len()
    }

    pub fn has_active_work(&self) -> bool {
        !self.active_tasks.is_empty() || !self.running_subagents.is_empty()
    }

    pub fn active_tasks(&self) -> &BTreeMap<String, TrackedBackgroundTask> {
        &self.active_tasks
    }

    pub fn active_tasks_mut(&mut self) -> &mut BTreeMap<String, TrackedBackgroundTask> {
        &mut self.active_tasks
    }

    pub fn running_subagents(&self) -> &BTreeMap<String, TrackedSubagent> {
        &self.running_subagents
    }
}

/// Incremental log chunk read from `.system_generated/tasks/task-<N>.log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyTaskLogDelta {
    pub task_id: String,
    pub tool_item_id: String,
    pub delta: String,
}

/// Settled background task paired with its original tracked tool card metadata (if present).
#[derive(Debug, Clone)]
pub struct AgySettledTaskEvent {
    pub settlement: AgyBackgroundTaskSettlement,
    pub tracked: Option<TrackedBackgroundTask>,
}

/// Settled subagent observed via native `conversation_summaries.db`.
#[derive(Debug, Clone)]
pub struct AgySettledSubagentEvent {
    pub subagent: TrackedSubagent,
    pub succeeded: bool,
}

/// Output produced by one poll cycle of [`AgyWakeObserver`].
#[derive(Debug, Default)]
pub struct AgyWakePollOutcome {
    pub native_status: AgyNativeStatus,
    pub task_log_deltas: Vec<AgyTaskLogDelta>,
    pub settled_tasks: Vec<AgySettledTaskEvent>,
    pub settled_subagents: Vec<AgySettledSubagentEvent>,
    pub wake_replies: Vec<AgyWakeReply>,
    pub observing_after: bool,
}

/// Native fingerprint & autonomous wake observer for one agy thread (`M3-03`).
#[derive(Debug)]
pub struct AgyWakeObserver {
    observing: bool,
    deadline: Option<Instant>,
    saw_native_running: bool,
    expect_wake_after_step: Option<u64>,
    last_fingerprint: Option<String>,
    last_poll_at: Option<Instant>,
    published_settlement_keys: HashSet<String>,
    published_wake_steps: HashSet<u64>,
    last_handled_restart_step: Option<u64>,
    last_native_status: AgyNativeStatus,
}

impl Default for AgyWakeObserver {
    fn default() -> Self {
        Self::new()
    }
}

impl AgyWakeObserver {
    pub fn new() -> Self {
        Self {
            observing: false,
            deadline: None,
            saw_native_running: false,
            expect_wake_after_step: None,
            last_fingerprint: None,
            last_poll_at: None,
            published_settlement_keys: HashSet::new(),
            published_wake_steps: HashSet::new(),
            last_handled_restart_step: None,
            last_native_status: AgyNativeStatus::Unknown,
        }
    }

    /// Seeds the baseline fingerprint (and existing transcript steps) on cold resume so historical
    /// settled items from before reclaim are not redundantly re-published on the first poll.
    pub fn seed_baseline(&mut self, reader: &dyn AgyNativeStateReader, native_session_id: &str) {
        self.last_fingerprint = reader.read_session_fingerprint(native_session_id);
        self.last_native_status = reader.read_conversation_status(native_session_id);
        if let Some(snap) = reader.read_transcript_snapshot(native_session_id) {
            for settlement in snap.settlements {
                self.published_settlement_keys
                    .insert(settlement_dedup_key(&settlement.task_id, settlement.step_index));
            }
            for msg in snap.task_messages {
                self.published_settlement_keys
                    .insert(settlement_dedup_key(&msg.task_id, msg.step_index));
            }
            self.last_handled_restart_step = snap.latest_server_restart_step;
            for reply in snap.wake_replies {
                self.published_wake_steps.insert(reply.step_index);
            }
        }
    }

    pub fn is_observing(&self) -> bool {
        self.observing
    }

    pub fn last_native_status(&self) -> AgyNativeStatus {
        self.last_native_status
    }

    pub fn set_last_native_status(&mut self, status: AgyNativeStatus) {
        self.last_native_status = status;
    }

    pub fn should_poll(&self, interval: Duration, now: Instant) -> bool {
        self.last_poll_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= interval)
    }

    /// Holds observation across the handoff from a finished background task/subagent to agy's
    /// autonomous wake turn so keepalive stays continuously true.
    pub fn expect_wake(&mut self, after_step: Option<u64>, window: Duration, now: Instant) {
        self.observing = true;
        let next_deadline = now + window;
        self.deadline = Some(match self.deadline {
            Some(existing) if existing > next_deadline => existing,
            _ => next_deadline,
        });
        if let Some(step) = after_step {
            self.expect_wake_after_step = Some(
                self.expect_wake_after_step
                    .map_or(step, |prev| prev.max(step)),
            );
        }
        self.last_fingerprint = None;
    }

    /// Arms or extends observation when idle ACP notifications arrive after a foreground turn ended.
    pub fn observe_activity(&mut self, window: Duration, now: Instant) {
        self.observing = true;
        let next_deadline = now + window;
        self.deadline = Some(match self.deadline {
            Some(existing) if existing > next_deadline => existing,
            _ => next_deadline,
        });
        self.last_fingerprint = None;
    }

    /// Clears pending wake expectations when a new foreground user prompt takes over.
    pub fn cancel_expected_wake(&mut self) {
        self.expect_wake_after_step = None;
        self.observing = false;
        self.deadline = None;
        self.saw_native_running = false;
    }

    /// Executes one poll cycle against `reader`, advancing task logs, subagent settlement,
    /// transcript settlement, and idempotent autonomous wake reply sync.
    pub fn poll(
        &mut self,
        native_session_id: &str,
        reader: &dyn AgyNativeStateReader,
        tracker: &mut AgyBackgroundTracker,
        has_active_foreground_turn: bool,
        wake_window: Duration,
        now: Instant,
    ) -> AgyWakePollOutcome {
        self.last_poll_at = Some(now);
        let native_status = reader.read_conversation_status(native_session_id);
        self.last_native_status = native_status;

        let mut outcome = AgyWakePollOutcome {
            native_status,
            ..AgyWakePollOutcome::default()
        };

        let mut transitioned_to_idle = false;
        match native_status {
            AgyNativeStatus::Running => {
                self.saw_native_running = true;
                if self.observing {
                    let extended = now + wake_window.min(Duration::from_secs(10));
                    self.deadline = Some(self.deadline.map_or(extended, |d| d.max(extended)));
                }
            }
            AgyNativeStatus::Idle if self.saw_native_running => {
                self.saw_native_running = false;
                transitioned_to_idle = true;
            }
            _ => {}
        }

        // 1. Poll tracked subagent statuses against `conversation_summaries.db`.
        let subagent_ids: Vec<String> = tracker.running_subagents().keys().cloned().collect();
        for sub_id in subagent_ids {
            match reader.read_subagent_status(native_session_id, &sub_id) {
                AgyNativeSubagentStatus::Completed => {
                    // Arm wake observer BEFORE removing the last running subagent so keepalive
                    // stays continuously active across handoff to parent's autonomous wake.
                    if !has_active_foreground_turn {
                        self.expect_wake(None, wake_window, now);
                    }
                    if let Some(sub) = tracker.settle_subagent(&sub_id) {
                        outcome.settled_subagents.push(AgySettledSubagentEvent {
                            subagent: sub,
                            succeeded: true,
                        });
                    }
                }
                AgyNativeSubagentStatus::Foreign => {
                    if let Some(sub) = tracker.settle_subagent(&sub_id) {
                        outcome.settled_subagents.push(AgySettledSubagentEvent {
                            subagent: sub,
                            succeeded: false,
                        });
                    }
                }
                AgyNativeSubagentStatus::Running | AgyNativeSubagentStatus::Unknown => {}
            }
        }

        // 2. Stream incremental task logs for still-active detached background tasks.
        for tracked in tracker.active_tasks_mut().values_mut() {
            if tracked.accumulated_output.len() >= TASK_OUTPUT_LIMIT_BYTES {
                continue;
            }
            if let Some((delta, new_offset)) =
                reader.read_task_log_delta(native_session_id, &tracked.task_number, tracked.log_offset)
            {
                tracked.log_offset = new_offset;
                if !delta.is_empty() {
                    let room = TASK_OUTPUT_LIMIT_BYTES.saturating_sub(tracked.accumulated_output.len());
                    let accepted: String = delta.chars().take(room).collect();
                    if !accepted.is_empty() {
                        tracked.accumulated_output.push_str(&accepted);
                        outcome.task_log_deltas.push(AgyTaskLogDelta {
                            task_id: tracked.task_id.clone(),
                            tool_item_id: tracked.tool_item_id.clone(),
                            delta: accepted,
                        });
                    }
                }
            }
        }

        // 3. Fingerprint-gated native transcript check for settlements and autonomous wake replies.
        let fingerprint = reader.read_session_fingerprint(native_session_id);
        let should_read_transcript = transitioned_to_idle
            || fingerprint.is_none()
            || fingerprint != self.last_fingerprint;
        let mut published_max_wake_step: Option<u64> = None;

        if should_read_transcript
            && let Some(snapshot) = reader.read_transcript_snapshot(native_session_id)
        {
            if fingerprint.is_some() {
                self.last_fingerprint = fingerprint;
            } else if snapshot.fingerprint.is_some() {
                self.last_fingerprint = snapshot.fingerprint;
            }

            for settlement in snapshot.settlements {
                let dedup = settlement_dedup_key(&settlement.task_id, settlement.step_index);
                if !self.published_settlement_keys.insert(dedup) {
                    continue;
                }
                // Arm wake observer BEFORE removing the last active background task so keepalive
                // never drops between task completion and agy's autonomous follow-up reply.
                if settlement.kind == BackgroundTaskSettlementKind::Finished
                    && !has_active_foreground_turn
                {
                    self.expect_wake(Some(settlement.step_index), wake_window, now);
                }
                let tracked = tracker.settle_task(&settlement.task_id);
                outcome.settled_tasks.push(AgySettledTaskEvent {
                    settlement,
                    tracked,
                });
            }

            // One-shot `schedule(DurationSeconds)` timers fire with a plain `[Message]`
            // (`sender=<sid>/task-<N> ... content=<Prompt>`) rather than `finished with result:`.
            // Only settle tasks that are actively tracked as non-command (`!is_command`) so
            // `run_command` progress reminders and untracked recurring cron schedules are never
            // misclassified.
            for msg in snapshot.task_messages {
                let is_tracked_oneshot = tracker
                    .active_tasks()
                    .get(&msg.task_id)
                    .is_some_and(|tracked| !tracked.is_command);
                if !is_tracked_oneshot {
                    continue;
                }
                let dedup = settlement_dedup_key(&msg.task_id, msg.step_index);
                if !self.published_settlement_keys.insert(dedup) {
                    continue;
                }
                if !has_active_foreground_turn {
                    self.expect_wake(Some(msg.step_index), wake_window, now);
                }
                let tracked = tracker.settle_task(&msg.task_id);
                outcome.settled_tasks.push(AgySettledTaskEvent {
                    settlement: AgyBackgroundTaskSettlement {
                        task_id: msg.task_id,
                        task_number: msg.task_number,
                        step_index: msg.step_index,
                        kind: BackgroundTaskSettlementKind::Finished,
                        exit_code: None,
                        result_text: msg.content,
                    },
                    tracked,
                });
            }

            if let Some(restart_step) = snapshot.latest_server_restart_step
                && self
                    .last_handled_restart_step
                    .is_none_or(|prev| restart_step > prev)
            {
                self.last_handled_restart_step = Some(restart_step);
                let (cleared_tasks, cleared_subagents) = tracker.clear_all_for_restart();
                for tracked in cleared_tasks {
                    let dedup = settlement_dedup_key(&tracked.task_id, restart_step);
                    self.published_settlement_keys.insert(dedup);
                    let settlement = AgyBackgroundTaskSettlement {
                        task_id: tracked.task_id.clone(),
                        task_number: tracked.task_number.clone(),
                        step_index: restart_step,
                        kind: BackgroundTaskSettlementKind::Cancelled,
                        exit_code: None,
                        result_text: "服务端重启，后台任务已终止".to_string(),
                    };
                    outcome.settled_tasks.push(AgySettledTaskEvent {
                        settlement,
                        tracked: Some(tracked),
                    });
                }
                for subagent in cleared_subagents {
                    outcome.settled_subagents.push(AgySettledSubagentEvent {
                        subagent,
                        succeeded: false,
                    });
                }
                if self
                    .expect_wake_after_step
                    .is_some_and(|expected| expected <= restart_step)
                {
                    self.expect_wake_after_step = None;
                }
                if native_status != AgyNativeStatus::Running && !tracker.has_active_work() {
                    self.observing = false;
                    self.deadline = None;
                    self.saw_native_running = false;
                }
            }

            if !has_active_foreground_turn {
                for reply in snapshot.wake_replies {
                    if !self.published_wake_steps.insert(reply.step_index) {
                        continue;
                    }
                    published_max_wake_step = Some(
                        published_max_wake_step
                            .map_or(reply.step_index, |prev| prev.max(reply.step_index)),
                    );
                    outcome.wake_replies.push(reply);
                }
            }
        }

        // 4. Advance wake observation window termination conditions.
        if let Some(max_step) = published_max_wake_step {
            let expected_met = self
                .expect_wake_after_step
                .is_none_or(|expected| max_step >= expected);
            if expected_met {
                self.expect_wake_after_step = None;
                if native_status == AgyNativeStatus::Idle && !tracker.has_active_work() {
                    self.observing = false;
                    self.deadline = None;
                    self.saw_native_running = false;
                }
            }
        } else if self.observing {
            if native_status == AgyNativeStatus::Idle
                && transitioned_to_idle
                && self.expect_wake_after_step.is_none()
                && !tracker.has_active_work()
            {
                self.observing = false;
                self.deadline = None;
            } else if self.deadline.is_some_and(|d| now >= d)
                && native_status != AgyNativeStatus::Running
            {
                self.observing = false;
                self.deadline = None;
                self.expect_wake_after_step = None;
                self.saw_native_running = false;
            }
        }

        outcome.observing_after = self.observing;
        outcome
    }
}

/// Deterministic idempotent deduplication key for a background task settlement.
pub fn settlement_dedup_key(task_id: &str, step_index: u64) -> String {
    format!("{task_id}@{step_index}")
}

/// Deterministic idempotent SQLite `item_id` for a settled background task notice.
pub fn background_settlement_item_id(
    native_session_id: &str,
    task_number: &str,
    step_index: u64,
) -> String {
    format!("agy-bg-settled-{native_session_id}-t{task_number}-s{step_index}")
}

/// Deterministic idempotent SQLite `item_id` for an autonomous wake assistant reply.
pub fn wake_reply_item_id(native_session_id: &str, step_index: u64) -> String {
    format!("agy-wake-reply-{native_session_id}-s{step_index}")
}

/// Deterministic idempotent SQLite `item_id` for an autonomous wake thinking card.
pub fn wake_thought_item_id(native_session_id: &str, step_index: u64) -> String {
    format!("agy-wake-thought-{native_session_id}-s{step_index}")
}

/// Evaluates agy's Gate-4 [`BackgroundTasksState`] plus a concise human-readable blocker detail
/// from detached tasks, running subagents, wake observation window, and native SQLite status (`M3-04`).
///
/// Hard keepalive invariants:
/// - Any active detached task, running subagent, active wake observation window, or native
///   `CASCADE_RUN_STATUS_RUNNING` -> `BackgroundTasksState::Known(n >= 1)` (blocks reclaim).
/// - Native status `Unknown` (DB missing/unreadable/locked/unrecognized) ->
///   `BackgroundTasksState::Unknown` (blocks reclaim by mandatory keepalive).
/// - Only when all local background work is zero, wake observation is settled, AND native status
///   is explicitly confirmed `Idle` -> `BackgroundTasksState::Known(0)` (allows reclaim).
pub fn evaluate_agy_background_gate(
    detached_tasks: usize,
    running_subagents: usize,
    wake_observing: bool,
    native_status: AgyNativeStatus,
) -> (BackgroundTasksState, Option<String>) {
    let mut parts = Vec::new();
    if detached_tasks > 0 {
        parts.push(format!("{detached_tasks} 个脱离后台任务运行中"));
    }
    if running_subagents > 0 {
        parts.push(format!("{running_subagents} 个运行中子代理"));
    }
    if wake_observing {
        parts.push("自主唤醒观察窗口监听中".to_string());
    }
    if native_status == AgyNativeStatus::Running {
        parts.push("原生状态 RUNNING (CASCADE_RUN_STATUS_RUNNING)".to_string());
    }

    if !parts.is_empty() {
        let active_count = detached_tasks
            + running_subagents
            + usize::from(wake_observing)
            + usize::from(
                native_status == AgyNativeStatus::Running
                    && detached_tasks == 0
                    && running_subagents == 0
                    && !wake_observing,
            );
        return (
            BackgroundTasksState::Known(active_count.max(1)),
            Some(format!("保活拦截：{}", parts.join(" · "))),
        );
    }

    if native_status == AgyNativeStatus::Unknown {
        return (
            BackgroundTasksState::Unknown,
            Some("agy 原生后台状态未知（无法确认 IDLE），按保活规则禁止回收".to_string()),
        );
    }

    (BackgroundTasksState::Known(0), None)
}

/// Builds a concise live status summary for the thread header / sidebar / right panel.
pub fn format_agy_background_summary(
    detached_tasks: usize,
    running_subagents: usize,
    wake_observing: bool,
    native_status: AgyNativeStatus,
) -> String {
    let mut parts = Vec::new();
    if detached_tasks > 0 {
        parts.push(format!("{detached_tasks} 个后台任务"));
    }
    if running_subagents > 0 {
        parts.push(format!("{running_subagents} 个子代理"));
    }
    if wake_observing {
        parts.push("等待自主唤醒回复".to_string());
    }
    if !parts.is_empty() {
        return format!("后台监听中：{}", parts.join(" · "));
    }
    match native_status {
        AgyNativeStatus::Running => "后台监听中：原生会话运行中 (RUNNING)".to_string(),
        AgyNativeStatus::Unknown => "原生状态未知 · 强制保活".to_string(),
        AgyNativeStatus::Idle => "全部后台任务已结清 · 原生 IDLE".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_finite_run_command_and_oneshot_schedule_and_excludes_daemon_and_cron() {
        let sid = "agy-sess-42";
        let output = "Tool is running as a background task with task id: agy-sess-42/task-7\nWait for notification.";

        // 1. Finite run_command -> tracked
        let detected = detect_agy_background_task(
            "run_command",
            Some("execute"),
            Some(&json!({ "CommandLine": "cargo test", "IsDaemon": false })),
            output,
            Some(sid),
        )
        .expect("finite run_command must be detected");
        assert_eq!(detected.task_id, "agy-sess-42/task-7");
        assert_eq!(detected.session_id, sid);
        assert_eq!(detected.task_number, "7");

        // 2. Persistent daemon (`IsDaemon: true` / stringified `"true"`) -> strictly excluded
        assert!(
            detect_agy_background_task(
                "run_command",
                Some("execute"),
                Some(&json!({ "CommandLine": "npm run dev", "IsDaemon": true })),
                output,
                Some(sid),
            )
            .is_none(),
            "IsDaemon=true must never block reclaim"
        );
        assert!(
            detect_agy_background_task(
                "run_command",
                Some("execute"),
                Some(&json!({ "input": { "is_daemon": "true" } })),
                output,
                Some(sid),
            )
            .is_none(),
            "nested is_daemon='true' must be excluded"
        );

        // 3. One-shot schedule (`DurationSeconds` without `CronExpression`) -> tracked
        let timer = detect_agy_background_task(
            "default_api:schedule",
            None,
            Some(&json!({ "DurationSeconds": 15, "Prompt": "check build" })),
            output,
            Some(sid),
        )
        .expect("one-shot schedule with DurationSeconds must be detected");
        assert_eq!(timer.task_number, "7");

        // 4. Recurring cron schedule (`CronExpression` present) -> strictly excluded
        assert!(
            detect_agy_background_task(
                "schedule",
                None,
                Some(&json!({ "CronExpression": "*/5 * * * *", "DurationSeconds": 10 })),
                output,
                Some(sid),
            )
            .is_none(),
            "recurring CronExpression schedule must never block reclaim"
        );

        // 5. Mismatched native session ID -> rejected
        assert!(
            detect_agy_background_task(
                "run_command",
                Some("execute"),
                Some(&json!({ "CommandLine": "echo hi" })),
                output,
                Some("other-session"),
            )
            .is_none()
        );
    }

    #[test]
    fn v3_08_schedule_with_execute_kind_checks_cron_and_duration_before_generic_execute() {
        let sid = "agy-sess-v308";
        let output = "Tool is running as a background task with task id: agy-sess-v308/task-12";

        // 1. Recurring cron schedule with kind="execute" -> MUST be excluded (regression for V3-08)
        assert!(
            detect_agy_background_task(
                "schedule",
                Some("execute"),
                Some(&json!({ "CronExpression": "*/5 * * * *", "Prompt": "poll" })),
                output,
                Some(sid),
            )
            .is_none(),
            "schedule with kind='execute' and CronExpression must be excluded"
        );
        assert!(
            detect_agy_background_task(
                "default_api:schedule",
                Some("execute"),
                Some(&json!({ "cron_expression": "0 * * * *", "duration_seconds": 30 })),
                output,
                Some(sid),
            )
            .is_none(),
            "namespaced schedule with kind='execute' and cron_expression must be excluded even if duration_seconds is present"
        );

        // 2. Schedule with kind="execute" but missing/invalid DurationSeconds -> MUST be excluded
        assert!(
            detect_agy_background_task(
                "schedule",
                Some("execute"),
                Some(&json!({ "Prompt": "missing duration" })),
                output,
                Some(sid),
            )
            .is_none(),
            "schedule with kind='execute' and no DurationSeconds must not fall through to generic execute"
        );
        assert!(
            detect_agy_background_task(
                "schedule",
                Some("execute"),
                Some(&json!({ "DurationSeconds": "not-a-number", "Prompt": "bad duration" })),
                output,
                Some(sid),
            )
            .is_none()
        );

        // 3. One-shot schedule with kind="execute" and finite DurationSeconds -> MUST be tracked
        let oneshot = detect_agy_background_task(
            "default_api:schedule",
            Some("execute"),
            Some(&json!({ "DurationSeconds": 45, "Prompt": "one-shot check" })),
            output,
            Some(sid),
        )
        .expect("one-shot schedule with kind='execute' and finite DurationSeconds must be tracked");
        assert_eq!(oneshot.task_id, "agy-sess-v308/task-12");
        assert_eq!(oneshot.task_number, "12");

        // 4. Contrast: normal run_command and generic execute tools continue to be tracked unless IsDaemon=true
        let cmd = detect_agy_background_task(
            "run_command",
            Some("execute"),
            Some(&json!({ "CommandLine": "cargo test" })),
            output,
            Some(sid),
        )
        .expect("normal run_command with kind='execute' must remain tracked");
        assert_eq!(cmd.task_id, "agy-sess-v308/task-12");

        let custom_exec = detect_agy_background_task(
            "shell_exec",
            Some("execute"),
            Some(&json!({ "CommandLine": "echo ok" })),
            output,
            Some(sid),
        )
        .expect("non-schedule tool with kind='execute' must remain tracked");
        assert_eq!(custom_exec.task_id, "agy-sess-v308/task-12");

        assert!(
            detect_agy_background_task(
                "run_command",
                Some("execute"),
                Some(&json!({ "CommandLine": "npm run dev", "IsDaemon": true })),
                output,
                Some(sid),
            )
            .is_none()
        );
    }

    #[test]
    fn extracts_manage_task_kill_and_invoke_subagent_and_manage_subagents_kill() {
        assert_eq!(
            extract_killed_background_task_id(
                "default_api:manage_task",
                Some(&json!({ "Action": "kill", "TaskId": "agy-sess-1/task-3" }))
            )
            .as_deref(),
            Some("agy-sess-1/task-3")
        );
        assert_eq!(
            extract_killed_background_task_id(
                "manage_task",
                Some(&json!({ "Action": "status", "TaskId": "agy-sess-1/task-3" }))
            ),
            None
        );

        let sub = detect_agy_subagent_spawn(
            "default_api:invoke_subagent",
            Some("Codebase Researcher"),
            Some(&json!({ "TypeName": "research", "Role": "Code Auditor", "Prompt": "Inspect lifecycle" })),
            Some(&json!({ "conversationId": "sub-conv-99" })),
            "",
        )
        .expect("invoke_subagent must be detected");
        assert_eq!(sub.subagent_id, "sub-conv-99");
        assert_eq!(sub.role.as_deref(), Some("Code Auditor"));

        assert_eq!(
            extract_killed_subagents(
                "manage_subagents",
                Some(&json!({ "Action": "kill", "ConversationIds": ["sub-conv-99"] }))
            ),
            Some(KilledAgySubagents::Specific(vec!["sub-conv-99".to_string()]))
        );
        assert_eq!(
            extract_killed_subagents("manage_subagents", Some(&json!({ "Action": "kill_all" }))),
            Some(KilledAgySubagents::All)
        );
    }

    #[test]
    fn parses_native_transcript_settlements_and_autonomous_wake_replies_without_foreground_leaks() {
        let jsonl = [
            json!({
                "step_index": 1,
                "type": "USER_INPUT",
                "status": "DONE",
                "content": "Run tests in background"
            })
            .to_string(),
            json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Foreground reply (must NOT be treated as wake reply)"
            })
            .to_string(),
            json!({
                "step_index": 5,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] sender=agy-sess-7/task-1\nTask id \"agy-sess-7/task-1\" finished with result: Command exited with code 0\nall 12 tests passed\n</SYSTEM_MESSAGE>"
            })
            .to_string(),
            json!({
                "step_index": 6,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "thinking": "Verify background output",
                "content": "后台测试已全部通过（12/12）。"
            })
            .to_string(),
            json!({
                "step_index": 7,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] sender=agy-sess-7/task-2\nTask id \"agy-sess-7/task-2\" was cancelled with result: Cancelled by user\n</SYSTEM_MESSAGE>"
            })
            .to_string(),
        ]
        .join("\n");

        let snap = parse_native_transcript_jsonl(&jsonl, Some("agy-sess-7"));
        assert_eq!(snap.settlements.len(), 2);
        assert_eq!(snap.settlements[0].task_id, "agy-sess-7/task-1");
        assert_eq!(snap.settlements[0].kind, BackgroundTaskSettlementKind::Finished);
        assert_eq!(snap.settlements[0].exit_code, Some(0));
        assert!(snap.settlements[0].result_text.contains("all 12 tests passed"));
        assert_eq!(snap.settlements[1].task_id, "agy-sess-7/task-2");
        assert_eq!(snap.settlements[1].kind, BackgroundTaskSettlementKind::Cancelled);

        assert_eq!(snap.wake_replies.len(), 1);
        assert_eq!(snap.wake_replies[0].step_index, 6);
        assert_eq!(snap.wake_replies[0].content, "后台测试已全部通过（12/12）。");
        assert_eq!(
            snap.wake_replies[0].thinking.as_deref(),
            Some("Verify background output")
        );
    }

    #[test]
    fn wake_replies_restore_full_content_or_keep_the_compact_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-agy-wake-full-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let reader = FsAgyNativeStateReader::with_home(&dir);
        let path = reader.transcript_jsonl_path("wake-085");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let compact = "开头<truncated 8474 bytes>结尾";
        let wake = json!({"step_index":1, "type":"SYSTEM_MESSAGE", "content":"wake"});
        let reply = json!({
            "step_index":2, "type":"PLANNER_RESPONSE", "status":"DONE",
            "content":compact, "thinking":"原思考", "truncated_fields":["content"]
        });
        std::fs::write(&path, format!("{wake}\n{reply}\n")).unwrap();
        let read = || {
            reader
                .read_transcript_snapshot("wake-085")
                .unwrap()
                .wake_replies
        };
        assert_eq!(read()[0].content, compact);

        let original = format!("    开头{}结尾\n", "x".repeat(8474));
        let full = json!({
            "step_index":2, "type":"PLANNER_RESPONSE", "content":original, "thinking":"不应覆盖"
        });
        std::fs::write(
            path.with_file_name("transcript_full.jsonl"),
            full.to_string(),
        )
        .unwrap();
        let replies = read();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].content, original);
        assert_eq!(replies[0].thinking.as_deref(), Some("原思考"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fs_native_state_reader_reads_real_temp_sqlite_and_returns_unknown_when_missing_or_unrecognized() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-agy-native-reader-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let reader = FsAgyNativeStateReader::with_home(&dir);

        // 1. Missing DB -> strictly Unknown (mandatory keepalive)
        assert_eq!(
            reader.read_conversation_status("sess-1"),
            AgyNativeStatus::Unknown
        );

        // 2. Create real SQLite `conversation_summaries.db`
        let db_path = reader.conversation_summaries_db_path();
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                status TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT ''
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries (conversation_id, status, parent_conversation_id)
             VALUES ('sess-1', 'CASCADE_RUN_STATUS_RUNNING', ''),
                    ('sess-idle', 'CASCADE_RUN_STATUS_IDLE', ''),
                    ('sess-weird', '', ''),
                    ('sub-1', 'CASCADE_RUN_STATUS_RUNNING', 'sess-1'),
                    ('sub-foreign', 'CASCADE_RUN_STATUS_IDLE', 'other-parent')",
            [],
        )
        .unwrap();

        assert_eq!(
            reader.read_conversation_status("sess-1"),
            AgyNativeStatus::Running
        );
        assert_eq!(
            reader.read_conversation_status("sess-idle"),
            AgyNativeStatus::Idle
        );
        assert_eq!(
            reader.read_conversation_status("sess-weird"),
            AgyNativeStatus::Unknown
        );
        assert_eq!(
            reader.read_conversation_status("sess-missing"),
            AgyNativeStatus::Unknown
        );
        assert_eq!(
            reader.read_subagent_status("sess-1", "sub-1"),
            AgyNativeSubagentStatus::Running
        );
        assert_eq!(
            reader.read_subagent_status("sess-1", "sub-foreign"),
            AgyNativeSubagentStatus::Foreign
        );

        conn.execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE' WHERE conversation_id = 'sub-1'",
            [],
        )
        .unwrap();
        assert_eq!(
            reader.read_subagent_status("sess-1", "sub-1"),
            AgyNativeSubagentStatus::Completed
        );

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_gate_blocks_on_unknown_running_tasks_subagents_and_wake_observing_and_allows_clean_idle() {
        assert!(matches!(
            evaluate_agy_background_gate(0, 0, false, AgyNativeStatus::Unknown).0,
            BackgroundTasksState::Unknown
        ));
        assert!(matches!(
            evaluate_agy_background_gate(1, 0, false, AgyNativeStatus::Idle).0,
            BackgroundTasksState::Known(1)
        ));
        assert!(matches!(
            evaluate_agy_background_gate(0, 2, false, AgyNativeStatus::Idle).0,
            BackgroundTasksState::Known(2)
        ));
        assert!(matches!(
            evaluate_agy_background_gate(0, 0, true, AgyNativeStatus::Idle).0,
            BackgroundTasksState::Known(1)
        ));
        assert!(matches!(
            evaluate_agy_background_gate(0, 0, false, AgyNativeStatus::Running).0,
            BackgroundTasksState::Known(1)
        ));
        assert_eq!(
            evaluate_agy_background_gate(0, 0, false, AgyNativeStatus::Idle),
            (BackgroundTasksState::Known(0), None)
        );
    }

    #[test]
    fn wake_observer_skips_unchanged_fingerprint_and_deduplicates_across_polls() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        struct MockReader {
            status: Mutex<AgyNativeStatus>,
            fingerprint: Mutex<Option<String>>,
            snapshot: Mutex<Option<AgyNativeTranscriptSnapshot>>,
            transcript_reads: AtomicUsize,
        }

        impl AgyNativeStateReader for MockReader {
            fn read_conversation_status(&self, _: &str) -> AgyNativeStatus {
                *self.status.lock().unwrap()
            }
            fn read_subagent_status(&self, _: &str, _: &str) -> AgyNativeSubagentStatus {
                AgyNativeSubagentStatus::Unknown
            }
            fn read_session_fingerprint(&self, _: &str) -> Option<String> {
                self.fingerprint.lock().unwrap().clone()
            }
            fn read_task_log_delta(&self, _: &str, _: &str, _: u64) -> Option<(String, u64)> {
                None
            }
            fn read_transcript_snapshot(&self, _: &str) -> Option<AgyNativeTranscriptSnapshot> {
                self.transcript_reads.fetch_add(1, Ordering::SeqCst);
                self.snapshot.lock().unwrap().clone()
            }
        }

        let reader = MockReader {
            status: Mutex::new(AgyNativeStatus::Running),
            fingerprint: Mutex::new(Some("fp-1".to_string())),
            snapshot: Mutex::new(Some(AgyNativeTranscriptSnapshot::default())),
            transcript_reads: AtomicUsize::new(0),
        };
        let mut tracker = AgyBackgroundTracker::new();
        tracker.track_task(TrackedBackgroundTask {
            task_id: "sess-1/task-1".into(),
            task_number: "1".into(),
            tool_item_id: "tool-1".into(),
            tool_name: "run_command".into(),
            summary: "cargo test".into(),
            command: Some("cargo test".into()),
            cwd: None,
            is_command: true,
            log_offset: 0,
            accumulated_output: String::new(),
            started_at: Instant::now(),
        });
        let mut observer = AgyWakeObserver::new();
        let now = Instant::now();

        // Poll 1: reads transcript once and caches fp-1.
        let o1 = observer.poll("sess-1", &reader, &mut tracker, false, Duration::from_secs(30), now);
        assert_eq!(reader.transcript_reads.load(Ordering::SeqCst), 1);
        assert!(o1.settled_tasks.is_empty());

        // Poll 2 with identical fingerprint -> MUST skip full transcript read!
        let o2 = observer.poll(
            "sess-1",
            &reader,
            &mut tracker,
            false,
            Duration::from_secs(30),
            now + Duration::from_millis(100),
        );
        assert_eq!(reader.transcript_reads.load(Ordering::SeqCst), 1);
        assert!(o2.settled_tasks.is_empty());

        // Poll 3: fingerprint changes + settlement arrives -> settles task & arms observing!
        *reader.fingerprint.lock().unwrap() = Some("fp-2".to_string());
        *reader.snapshot.lock().unwrap() = Some(AgyNativeTranscriptSnapshot {
            fingerprint: Some("fp-2".to_string()),
            settlements: vec![AgyBackgroundTaskSettlement {
                task_id: "sess-1/task-1".into(),
                task_number: "1".into(),
                step_index: 5,
                kind: BackgroundTaskSettlementKind::Finished,
                exit_code: Some(0),
                result_text: "done".into(),
            }],
            task_messages: Vec::new(),
            latest_server_restart_step: None,
            wake_replies: Vec::new(),
            max_step_index: Some(5),
        });
        let o3 = observer.poll(
            "sess-1",
            &reader,
            &mut tracker,
            false,
            Duration::from_secs(30),
            now + Duration::from_millis(200),
        );
        assert_eq!(o3.settled_tasks.len(), 1);
        assert_eq!(tracker.active_task_count(), 0);
        assert!(observer.is_observing(), "must hold wake observation across handoff");

        // Poll 4: wake reply arrives + status becomes Idle -> publishes reply once and clears observing!
        *reader.status.lock().unwrap() = AgyNativeStatus::Idle;
        *reader.fingerprint.lock().unwrap() = Some("fp-3".to_string());
        reader
            .snapshot
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .wake_replies
            .push(AgyWakeReply {
                step_index: 6,
                content: "Wake summary".into(),
                thinking: None,
            });
        let o4 = observer.poll(
            "sess-1",
            &reader,
            &mut tracker,
            false,
            Duration::from_secs(30),
            now + Duration::from_millis(300),
        );
        assert!(o4.settled_tasks.is_empty(), "settlement must never duplicate");
        assert_eq!(o4.wake_replies.len(), 1);
        assert!(!observer.is_observing(), "observing must settle once wake reply & IDLE confirmed");

        // Poll 5: forced new fingerprint with same transcript -> strictly 0 duplicates!
        *reader.fingerprint.lock().unwrap() = Some("fp-4".to_string());
        let o5 = observer.poll(
            "sess-1",
            &reader,
            &mut tracker,
            false,
            Duration::from_secs(30),
            now + Duration::from_millis(400),
        );
        assert!(o5.settled_tasks.is_empty());
        assert!(o5.wake_replies.is_empty());
    }

    #[test]
    fn oneshot_schedule_timer_message_settles_tracked_timer_and_ignores_command_still_running_notice() {
        use std::sync::Mutex;

        let jsonl = [
            json!({
                "step_index": 10,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] timestamp=2026-12-23T03:47:30Z sender=sess-1/task-101 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 300s: cargo test"
            })
            .to_string(),
            json!({
                "step_index": 11,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] timestamp=2026-12-23T03:47:30Z sender=sess-1/task-4010 priority=MESSAGE_PRIORITY_HIGH content=检查子任务进度"
            })
            .to_string(),
            json!({
                "step_index": 12,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "定时器已触发，继续检查。"
            })
            .to_string(),
            json!({
                "step_index": 13,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] timestamp=2026-12-23T03:52:30Z sender=sess-1/task-999 priority=MESSAGE_PRIORITY_HIGH content=recurring cron tick"
            })
            .to_string(),
        ]
        .join("\n");

        let snap = parse_native_transcript_jsonl(&jsonl, Some("sess-1"));
        assert!(snap.settlements.is_empty());
        // `task-101` still-running progress reminder MUST be excluded; `task-4010` and `task-999` parsed.
        assert_eq!(snap.task_messages.len(), 2);
        assert_eq!(snap.task_messages[0].task_id, "sess-1/task-4010");
        assert_eq!(snap.task_messages[0].content, "检查子任务进度");
        assert_eq!(snap.task_messages[1].task_id, "sess-1/task-999");
        assert_eq!(snap.wake_replies.len(), 1);
        assert_eq!(snap.wake_replies[0].step_index, 12);

        struct MockReader {
            status: Mutex<AgyNativeStatus>,
            fingerprint: Mutex<Option<String>>,
            snapshot: Mutex<Option<AgyNativeTranscriptSnapshot>>,
        }
        impl AgyNativeStateReader for MockReader {
            fn read_conversation_status(&self, _: &str) -> AgyNativeStatus {
                *self.status.lock().unwrap()
            }
            fn read_subagent_status(&self, _: &str, _: &str) -> AgyNativeSubagentStatus {
                AgyNativeSubagentStatus::Unknown
            }
            fn read_session_fingerprint(&self, _: &str) -> Option<String> {
                self.fingerprint.lock().unwrap().clone()
            }
            fn read_task_log_delta(&self, _: &str, _: &str, _: u64) -> Option<(String, u64)> {
                None
            }
            fn read_transcript_snapshot(&self, _: &str) -> Option<AgyNativeTranscriptSnapshot> {
                self.snapshot.lock().unwrap().clone()
            }
        }

        // Also inject a generic non-still-running message for command `task-101` to prove
        // the `!tracked.is_command` guard prevents settling `run_command` via plain `[Message]`.
        let mut snap_with_cmd_msg = snap;
        snap_with_cmd_msg.task_messages.push(AgyBackgroundTaskMessage {
            task_id: "sess-1/task-101".into(),
            task_number: "101".into(),
            step_index: 14,
            content: "custom intermediate message".into(),
        });

        let reader = MockReader {
            status: Mutex::new(AgyNativeStatus::Running),
            fingerprint: Mutex::new(Some("fp-timer-1".into())),
            snapshot: Mutex::new(Some(snap_with_cmd_msg)),
        };
        let mut tracker = AgyBackgroundTracker::new();
        tracker.track_task(TrackedBackgroundTask {
            task_id: "sess-1/task-4010".into(),
            task_number: "4010".into(),
            tool_item_id: "tool-timer".into(),
            tool_name: "schedule".into(),
            summary: "timer".into(),
            command: None,
            cwd: None,
            is_command: false,
            log_offset: 0,
            accumulated_output: String::new(),
            started_at: Instant::now(),
        });
        tracker.track_task(TrackedBackgroundTask {
            task_id: "sess-1/task-101".into(),
            task_number: "101".into(),
            tool_item_id: "tool-cmd".into(),
            tool_name: "run_command".into(),
            summary: "cargo test".into(),
            command: Some("cargo test".into()),
            cwd: None,
            is_command: true,
            log_offset: 0,
            accumulated_output: String::new(),
            started_at: Instant::now(),
        });

        let mut observer = AgyWakeObserver::new();
        let now = Instant::now();
        let outcome = observer.poll(
            "sess-1",
            &reader,
            &mut tracker,
            false,
            Duration::from_secs(30),
            now,
        );
        // Only the tracked one-shot timer (`task-4010`) must settle.
        assert_eq!(outcome.settled_tasks.len(), 1);
        assert_eq!(outcome.settled_tasks[0].settlement.task_id, "sess-1/task-4010");
        assert_eq!(
            outcome.settled_tasks[0].settlement.kind,
            BackgroundTaskSettlementKind::Finished
        );
        assert_eq!(outcome.settled_tasks[0].settlement.exit_code, None);
        assert_eq!(outcome.settled_tasks[0].settlement.result_text, "检查子任务进度");
        assert!(outcome.settled_tasks[0].tracked.is_some());
        // `task-101` (`is_command == true`) must remain active.
        assert_eq!(tracker.active_task_count(), 1);
        assert!(tracker.active_tasks().contains_key("sess-1/task-101"));
        assert!(observer.is_observing());
    }

    #[test]
    fn server_restart_notice_clears_stale_tasks_and_subagents_without_affecting_post_baseline_tasks() {
        use std::sync::Mutex;

        let jsonl = [
            json!({
                "step_index": 20,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Notice] All your subagents and background tasks have been stopped due to server restart."
            })
            .to_string(),
            json!({
                "step_index": 21,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Should not be treated as autonomous wake reply after restart notice"
            })
            .to_string(),
        ]
        .join("\n");

        let snap = parse_native_transcript_jsonl(&jsonl, Some("sess-r"));
        assert_eq!(snap.latest_server_restart_step, Some(20));
        assert!(snap.wake_replies.is_empty());

        struct MockReader {
            status: Mutex<AgyNativeStatus>,
            fingerprint: Mutex<Option<String>>,
            snapshot: Mutex<Option<AgyNativeTranscriptSnapshot>>,
        }
        impl AgyNativeStateReader for MockReader {
            fn read_conversation_status(&self, _: &str) -> AgyNativeStatus {
                *self.status.lock().unwrap()
            }
            fn read_subagent_status(&self, _: &str, _: &str) -> AgyNativeSubagentStatus {
                AgyNativeSubagentStatus::Running
            }
            fn read_session_fingerprint(&self, _: &str) -> Option<String> {
                self.fingerprint.lock().unwrap().clone()
            }
            fn read_task_log_delta(&self, _: &str, _: &str, _: u64) -> Option<(String, u64)> {
                None
            }
            fn read_transcript_snapshot(&self, _: &str) -> Option<AgyNativeTranscriptSnapshot> {
                self.snapshot.lock().unwrap().clone()
            }
        }

        let reader = MockReader {
            status: Mutex::new(AgyNativeStatus::Idle),
            fingerprint: Mutex::new(Some("fp-r-1".into())),
            snapshot: Mutex::new(Some(snap)),
        };

        // 1. Live poll receives restart notice -> clears stale task & subagent and exits observing.
        let mut tracker = AgyBackgroundTracker::new();
        tracker.track_task(TrackedBackgroundTask {
            task_id: "sess-r/task-1".into(),
            task_number: "1".into(),
            tool_item_id: "tool-1".into(),
            tool_name: "schedule".into(),
            summary: "timer".into(),
            command: None,
            cwd: None,
            is_command: false,
            log_offset: 0,
            accumulated_output: String::new(),
            started_at: Instant::now(),
        });
        tracker.track_subagent(TrackedSubagent {
            subagent_id: "sub-1".into(),
            tool_item_id: "tool-sub".into(),
            description: "research".into(),
            role: None,
            started_at: Instant::now(),
        });
        let mut observer = AgyWakeObserver::new();
        let now = Instant::now();
        observer.expect_wake(Some(15), Duration::from_secs(30), now);

        let outcome = observer.poll(
            "sess-r",
            &reader,
            &mut tracker,
            false,
            Duration::from_secs(30),
            now,
        );
        assert_eq!(outcome.settled_tasks.len(), 1);
        assert_eq!(
            outcome.settled_tasks[0].settlement.kind,
            BackgroundTaskSettlementKind::Cancelled
        );
        assert_eq!(outcome.settled_subagents.len(), 1);
        assert!(!outcome.settled_subagents[0].succeeded);
        assert!(!tracker.has_active_work());
        assert!(!observer.is_observing());

        // 2. Cold-resume `seed_baseline` remembers historical restart step 20 and does NOT clear
        // a newly spawned task on the subsequent poll.
        let mut resumed_observer = AgyWakeObserver::new();
        resumed_observer.seed_baseline(&reader, "sess-r");
        let mut resumed_tracker = AgyBackgroundTracker::new();
        resumed_tracker.track_task(TrackedBackgroundTask {
            task_id: "sess-r/task-2".into(),
            task_number: "2".into(),
            tool_item_id: "tool-2".into(),
            tool_name: "run_command".into(),
            summary: "build".into(),
            command: Some("build".into()),
            cwd: None,
            is_command: true,
            log_offset: 0,
            accumulated_output: String::new(),
            started_at: Instant::now(),
        });
        *reader.fingerprint.lock().unwrap() = Some("fp-r-2".into());
        let o2 = resumed_observer.poll(
            "sess-r",
            &reader,
            &mut resumed_tracker,
            false,
            Duration::from_secs(30),
            now + Duration::from_secs(1),
        );
        assert!(o2.settled_tasks.is_empty());
        assert_eq!(resumed_tracker.active_task_count(), 1);
    }

    #[test]
    fn detects_manage_task_list_empty_and_ignores_non_empty_or_other_actions() {
        assert!(is_manage_task_list_empty(
            "manage_task",
            Some(&json!({ "Action": "list" })),
            "No background tasks are currently running."
        ));
        assert!(is_manage_task_list_empty(
            "default_api:manage_task",
            Some(&json!({ "action": "LIST" })),
            "No active background tasks."
        ));
        assert!(!is_manage_task_list_empty(
            "manage_task",
            Some(&json!({ "Action": "list" })),
            "sess-1/task-7 (running)"
        ));
        assert!(!is_manage_task_list_empty(
            "manage_task",
            Some(&json!({ "Action": "status", "TaskId": "sess-1/task-7" })),
            "No background tasks are currently running."
        ));
        assert!(!is_manage_task_list_empty(
            "run_command",
            Some(&json!({ "Action": "list" })),
            "No background tasks are currently running."
        ));
    }
}
