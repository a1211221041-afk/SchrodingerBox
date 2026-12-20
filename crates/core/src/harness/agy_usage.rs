//! agy account quota query (`agy --print=/usage --output-format stream-json`) and native
//! session usage / timing / context-window collector.
//!
//! Aligned with CodexHost's antigravity plugin (`dist/quota.js`, `dist/acp-usage.js`,
//! `dist/native-protobuf.js`, `dist/native-request-timing.js`):
//! - Reuses [`apply_sanitized_harness_env`] so GNOME system proxy settings pass through cleanly
//!   and `CODEXHOST_*` variables are stripped.
//! - Runs with strict timeout + stdout cap + process-group cleanup so it never blocks `CoreWorker`.
//! - Decodes native `transcript.jsonl` (`PLANNER_RESPONSE`) and read-only SQLite
//!   `conversations/<native_session_id>.db` protobuf metadata (`steps.metadata` / `gen_metadata.data`)
//!   for per-step tokens, cache read/write, reasoning tokens, native context window, TTFT, and tok/s.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;

use crate::harness::agy::AgyPromptUsage;
use crate::harness::agy_background::is_valid_native_session_id;
use crate::harness::apply_sanitized_harness_env;
use crate::harness::pricing::{
    ModelPriceCatalog, PricedUsageRequest, has_implicit_zero_cache_write, normalize_usage_model,
};
use crate::model::{AgyQuotaSnapshot, CostSource, QuotaBucket, QuotaPeriodKind, SessionUsageSnapshot};

/// Default timeout for `agy --print=/usage --output-format stream-json`.
pub const DEFAULT_AGY_QUOTA_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum stdout bytes accepted from `agy --print=/usage` (4 MiB, matching CodexHost).
const MAX_QUOTA_STDOUT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum protobuf metadata blob size accepted from `conversations/<sid>.db` (8 MiB).
const MAX_METADATA_BYTES: i64 = 8 * 1024 * 1024;
const NANOS_PER_MS: u128 = 1_000_000;

/// Outcome of one `agy --print=/usage` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyQuotaFetchError {
    pub message: String,
    /// `true` when stderr indicates HTTP 429/403 / `RESOURCE_EXHAUSTED` / `PERMISSION_DENIED`.
    pub severe: bool,
}

/// Parses `agy --print=/usage --output-format stream-json` JSONL stdout into an [`AgyQuotaSnapshot`].
///
/// Prefers `event == "command_result"` with `command.name == "usage"`, and falls back to
/// `event == "result"` with `result.command.name == "usage"`.
pub fn parse_agy_quota_jsonl(stdout: &str, fetched_at_ms: i64) -> Option<AgyQuotaSnapshot> {
    let mut fallback: Option<AgyQuotaSnapshot> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let kind = event.get("event").and_then(Value::as_str);
        if kind == Some("command_result")
            && let Some(cmd) = event.get("command")
            && let Some(snap) = parse_usage_command_payload(cmd, fetched_at_ms)
        {
            return Some(snap);
        }
        if fallback.is_none()
            && kind == Some("result")
            && let Some(cmd) = event.get("result").and_then(|r| r.get("command"))
            && let Some(snap) = parse_usage_command_payload(cmd, fetched_at_ms)
        {
            fallback = Some(snap);
        }
    }
    fallback
}

fn parse_usage_command_payload(command: &Value, fetched_at_ms: i64) -> Option<AgyQuotaSnapshot> {
    let obj = command.as_object()?;
    if obj.get("name").and_then(Value::as_str) != Some("usage") {
        return None;
    }
    let data = obj.get("data")?.as_object()?;
    let groups = data.get("groups")?.as_array()?;
    let description = data
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut buckets = Vec::new();
    let mut group_order: u16 = 0;
    for group in groups {
        let Some(group_obj) = group.as_object() else {
            continue;
        };
        let Some(group_buckets) = group_obj.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        let group_name = group_obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let current_order = group_order;
        group_order = group_order.saturating_add(1);

        for bucket in group_buckets {
            let Some(bucket_obj) = bucket.as_object() else {
                continue;
            };
            let Some(remaining_fraction) = bucket_obj
                .get("remaining_fraction")
                .and_then(Value::as_f64)
            else {
                continue;
            };
            let Some((remaining_permille, used_percent, remaining_percent)) =
                QuotaBucket::percentages_from_remaining_fraction(remaining_fraction)
            else {
                continue;
            };
            let window = bucket_obj
                .get("window")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let id = bucket_obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if window.is_empty() {
                        format!("group-{current_order}-{}", buckets.len())
                    } else {
                        format!("group-{current_order}-{window}")
                    }
                });
            let reset_time = bucket_obj
                .get("reset_time")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let bucket_desc = bucket_obj
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            buckets.push(QuotaBucket {
                id,
                group_name: group_name.clone(),
                group_order: current_order,
                period: QuotaPeriodKind::from_window(&window),
                window,
                remaining_permille,
                used_percent,
                remaining_percent,
                reset_time,
                description: bucket_desc,
            });
        }
    }

    if buckets.is_empty() {
        return None;
    }

    Some(AgyQuotaSnapshot {
        buckets,
        fetched_at_ms,
        description,
        source: "agy --print=/usage".to_string(),
    })
}

fn is_severe_quota_stderr(stderr: &str) -> bool {
    let upper = stderr.to_ascii_uppercase();
    upper.contains("RESOURCE_EXHAUSTED")
        || upper.contains("PERMISSION_DENIED")
        || upper.contains(" 429")
        || upper.contains("HTTP 429")
        || upper.contains("STATUS 429")
        || upper.contains(" 403")
        || upper.contains("HTTP 403")
        || upper.contains("STATUS 403")
}

