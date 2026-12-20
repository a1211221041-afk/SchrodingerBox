//! agy account quota query (`agy --print=/usage --output-format stream-json`) and native
//! session usage / timing / context-window collector.
//!
//! Security & stability invariants (R-007 hardened):
//! - **Zero stderr leakage (P0-1)**: `stderr` is used strictly for internal error classification;
//!   external error messages come exclusively from a static safe allowlist.
//! - **Unified deadline + managed process tree (P1-1)**: spawns via [`ManagedProcessTree`]
//!   (Windows Job Object / Unix process group), honors a single deadline across every exit path
//!   plus runtime shutdown cancellation, and never calls unbounded `wait()` or `join()`.
//! - **Pre-read byte/line/payload caps (P1-2)**: caps stdout/stderr via `.take(...)` and bounded
//!   line reading before allocation, and bounds parsed groups/buckets/string lengths.
//! - **Zero-write external SQLite snapshot + bounded native files (P1-3)**: copies external
//!   `conversations/<sid>.db` (and `-wal` if present) into a private temporary directory before
//!   opening so `~/.gemini/antigravity-cli/` never receives `-shm` or write traffic, and caps
//!   `transcript.jsonl` bytes/lines/steps.
//! - **Checked integer conversions (P1-4)** and **turn-scoped freshness (P1-5)**.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{DirBuilder, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom as _, SystemRandom};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;

use crate::harness::agy::AgyPromptUsage;
use crate::harness::agy_background::is_valid_native_session_id;
use crate::harness::apply_sanitized_harness_env;
use crate::harness::pricing::{
    ModelPriceCatalog, PricedUsageRequest, has_implicit_zero_cache_write, normalize_usage_model,
};
use crate::model::{AgyQuotaSnapshot, CostSource, QuotaBucket, QuotaPeriodKind, SessionUsageSnapshot};
use crate::process::ManagedProcessTree;

/// Default timeout for `agy --print=/usage --output-format stream-json`.
pub const DEFAULT_AGY_QUOTA_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum stdout bytes accepted from `agy --print=/usage` (4 MiB, matching CodexHost).
const MAX_QUOTA_STDOUT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum single JSONL line bytes accepted from `agy --print=/usage` (256 KiB).
const MAX_QUOTA_LINE_BYTES: usize = 256 * 1024;
/// Maximum stderr bytes inspected internally for error classification (64 KiB).
const MAX_QUOTA_STDERR_BYTES: usize = 64 * 1024;
/// Memory-amplification caps on parsed quota payloads (P1-2).
const MAX_QUOTA_GROUPS: usize = 32;
const MAX_QUOTA_BUCKETS: usize = 64;
const MAX_QUOTA_STRING_BYTES: usize = 256;

/// Native trajectory & DB read bounds (P1-3 / R-007 final).
const MAX_TRANSCRIPT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TRANSCRIPT_LINE_BYTES: usize = 512 * 1024;
const MAX_TRANSCRIPT_STEPS: usize = 2_048;
const MAX_NATIVE_DB_BYTES: u64 = 128 * 1024 * 1024;
const MAX_NATIVE_WAL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum protobuf metadata blob size accepted from `conversations/<sid>.db` (8 MiB).
const MAX_METADATA_BYTES: i64 = 8 * 1024 * 1024;
const NANOS_PER_MS: u128 = 1_000_000;