/// Executes `agy --print=/usage --output-format stream-json` with sanitized proxy-aware
/// environment, bounded stdout, and strict timeout. Safe to call on a dedicated background thread.
pub fn fetch_agy_quota(
    program: &Path,
    cwd: Option<&Path>,
    extra_env: &[(String, String)],
    timeout: Duration,
) -> Result<AgyQuotaSnapshot, AgyQuotaFetchError> {
    let mut cmd = Command::new(program);
    cmd.args(["--print=/usage", "--output-format", "stream-json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd.filter(|p| p.is_dir()) {
        cmd.current_dir(dir);
    }
    apply_sanitized_harness_env(&mut cmd, extra_env);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| AgyQuotaFetchError {
        message: format!("启动 agy 额度查询失败：{err}"),
        severe: false,
    })?;
    #[cfg(unix)]
    let pgid = child.id() as libc::pid_t;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (line_tx, line_rx) = mpsc::channel::<Option<String>>();
    let stdout_thread = thread::Builder::new()
        .name("agy-quota-stdout".to_string())
        .spawn(move || {
            let Some(pipe) = stdout_pipe else {
                let _ = line_tx.send(None);
                return;
            };
            let mut reader = BufReader::new(pipe);
            let mut total_bytes = 0usize;
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(n) => {
                        total_bytes = total_bytes.saturating_add(n);
                        if total_bytes > MAX_QUOTA_STDOUT_BYTES {
                            break;
                        }
                        if line_tx.send(Some(line)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = line_tx.send(None);
        })
        .ok();

    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    let stderr_thread = thread::Builder::new()
        .name("agy-quota-stderr".to_string())
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stderr_pipe {
                let _ = pipe.take(64 * 1024).read_to_end(&mut buf);
            }
            let _ = stderr_tx.send(String::from_utf8_lossy(&buf).into_owned());
        })
        .ok();

    let cleanup_child = |child: &mut std::process::Child| {
        #[cfg(unix)]
        if pgid > 1 {
            // SAFETY: child was spawned with `process_group(0)` so `-pgid` targets only its group.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    };

    let deadline = Instant::now() + timeout;
    let mut accumulated = String::new();
    let mut parsed: Option<AgyQuotaSnapshot> = None;
    let mut timed_out = false;

    loop {
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        match line_rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(Some(line)) => {
                accumulated.push_str(&line);
                if line.contains("\"command_result\"") {
                    let fetched_at = now_unix_ms();
                    if let Some(snap) = parse_agy_quota_jsonl(&line, fetched_at) {
                        parsed = Some(snap);
                        break;
                    }
                }
            }
            Ok(None) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    if parsed.is_none() && !timed_out {
        parsed = parse_agy_quota_jsonl(&accumulated, now_unix_ms());
    }

    if timed_out || parsed.is_some() {
        cleanup_child(&mut child);
    } else {
        let _ = child.wait();
    }
    if let Some(h) = stdout_thread {
        let _ = h.join();
    }
    let stderr_text = stderr_rx
        .recv_timeout(Duration::from_millis(200))
        .unwrap_or_default();
    if let Some(h) = stderr_thread {
        let _ = h.join();
    }

    if let Some(snap) = parsed {
        return Ok(snap);
    }

    let severe = is_severe_quota_stderr(&stderr_text);
    if timed_out {
        return Err(AgyQuotaFetchError {
            message: format!("agy 额度查询超时（{}s）", timeout.as_secs()),
            severe,
        });
    }
    let detail = stderr_text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(str::trim)
        .unwrap_or("未返回有效 usage 数据");
    Err(AgyQuotaFetchError {
        message: format!("agy 额度查询失败：{detail}"),
        severe,
    })
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

// ---------------------------------------------------------------------------
// Minimal protobuf wire decoder & native agy request metadata reader
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum ProtoValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

#[derive(Debug, Clone)]
struct ProtoField<'a> {
    number: u32,
    value: ProtoValue<'a>,
}

fn decode_varint(buf: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for index in 0..10 {
        let byte = *buf.get(start + index)?;
        if index == 9 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << (index * 7);
        if (byte & 0x80) == 0 {
            return Some((value, start + index + 1));
        }
    }
    None
}

fn read_proto_fields(blob: &[u8]) -> Option<Vec<ProtoField<'_>>> {
    let mut fields = Vec::new();
    let mut offset = 0usize;
    while offset < blob.len() {
        if fields.len() >= 10_000 {
            return None;
        }
        let (tag, after_tag) = decode_varint(blob, offset)?;
        if tag < 8 || tag > u64::from(u32::MAX) {
            return None;
        }
        offset = after_tag;
        let number = (tag >> 3) as u32;
        let wire = (tag & 7) as u8;
        match wire {
            0 => {
                let (val, next) = decode_varint(blob, offset)?;
                fields.push(ProtoField {
                    number,
                    value: ProtoValue::Varint(val),
                });
                offset = next;
            }
            1 | 5 => {
                let len = if wire == 1 { 8 } else { 4 };
                if offset.checked_add(len)? > blob.len() {
                    return None;
                }
                fields.push(ProtoField {
                    number,
                    value: ProtoValue::Fixed,
                });
                offset += len;
            }
            2 => {
                let (len, after_len) = decode_varint(blob, offset)?;
                let len = usize::try_from(len).ok()?;
                let end = after_len.checked_add(len)?;
                if end > blob.len() {
                    return None;
                }
                fields.push(ProtoField {
                    number,
                    value: ProtoValue::Bytes(&blob[after_len..end]),
                });
                offset = end;
            }
            _ => return None,
        }
    }
    Some(fields)
}

fn proto_single_field<'a>(fields: &'a [ProtoField<'a>], number: u32) -> Option<&'a ProtoField<'a>> {
    let mut matched: Option<&ProtoField<'a>> = None;
    for f in fields {
        if f.number == number {
            if matched.is_some() {
                return None;
            }
            matched = Some(f);
        }
    }
    matched
}

fn proto_message<'a>(fields: &'a [ProtoField<'a>], number: u32) -> Option<Vec<ProtoField<'a>>> {
    match proto_single_field(fields, number)?.value {
        ProtoValue::Bytes(bytes) => read_proto_fields(bytes),
        _ => None,
    }
}

fn proto_unsigned(fields: &[ProtoField<'_>], number: u32) -> Option<u64> {
    let mut matched: Option<u64> = None;
    let mut count = 0usize;
    for f in fields {
        if f.number == number {
            count += 1;
            if count > 1 {
                return None;
            }
            match f.value {
                ProtoValue::Varint(v) => matched = Some(v),
                _ => return None,
            }
        }
    }
    Some(matched.unwrap_or(0))
}

fn proto_nanos(fields: &[ProtoField<'_>]) -> Option<u128> {
    let seconds = u128::from(proto_unsigned(fields, 1)?);
    let nanos = u128::from(proto_unsigned(fields, 2)?);
    if nanos >= 1_000_000_000 {
        return None;
    }
    seconds.checked_mul(1_000_000_000)?.checked_add(nanos)
}

fn proto_generator_step_indices(fields: &[ProtoField<'_>]) -> Option<Vec<u64>> {
    let mut result = Vec::new();
    for item in fields.iter().filter(|f| f.number == 2) {
        match item.value {
            ProtoValue::Varint(v) => {
                if v > u64::from(u32::MAX) {
                    return None;
                }
                result.push(v);
            }
            ProtoValue::Bytes(bytes) => {
                let mut offset = 0usize;
                while offset < bytes.len() {
                    let (v, next) = decode_varint(bytes, offset)?;
                    if v > u64::from(u32::MAX) {
                        return None;
                    }
                    result.push(v);
                    offset = next;
                }
            }
            ProtoValue::Fixed => return None,
        }
    }
    Some(result)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeStepFacts {
    reasoning_output_tokens: u64,
    context_window_tokens: Option<u64>,
    ttft_ms: Option<u64>,
    stream_started_at_ms: Option<u64>,
    stream_completed_at_ms: Option<u64>,
}

/// One parsed `PLANNER_RESPONSE` step from `~/.gemini/antigravity-cli/brain/<sid>/.system_generated/logs/transcript.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTranscriptStep {
    pub step_index: u64,
    pub model: Option<String>,
    pub provider: Option<String>,
    /// Total prompt input tokens (`uncached + cached_read + cached_write`).
    pub input_tokens: u64,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub output_tokens: u64,
    pub has_tool_calls: bool,
}

fn usage_matches_proto(fields: &[ProtoField<'_>], step: &NativeTranscriptStep) -> bool {
    let (Some(input), Some(output), Some(cached), Some(thought)) = (
        proto_unsigned(fields, 2),
        proto_unsigned(fields, 3),
        proto_unsigned(fields, 5),
        proto_unsigned(fields, 9),
    ) else {
        return false;
    };
    let expected_total_input = input
        .saturating_add(cached)
        .saturating_add(step.cached_write_tokens.unwrap_or(0));
    output >= thought
        && expected_total_input == step.input_tokens
        && output == step.output_tokens
        && step.cached_read_tokens.is_none_or(|c| cached == c)
}

fn close_within_1ms(left: u128, right: u128) -> bool {
    left.abs_diff(right) <= NANOS_PER_MS
}

fn decode_native_context_window(chat: &[ProtoField<'_>]) -> Option<u64> {
    let start = proto_message(chat, 9)?;
    let ctx = proto_message(&start, 10)?;
    let max_tokens = proto_unsigned(&ctx, 4)?;
    (max_tokens > 0).then_some(max_tokens)
}

fn extract_step_facts_from_blobs(
    metadata_blob: &[u8],
    generator_blob: Option<&[u8]>,
    native_session_id: &str,
    step: &NativeTranscriptStep,
    all_step_indices: &HashSet<u64>,
) -> Option<NativeStepFacts> {
    let metadata = read_proto_fields(metadata_blob)?;
    let source = proto_message(&metadata, 20)?;
    let cascade_bytes = match proto_single_field(&source, 4)?.value {
        ProtoValue::Bytes(b) => b,
        _ => return None,
    };
    if std::str::from_utf8(cascade_bytes).ok()? != native_session_id {
        return None;
    }
    if proto_unsigned(&source, 2)? != step.step_index {
        return None;
    }
    let step_usage = proto_message(&metadata, 9)?;
    if !usage_matches_proto(&step_usage, step) {
        return None;
    }
    let thought = proto_unsigned(&step_usage, 9)?;
    let mut facts = NativeStepFacts {
        reasoning_output_tokens: thought,
        context_window_tokens: None,
        ttft_ms: None,
        stream_started_at_ms: None,
        stream_completed_at_ms: None,
    };

    let Some(gen_blob) = generator_blob else {
        return Some(facts);
    };
    let gen_fields = read_proto_fields(gen_blob)?;
    let indices = proto_generator_step_indices(&gen_fields)?;
    let planner_steps: HashSet<u64> = indices
        .into_iter()
        .filter(|idx| all_step_indices.contains(idx))
        .collect();
    if planner_steps.len() != 1 || !planner_steps.contains(&step.step_index) {
        return Some(facts);
    }

    let chat = proto_message(&gen_fields, 1)?;
    let chat_usage = proto_message(&chat, 4)?;
    if !usage_matches_proto(&chat_usage, step) || proto_unsigned(&chat_usage, 9)? != thought {
        return None;
    }
    facts.context_window_tokens = decode_native_context_window(&chat);

    // Reject multi-segment/retried chat timing blocks (matching CodexHost `native-request-timing.js`).
    if proto_unsigned(&chat, 14)? != 0
        || chat.iter().filter(|f| f.number == 17).count() > 1
    {
        return Some(facts);
    }

    let (Some(created_f), Some(started_f), Some(completed_f), Some(ttft_f), Some(streamed_f)) = (
        proto_message(&metadata, 1),
        proto_message(&metadata, 6),
        proto_message(&metadata, 7),
        proto_message(&chat, 11),
        proto_message(&chat, 12),
    ) else {
        return Some(facts);
    };
    let (Some(created), Some(started), Some(completed), Some(ttft), Some(streamed)) = (
        proto_nanos(&created_f),
        proto_nanos(&started_f),
        proto_nanos(&completed_f),
        proto_nanos(&ttft_f),
        proto_nanos(&streamed_f),
    ) else {
        return Some(facts);
    };
    if started < created
        || completed <= started
        || streamed == 0
        || !close_within_1ms(started - created, ttft)
        || !close_within_1ms(completed - started, streamed)
    {
        return Some(facts);
    }

    facts.ttft_ms = Some((ttft / NANOS_PER_MS) as u64);
    facts.stream_started_at_ms = Some((started / NANOS_PER_MS) as u64);
    facts.stream_completed_at_ms = Some((completed / NANOS_PER_MS) as u64);
    Some(facts)
}

/// Parses `PLANNER_RESPONSE` usage rows from an agy native `transcript.jsonl` file.
pub fn parse_agy_transcript_usage(path: &Path) -> Option<BTreeMap<u64, NativeTranscriptStep>> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut steps = BTreeMap::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains("\"PLANNER_RESPONSE\"") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if record.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            continue;
        }
        let status = record.get("status").and_then(Value::as_str);
        if status != Some("DONE") && status != Some("ERROR") {
            continue;
        }
        let Some(step_index) = record.get("step_index").and_then(Value::as_u64) else {
            continue;
        };
        let Some(raw_input) = record.get("input_tokens").and_then(Value::as_u64) else {
            continue;
        };
        let Some(output_tokens) = record.get("output_tokens").and_then(Value::as_u64) else {
            continue;
        };
        let (norm_model, provider) = record
            .get("model")
            .and_then(Value::as_str)
            .map(normalize_usage_model)
            .unwrap_or_default();
        let model = (!norm_model.is_empty()).then_some(norm_model);
        let cached_read_tokens = record.get("cache_read_tokens").and_then(Value::as_u64);
        let cached_write_tokens = record
            .get("cache_write_tokens")
            .and_then(Value::as_u64)
            .or_else(|| {
                (cached_read_tokens.is_some()
                    && has_implicit_zero_cache_write(model.as_deref(), provider.as_deref()))
                .then_some(0)
            });
        // In agy native logs, `input_tokens` excludes `cache_read_tokens` and `cache_write_tokens`.
        let total_input = raw_input
            .saturating_add(cached_read_tokens.unwrap_or(0))
            .saturating_add(cached_write_tokens.unwrap_or(0));
        let has_tool_calls = match record.get("tool_calls") {
            None | Some(Value::Null) => false,
            Some(Value::Array(arr)) => !arr.is_empty(),
            Some(_) => true,
        };
        steps.insert(
            step_index,
            NativeTranscriptStep {
                step_index,
                model,
                provider,
                input_tokens: total_input,
                cached_read_tokens,
                cached_write_tokens,
                output_tokens,
                has_tool_calls,
            },
        );
    }
    Some(steps)
}

fn read_native_conversation_facts(
    db_path: &Path,
    native_session_id: &str,
    steps: &BTreeMap<u64, NativeTranscriptStep>,
) -> HashMap<u64, NativeStepFacts> {
    let mut result = HashMap::new();
    if steps.is_empty() || !db_path.is_file() {
        return result;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(db_path, flags) else {
        return result;
    };
    let _ = conn.busy_timeout(Duration::from_millis(120));
    let Ok(mut step_stmt) = conn.prepare(
        "SELECT CASE WHEN length(metadata) <= ?1 THEN metadata END FROM steps WHERE idx = ?2",
    ) else {
        return result;
    };
    let Ok(mut gen_stmt) = conn.prepare(
        "SELECT CASE WHEN length(data) <= ?1 THEN data END FROM gen_metadata WHERE idx = ?2",
    ) else {
        return result;
    };
    let all_indices: HashSet<u64> = steps.keys().copied().collect();

    for (&step_idx, step) in steps {
        let Ok(idx_i64) = i64::try_from(step_idx) else {
            continue;
        };
        let meta_blob: Option<Vec<u8>> = step_stmt
            .query_row(params![MAX_METADATA_BYTES, idx_i64], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        let Some(meta_blob) = meta_blob else {
            continue;
        };
        // Peek generator index from metadata.field(20).field(3)
        let gen_idx_opt: Option<i64> = read_proto_fields(&meta_blob)
            .and_then(|fields| {
                let source = proto_message(&fields, 20)?;
                proto_unsigned(&source, 3)
            })
            .and_then(|gen_idx| i64::try_from(gen_idx).ok());
        let gen_blob: Option<Vec<u8>> = gen_idx_opt.and_then(|gen_idx| {
            gen_stmt
                .query_row(params![MAX_METADATA_BYTES, gen_idx], |r| r.get(0))
                .optional()
                .ok()
                .flatten()
        });

        if let Some(facts) = extract_step_facts_from_blobs(
            &meta_blob,
            gen_blob.as_deref(),
            native_session_id,
            step,
            &all_indices,
        ) {
            result.insert(step_idx, facts);
        }
    }
    result
}

/// Live turn timing & ACP context inputs merged with native agy trajectory data.
#[derive(Debug, Clone, Default)]
pub struct AgyTurnObservation {
    pub active_model_id: Option<String>,
    pub acp_context_used: Option<u64>,
    pub acp_context_window: Option<u64>,
    pub prompt_usage: Option<AgyPromptUsage>,
    pub host_ttft_ms: Option<u64>,
    pub host_stream_duration_ms: Option<u64>,
    pub turn_duration_ms: Option<u64>,
    pub previous_usage: Option<SessionUsageSnapshot>,
}

fn resolve_agy_home(override_home: Option<&Path>) -> Option<PathBuf> {
    if let Some(h) = override_home {
        return Some(h.to_path_buf());
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Collects and computes a complete, truthful [`SessionUsageSnapshot`] for an agy session by
/// combining native `transcript.jsonl`, native `conversations/<sid>.db` protobuf metadata,
/// live ACP `UsageContext`/`PromptUsage`, host turn timing, and [`ModelPriceCatalog`].
pub fn collect_agy_session_usage(
    native_session_id: Option<&str>,
    agy_native_home: Option<&Path>,
    observation: &AgyTurnObservation,
    pricing: &ModelPriceCatalog,
) -> SessionUsageSnapshot {
    let mut snap = observation.previous_usage.clone().unwrap_or_default();

    let mut native_steps: BTreeMap<u64, NativeTranscriptStep> = BTreeMap::new();
    let mut native_facts: HashMap<u64, NativeStepFacts> = HashMap::new();

    if let Some(sid) = native_session_id
        .map(str::trim)
        .filter(|s| is_valid_native_session_id(s))
        && let Some(home) = resolve_agy_home(agy_native_home)
    {
        let agy_root = home.join(".gemini").join("antigravity-cli");
        let transcript_path = agy_root
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if let Some(steps) = parse_agy_transcript_usage(&transcript_path) {
            native_steps = steps;
        }
        if !native_steps.is_empty() {
            let db_path = agy_root.join("conversations").join(format!("{sid}.db"));
            native_facts = read_native_conversation_facts(&db_path, sid, &native_steps);
        }
    }

    // 1. Native per-step aggregation (exact session totals, cache hit rates, native timing, cost)
    if !native_steps.is_empty() {
        let mut total_input = 0u64;
        let mut total_output = 0u64;
        let mut total_cached_read = 0u64;
        let mut total_cached_write = 0u64;
        let mut all_have_cached_read = true;
        let mut all_have_cached_write = true;
        let mut total_reasoning = 0u64;
        let mut any_reasoning = false;
        let mut timed_tokens = 0u64;
        let mut timed_ms = 0u64;
        let mut latest_request_ttft_ms: Option<u64> = None;
        let mut latest_request_speed_x10: Option<u32> = None;
        let mut native_context_window: Option<u64> = None;
        let mut last_model: Option<String> = None;
        let mut priced_requests = Vec::with_capacity(native_steps.len());

        let active_norm_model = observation
            .active_model_id
            .as_deref()
            .map(normalize_usage_model)
            .map(|(m, _)| m)
            .filter(|m| !m.is_empty());

        for (&step_idx, step) in &native_steps {
            total_input = total_input.saturating_add(step.input_tokens);
            total_output = total_output.saturating_add(step.output_tokens);
            match step.cached_read_tokens {
                Some(cr) => total_cached_read = total_cached_read.saturating_add(cr),
                None => all_have_cached_read = false,
            }
            match step.cached_write_tokens {
                Some(cw) => total_cached_write = total_cached_write.saturating_add(cw),
                None => all_have_cached_write = false,
            }
            if let Some(ref m) = step.model {
                last_model = Some(m.clone());
            }

            if let Some(facts) = native_facts.get(&step_idx) {
                any_reasoning = true;
                total_reasoning = total_reasoning.saturating_add(facts.reasoning_output_tokens);
                if let Some(win) = facts.context_window_tokens
                    && (active_norm_model.is_none() || step.model == active_norm_model)
                {
                    native_context_window = Some(win);
                }
                if let Some(ttft) = facts.ttft_ms {
                    latest_request_ttft_ms = Some(ttft);
                }
                if let (Some(start), Some(end)) =
                    (facts.stream_started_at_ms, facts.stream_completed_at_ms)
                    && end > start
                    && !step.has_tool_calls
                    && step.output_tokens > facts.reasoning_output_tokens
                {
                    let non_thought_out = step
                        .output_tokens
                        .saturating_sub(facts.reasoning_output_tokens);
                    let dur_ms = end - start;
                    timed_tokens = timed_tokens.saturating_add(non_thought_out);
                    timed_ms = timed_ms.saturating_add(dur_ms);
                    latest_request_speed_x10 =
                        SessionUsageSnapshot::speed_x10(non_thought_out, dur_ms);
                }
            }

            priced_requests.push(PricedUsageRequest {
                model: step
                    .model
                    .clone()
                    .or_else(|| observation.active_model_id.clone()),
                provider: step.provider.clone(),
                input_tokens: step.input_tokens,
                cached_read_tokens: step.cached_read_tokens,
                cached_write_tokens: step.cached_write_tokens,
                output_tokens: step.output_tokens,
            });
        }

        let cached_read_opt = all_have_cached_read.then_some(total_cached_read);
        let cached_write_opt = all_have_cached_write.then_some(total_cached_write);
        let uncached_input = total_input.saturating_sub(
            cached_read_opt
                .unwrap_or(0)
                .saturating_add(cached_write_opt.unwrap_or(0)),
        );

        snap.input_tokens = Some(total_input);
        snap.uncached_input_tokens = Some(uncached_input);
        snap.cached_read_tokens = cached_read_opt;
        snap.cached_write_tokens = cached_write_opt;
        snap.output_tokens = Some(total_output);
        if any_reasoning {
            snap.reasoning_output_tokens = Some(total_reasoning);
        }
        snap.total_tokens = Some(total_input.saturating_add(total_output));
        snap.request_count = native_steps.len().min(u32::MAX as usize) as u32;
        if let Some(m) = last_model {
            snap.last_model_id = Some(m);
        }

        if let Some((_, latest)) = native_steps.iter().next_back()
            && let Some(cr) = latest.cached_read_tokens
            && latest.input_tokens > 0
        {
            snap.latest_cache_hit_permille =
                SessionUsageSnapshot::ratio_permille(cr, latest.input_tokens);
        }
        if let Some(cr) = cached_read_opt
            && total_input > 0
        {
            snap.session_cache_hit_permille =
                SessionUsageSnapshot::ratio_permille(cr, total_input);
        }
        if let Some(ttft) = latest_request_ttft_ms {
            snap.latest_request_ttft_ms = Some(ttft);
        }
        if let Some(speed) = latest_request_speed_x10 {
            snap.output_tokens_per_sec_x10 = Some(speed);
        }
        if timed_tokens > 0 && timed_ms > 0 {
            snap.session_output_tokens_per_sec_x10 =
                SessionUsageSnapshot::speed_x10(timed_tokens, timed_ms);
        }
        if let Some(win) = native_context_window {
            snap.context_window_tokens = Some(win);
        }

        let cost = pricing.estimate_requests(&priced_requests);
        apply_cost_estimate(&mut snap, cost);
        snap.data_source = Some(if native_facts.is_empty() {
            "agy ACP + 原生轨迹".to_string()
        } else {
            "agy ACP + 原生轨迹/DB".to_string()
        });
    } else if let Some(ref pu) = observation.prompt_usage {
        // Fallback when native transcript.jsonl is absent (e.g. test fixtures / fresh turn):
        // accumulate from ACP PromptResponse.usage faithfully.
        let (norm_model, provider) = observation
            .active_model_id
            .as_deref()
            .map(normalize_usage_model)
            .unwrap_or_default();
        let model = (!norm_model.is_empty()).then_some(norm_model);
        let cached_read = pu.cached_read_tokens;
        let cached_write = pu.cached_write_tokens.or_else(|| {
            (cached_read.is_some()
                && has_implicit_zero_cache_write(model.as_deref(), provider.as_deref()))
            .then_some(0)
        });
        let req_input = pu.input_tokens.map(|raw_in| {
            raw_in
                .saturating_add(cached_read.unwrap_or(0))
                .saturating_add(cached_write.unwrap_or(0))
        });
        let req_output = pu.output_tokens;

        if let Some(inp) = req_input {
            let prev_in = snap.input_tokens.unwrap_or(0);
            let next_in = prev_in.saturating_add(inp);
            snap.input_tokens = Some(next_in);
            let next_cr = cached_read.map(|c| snap.cached_read_tokens.unwrap_or(0).saturating_add(c));
            let next_cw = cached_write.map(|c| snap.cached_write_tokens.unwrap_or(0).saturating_add(c));
            if let Some(cr) = next_cr {
                snap.cached_read_tokens = Some(cr);
            }
            if let Some(cw) = next_cw {
                snap.cached_write_tokens = Some(cw);
            }
            snap.uncached_input_tokens = Some(next_in.saturating_sub(
                snap.cached_read_tokens
                    .unwrap_or(0)
                    .saturating_add(snap.cached_write_tokens.unwrap_or(0)),
            ));
            if let Some(cr) = cached_read
                && inp > 0
            {
                snap.latest_cache_hit_permille = SessionUsageSnapshot::ratio_permille(cr, inp);
            }
            if let Some(cr) = snap.cached_read_tokens
                && next_in > 0
            {
                snap.session_cache_hit_permille = SessionUsageSnapshot::ratio_permille(cr, next_in);
            }
        }
        if let Some(out) = req_output {
            snap.output_tokens = Some(snap.output_tokens.unwrap_or(0).saturating_add(out));
            if let Some(dur) = observation.host_stream_duration_ms
                && let Some(speed) = SessionUsageSnapshot::speed_x10(out, dur)
            {
                snap.output_tokens_per_sec_x10 = Some(speed);
            }
        }
        if let Some(th) = pu.thought_tokens {
            snap.reasoning_output_tokens =
                Some(snap.reasoning_output_tokens.unwrap_or(0).saturating_add(th));
        }
        if let (Some(i), Some(o)) = (snap.input_tokens, snap.output_tokens) {
            snap.total_tokens = Some(i.saturating_add(o));
        } else if let Some(tot) = pu.total_tokens {
            snap.total_tokens = Some(snap.total_tokens.unwrap_or(0).saturating_add(tot));
        }
        snap.request_count = snap.request_count.saturating_add(1);
        if let Some(ref m) = model {
            snap.last_model_id = Some(m.clone());
        }

        if let (Some(inp), Some(out)) = (req_input, req_output) {
            let turn_cost = pricing.estimate_requests(&[PricedUsageRequest {
                model,
                provider,
                input_tokens: inp,
                cached_read_tokens: cached_read,
                cached_write_tokens: cached_write,
                output_tokens: out,
            }]);
            if let Some(add_total) = turn_cost.total_cost_micros {
                snap.estimated_cost_micros = Some(
                    snap.estimated_cost_micros
                        .unwrap_or(0)
                        .saturating_add(add_total),
                );
                snap.input_cost_micros = Some(
                    snap.input_cost_micros
                        .unwrap_or(0)
                        .saturating_add(turn_cost.input_cost_micros.unwrap_or(0)),
                );
                snap.cache_read_cost_micros = Some(
                    snap.cache_read_cost_micros
                        .unwrap_or(0)
                        .saturating_add(turn_cost.cache_read_cost_micros.unwrap_or(0)),
                );
                snap.cache_write_cost_micros = Some(
                    snap.cache_write_cost_micros
                        .unwrap_or(0)
                        .saturating_add(turn_cost.cache_write_cost_micros.unwrap_or(0)),
                );
                snap.output_cost_micros = Some(
                    snap.output_cost_micros
                        .unwrap_or(0)
                        .saturating_add(turn_cost.output_cost_micros.unwrap_or(0)),
                );
                snap.cost_source = Some(CostSource::PublicPrice);
                snap.pricing_table_source = Some(turn_cost.table_source);
            }
            for unpriced in turn_cost.unpriced_models {
                if !snap.unpriced_models.contains(&unpriced) {
                    snap.unpriced_models.push(unpriced);
                }
            }
        }
        snap.data_source = Some("agy ACP".to_string());
    }

    // 2. Apply live ACP context window + host-observed timing
    if let Some(used) = observation.acp_context_used {
        snap.context_used_tokens = Some(used);
    }
    if let Some(win) = observation.acp_context_window.filter(|&w| w > 0)
        && snap.context_window_tokens.is_none()
    {
        snap.context_window_tokens = Some(win);
    }
    snap.recompute_context_permille();

    if let Some(ttft) = observation.host_ttft_ms {
        snap.ttft_ms = Some(ttft);
    }
    if let Some(dur) = observation.turn_duration_ms {
        snap.turn_duration_ms = Some(dur);
    }
    // Fallback host output speed if native DB didn't produce one for this turn
    if snap.output_tokens_per_sec_x10.is_none()
        && let Some(dur) = observation.host_stream_duration_ms
        && let Some(out) = observation
            .prompt_usage
            .as_ref()
            .and_then(|u| u.output_tokens)
            .or_else(|| native_steps.values().next_back().map(|s| s.output_tokens))
        && let Some(speed) = SessionUsageSnapshot::speed_x10(out, dur)
    {
        snap.output_tokens_per_sec_x10 = Some(speed);
    }
    if snap.last_model_id.is_none()
        && let Some(ref m) = observation.active_model_id
    {
        snap.last_model_id = Some(m.clone());
    }

    snap
}

pub(crate) fn apply_cost_estimate(
    snap: &mut SessionUsageSnapshot,
    cost: crate::harness::pricing::CostEstimate,
) {
    snap.estimated_cost_micros = cost.total_cost_micros;
    snap.input_cost_micros = cost.input_cost_micros;
    snap.cache_read_cost_micros = cost.cache_read_cost_micros;
    snap.cache_write_cost_micros = cost.cache_write_cost_micros;
    snap.output_cost_micros = cost.output_cost_micros;
    snap.cost_source = cost.total_cost_micros.map(|_| CostSource::PublicPrice);
    snap.pricing_table_source = Some(cost.table_source);
    snap.unpriced_models = cost.unpriced_models;
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_USAGE_JSONL: &str = r#"{"event":"command_result","command":{"name":"usage","data":{"description":"Within each group, models share a weekly limit and a 5-hour limit.","groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.9490014910697937,"reset_time":"2026-12-26T02:44:20Z"},{"id":"gemini-5h","window":"5h","remaining_fraction":0.995699942111969,"reset_time":"2026-12-20T04:41:26Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","window":"weekly","remaining_fraction":0.8805873394012451,"reset_time":"2026-12-26T13:19:26Z"},{"id":"3p-5h","window":"5h","remaining_fraction":1}]}]}}}"#;

    #[test]
    fn parses_live_agy_usage_command_result_jsonl() {
        let snap = parse_agy_quota_jsonl(SAMPLE_USAGE_JSONL, 1_797_661_156_400)
            .expect("should parse usage snapshot");
        assert_eq!(snap.buckets.len(), 4);
        assert_eq!(snap.buckets[0].id, "gemini-weekly");
        assert_eq!(snap.buckets[0].period, QuotaPeriodKind::Weekly);
        assert_eq!(snap.buckets[0].used_percent, 5);
        assert_eq!(snap.buckets[0].remaining_percent, 95);
        assert_eq!(snap.buckets[1].id, "gemini-5h");
        assert_eq!(snap.buckets[1].period, QuotaPeriodKind::FiveHour);
        assert_eq!(snap.buckets[1].used_percent, 0);
        assert_eq!(snap.buckets[1].remaining_percent, 100);
        assert_eq!(snap.buckets[2].id, "3p-weekly");
        assert_eq!(snap.buckets[2].used_percent, 12);
        assert_eq!(snap.buckets[2].remaining_percent, 88);
        assert_eq!(snap.buckets[3].id, "3p-5h");
        assert_eq!(snap.buckets[3].remaining_percent, 100);
    }

    fn encode_varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while v >= 0x80 {
            out.push(((v & 0x7f) as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
        out
    }

    fn encode_field_varint(num: u32, v: u64) -> Vec<u8> {
        let mut out = encode_varint((u64::from(num) << 3) | 0);
        out.extend(encode_varint(v));
        out
    }

    fn encode_field_bytes(num: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = encode_varint((u64::from(num) << 3) | 2);
        out.extend(encode_varint(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }

    fn encode_timestamp_ms(ms: u64) -> Vec<u8> {
        let mut out = encode_field_varint(1, ms / 1000);
        out.extend(encode_field_varint(2, (ms % 1000) * 1_000_000));
        out
    }

    #[test]
    fn collects_native_transcript_and_protobuf_db_timing_context_cache_and_cost() {
        let tmp = std::env::temp_dir().join(format!(
            "wb-agy-usage-test-{}",
            now_unix_ms()
        ));
        let sid = "conv-test-007";
        let logs_dir = tmp
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs");
        let conv_dir = tmp.join(".gemini").join("antigravity-cli").join("conversations");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&conv_dir).unwrap();

        // Step 1: 20_000 uncached input + 80_000 cache_read = 100_000 total input (80% cache hit)
        // Output: 1_500 tokens (including 500 thought tokens -> 1_000 visible output tokens)
        let transcript_line = r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-neon-high","input_tokens":20000,"cache_read_tokens":80000,"output_tokens":1500}"#;
        std::fs::write(logs_dir.join("transcript.jsonl"), format!("{transcript_line}\n")).unwrap();

        // Build matching read-only SQLite conversations/<sid>.db with protobuf metadata
        let db_path = conv_dir.join(format!("{sid}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();

        let created_ms = 1_700_000_000_000u64;
        let ttft_ms = 1_200u64;
        let stream_ms = 10_000u64; // 1000 non-thought output tokens / 10s = 100.0 tok/s
        let started_ms = created_ms + ttft_ms;
        let completed_ms = started_ms + stream_ms;

        let mut usage_proto = Vec::new();
        usage_proto.extend(encode_field_varint(2, 20_000)); // input (uncached)
        usage_proto.extend(encode_field_varint(3, 1_500)); // output
        usage_proto.extend(encode_field_varint(5, 80_000)); // cached
        usage_proto.extend(encode_field_varint(9, 500)); // thought

        let mut source_proto = Vec::new();
        source_proto.extend(encode_field_varint(2, 1)); // step idx
        source_proto.extend(encode_field_varint(3, 7)); // generator idx
        source_proto.extend(encode_field_bytes(4, sid.as_bytes()));

        let mut metadata_proto = Vec::new();
        metadata_proto.extend(encode_field_bytes(1, &encode_timestamp_ms(created_ms)));
        metadata_proto.extend(encode_field_bytes(6, &encode_timestamp_ms(started_ms)));
        metadata_proto.extend(encode_field_bytes(7, &encode_timestamp_ms(completed_ms)));
        metadata_proto.extend(encode_field_bytes(9, &usage_proto));
        metadata_proto.extend(encode_field_bytes(20, &source_proto));

        let ctx_proto = encode_field_varint(4, 1_048_576); // 1M native context window
        let start_proto = encode_field_bytes(10, &ctx_proto);
        let mut chat_proto = Vec::new();
        chat_proto.extend(encode_field_bytes(4, &usage_proto));
        chat_proto.extend(encode_field_bytes(9, &start_proto));
        chat_proto.extend(encode_field_bytes(11, &encode_timestamp_ms(ttft_ms)));
        chat_proto.extend(encode_field_bytes(12, &encode_timestamp_ms(stream_ms)));

        let mut gen_proto = Vec::new();
        gen_proto.extend(encode_field_bytes(1, &chat_proto));
        gen_proto.extend(encode_field_varint(2, 1)); // step index 1

        conn.execute(
            "INSERT INTO steps (idx, metadata) VALUES (1, ?1)",
            params![metadata_proto],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (7, ?1)",
            params![gen_proto],
        )
        .unwrap();
        drop(conn);

        let pricing = ModelPriceCatalog::builtin();
        let obs = AgyTurnObservation {
            active_model_id: Some("gemini-4-neon-high".into()),
            acp_context_used: Some(100_000),
            acp_context_window: Some(200_000),
            prompt_usage: None,
            host_ttft_ms: Some(1_350),
            host_stream_duration_ms: Some(10_500),
            turn_duration_ms: Some(11_850),
            previous_usage: None,
        };
        let snap = collect_agy_session_usage(Some(sid), Some(&tmp), &obs, &pricing);

        // Native context window (1_048_576) overrides ACP generic 200_000!
        assert_eq!(snap.context_used_tokens, Some(100_000));
        assert_eq!(snap.context_window_tokens, Some(1_048_576));
        assert_eq!(snap.context_usage_permille, Some(95)); // 9.5%
        assert_eq!(snap.input_tokens, Some(100_000));
        assert_eq!(snap.uncached_input_tokens, Some(20_000));
        assert_eq!(snap.cached_read_tokens, Some(80_000));
        assert_eq!(snap.cached_write_tokens, Some(0));
        assert_eq!(snap.output_tokens, Some(1_500));
        assert_eq!(snap.reasoning_output_tokens, Some(500));
        assert_eq!(snap.latest_cache_hit_permille, Some(800)); // 80.0%
        assert_eq!(snap.session_cache_hit_permille, Some(800));
        assert_eq!(snap.ttft_ms, Some(1_350));
        assert_eq!(snap.latest_request_ttft_ms, Some(1_200));
        assert_eq!(snap.output_tokens_per_sec_x10, Some(1_000)); // 100.0 tok/s
        assert_eq!(snap.session_output_tokens_per_sec_x10, Some(1_000));
        assert_eq!(snap.turn_duration_ms, Some(11_850));
        // Cost: 20k * $3/M ($0.060) + 80k * $0.15/M ($0.012) + 1.5k * $15/M ($0.0225) = $0.0945 (94_500 micros)
        assert_eq!(snap.estimated_cost_micros, Some(94_500));
        assert_eq!(snap.input_cost_micros, Some(60_000));
        assert_eq!(snap.cache_read_cost_micros, Some(12_000));
        assert_eq!(snap.output_cost_micros, Some(22_500));
        assert_eq!(snap.cost_source, Some(CostSource::PublicPrice));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