/// Terminates the managed process tree and polls non-blocking `try_wait()` + `alive_pids()`
/// strictly within `timeout`, never falling back to an unbounded `child.wait()` (R-007 round-2).
fn terminate_tree_bounded(tree: &mut ManagedProcessTree, timeout: Duration) -> bool {
    let _ = tree.job().terminate(1);
    let deadline = Instant::now() + timeout;
    loop {
        let _ = tree.try_wait();
        let empty = tree
            .alive_pids()
            .map(|pids| pids.is_empty())
            .unwrap_or(false);
        if empty {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Safe internal classification for quota query failures (never embeds raw stderr).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyQuotaErrorKind {
    BinaryNotFound,
    SpawnFailed,
    RateLimited,
    AuthRequired,
    Timeout,
    Cancelled,
    OutputLimitExceeded,
    InvalidResponse,
    ProcessFailed,
}

/// Outcome of one `agy --print=/usage` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyQuotaFetchError {
    pub kind: AgyQuotaErrorKind,
    /// Strictly allowlisted safe user-facing message (never contains raw stderr/tokens).
    pub message: String,
    /// `true` when stderr indicates HTTP 429/403 / `RESOURCE_EXHAUSTED` / `PERMISSION_DENIED`.
    pub severe: bool,
}

impl AgyQuotaFetchError {
    pub fn from_kind(kind: AgyQuotaErrorKind, timeout_secs: Option<u64>) -> Self {
        let (message, severe) = match kind {
            AgyQuotaErrorKind::BinaryNotFound => ("未在本机找到 agy 可执行文件".to_string(), false),
            AgyQuotaErrorKind::SpawnFailed => ("无法启动 agy 额度查询进程".to_string(), false),
            AgyQuotaErrorKind::RateLimited => {
                ("agy 额度查询触发限流，请稍后重试".to_string(), true)
            }
            AgyQuotaErrorKind::AuthRequired => (
                "agy 登录状态失效或无权限，请重新登录后重试".to_string(),
                true,
            ),
            AgyQuotaErrorKind::Timeout => (
                format!("agy 额度查询超时（{}s）", timeout_secs.unwrap_or(20)),
                false,
            ),
            AgyQuotaErrorKind::Cancelled => ("agy 额度查询已取消".to_string(), false),
            AgyQuotaErrorKind::OutputLimitExceeded => {
                ("agy 额度查询输出超过安全上限".to_string(), false)
            }
            AgyQuotaErrorKind::InvalidResponse => {
                ("agy 额度查询未返回有效数据".to_string(), false)
            }
            AgyQuotaErrorKind::ProcessFailed => (
                "agy 额度查询进程异常退出，请检查网络或代理设置".to_string(),
                false,
            ),
        };
        Self {
            kind,
            message,
            severe,
        }
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

fn bounded_opt_str(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    let raw = obj.get(key)?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(truncate_utf8_bytes(raw, MAX_QUOTA_STRING_BYTES))
}

/// Parses `agy --print=/usage --output-format stream-json` JSONL stdout into an [`AgyQuotaSnapshot`].
///
/// Prefers `event == "command_result"` with `command.name == "usage"`, and falls back to
/// `event == "result"` with `result.command.name == "usage"`. Enforces strict caps on group count,
/// bucket count, and string lengths (P1-2).
pub fn parse_agy_quota_jsonl(stdout: &str, fetched_at_ms: i64) -> Option<AgyQuotaSnapshot> {
    let mut fallback: Option<AgyQuotaSnapshot> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_QUOTA_LINE_BYTES || !trimmed.starts_with('{') {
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
    let description = bounded_opt_str(data, "description");

    let mut buckets = Vec::new();
    let mut group_order: u16 = 0;
    for group in groups.iter().take(MAX_QUOTA_GROUPS) {
        if buckets.len() >= MAX_QUOTA_BUCKETS {
            break;
        }
        let Some(group_obj) = group.as_object() else {
            continue;
        };
        let Some(group_buckets) = group_obj.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        let group_name = bounded_opt_str(group_obj, "name");
        let current_order = group_order;
        group_order = group_order.saturating_add(1);

        for bucket in group_buckets {
            if buckets.len() >= MAX_QUOTA_BUCKETS {
                break;
            }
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
            let window = bounded_opt_str(bucket_obj, "window").unwrap_or_default();
            let id = bounded_opt_str(bucket_obj, "id").unwrap_or_else(|| {
                if window.is_empty() {
                    format!("group-{current_order}-{}", buckets.len())
                } else {
                    format!("group-{current_order}-{window}")
                }
            });
            let reset_time = bounded_opt_str(bucket_obj, "reset_time");
            let bucket_desc = bounded_opt_str(bucket_obj, "description");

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

fn classify_stderr_error(stderr: &str) -> Option<AgyQuotaErrorKind> {
    let upper = stderr.to_ascii_uppercase();
    if upper.contains("RESOURCE_EXHAUSTED")
        || upper.contains("RATE_LIMIT")
        || upper.contains(" 429")
        || upper.contains("HTTP 429")
        || upper.contains("STATUS 429")
    {
        return Some(AgyQuotaErrorKind::RateLimited);
    }
    if upper.contains("PERMISSION_DENIED")
        || upper.contains("UNAUTHENTICATED")
        || upper.contains(" 401")
        || upper.contains("HTTP 401")
        || upper.contains(" 403")
        || upper.contains("HTTP 403")
        || upper.contains("NOT LOGGED IN")
        || upper.contains("SIGN IN")
    {
        return Some(AgyQuotaErrorKind::AuthRequired);
    }
    None
}

enum BoundedLineOutcome {
    Line(String),
    Eof,
    LineTooLong,
    IoError,
}

/// Reads at most `max_line_bytes` into a line buffer before allocation can grow unbounded (P1-2).
fn read_bounded_line<R: BufRead>(reader: &mut R, max_line_bytes: usize) -> BoundedLineOutcome {
    let mut buf = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(b) => b,
            Err(_) => return BoundedLineOutcome::IoError,
        };
        if available.is_empty() {
            if buf.is_empty() {
                return BoundedLineOutcome::Eof;
            }
            return BoundedLineOutcome::Line(String::from_utf8_lossy(&buf).into_owned());
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take_len = pos + 1;
            if buf.len().saturating_add(take_len) > max_line_bytes {
                reader.consume(take_len);
                return BoundedLineOutcome::LineTooLong;
            }
            buf.extend_from_slice(&available[..take_len]);
            reader.consume(take_len);
            return BoundedLineOutcome::Line(String::from_utf8_lossy(&buf).into_owned());
        }
        let avail_len = available.len();
        if buf.len().saturating_add(avail_len) > max_line_bytes {
            reader.consume(avail_len);
            return BoundedLineOutcome::LineTooLong;
        }
        buf.extend_from_slice(available);
        reader.consume(avail_len);
    }
}

enum QuotaStdoutMsg {
    Line(String),
    LimitExceeded,
    Eof,
}

/// Executes `agy --print=/usage --output-format stream-json` with sanitized proxy-aware
/// environment, [`ManagedProcessTree`] lifecycle management, pre-read byte/line limits,
/// unified timeout across all exit paths, and zero stderr leakage.
pub fn fetch_agy_quota(
    program: &Path,
    cwd: Option<&Path>,
    extra_env: &[(String, String)],
    timeout: Duration,
) -> Result<AgyQuotaSnapshot, AgyQuotaFetchError> {
    let never_cancel = Arc::new(AtomicBool::new(false));
    fetch_agy_quota_cancellable(program, cwd, extra_env, timeout, &never_cancel)
}

/// Cancellable variant of [`fetch_agy_quota`] wired to `CoreRuntime`'s shutdown flag (P1-1).
pub fn fetch_agy_quota_cancellable(
    program: &Path,
    cwd: Option<&Path>,
    extra_env: &[(String, String)],
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<AgyQuotaSnapshot, AgyQuotaFetchError> {
    if cancel.load(Ordering::Acquire) {
        return Err(AgyQuotaFetchError::from_kind(
            AgyQuotaErrorKind::Cancelled,
            None,
        ));
    }
    let mut cmd = Command::new(program);
    cmd.args(["--print=/usage", "--output-format", "stream-json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd.filter(|p| p.is_dir()) {
        cmd.current_dir(dir);
    }
    apply_sanitized_harness_env(&mut cmd, extra_env);

    let mut tree = ManagedProcessTree::spawn(&mut cmd)
        .map_err(|_| AgyQuotaFetchError::from_kind(AgyQuotaErrorKind::SpawnFailed, None))?;
    let (_, stdout_pipe, stderr_pipe) = tree.take_stdio();

    let (line_tx, line_rx) = mpsc::channel::<QuotaStdoutMsg>();
    let _ = thread::Builder::new()
        .name("agy-quota-stdout".to_string())
        .spawn(move || {
            let Some(pipe) = stdout_pipe else {
                let _ = line_tx.send(QuotaStdoutMsg::Eof);
                return;
            };
            // Pre-read hard cap via `.take(MAX_QUOTA_STDOUT_BYTES + 1)` (P1-2).
            let mut reader = BufReader::new(pipe.take((MAX_QUOTA_STDOUT_BYTES + 1) as u64));
            let mut total_bytes = 0usize;
            loop {
                match read_bounded_line(&mut reader, MAX_QUOTA_LINE_BYTES) {
                    BoundedLineOutcome::Line(line) => {
                        total_bytes = total_bytes.saturating_add(line.len());
                        if total_bytes > MAX_QUOTA_STDOUT_BYTES {
                            let _ = line_tx.send(QuotaStdoutMsg::LimitExceeded);
                            return;
                        }
                        if line_tx.send(QuotaStdoutMsg::Line(line)).is_err() {
                            return;
                        }
                    }
                    BoundedLineOutcome::LineTooLong => {
                        let _ = line_tx.send(QuotaStdoutMsg::LimitExceeded);
                        return;
                    }
                    BoundedLineOutcome::Eof | BoundedLineOutcome::IoError => break,
                }
            }
            let _ = line_tx.send(QuotaStdoutMsg::Eof);
        });

    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    let _ = thread::Builder::new()
        .name("agy-quota-stderr".to_string())
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stderr_pipe {
                let _ = pipe.take(MAX_QUOTA_STDERR_BYTES as u64).read_to_end(&mut buf);
            }
            let _ = stderr_tx.send(String::from_utf8_lossy(&buf).into_owned());
        });

    let deadline = Instant::now() + timeout;
    let mut fallback_snapshot: Option<AgyQuotaSnapshot> = None;
    let mut parsed: Option<AgyQuotaSnapshot> = None;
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
        let remaining = deadline.saturating_duration_since(now);
        match line_rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(QuotaStdoutMsg::Line(line)) => {
                if line.contains("\"command_result\"") {
                    if let Some(snap) = parse_agy_quota_jsonl(&line, now_unix_ms()) {
                        parsed = Some(snap);
                        break;
                    }
                } else if fallback_snapshot.is_none() && line.contains("\"usage\"") {
                    fallback_snapshot = parse_agy_quota_jsonl(&line, now_unix_ms());
                }
            }
            Ok(QuotaStdoutMsg::LimitExceeded) => {
                limit_exceeded = true;
                break;
            }
            Ok(QuotaStdoutMsg::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }

    if parsed.is_none() && !timed_out && !cancelled && !limit_exceeded {
        parsed = fallback_snapshot;
    }

    // Unified deadline cleanup across ALL exit paths (P1-1): never call unbounded `wait()` or `join()`.
    let mut exited_cleanly = false;
    if parsed.is_none() && !timed_out && !cancelled && !limit_exceeded {
        let grace_deadline = deadline.min(Instant::now() + Duration::from_millis(200));
        while Instant::now() < grace_deadline && !cancel.load(Ordering::Acquire) {
            match tree.try_wait() {
                Ok(Some(status)) => {
                    exited_cleanly = status.success();
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(15)),
                Err(_) => break,
            }
        }
    }
    if tree.has_alive_processes() || timed_out || cancelled || limit_exceeded || parsed.is_some() {
        let _ = terminate_tree_bounded(&mut tree, Duration::from_millis(500));
    }

    if let Some(snap) = parsed {
        return Ok(snap);
    }

    if cancelled {
        return Err(AgyQuotaFetchError::from_kind(
            AgyQuotaErrorKind::Cancelled,
            None,
        ));
    }
    if limit_exceeded {
        return Err(AgyQuotaFetchError::from_kind(
            AgyQuotaErrorKind::OutputLimitExceeded,
            None,
        ));
    }

    let stderr_wait = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(120));
    let stderr_text = stderr_rx.recv_timeout(stderr_wait).unwrap_or_default();

    // P0-1: stderr is ONLY classified internally; raw stderr text NEVER leaves this function.
    if let Some(classified) = classify_stderr_error(&stderr_text) {
        return Err(AgyQuotaFetchError::from_kind(classified, None));
    }
    if timed_out {
        return Err(AgyQuotaFetchError::from_kind(
            AgyQuotaErrorKind::Timeout,
            Some(timeout.as_secs()),
        ));
    }
    let kind = if exited_cleanly {
        AgyQuotaErrorKind::InvalidResponse
    } else {
        AgyQuotaErrorKind::ProcessFailed
    };
    Err(AgyQuotaFetchError::from_kind(kind, None))
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

// ---------------------------------------------------------------------------
// Minimal protobuf wire decoder & zero-write native agy request metadata reader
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
    /// Original trimmed model ID from `transcript.jsonl` (e.g. `gpt-5.1-codex-max`), preserved for
    /// exact-first lookup in [`ModelPriceCatalog`] (R-007 round-2).
    pub raw_model: Option<String>,
    /// Normalized model ID (effort/thinking suffixes stripped) used for context-window matching.
    pub model: Option<String>,
    pub provider: Option<String>,
    /// Total prompt input tokens (`uncached + cached_read + cached_write`).
    pub input_tokens: u64,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub output_tokens: u64,
    pub has_tool_calls: bool,
}

/// Parsed native `transcript.jsonl` result carrying truncation provenance so oversized files
/// (`> 16 MiB` / `> 20_000` lines / `> 2_048` steps) read from the tail and never present partial
/// session totals as complete (R-007 round-2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedNativeTranscript {
    pub steps: BTreeMap<u64, NativeTranscriptStep>,
    pub truncated: bool,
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

    if proto_unsigned(&chat, 14)? != 0 || chat.iter().filter(|f| f.number == 17).count() > 1 {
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

    // P1-4: checked conversions replacing raw `as u64` truncation.
    let (Ok(ttft_ms), Ok(started_ms), Ok(completed_ms)) = (
        u64::try_from(ttft / NANOS_PER_MS),
        u64::try_from(started / NANOS_PER_MS),
        u64::try_from(completed / NANOS_PER_MS),
    ) else {
        return Some(facts);
    };
    facts.ttft_ms = Some(ttft_ms);
    facts.stream_started_at_ms = Some(started_ms);
    facts.stream_completed_at_ms = Some(completed_ms);
    Some(facts)
}

/// Parses `PLANNER_RESPONSE` usage rows from an agy native `transcript.jsonl` file with strict
/// byte, line-length, line-count, and step-count limits.
///
/// When the file exceeds `MAX_TRANSCRIPT_BYTES` (16 MiB), seeks to `SeekFrom::End(-16 MiB)`,
/// discards the leading partial line, parses the newest tail, and marks `truncated = true` so
/// callers never mistake a stale file prefix for the latest turn (R-007 round-2).
pub fn parse_agy_transcript_usage(path: &Path) -> Option<ParsedNativeTranscript> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok().map(|m| m.len()).unwrap_or(0);
    let mut truncated = false;
    if file_len > MAX_TRANSCRIPT_BYTES {
        let seek_offset = -(MAX_TRANSCRIPT_BYTES as i64);
        if file.seek(SeekFrom::End(seek_offset)).is_ok() {
            truncated = true;
        }
    }
    let mut reader = BufReader::new(file.take(MAX_TRANSCRIPT_BYTES));
    if truncated {
        // Discard the partial first line landed on after seeking to the tail.
        let _ = read_bounded_line(&mut reader, MAX_TRANSCRIPT_LINE_BYTES);
    }

    let mut steps = BTreeMap::new();

    // Bounded to MAX_TRANSCRIPT_BYTES (16 MiB); never break early on line count so a file with
    // >20,000 lines under 16 MiB still reads all the way to EOF and retains the true latest steps
    // (capped in memory to MAX_TRANSCRIPT_STEPS = 2,048).
    loop {
        let line = match read_bounded_line(&mut reader, MAX_TRANSCRIPT_LINE_BYTES) {
            BoundedLineOutcome::Line(l) => l,
            BoundedLineOutcome::LineTooLong => {
                truncated = true;
                continue;
            }
            BoundedLineOutcome::Eof | BoundedLineOutcome::IoError => break,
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
        let raw_model = record
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let (norm_model, provider) = raw_model
            .as_deref()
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
                raw_model,
                model,
                provider,
                input_tokens: total_input,
                cached_read_tokens,
                cached_write_tokens,
                output_tokens,
                has_tool_calls,
            },
        );
        if steps.len() > MAX_TRANSCRIPT_STEPS {
            let _ = steps.pop_first();
            truncated = true;
        }
    }
    Some(ParsedNativeTranscript { steps, truncated })
}

fn generate_random_uuid_v4() -> Option<String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new().fill(&mut bytes).ok()?;
    // RFC 4122 version 4 & variant 1 bits
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Some(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}

struct SnapshotTempDir {
    path: PathBuf,
}

impl SnapshotTempDir {
    /// Exclusively creates a cryptographically unpredictable, owner-only (`0o700` on Unix)
    /// temporary directory for zero-write SQLite snapshots (R-007 round-2).
    fn create() -> Option<Self> {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        for _ in 0..4 {
            let uuid = generate_random_uuid_v4()?;
            let path = std::env::temp_dir().join(format!("wb-agy-db-snap-{uuid}"));
            if builder.create(&path).is_ok() {
                return Some(Self { path });
            }
        }
        None
    }
}

impl Drop for SnapshotTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Copies external `conversations/<sid>.db` (and `-wal` if present) into a private temporary
/// snapshot directory before opening SQLite so the source directory experiences strictly zero
/// writes (no `-shm` creation in `~/.gemini/antigravity-cli/conversations/`, P1-3).
fn read_native_conversation_facts(
    db_path: &Path,
    native_session_id: &str,
    steps: &BTreeMap<u64, NativeTranscriptStep>,
) -> HashMap<u64, NativeStepFacts> {
    let mut result = HashMap::new();
    if steps.is_empty() || !db_path.is_file() {
        return result;
    }
    let Ok(db_meta) = std::fs::metadata(db_path) else {
        return result;
    };
    if db_meta.len() > MAX_NATIVE_DB_BYTES {
        return result;
    }
    let Some(temp_dir) = SnapshotTempDir::create() else {
        return result;
    };
    let snap_db_path = temp_dir.path.join("snapshot.db");
    if std::fs::copy(db_path, &snap_db_path).is_err() {
        return result;
    }

    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_src = PathBuf::from(wal_os);
    if wal_src.is_file()
        && std::fs::metadata(&wal_src).is_ok_and(|m| m.len() <= MAX_NATIVE_WAL_BYTES)
    {
        let snap_wal_path = temp_dir.path.join("snapshot.db-wal");
        let _ = std::fs::copy(&wal_src, &snap_wal_path);
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(&snap_db_path, flags) else {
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
    drop(step_stmt);
    drop(gen_stmt);
    drop(conn);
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
    /// `true` when invoked at turn completion (`PromptCompleted`), signaling per-turn/latest-request
    /// metrics must be refreshed strictly from this turn rather than retaining stale prior turns (P1-5).
    pub is_turn_completion: bool,
}

impl AgyTurnObservation {
    /// Merges a newer queued observation into an existing pending observation without ever
    /// discarding a queued completion's timing/usage when followed by a `UsageContext` or
    /// `SelectThread` refresh, and without ever summing tokens across different turns/models
    /// (R-007 final).
    pub fn merge_newer(&mut self, incoming: AgyTurnObservation) {
        if incoming.active_model_id.is_some() {
            self.active_model_id = incoming.active_model_id;
        }
        if incoming.acp_context_used.is_some() {
            self.acp_context_used = incoming.acp_context_used;
        }
        if incoming.acp_context_window.is_some() {
            self.acp_context_window = incoming.acp_context_window;
        }
        if incoming.is_turn_completion {
            self.is_turn_completion = true;
            if incoming.prompt_usage.is_some() {
                self.prompt_usage = incoming.prompt_usage;
            }
            if incoming.host_ttft_ms.is_some() {
                self.host_ttft_ms = incoming.host_ttft_ms;
            }
            if incoming.host_stream_duration_ms.is_some() {
                self.host_stream_duration_ms = incoming.host_stream_duration_ms;
            }
            if incoming.turn_duration_ms.is_some() {
                self.turn_duration_ms = incoming.turn_duration_ms;
            }
        } else {
            // Non-completion event (UsageContext / SelectThread / post-commit enrichment):
            // newer observations with explicit timing overwrite older queued timing, while `None`
            // fields preserve any previously queued timing.
            if self.prompt_usage.is_none() && incoming.prompt_usage.is_some() {
                self.prompt_usage = incoming.prompt_usage;
            }
            if incoming.turn_duration_ms.is_some() {
                self.turn_duration_ms = incoming.turn_duration_ms;
                self.host_ttft_ms = incoming.host_ttft_ms;
                self.host_stream_duration_ms = incoming.host_stream_duration_ms;
            } else {
                if incoming.host_ttft_ms.is_some() {
                    self.host_ttft_ms = incoming.host_ttft_ms;
                }
                if incoming.host_stream_duration_ms.is_some() {
                    self.host_stream_duration_ms = incoming.host_stream_duration_ms;
                }
            }
        }
        if incoming.previous_usage.is_some() {
            self.previous_usage = incoming.previous_usage;
        }
    }
}

/// Pure, zero-I/O per-turn ACP completion accumulator executed synchronously on `CoreWorker`
/// when `PromptCompleted` arrives (R-007 final).
///
/// Prices THIS turn's `prompt_usage` individually using THIS turn's `active_model_id` and
/// accumulates deterministically onto `previous`, ensuring:
/// - Completed-turn cost and timing are persisted immediately and can never be lost if a later
///   `SelectThread` / `UsageContext` supersedes an in-flight background native enrichment job.
/// - Consecutive turns using different models are each priced at their own model rate rather than
///   summing tokens across models.
#[allow(clippy::too_many_arguments)]
pub fn apply_agy_acp_turn_completion(
    previous: Option<SessionUsageSnapshot>,
    active_model_id: Option<&str>,
    acp_context_used: Option<u64>,
    acp_context_window: Option<u64>,
    prompt_usage: Option<&AgyPromptUsage>,
    host_ttft_ms: Option<u64>,
    host_stream_duration_ms: Option<u64>,
    turn_duration_ms: Option<u64>,
    pricing: &ModelPriceCatalog,
) -> SessionUsageSnapshot {
    let mut snap = previous.unwrap_or_default();

    // Reset turn-scoped / latest-request fields before recording this turn's measurements.
    snap.ttft_ms = host_ttft_ms;
    snap.latest_request_ttft_ms = None;
    snap.output_tokens_per_sec_x10 = None;
    snap.turn_duration_ms = turn_duration_ms;
    snap.latest_cache_hit_permille = None;

    if let Some(pu) = prompt_usage {
        let (norm_model, provider) = active_model_id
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
            let next_cr = match (snap.cached_read_tokens, cached_read, snap.request_count) {
                (Some(prev), Some(c), _) => Some(prev.saturating_add(c)),
                (None, Some(c), 0) => Some(c),
                _ => None,
            };
            let next_cw = match (snap.cached_write_tokens, cached_write, snap.request_count) {
                (Some(prev), Some(c), _) => Some(prev.saturating_add(c)),
                (None, Some(c), 0) => Some(c),
                _ => None,
            };
            snap.cached_read_tokens = next_cr;
            snap.cached_write_tokens = next_cw;
            snap.uncached_input_tokens = Some(next_in.saturating_sub(
                next_cr.unwrap_or(0).saturating_add(next_cw.unwrap_or(0)),
            ));
            snap.latest_cache_hit_permille = cached_read
                .filter(|_| inp > 0)
                .and_then(|cr| SessionUsageSnapshot::ratio_permille(cr, inp));
            snap.session_cache_hit_permille = next_cr
                .filter(|_| next_in > 0)
                .and_then(|cr| SessionUsageSnapshot::ratio_permille(cr, next_in));
        }
        if let Some(out) = req_output {
            snap.output_tokens = Some(snap.output_tokens.unwrap_or(0).saturating_add(out));
            if let Some(dur) = host_stream_duration_ms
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
        if let Some(m) = active_model_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| model.clone())
        {
            snap.last_model_id = Some(m);
        }

        if let (Some(inp), Some(out)) = (req_input, req_output) {
            let turn_cost = pricing.estimate_requests(&[PricedUsageRequest {
                model: active_model_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or(model),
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

    if let Some(used) = acp_context_used {
        snap.context_used_tokens = Some(used);
    }
    if let Some(win) = acp_context_window.filter(|&w| w > 0) {
        snap.context_window_tokens = Some(win);
    }
    snap.recompute_context_permille();
    if snap.last_model_id.is_none()
        && let Some(m) = active_model_id.map(str::trim).filter(|s| !s.is_empty())
    {
        snap.last_model_id = Some(m.to_string());
    }
    snap
}

fn resolve_agy_home(override_home: Option<&Path>) -> Option<PathBuf> {
    if let Some(h) = override_home {
        return Some(h.to_path_buf());
    }
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
            })
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
    }
}

/// Collects and computes a complete, truthful [`SessionUsageSnapshot`] for an agy session by
/// combining native `transcript.jsonl`, zero-write copied `conversations/<sid>.db` protobuf metadata,
/// live ACP `UsageContext`/`PromptUsage`, host turn timing, and [`ModelPriceCatalog`].
pub fn collect_agy_session_usage(
    native_session_id: Option<&str>,
    agy_native_home: Option<&Path>,
    observation: &AgyTurnObservation,
    pricing: &ModelPriceCatalog,
) -> SessionUsageSnapshot {
    let mut snap = observation.previous_usage.clone().unwrap_or_default();

    // P1-5: On a new turn completion, clear previous turn-scoped / latest-request fields up front
    // so stale timing or cache hit rate from an earlier turn never masquerades as this turn's data.
    if observation.is_turn_completion {
        snap.ttft_ms = None;
        snap.latest_request_ttft_ms = None;
        snap.output_tokens_per_sec_x10 = None;
        snap.turn_duration_ms = None;
        snap.latest_cache_hit_permille = None;
    }

    let mut native_steps: BTreeMap<u64, NativeTranscriptStep> = BTreeMap::new();
    let mut native_truncated = false;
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
        if let Some(parsed) = parse_agy_transcript_usage(&transcript_path) {
            native_steps = parsed.steps;
            native_truncated = parsed.truncated;
        }
        if !native_steps.is_empty() {
            let db_path = agy_root.join("conversations").join(format!("{sid}.db"));
            native_facts = read_native_conversation_facts(&db_path, sid, &native_steps);
        }
    }

    let mut native_context_window: Option<u64> = None;

    // 1. Native per-step aggregation (exact session totals when untruncated; tail latest-step only
    //    when truncated so partial tails never fabricate incomplete session totals/costs).
    if !native_steps.is_empty() && !native_truncated {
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
            if let Some(ref m) = step.raw_model.as_ref().or(step.model.as_ref()) {
                last_model = Some((*m).clone());
            }

            if let Some(facts) = native_facts.get(&step_idx) {
                any_reasoning = true;
                total_reasoning = total_reasoning.saturating_add(facts.reasoning_output_tokens);
                if let Some(win) = facts.context_window_tokens
                    && (active_norm_model.is_none() || step.model == active_norm_model)
                {
                    native_context_window = Some(win);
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
                }
            }

            // R-007 round-2: preserve raw full model ID (e.g. `gpt-5.1-codex-max`) for exact-first pricing.
            priced_requests.push(PricedUsageRequest {
                model: step
                    .raw_model
                    .clone()
                    .or_else(|| step.model.clone())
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
        let native_total_tokens = total_input.saturating_add(total_output);
        let native_request_count = native_steps.len().min(u32::MAX as usize) as u32;
        let native_is_lagging = native_request_count < snap.request_count
            || snap
                .total_tokens
                .is_some_and(|prev_total| native_total_tokens < prev_total);

        if !native_is_lagging {
            snap.input_tokens = Some(total_input);
            snap.uncached_input_tokens = Some(uncached_input);
            snap.cached_read_tokens = cached_read_opt;
            snap.cached_write_tokens = cached_write_opt;
            snap.output_tokens = Some(total_output);
            snap.reasoning_output_tokens = any_reasoning.then_some(total_reasoning);
            snap.total_tokens = Some(native_total_tokens);
            snap.request_count = native_request_count;
            if let Some(m) = last_model {
                snap.last_model_id = Some(m);
            }

            // P1-5: Latest-request fields derive STRICTLY from the latest step, never an older step.
            // When native DB lacks streaming timestamps, preserve any confirmed current-turn host
            // `tok/s` already recorded in `snap` (cleared on `is_turn_completion` / new turn commit).
            if let Some((&latest_idx, latest)) = native_steps.iter().next_back() {
                snap.latest_cache_hit_permille = latest
                    .cached_read_tokens
                    .filter(|_| latest.input_tokens > 0)
                    .and_then(|cr| SessionUsageSnapshot::ratio_permille(cr, latest.input_tokens));
                let latest_facts = native_facts.get(&latest_idx);
                snap.latest_request_ttft_ms = latest_facts.and_then(|f| f.ttft_ms);
                if let Some(speed) = latest_facts.and_then(|f| {
                    let (start, end) = (f.stream_started_at_ms?, f.stream_completed_at_ms?);
                    if end <= start
                        || latest.has_tool_calls
                        || latest.output_tokens <= f.reasoning_output_tokens
                    {
                        return None;
                    }
                    let non_thought = latest.output_tokens.saturating_sub(f.reasoning_output_tokens);
                    SessionUsageSnapshot::speed_x10(non_thought, end - start)
                }) {
                    snap.output_tokens_per_sec_x10 = Some(speed);
                }
            }
            snap.session_cache_hit_permille = cached_read_opt
                .filter(|_| total_input > 0)
                .and_then(|cr| SessionUsageSnapshot::ratio_permille(cr, total_input));
            snap.session_output_tokens_per_sec_x10 = if timed_tokens > 0 && timed_ms > 0 {
                SessionUsageSnapshot::speed_x10(timed_tokens, timed_ms)
            } else {
                None
            };

            let cost = pricing.estimate_requests(&priced_requests);
            apply_cost_estimate(&mut snap, cost);
            snap.data_source = Some(if native_facts.is_empty() {
                "agy ACP + 原生轨迹".to_string()
            } else {
                "agy ACP + 原生轨迹/DB".to_string()
            });
        }
    } else {
        // Either native transcript is absent OR oversized/truncated (read from tail).
        // When truncated: extract ONLY latest-request metrics from the tail, honestly withhold
        // incomplete session totals/cost, and still apply any fresh ACP prompt_usage update.
        if native_truncated {
            snap.input_tokens = None;
            snap.uncached_input_tokens = None;
            snap.cached_read_tokens = None;
            snap.cached_write_tokens = None;
            snap.output_tokens = None;
            snap.reasoning_output_tokens = None;
            snap.total_tokens = None;
            snap.session_cache_hit_permille = None;
            snap.session_output_tokens_per_sec_x10 = None;
            snap.estimated_cost_micros = None;
            snap.input_cost_micros = None;
            snap.cache_read_cost_micros = None;
            snap.cache_write_cost_micros = None;
            snap.output_cost_micros = None;
            snap.cost_source = None;
            snap.unpriced_models.clear();

            if let Some((&latest_idx, latest)) = native_steps.iter().next_back() {
                let active_norm_model = observation
                    .active_model_id
                    .as_deref()
                    .map(normalize_usage_model)
                    .map(|(m, _)| m)
                    .filter(|m| !m.is_empty());
                if let Some(m) = latest.raw_model.as_ref().or(latest.model.as_ref()) {
                    snap.last_model_id = Some(m.clone());
                }
                snap.latest_cache_hit_permille = latest
                    .cached_read_tokens
                    .filter(|_| latest.input_tokens > 0)
                    .and_then(|cr| SessionUsageSnapshot::ratio_permille(cr, latest.input_tokens));
                let latest_facts = native_facts.get(&latest_idx);
                // R-007 final: apply the same active-model guard as the untruncated branch so an
                // older model's native context window never overrides a newly switched model's ACP window.
                if let Some(win) = latest_facts.and_then(|f| f.context_window_tokens)
                    && (active_norm_model.is_none() || latest.model == active_norm_model)
                {
                    native_context_window = Some(win);
                }
                snap.latest_request_ttft_ms = latest_facts.and_then(|f| f.ttft_ms);
                if let Some(speed) = latest_facts.and_then(|f| {
                    let (start, end) = (f.stream_started_at_ms?, f.stream_completed_at_ms?);
                    if end <= start
                        || latest.has_tool_calls
                        || latest.output_tokens <= f.reasoning_output_tokens
                    {
                        return None;
                    }
                    let non_thought = latest
                        .output_tokens
                        .saturating_sub(f.reasoning_output_tokens);
                    SessionUsageSnapshot::speed_x10(non_thought, end - start)
                }) {
                    snap.output_tokens_per_sec_x10 = Some(speed);
                }
            }
            if let Some(ref pu) = observation.prompt_usage {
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
                if let Some(raw_in) = pu.input_tokens {
                    let req_in = raw_in
                        .saturating_add(cached_read.unwrap_or(0))
                        .saturating_add(cached_write.unwrap_or(0));
                    if let Some(cr) = cached_read
                        && req_in > 0
                    {
                        snap.latest_cache_hit_permille =
                            SessionUsageSnapshot::ratio_permille(cr, req_in);
                    }
                }
                if snap.output_tokens_per_sec_x10.is_none()
                    && let (Some(out), Some(dur)) =
                        (pu.output_tokens, observation.host_stream_duration_ms)
                {
                    snap.output_tokens_per_sec_x10 = SessionUsageSnapshot::speed_x10(out, dur);
                }
            }
            snap.data_source = Some("agy 原生轨迹（超长仅尾部 · 累计不完整）".to_string());
        } else if let Some(ref pu) = observation.prompt_usage {
            // Native transcript absent: accumulate session totals faithfully from ACP PromptResponse.usage.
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
                let next_cr = match (snap.cached_read_tokens, cached_read, snap.request_count) {
                    (Some(prev), Some(c), _) => Some(prev.saturating_add(c)),
                    (None, Some(c), 0) => Some(c),
                    _ => None,
                };
                let next_cw = match (snap.cached_write_tokens, cached_write, snap.request_count) {
                    (Some(prev), Some(c), _) => Some(prev.saturating_add(c)),
                    (None, Some(c), 0) => Some(c),
                    _ => None,
                };
                snap.cached_read_tokens = next_cr;
                snap.cached_write_tokens = next_cw;
                snap.uncached_input_tokens = Some(next_in.saturating_sub(
                    next_cr.unwrap_or(0).saturating_add(next_cw.unwrap_or(0)),
                ));
                snap.latest_cache_hit_permille = cached_read
                    .filter(|_| inp > 0)
                    .and_then(|cr| SessionUsageSnapshot::ratio_permille(cr, inp));
                snap.session_cache_hit_permille = next_cr
                    .filter(|_| next_in > 0)
                    .and_then(|cr| SessionUsageSnapshot::ratio_permille(cr, next_in));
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
            if let Some(ref m) = observation.active_model_id.as_ref().or(model.as_ref()) {
                snap.last_model_id = Some((*m).clone());
            }

            if let (Some(inp), Some(out)) = (req_input, req_output) {
                let turn_cost = pricing.estimate_requests(&[PricedUsageRequest {
                    model: observation.active_model_id.clone().or(model),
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
    }

    // 2. Apply live ACP context window (P1-5: allow fresh ACP window to update instead of locking
    //    to a stale prior model's window; native DB window for the active model takes precedence).
    if let Some(used) = observation.acp_context_used {
        snap.context_used_tokens = Some(used);
    }
    if let Some(win) = native_context_window.filter(|&w| w > 0) {
        snap.context_window_tokens = Some(win);
    } else if let Some(win) = observation.acp_context_window.filter(|&w| w > 0) {
        snap.context_window_tokens = Some(win);
    }
    snap.recompute_context_permille();

    if let Some(ttft) = observation.host_ttft_ms {
        snap.ttft_ms = Some(ttft);
    }
    if let Some(dur) = observation.turn_duration_ms {
        snap.turn_duration_ms = Some(dur);
    }
    // Host stream speed fallback ONLY for the current turn's real output tokens.
    if snap.output_tokens_per_sec_x10.is_none()
        && let Some(dur) = observation.host_stream_duration_ms
        && let Some(out) = observation
            .prompt_usage
            .as_ref()
            .and_then(|u| u.output_tokens)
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

    #[test]
    fn quota_parser_caps_groups_buckets_and_string_lengths() {
        let huge_name = "G".repeat(1024);
        let mut groups = Vec::new();
        for g in 0..50 {
            let mut buckets = Vec::new();
            for b in 0..10 {
                buckets.push(serde_json::json!({
                    "id": format!("b-{g}-{b}"),
                    "window": "5h",
                    "remaining_fraction": 0.5
                }));
            }
            groups.push(serde_json::json!({
                "name": format!("{huge_name}-{g}"),
                "buckets": buckets
            }));
        }
        let payload = serde_json::json!({
            "event": "command_result",
            "command": { "name": "usage", "data": { "groups": groups } }
        })
        .to_string();
        let snap = parse_agy_quota_jsonl(&payload, 1_000).expect("bounded parse");
        assert!(snap.buckets.len() <= MAX_QUOTA_BUCKETS);
        assert!(
            snap.buckets[0]
                .group_name
                .as_deref()
                .unwrap()
                .len()
                <= MAX_QUOTA_STRING_BYTES
        );
    }

    #[cfg(unix)]
    #[test]
    fn fetch_agy_quota_never_leaks_stderr_secrets_and_enforces_timeout() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = std::env::temp_dir().join(format!("wb-quota-sec-{}", now_unix_ms()));
        std::fs::create_dir_all(&tmp).unwrap();

        // Case 1 (P0-1): stderr contains fake Bearer secret -> error must be allowlisted safe text
        let secret_script = tmp.join("secret-fail.sh");
        std::fs::write(
            &secret_script,
            "#!/bin/sh\necho 'HTTP 401 Authorization: Bearer secret_tok_12345' >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&secret_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&secret_script, perms).unwrap();

        let err = fetch_agy_quota(&secret_script, Some(&tmp), &[], Duration::from_secs(3))
            .expect_err("must fail");
        assert_eq!(err.kind, AgyQuotaErrorKind::AuthRequired);
        assert!(!err.message.contains("secret_tok"));
        assert!(!err.message.contains("Bearer"));

        // Case 2 (P1-1): stdout closes early while child sleeps -> bounded by deadline, never hangs
        let hang_script = tmp.join("eof-hang.sh");
        std::fs::write(
            &hang_script,
            "#!/bin/sh\nexec 1>&-\nexec 2>&-\nsleep 30\n",
        )
        .unwrap();
        let mut perms2 = std::fs::metadata(&hang_script).unwrap().permissions();
        perms2.set_mode(0o755);
        std::fs::set_permissions(&hang_script, perms2).unwrap();

        let started = Instant::now();
        let err2 = fetch_agy_quota(&hang_script, Some(&tmp), &[], Duration::from_millis(400))
            .expect_err("must fail bounded");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "must not hang on child.wait() after early EOF: elapsed={:?}",
            started.elapsed()
        );
        assert!(!err2.message.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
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
    fn collects_native_transcript_and_wal_db_zero_write_and_prevents_stale_leak() {
        let tmp = std::env::temp_dir().join(format!("wb-agy-usage-test-{}", now_unix_ms()));
        let sid = "conv-test-007";
        let logs_dir = tmp
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs");
        let conv_dir = tmp
            .join(".gemini")
            .join("antigravity-cli")
            .join("conversations");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&conv_dir).unwrap();

        let transcript_line = r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-neon-high","input_tokens":20000,"cache_read_tokens":80000,"output_tokens":1500}"#;
        std::fs::write(
            logs_dir.join("transcript.jsonl"),
            format!("{transcript_line}\n"),
        )
        .unwrap();

        // Build WAL-mode SQLite DB, close it cleanly so `-shm` is removed, then verify our read
        // creates ZERO `-shm` file in `conv_dir` (P1-3).
        let db_path = conv_dir.join(format!("{sid}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();

        let created_ms = 1_700_000_000_000u64;
        let ttft_ms = 1_200u64;
        let stream_ms = 10_000u64;
        let started_ms = created_ms + ttft_ms;
        let completed_ms = started_ms + stream_ms;

        let mut usage_proto = Vec::new();
        usage_proto.extend(encode_field_varint(2, 20_000));
        usage_proto.extend(encode_field_varint(3, 1_500));
        usage_proto.extend(encode_field_varint(5, 80_000));
        usage_proto.extend(encode_field_varint(9, 500));

        let mut source_proto = Vec::new();
        source_proto.extend(encode_field_varint(2, 1));
        source_proto.extend(encode_field_varint(3, 7));
        source_proto.extend(encode_field_bytes(4, sid.as_bytes()));

        let mut metadata_proto = Vec::new();
        metadata_proto.extend(encode_field_bytes(1, &encode_timestamp_ms(created_ms)));
        metadata_proto.extend(encode_field_bytes(6, &encode_timestamp_ms(started_ms)));
        metadata_proto.extend(encode_field_bytes(7, &encode_timestamp_ms(completed_ms)));
        metadata_proto.extend(encode_field_bytes(9, &usage_proto));
        metadata_proto.extend(encode_field_bytes(20, &source_proto));

        let ctx_proto = encode_field_varint(4, 1_048_576);
        let start_proto = encode_field_bytes(10, &ctx_proto);
        let mut chat_proto = Vec::new();
        chat_proto.extend(encode_field_bytes(4, &usage_proto));
        chat_proto.extend(encode_field_bytes(9, &start_proto));
        chat_proto.extend(encode_field_bytes(11, &encode_timestamp_ms(ttft_ms)));
        chat_proto.extend(encode_field_bytes(12, &encode_timestamp_ms(stream_ms)));

        let mut gen_proto = Vec::new();
        gen_proto.extend(encode_field_bytes(1, &chat_proto));
        gen_proto.extend(encode_field_varint(2, 1));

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

        let shm_path = conv_dir.join(format!("{sid}.db-shm"));
        assert!(!shm_path.exists(), "precondition: no -shm before read");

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
            is_turn_completion: true,
        };
        let snap = collect_agy_session_usage(Some(sid), Some(&tmp), &obs, &pricing);

        assert!(
            !shm_path.exists(),
            "zero-write snapshot must never create -shm in source conversations dir"
        );
        assert_eq!(snap.context_window_tokens, Some(1_048_576));
        assert_eq!(snap.latest_cache_hit_permille, Some(800));
        assert_eq!(snap.latest_request_ttft_ms, Some(1_200));
        assert_eq!(snap.output_tokens_per_sec_x10, Some(1_000));
        assert_eq!(snap.estimated_cost_micros, Some(94_500));

        // P1-5: Turn 2 without native transcript/timing and with a DIFFERENT model context window
        // must update context_window_tokens and clear stale latest_request_ttft_ms / speed / cache hit.
        let obs2 = AgyTurnObservation {
            active_model_id: Some("claude-sonnet-5-5".into()),
            acp_context_used: Some(50_000),
            acp_context_window: Some(200_000),
            prompt_usage: Some(AgyPromptUsage {
                input_tokens: Some(10_000),
                output_tokens: Some(500),
                cached_read_tokens: None,
                cached_write_tokens: None,
                thought_tokens: None,
                total_tokens: Some(10_500),
            }),
            host_ttft_ms: Some(400),
            host_stream_duration_ms: None,
            turn_duration_ms: Some(2_000),
            previous_usage: Some(snap),
            is_turn_completion: true,
        };
        let snap2 = collect_agy_session_usage(None, Some(&tmp), &obs2, &pricing);
        assert_eq!(snap2.context_window_tokens, Some(200_000));
        assert_eq!(snap2.context_usage_permille, Some(250));
        assert_eq!(snap2.ttft_ms, Some(400));
        assert_eq!(snap2.latest_request_ttft_ms, None);
        assert_eq!(snap2.output_tokens_per_sec_x10, None);
        assert_eq!(snap2.latest_cache_hit_permille, None);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn observation_coalescing_preserves_prompt_completed_data() {
        let mut pending = AgyTurnObservation {
            active_model_id: Some("gemini-4-neon-high".into()),
            acp_context_used: Some(40_000),
            acp_context_window: Some(1_000_000),
            prompt_usage: Some(AgyPromptUsage {
                input_tokens: Some(10_000),
                output_tokens: Some(500),
                cached_read_tokens: Some(30_000),
                cached_write_tokens: Some(0),
                thought_tokens: Some(100),
                total_tokens: Some(40_500),
            }),
            host_ttft_ms: Some(900),
            host_stream_duration_ms: Some(5_000),
            turn_duration_ms: Some(5_900),
            previous_usage: None,
            is_turn_completion: true,
        };
        let follow_up_select = AgyTurnObservation {
            active_model_id: Some("gemini-4-neon-high".into()),
            acp_context_used: Some(42_000),
            acp_context_window: Some(1_000_000),
            prompt_usage: None,
            host_ttft_ms: None,
            host_stream_duration_ms: None,
            turn_duration_ms: None,
            previous_usage: None,
            is_turn_completion: false,
        };
        pending.merge_newer(follow_up_select);
        assert!(pending.is_turn_completion);
        assert_eq!(pending.prompt_usage.as_ref().unwrap().output_tokens, Some(500));
        assert_eq!(pending.host_ttft_ms, Some(900));
        assert_eq!(pending.turn_duration_ms, Some(5_900));
        assert_eq!(pending.acp_context_used, Some(42_000));
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_temp_dir_is_exclusive_mode_0700_and_cleaned_on_drop() {
        use std::os::unix::fs::PermissionsExt as _;

        let path = {
            let guard = SnapshotTempDir::create().expect("create private temp dir");
            let mode = std::fs::metadata(&guard.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "temp snapshot dir must be 0700");
            assert!(
                guard
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("wb-agy-db-snap-")
            );
            guard.path.clone()
        };
        assert!(!path.exists(), "temp snapshot dir must be removed on drop");
    }

    #[test]
    fn oversized_transcript_reads_tail_latest_step_and_marks_incomplete_cost() {
        use std::io::Write as _;

        let tmp = std::env::temp_dir().join(format!("wb-agy-tail-{}", now_unix_ms()));
        let sid = "conv-tail-007";
        let logs_dir = tmp
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        let path = logs_dir.join("transcript.jsonl");

        let mut f = File::create(&path).unwrap();
        // Old prefix step with 10% cache hit
        writeln!(
            f,
            r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-neon-high","input_tokens":9000,"cache_read_tokens":1000,"output_tokens":100}}"#
        )
        .unwrap();
        // Pad > 16 MiB with dummy non-planner lines
        let pad_line = format!(
            r#"{{"type":"PADDING","text":"{}"}}"#,
            "x".repeat(4000)
        );
        for _ in 0..4_500 {
            writeln!(f, "{pad_line}").unwrap();
        }
        // Newest tail step with 90% cache hit (1000 uncached + 9000 cached = 10000)
        writeln!(
            f,
            r#"{{"step_index":999,"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-neon-high","input_tokens":1000,"cache_read_tokens":9000,"output_tokens":400}}"#
        )
        .unwrap();
        f.flush().unwrap();
        drop(f);

        let pricing = ModelPriceCatalog::builtin();
        let obs = AgyTurnObservation {
            active_model_id: Some("gemini-4-neon-high".into()),
            acp_context_used: Some(10_000),
            acp_context_window: Some(1_000_000),
            prompt_usage: None,
            host_ttft_ms: Some(500),
            host_stream_duration_ms: None,
            turn_duration_ms: Some(2_000),
            previous_usage: None,
            is_turn_completion: true,
        };
        let snap = collect_agy_session_usage(Some(sid), Some(&tmp), &obs, &pricing);
        // Must read tail step 999 (90% cache hit), NOT stale prefix step 1 (10%)!
        assert_eq!(snap.latest_cache_hit_permille, Some(900));
        // Must honestly withhold incomplete cumulative cost & session totals!
        assert_eq!(snap.estimated_cost_micros, None);
        assert_eq!(snap.input_tokens, None);
        assert!(
            snap.data_source
                .as_deref()
                .unwrap_or("")
                .contains("尾部")
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_transcript_preserves_raw_full_model_id_for_exact_pricing() {
        let tmp = std::env::temp_dir().join(format!("wb-agy-rawmodel-{}", now_unix_ms()));
        let sid = "conv-rawmodel-007";
        let logs_dir = tmp
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();

        // Native transcript records `gpt-5.1-codex-max` (distinct price from `gpt-5.1-codex`).
        let line = r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","model":"gpt-5.1-codex-max","input_tokens":100000,"cache_read_tokens":0,"output_tokens":10000}"#;
        std::fs::write(logs_dir.join("transcript.jsonl"), format!("{line}\n")).unwrap();

        let catalog_json = r#"{
            "fetchedAtMs": 1797661156400,
            "providers": {
                "openai": {
                    "gpt-5.1-codex": [1.0, 5.0, 0.1, null, true],
                    "gpt-5.1-codex-max": [5.0, 25.0, 0.5, null, true]
                }
            }
        }"#;
        let pricing = ModelPriceCatalog::from_models_dev_json(catalog_json, "test.json").unwrap();
        let obs = AgyTurnObservation::default();
        let snap = collect_agy_session_usage(Some(sid), Some(&tmp), &obs, &pricing);

        // 100k * $5/M ($0.500) + 10k * $25/M ($0.250) = $0.750 (750_000 micros),
        // NOT gpt-5.1-codex ($0.100 + $0.050 = $0.150)!
        assert_eq!(snap.estimated_cost_micros, Some(750_000));
        assert_eq!(snap.last_model_id.as_deref(), Some("gpt-5.1-codex-max"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn over_20k_lines_under_16mib_transcript_reads_to_eof_and_finds_latest_step() {
        use std::io::Write as _;

        let tmp = std::env::temp_dir().join(format!("wb-agy-over20k-{}", now_unix_ms()));
        let sid = "conv-over20k-007";
        let logs_dir = tmp
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        let path = logs_dir.join("transcript.jsonl");

        let mut f = File::create(&path).unwrap();
        // Old prefix step with 10% cache hit
        writeln!(
            f,
            r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-neon-high","input_tokens":9000,"cache_read_tokens":1000,"output_tokens":100}}"#
        )
        .unwrap();
        // 25,000 short non-planner lines (~800 KB total, well under 16 MiB)
        for i in 0..25_000u32 {
            writeln!(f, r#"{{"type":"EVENT","seq":{i}}}"#).unwrap();
        }
        // True EOF latest step with 95% cache hit (500 uncached + 9500 cached = 10000)
        writeln!(
            f,
            r#"{{"step_index":25000,"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-neon-high","input_tokens":500,"cache_read_tokens":9500,"output_tokens":300}}"#
        )
        .unwrap();
        f.flush().unwrap();
        drop(f);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(file_len < MAX_TRANSCRIPT_BYTES, "test file must be < 16 MiB");

        let parsed = parse_agy_transcript_usage(&path).expect("parsed transcript");
        assert!(!parsed.truncated, "< 16 MiB with only 2 steps must not be truncated");
        assert_eq!(parsed.steps.len(), 2);
        assert!(
            parsed.steps.contains_key(&25_000),
            "must read past line 20,000 to true EOF"
        );

        let pricing = ModelPriceCatalog::builtin();
        let snap = collect_agy_session_usage(
            Some(sid),
            Some(&tmp),
            &AgyTurnObservation::default(),
            &pricing,
        );
        assert_eq!(snap.latest_cache_hit_permille, Some(950));
        assert_eq!(snap.request_count, 2);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn truncated_transcript_guards_native_context_window_by_active_model() {
        use std::io::Write as _;

        let tmp = std::env::temp_dir().join(format!("wb-agy-trunc-win-{}", now_unix_ms()));
        let sid = "conv-trunc-win-007";
        let agy_root = tmp.join(".gemini").join("antigravity-cli");
        let logs_dir = agy_root
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs");
        let conv_dir = agy_root.join("conversations");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&conv_dir).unwrap();

        // Write > MAX_TRANSCRIPT_STEPS (2,048) planner steps so `native_truncated == true`,
        // with latest step 2_100 belonging to `gemini-4-neon-high`.
        let path = logs_dir.join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        for idx in 1..=2_100u64 {
            writeln!(
                f,
                r#"{{"step_index":{idx},"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-neon-high","input_tokens":1000,"cache_read_tokens":4000,"output_tokens":50}}"#
            )
            .unwrap();
        }
        f.flush().unwrap();
        drop(f);

        // Native DB records 1_048_576 context window for step 2_100 (gemini-4-neon).
        let db_path = conv_dir.join(format!("{sid}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let mut usage_proto = Vec::new();
        usage_proto.extend(encode_field_varint(2, 1_000));
        usage_proto.extend(encode_field_varint(3, 50));
        usage_proto.extend(encode_field_varint(5, 4_000));
        usage_proto.extend(encode_field_varint(9, 10));
        let mut source_proto = Vec::new();
        source_proto.extend(encode_field_varint(2, 2_100));
        source_proto.extend(encode_field_varint(3, 7));
        source_proto.extend(encode_field_bytes(4, sid.as_bytes()));
        let mut metadata_proto = Vec::new();
        metadata_proto.extend(encode_field_bytes(9, &usage_proto));
        metadata_proto.extend(encode_field_bytes(20, &source_proto));

        let ctx_proto = encode_field_varint(4, 1_048_576);
        let start_proto = encode_field_bytes(10, &ctx_proto);
        let mut chat_proto = Vec::new();
        chat_proto.extend(encode_field_bytes(4, &usage_proto));
        chat_proto.extend(encode_field_bytes(9, &start_proto));
        let mut gen_proto = Vec::new();
        gen_proto.extend(encode_field_bytes(1, &chat_proto));
        gen_proto.extend(encode_field_varint(2, 2_100));

        conn.execute(
            "INSERT INTO steps (idx, metadata) VALUES (?1, ?2)",
            params![2_100i64, metadata_proto],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
            params![7i64, gen_proto],
        )
        .unwrap();
        drop(conn);

        let pricing = ModelPriceCatalog::builtin();
        // Active model has switched to `claude-sonnet-5-5` with ACP window 200_000.
        let obs_switched = AgyTurnObservation {
            active_model_id: Some("claude-sonnet-5-5".into()),
            acp_context_used: Some(25_000),
            acp_context_window: Some(200_000),
            ..Default::default()
        };
        let snap_switched =
            collect_agy_session_usage(Some(sid), Some(&tmp), &obs_switched, &pricing);
        assert_eq!(
            snap_switched.context_window_tokens,
            Some(200_000),
            "truncated branch must NOT override newly switched model's ACP window with old model's native DB window"
        );

        // When active model matches the tail step (`gemini-4-neon-high`), native DB window IS accepted.
        let obs_same = AgyTurnObservation {
            active_model_id: Some("gemini-4-neon-high".into()),
            acp_context_used: Some(25_000),
            acp_context_window: Some(1_000_000),
            ..Default::default()
        };
        let snap_same = collect_agy_session_usage(Some(sid), Some(&tmp), &obs_same, &pricing);
        assert_eq!(snap_same.context_window_tokens, Some(1_048_576));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn acp_turn_completion_prices_each_model_turn_independently_without_cross_model_summing() {
        let catalog_json = r#"{
            "fetchedAtMs": 1797661156400,
            "providers": {
                "google": {
                    "gemini-4-neon": [2.0, 12.0, 0.2, null, true]
                },
                "anthropic": {
                    "claude-sonnet-5-5": [3.0, 15.0, 0.3, 3.75, true]
                }
            }
        }"#;
        let pricing = ModelPriceCatalog::from_models_dev_json(catalog_json, "test.json").unwrap();

        // Turn 1: gemini-4-neon-high: 100k uncached input ($0.200) + 10k output ($0.120) = $0.320 (320_000 micros)
        let t1 = apply_agy_acp_turn_completion(
            None,
            Some("gemini-4-neon-high"),
            Some(110_000),
            Some(1_048_576),
            Some(&AgyPromptUsage {
                input_tokens: Some(100_000),
                output_tokens: Some(10_000),
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(0),
                thought_tokens: None,
                total_tokens: Some(110_000),
            }),
            Some(800),
            Some(2_000),
            Some(2_800),
            &pricing,
        );
        assert_eq!(t1.estimated_cost_micros, Some(320_000));
        assert_eq!(t1.request_count, 1);

        // Turn 2: claude-sonnet-5-5: 100k uncached input ($0.300) + 10k output ($0.150) = $0.450 (450_000 micros)
        // Cumulative MUST be $0.320 + $0.450 = $0.770 (770_000 micros), NOT 200k/20k @ sonnet ($0.900)!
        let t2 = apply_agy_acp_turn_completion(
            Some(t1),
            Some("claude-sonnet-5-5"),
            Some(120_000),
            Some(200_000),
            Some(&AgyPromptUsage {
                input_tokens: Some(100_000),
                output_tokens: Some(10_000),
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(0),
                thought_tokens: None,
                total_tokens: Some(110_000),
            }),
            Some(600),
            Some(1_000),
            Some(1_600),
            &pricing,
        );
        assert_eq!(t2.estimated_cost_micros, Some(770_000));
        assert_eq!(t2.request_count, 2);
        assert_eq!(t2.context_window_tokens, Some(200_000));
        assert_eq!(t2.ttft_ms, Some(600));
        assert_eq!(t2.turn_duration_ms, Some(1_600));
    }

    #[test]
    fn lagging_native_transcript_never_regresses_committed_totals_and_preserves_host_speed() {
        let tmp = std::env::temp_dir().join(format!("wb-agy-lag-{}", now_unix_ms()));
        let sid = "conv-lag-007";
        let logs_dir = tmp
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();

        let catalog_json = r#"{
            "fetchedAtMs": 1797661156400,
            "providers": {
                "google": {
                    "gemini-4-neon": [2.0, 12.0, 0.2, null, true]
                },
                "anthropic": {
                    "claude-sonnet-5-5": [3.0, 15.0, 0.3, 3.75, true]
                }
            }
        }"#;
        let pricing = ModelPriceCatalog::from_models_dev_json(catalog_json, "test.json").unwrap();

        // Synchronously committed 2 turns ($0.320 + $0.450 = $0.770, 220k total tokens, 100.0 tok/s host speed)
        let t1 = apply_agy_acp_turn_completion(
            None,
            Some("gemini-4-neon-high"),
            Some(110_000),
            Some(1_048_576),
            Some(&AgyPromptUsage {
                input_tokens: Some(100_000),
                output_tokens: Some(10_000),
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(0),
                thought_tokens: None,
                total_tokens: Some(110_000),
            }),
            Some(800),
            Some(2_000),
            Some(2_800),
            &pricing,
        );
        let t2 = apply_agy_acp_turn_completion(
            Some(t1),
            Some("claude-sonnet-5-5"),
            Some(120_000),
            Some(200_000),
            Some(&AgyPromptUsage {
                input_tokens: Some(100_000),
                output_tokens: Some(10_000),
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(0),
                thought_tokens: None,
                total_tokens: Some(110_000),
            }),
            Some(400),
            Some(1_000),
            Some(1_400),
            &pricing,
        );
        assert_eq!(t2.output_tokens_per_sec_x10, Some(100_000)); // 10,000 tok / 1.0s = 10,000.0 tok/s

        // Case A: Disk transcript lags behind (only step 1 flushed so far).
        let step1 = r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-neon-high","input_tokens":100000,"cache_read_tokens":0,"output_tokens":10000}"#;
        std::fs::write(logs_dir.join("transcript.jsonl"), format!("{step1}\n")).unwrap();

        let obs = AgyTurnObservation {
            active_model_id: Some("claude-sonnet-5-5".into()),
            acp_context_used: Some(120_000),
            acp_context_window: Some(200_000),
            prompt_usage: None,
            host_ttft_ms: Some(400),
            host_stream_duration_ms: Some(1_000),
            turn_duration_ms: Some(1_400),
            previous_usage: Some(t2.clone()),
            is_turn_completion: false,
        };
        let after_lag = collect_agy_session_usage(Some(sid), Some(&tmp), &obs, &pricing);
        // Must NEVER regress request_count, total_tokens, cost, or host speed!
        assert_eq!(after_lag.request_count, 2);
        assert_eq!(after_lag.total_tokens, Some(220_000));
        assert_eq!(after_lag.estimated_cost_micros, Some(770_000));
        assert_eq!(after_lag.output_tokens_per_sec_x10, Some(100_000));

        // Case B: Disk transcript catches up with both steps, but native DB has NO streaming speed.
        let step2 = r#"{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","model":"claude-sonnet-5-5","input_tokens":100000,"cache_read_tokens":0,"output_tokens":10000}"#;
        std::fs::write(
            logs_dir.join("transcript.jsonl"),
            format!("{step1}\n{step2}\n"),
        )
        .unwrap();
        let after_caught_up = collect_agy_session_usage(Some(sid), Some(&tmp), &obs, &pricing);
        assert_eq!(after_caught_up.request_count, 2);
        assert_eq!(after_caught_up.total_tokens, Some(220_000));
        assert_eq!(after_caught_up.estimated_cost_micros, Some(770_000));
        assert_eq!(
            after_caught_up.output_tokens_per_sec_x10,
            Some(100_000),
            "must preserve confirmed host tok/s when native DB lacks streaming timestamps"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn merge_newer_overwrites_stale_queued_timing_with_newer_turn_timing() {
        let mut queued = AgyTurnObservation {
            active_model_id: Some("gemini-4-neon-high".into()),
            host_ttft_ms: Some(900),
            host_stream_duration_ms: Some(5_000),
            turn_duration_ms: Some(5_900),
            is_turn_completion: false,
            ..Default::default()
        };
        let newer_turn_enrichment = AgyTurnObservation {
            active_model_id: Some("claude-sonnet-5-5".into()),
            host_ttft_ms: Some(300),
            host_stream_duration_ms: Some(1_200),
            turn_duration_ms: Some(1_500),
            is_turn_completion: false,
            ..Default::default()
        };
        queued.merge_newer(newer_turn_enrichment);
        assert_eq!(queued.host_ttft_ms, Some(300));
        assert_eq!(queued.host_stream_duration_ms, Some(1_200));
        assert_eq!(queued.turn_duration_ms, Some(1_500));

        // Subsequent SelectThread (all timing None) still preserves the newer turn's timing.
        queued.merge_newer(AgyTurnObservation::default());
        assert_eq!(queued.host_ttft_ms, Some(300));
        assert_eq!(queued.turn_duration_ms, Some(1_500));
    }
}
