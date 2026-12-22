//! Read-only native log ingestion and fixed-offset, half-open usage reports.
//! Only the workbench connection is written. Times (including hour_utc) are UTC milliseconds.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub use rusqlite::Connection;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::local_sessions::{
    MAX_JSONL_LINE_BYTES, MAX_SCAN_DEPTH, MAX_SESSION_FILE_BYTES, ResolvedLocalScanRoots,
    parse_timestamp_to_ms,
};
use crate::harness::pricing::{
    ModelPriceCatalog, PricedUsageRequest, ensure_public_pricing_catalog_cached,
    normalize_usage_model,
};
use crate::model::HarnessKind;

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
const SCAN_BATCH_SIZE: usize = 64;
const MAX_SCAN_WORKERS: usize = 4;

// SQLite INTEGER is signed. Clamp out-of-range counters instead of wrapping.
fn u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn read_u64(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    Ok(row.get::<_, i64>(column)?.max(0) as u64)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageScanProgress {
    pub done: usize,
    pub total: usize,
    pub new_events: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageScanSummary {
    pub scanned_files: usize,
    pub skipped_files: usize,
    pub new_events: usize,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BucketPrecision {
    Hour,
    Day,
    Month,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageFilter {
    pub machine: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageQuery {
    pub start_ms: i64,
    pub end_ms: i64,
    pub tz_offset_secs: i32,
    pub precision: BucketPrecision,
    pub filter: UsageFilter,
}

impl UsageQuery {
    pub fn validate(&self) -> Result<(), String> {
        let span = self
            .end_ms
            .checked_sub(self.start_ms)
            .filter(|&s| s > 0)
            .ok_or("时间范围无效，结束时间必须晚于开始时间")?;
        if self.precision == BucketPrecision::Hour && span > 31 * DAY {
            return Err("按小时统计最多支持 31 天".into());
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageAgg {
    pub requests: u64,
    pub input_uncached: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub duration_ms: u64,
    pub cost_micros: u64,
    pub cost_in_micros: u64,
    pub cost_cache_micros: u64,
    pub cost_out_micros: u64,
    pub cache_saved_micros: u64,
    pub unpriced_requests: u64,
    pub session_count: u64,
}

fn permille(n: u64, total: u64) -> u16 {
    (u128::from(n) * 1000)
        .checked_div(u128::from(total))
        .unwrap_or(0) as u16
}

impl UsageAgg {
    pub fn total_tokens(&self) -> u64 {
        self.input_uncached + self.cache_read + self.cache_write + self.output
    }

    pub fn cache_hit_permille(&self) -> u16 {
        permille(self.cache_read, self.input_uncached + self.cache_read)
    }

    // Distinct sessions are counted independently at each grouping level.
    fn add(&mut self, other: &Self) {
        self.requests += other.requests;
        self.input_uncached += other.input_uncached;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.output += other.output;
        self.duration_ms += other.duration_ms;
        self.cost_micros += other.cost_micros;
        self.cost_in_micros += other.cost_in_micros;
        self.cost_cache_micros += other.cost_cache_micros;
        self.cost_out_micros += other.cost_out_micros;
        self.cache_saved_micros += other.cache_saved_micros;
        self.unpriced_requests += other.unpriced_requests;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageBucket {
    pub start_ms: i64,
    pub end_ms: i64,
    pub label: String,
    pub full_label: String,
    pub partial: bool,
    pub agg: UsageAgg,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageBreakdownRow {
    pub key: String,
    pub label: String,
    pub subtitle: Option<String>,
    pub harness: Option<String>,
    pub agg: UsageAgg,
    pub share_cost_permille: u16,
    pub share_token_permille: u16,
    pub all_unpriced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageQueryResult {
    pub totals: UsageAgg,
    pub previous: Option<UsageAgg>,
    pub buckets: Vec<UsageBucket>,
    pub by_harness: Vec<UsageBreakdownRow>,
    pub by_model: Vec<UsageBreakdownRow>,
    pub by_project: Vec<UsageBreakdownRow>,
    pub top_sessions: Vec<UsageBreakdownRow>,
    pub unpriced_models: Vec<String>,
    pub available_machines: Vec<String>,
    pub available_harnesses: Vec<String>,
    pub available_models: Vec<String>,
    pub available_projects: Vec<String>,
}

/// Pure dollar back-calculation estimate for a 5h or weekly quota window (`WO-101` / `WO-118`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindowBackcalc {
    pub window_cost_usd: f64,
    pub window_tokens: u64,
    pub used_pct: f64,
    pub remaining_pct: f64,
    pub estimated_total_usd: f64,
    pub estimated_remaining_usd: f64,
}

/// Estimates remaining & total USD value for one quota window from local spend and reported
/// utilization percentage (`WO-101` / `WO-118`).
///
/// Returns `None` when `used_pct < 1.0`, `window_cost_usd < 0.01`, or any input is non-finite.
pub fn backcalculate_quota_window(
    used_pct: f64,
    remaining_pct: f64,
    window_cost_usd: f64,
    window_tokens: u64,
) -> Option<QuotaWindowBackcalc> {
    if !used_pct.is_finite()
        || !remaining_pct.is_finite()
        || !window_cost_usd.is_finite()
        || used_pct < 1.0
        || window_cost_usd < 0.01
    {
        return None;
    }
    let used_clamped = used_pct.clamp(1.0, 100.0);
    let rem_clamped = remaining_pct.clamp(0.0, 100.0);
    let estimated_total_usd = window_cost_usd / (used_clamped / 100.0);
    let estimated_remaining_usd = (estimated_total_usd * (rem_clamped / 100.0)).max(0.0);
    Some(QuotaWindowBackcalc {
        window_cost_usd,
        window_tokens,
        used_pct: used_clamped,
        remaining_pct: rem_clamped,
        estimated_total_usd,
        estimated_remaining_usd,
    })
}

/// Keep the parser checkpoint with its byte offset, and itemized costs with the
/// original request so partial hours never need to be repriced at query time.
/// Triggers only fire for actual changes (including truncation and deduplication).
pub fn ensure_usage_ledger_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(r#"
        CREATE TABLE IF NOT EXISTS usage_sources (
            id INTEGER PRIMARY KEY, harness TEXT NOT NULL, path TEXT NOT NULL UNIQUE,
            size INTEGER NOT NULL DEFAULT 0, mtime_ms INTEGER NOT NULL DEFAULT 0,
            byte_offset INTEGER NOT NULL DEFAULT 0, last_seq INTEGER NOT NULL DEFAULT 0,
            truncated INTEGER NOT NULL DEFAULT 0, scanned_at_ms INTEGER NOT NULL DEFAULT 0,
            checkpoint TEXT
        );
        CREATE TABLE IF NOT EXISTS usage_events (
            source_id INTEGER NOT NULL REFERENCES usage_sources(id) ON DELETE CASCADE,
            native_session TEXT NOT NULL, seq INTEGER NOT NULL, ts_ms INTEGER NOT NULL,
            harness TEXT NOT NULL, machine TEXT NOT NULL DEFAULT 'local',
            project TEXT NOT NULL DEFAULT '', raw_model TEXT, model TEXT NOT NULL DEFAULT '',
            input_uncached INTEGER NOT NULL DEFAULT 0, cache_read INTEGER NOT NULL DEFAULT 0,
            cache_write INTEGER NOT NULL DEFAULT 0, output INTEGER NOT NULL DEFAULT 0,
            duration_ms INTEGER DEFAULT 0, cost_micros INTEGER, price_rev TEXT,
            cost_in INTEGER NOT NULL DEFAULT 0, cost_cache INTEGER NOT NULL DEFAULT 0,
            cost_out INTEGER NOT NULL DEFAULT 0, cache_saved INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (source_id, native_session, seq)
        );
        CREATE INDEX IF NOT EXISTS usage_events_ts ON usage_events(ts_ms);
        CREATE UNIQUE INDEX IF NOT EXISTS usage_native_request
            ON usage_events(machine,harness,native_session,seq);
        CREATE TABLE IF NOT EXISTS usage_hourly (
            hour_utc INTEGER NOT NULL, harness TEXT NOT NULL, machine TEXT NOT NULL,
            project TEXT NOT NULL, model TEXT NOT NULL, requests INTEGER NOT NULL,
            input_uncached INTEGER NOT NULL, cache_read INTEGER NOT NULL,
            cache_write INTEGER NOT NULL, output INTEGER NOT NULL, duration_ms INTEGER NOT NULL,
            cost_micros INTEGER NOT NULL, unpriced_requests INTEGER NOT NULL,
            cost_in INTEGER NOT NULL, cost_cache INTEGER NOT NULL, cost_out INTEGER NOT NULL,
            cache_saved INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (hour_utc,harness,machine,project,model)
        ) WITHOUT ROWID;
        CREATE TRIGGER IF NOT EXISTS usage_insert AFTER INSERT ON usage_events BEGIN
            INSERT INTO usage_hourly (hour_utc,harness,machine,project,model,requests,
                input_uncached,cache_read,cache_write,output,duration_ms,cost_micros,
                unpriced_requests,cost_in,cost_cache,cost_out,cache_saved)
            VALUES (NEW.ts_ms-((NEW.ts_ms%3600000+3600000)%3600000),
                NEW.harness,NEW.machine,NEW.project,NEW.model,1,NEW.input_uncached,
                NEW.cache_read,NEW.cache_write,NEW.output,coalesce(NEW.duration_ms,0),
                coalesce(NEW.cost_micros,0),NEW.cost_micros IS NULL,
                NEW.cost_in,NEW.cost_cache,NEW.cost_out,NEW.cache_saved)
            ON CONFLICT DO UPDATE SET requests=requests+1,
                input_uncached=input_uncached+excluded.input_uncached,
                cache_read=cache_read+excluded.cache_read,cache_write=cache_write+excluded.cache_write,
                output=output+excluded.output,duration_ms=duration_ms+excluded.duration_ms,
                cost_micros=cost_micros+excluded.cost_micros,
                unpriced_requests=unpriced_requests+excluded.unpriced_requests,
                cost_in=cost_in+excluded.cost_in,cost_cache=cost_cache+excluded.cost_cache,
                cost_out=cost_out+excluded.cost_out,cache_saved=cache_saved+excluded.cache_saved;
        END;
        CREATE TRIGGER IF NOT EXISTS usage_delete AFTER DELETE ON usage_events BEGIN
            UPDATE usage_hourly SET requests=requests-1,
                input_uncached=input_uncached-OLD.input_uncached,
                cache_read=cache_read-OLD.cache_read,cache_write=cache_write-OLD.cache_write,
                output=output-OLD.output,duration_ms=duration_ms-coalesce(OLD.duration_ms,0),
                cost_micros=cost_micros-coalesce(OLD.cost_micros,0),
                unpriced_requests=unpriced_requests-(OLD.cost_micros IS NULL),
                cost_in=cost_in-OLD.cost_in,cost_cache=cost_cache-OLD.cost_cache,
                cost_out=cost_out-OLD.cost_out,cache_saved=cache_saved-OLD.cache_saved
            WHERE hour_utc=OLD.ts_ms-((OLD.ts_ms%3600000+3600000)%3600000)
              AND harness=OLD.harness AND machine=OLD.machine AND project=OLD.project AND model=OLD.model;
            DELETE FROM usage_hourly WHERE requests=0
              AND hour_utc=OLD.ts_ms-((OLD.ts_ms%3600000+3600000)%3600000)
              AND harness=OLD.harness AND machine=OLD.machine AND project=OLD.project AND model=OLD.model;
        END;
    "#)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Tokens {
    input: u64,
    read: u64,
    write: u64,
    output: u64,
}

fn number(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| value.get(*key)?.as_u64())
}

impl Tokens {
    fn parse(v: &Value) -> Option<Self> {
        let input = number(
            v,
            &["input_tokens", "input", "inputTokens", "promptTokenCount"],
        );
        let output = number(
            v,
            &[
                "output_tokens",
                "output",
                "outputTokens",
                "candidatesTokenCount",
            ],
        );
        let read = number(
            v,
            &[
                "cached_input_tokens",
                "cache_read_tokens",
                "cacheRead",
                "cachedContentTokenCount",
            ],
        );
        let write = number(v, &["cache_write_tokens", "cacheWrite"]);
        if input.is_none() && output.is_none() && read.is_none() && write.is_none() {
            return None;
        }
        Some(Self {
            input: input.unwrap_or(0),
            output: output.unwrap_or(0),
            read: read.unwrap_or(0),
            write: write.unwrap_or(0),
        })
    }

    fn delta(self, old: Self) -> Self {
        // A context reset starts a new cumulative series.
        if self.input < old.input
            || self.read < old.read
            || self.output < old.output
            || self.write < old.write
        {
            return self;
        }
        Self {
            input: self.input - old.input,
            read: self.read - old.read,
            write: self.write - old.write,
            output: self.output - old.output,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Checkpoint {
    session: String,
    project: String,
    model: String,
    provider: Option<String>,
    cumulative: Option<Tokens>,
    price_rev: String,
    // A long record can span several bounded reads, even across scans.
    discarding_line: bool,
    skipped_line: bool,
}

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn timestamp(v: &Value) -> Option<i64> {
    [
        "timestamp",
        "ts_ms",
        "timestamp_ms",
        "created_at",
        "createdAt",
        "create_time",
        "time",
    ]
    .iter()
    .find_map(|key| {
        let t = v.get(*key)?;
        t.as_i64().or_else(|| {
            let raw = t.as_str()?;
            parse_timestamp_to_ms(raw).or_else(|| raw.parse().ok())
        })
    })
}

struct Request {
    seq: i64,
    ts: i64,
    tokens: Tokens,
    duration: u64,
}

impl Checkpoint {
    fn new(kind: HarnessKind, path: &Path, catalog: &ModelPriceCatalog) -> Self {
        let id_path = if kind == HarnessKind::Agy {
            path.ancestors().nth(3).unwrap_or(path)
        } else {
            path
        };
        let session = id_path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut project = String::new();
        if kind == HarnessKind::Pi
            && let Some(dir) = path
                .parent()
                .and_then(Path::file_name)
                .and_then(|d| d.to_str())
        {
            // Pi encodes /a/b as --a-b--. The header's original cwd takes precedence.
            project = if dir.starts_with("--") {
                dir.trim_matches('-').rsplit('-').next().unwrap_or_default()
            } else {
                dir
            }
            .to_owned();
        }
        Self {
            session,
            project,
            model: "unknown".into(),
            price_rev: catalog.source_label().into(),
            ..Self::default()
        }
    }

    fn parse(&mut self, kind: HarnessKind, v: &Value, line: i64) -> Option<Request> {
        let body = match kind {
            HarnessKind::Codex => v.get("payload"),
            HarnessKind::Pi => v.get("message"),
            HarnessKind::Agy => None,
        }
        .filter(|x| x.is_object())
        .unwrap_or(v);
        if matches!(text(v, "type"), Some("session_meta" | "session"))
            && let Some(id) = text(body, "id")
        {
            self.session = id.into();
        }
        if let Some(cwd) = text(body, "cwd").or_else(|| text(v, "cwd")) {
            self.project = cwd
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()?
                .to_owned();
        }
        let info = body.get("info").filter(|x| x.is_object()).unwrap_or(body);
        if let Some(model) = text(body, "model")
            .or_else(|| text(body, "modelId"))
            .or_else(|| text(v, "model"))
            .or_else(|| text(info, "model"))
            .or_else(|| body.pointer("/settings/model").and_then(Value::as_str))
        {
            if self.model != model {
                self.model = model.into();
                self.provider = None;
            }
        }
        if let Some(provider) = text(body, "provider").or_else(|| text(body, "model_provider")) {
            self.provider = Some(provider.into());
        }

        let ts = timestamp(v).or_else(|| timestamp(body))?;
        let seq = if kind == HarnessKind::Agy {
            v.get("step_index")
                .and_then(Value::as_i64)
                .filter(|&i| i >= 0)
                .unwrap_or(-line)
        } else {
            line
        };
        let tokens = match kind {
            HarnessKind::Codex => {
                if text(body, "type") != Some("token_count")
                    && text(v, "type") != Some("token_count")
                {
                    return None;
                }
                let mut t =
                    if let Some(total) = info.get("total_token_usage").and_then(Tokens::parse) {
                        let old = self.cumulative.replace(total);
                        if old == Some(total) {
                            return None;
                        }
                        total.delta(old.unwrap_or_default())
                    } else {
                        Tokens::parse(
                            info.get("last_token_usage")
                                .or_else(|| info.get("usage"))
                                .unwrap_or(info),
                        )?
                    };
                t.input = t.input.saturating_sub(t.read.saturating_add(t.write));
                t
            }
            HarnessKind::Pi => Tokens::parse(body.get("usage").or_else(|| v.get("usage"))?)?,
            HarnessKind::Agy => {
                let usage = v
                    .get("usage")
                    .or_else(|| v.get("usageMetadata"))
                    .unwrap_or(v);
                let mut t = Tokens::parse(usage)?;
                if usage.get("promptTokenCount").is_some() {
                    t.input = t.input.saturating_sub(t.read);
                }
                t
            }
        };
        let duration = number(body, &["duration_ms", "durationMs"])
            .or_else(|| number(v, &["duration_ms", "durationMs"]))
            .unwrap_or(0);
        Some(Request {
            seq,
            ts,
            tokens,
            duration,
        })
    }

    fn prepare_event(
        &self,
        catalog: &ModelPriceCatalog,
        kind: HarnessKind,
        req: Request,
    ) -> PreparedEvent {
        let t = req.tokens;
        let (model, inferred) = normalize_usage_model(&self.model);
        let request = PricedUsageRequest {
            model: Some(self.model.clone()),
            provider: self.provider.clone().or(inferred),
            input_tokens: t.input.saturating_add(t.read).saturating_add(t.write),
            cached_read_tokens: Some(t.read),
            cached_write_tokens: Some(t.write),
            output_tokens: t.output,
        };
        let price = catalog.estimate_requests(std::slice::from_ref(&request));
        let saved = if t.read > 0 && price.total_cost_micros.is_some() {
            catalog
                .find(&self.model, request.provider.as_deref())
                .map(|p| {
                    ((p.input - p.cache_read.unwrap_or(p.input)) * t.read as f64).round() as u64
                })
                .unwrap_or_default()
        } else {
            0
        };
        PreparedEvent {
            session: self.session.clone(),
            seq: req.seq,
            ts_ms: req.ts,
            harness: kind.code(),
            project: self.project.clone(),
            raw_model: self.model.clone(),
            model,
            input_uncached: u64_to_i64(t.input),
            cache_read: u64_to_i64(t.read),
            cache_write: u64_to_i64(t.write),
            output: u64_to_i64(t.output),
            duration_ms: u64_to_i64(req.duration),
            cost_micros: price.total_cost_micros.map(u64_to_i64),
            price_rev: self.price_rev.clone(),
            cost_in: u64_to_i64(price.input_cost_micros.unwrap_or(0)),
            cost_cache: u64_to_i64(
                price
                    .cache_read_cost_micros
                    .unwrap_or(0)
                    .saturating_add(price.cache_write_cost_micros.unwrap_or(0)),
            ),
            cost_out: u64_to_i64(price.output_cost_micros.unwrap_or(0)),
            cache_saved: u64_to_i64(saved),
        }
    }
}

struct CachedSource {
    id: i64,
    size: u64,
    mtime_ms: i64,
    byte_offset: u64,
    last_seq: i64,
    checkpoint: Option<Checkpoint>,
}

struct FileScanTask {
    kind: HarnessKind,
    path: PathBuf,
    path_str: String,
    size: u64,
    mtime_ms: i64,
    source_id: i64,
    reset: bool,
    start_offset: u64,
    start_seq: i64,
    state: Checkpoint,
}

struct PreparedEvent {
    session: String,
    seq: i64,
    ts_ms: i64,
    harness: &'static str,
    project: String,
    raw_model: String,
    model: String,
    input_uncached: i64,
    cache_read: i64,
    cache_write: i64,
    output: i64,
    duration_ms: i64,
    cost_micros: Option<i64>,
    price_rev: String,
    cost_in: i64,
    cost_cache: i64,
    cost_out: i64,
    cache_saved: i64,
}

struct FileScanOutcome {
    kind: HarnessKind,
    path_str: String,
    size: u64,
    mtime_ms: i64,
    source_id: i64,
    reset: bool,
    end_offset: u64,
    end_seq: i64,
    truncated: bool,
    state: Checkpoint,
    checkpoint_json: String,
    events: Vec<PreparedEvent>,
}

/// Zero-allocation single-pass ASCII byte pre-filter run before `serde_json::from_slice`.
/// Must never drop any line that updates `Checkpoint` (`session`/`session_meta`, `cwd`, `model`,
/// `modelId`, `provider`, `model_provider`) or emits usage tokens for the given `HarnessKind`.
fn line_may_be_relevant(kind: HarnessKind, line: &[u8]) -> bool {
    let len = line.len();
    let mut i = 0;
    while i < len {
        if line[i] == b'"' {
            let rest = &line[i + 1..];
            if rest.starts_with(b"model")
                || rest.starts_with(b"cwd\"")
                || rest.starts_with(b"provider\"")
                || rest.starts_with(b"session")
            {
                return true;
            }
            match kind {
                HarnessKind::Codex => {
                    if rest.starts_with(b"token_count") {
                        return true;
                    }
                }
                HarnessKind::Pi => {
                    if rest.starts_with(b"usage\"") {
                        return true;
                    }
                }
                HarnessKind::Agy => {
                    if rest.starts_with(b"usage")
                        || rest.starts_with(b"input")
                        || rest.starts_with(b"output")
                        || rest.starts_with(b"cache")
                        || rest.starts_with(b"promptTokenCount\"")
                        || rest.starts_with(b"candidatesTokenCount\"")
                    {
                        return true;
                    }
                }
            }
            if rest.first().is_some_and(u8::is_ascii_whitespace) {
                let trimmed = rest.trim_ascii_start();
                if trimmed.starts_with(b"session")
                    || (kind == HarnessKind::Codex && trimmed.starts_with(b"token_count"))
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Include directory junctions and other reparse points.
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn discover(
    dir: &Path,
    kind: HarnessKind,
    depth: usize,
    cancel: &AtomicBool,
    files: &mut Vec<(HarnessKind, PathBuf)>,
) {
    if depth > MAX_SCAN_DEPTH || cancel.load(Ordering::Relaxed) {
        return;
    }
    if depth == 0
        && dir
            .ancestors()
            .any(|p| fs::symlink_metadata(p).is_ok_and(|m| is_link(&m)))
    {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link(&meta) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if meta.is_dir() {
            if kind != HarnessKind::Agy
                || matches!(
                    (depth, name),
                    (0, _) | (1, ".system_generated") | (2, "logs")
                )
            {
                discover(&path, kind, depth + 1, cancel, files);
            }
        } else if meta.is_file()
            && name.ends_with(".jsonl")
            && match kind {
                HarnessKind::Codex => name.starts_with("rollout-"),
                HarnessKind::Pi => true,
                HarnessKind::Agy => depth == 3 && name == "transcript.jsonl",
            }
        {
            files.push((kind, path));
        }
    }
}

pub fn scan_local_usage_sources(
    conn: &mut Connection,
    price_catalog: &ModelPriceCatalog,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(UsageScanProgress),
) -> Result<UsageScanSummary, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(UsageScanSummary::default());
    }
    let fetched_catalog = if price_catalog.is_builtin() {
        ensure_public_pricing_catalog_cached()
    } else {
        None
    };
    let active_catalog = fetched_catalog.as_ref().unwrap_or(price_catalog);
    scan_roots(
        conn,
        &ResolvedLocalScanRoots::resolve(None),
        active_catalog,
        cancel,
        on_progress,
    )
}

fn preload_cached_sources(conn: &Connection) -> rusqlite::Result<HashMap<String, CachedSource>> {
    let mut stmt = conn.prepare(
        "SELECT path,id,size,mtime_ms,byte_offset,last_seq,checkpoint FROM usage_sources",
    )?;
    let mut rows = stmt.query([])?;
    let mut map = HashMap::new();
    while let Some(r) = rows.next()? {
        let path: String = r.get(0)?;
        let json: Option<String> = r.get(6)?;
        let checkpoint = json.and_then(|s| serde_json::from_str::<Checkpoint>(&s).ok());
        map.insert(
            path,
            CachedSource {
                id: r.get(1)?,
                size: read_u64(r, 2)?,
                mtime_ms: r.get(3)?,
                byte_offset: read_u64(r, 4)?,
                last_seq: r.get(5)?,
                checkpoint,
            },
        );
    }
    Ok(map)
}

fn scan_roots(
    conn: &mut Connection,
    roots: &ResolvedLocalScanRoots,
    catalog: &ModelPriceCatalog,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(UsageScanProgress),
) -> Result<UsageScanSummary, String> {
    ensure_usage_ledger_schema(conn).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    for (kind, dir) in [
        (HarnessKind::Codex, roots.codex_home.join("sessions")),
        (
            HarnessKind::Codex,
            roots.codex_home.join("archived_sessions"),
        ),
        (HarnessKind::Pi, roots.pi_sessions_dir.clone()),
        (HarnessKind::Agy, roots.agy_cli_root.join("brain")),
    ] {
        discover(&dir, kind, 0, cancel, &mut files);
    }
    let mut seen_paths = HashSet::with_capacity(files.len());
    files.retain(|(_, path)| seen_paths.insert(path.clone()));

    let mut cached_sources = preload_cached_sources(conn).map_err(|e| e.to_string())?;
    let total = files.len();
    let mut result = UsageScanSummary::default();
    let mut done = 0usize;
    let mut pending_batch = Vec::with_capacity(SCAN_BATCH_SIZE);

    for (kind, path) in files {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            result.skipped_files += 1;
            done += 1;
            on_progress(UsageScanProgress {
                done,
                total,
                new_events: result.new_events,
            });
            continue;
        };
        if is_link(&meta) || !meta.is_file() {
            result.skipped_files += 1;
            done += 1;
            on_progress(UsageScanProgress {
                done,
                total,
                new_events: result.new_events,
            });
            continue;
        }
        let size = meta.len();
        let mtime_ms = millis(
            meta.modified()
                .map_err(|e| format!("读取用量 {} 失败: {e}", path.display()))?,
        );
        let path_str = path.to_string_lossy().into_owned();
        let (source_id, old_size, old_mtime, old_offset, old_seq, checkpoint) =
            match cached_sources.get(&path_str) {
                Some(cached) => (
                    cached.id,
                    cached.size,
                    cached.mtime_ms,
                    cached.byte_offset,
                    cached.last_seq,
                    cached.checkpoint.as_ref(),
                ),
                None => (0, 0, 0, 0, 0, None),
            };
        let reset = size < old_size
            || old_offset > size
            || (size == old_size && mtime_ms != old_mtime)
            || checkpoint.is_none_or(|c| c.price_rev != catalog.source_label());
        if !reset && size == old_size && old_offset == size {
            result.skipped_files += 1;
            done += 1;
            on_progress(UsageScanProgress {
                done,
                total,
                new_events: result.new_events,
            });
            continue;
        }

        let (start_offset, start_seq, state) = if reset {
            (0, 0, Checkpoint::new(kind, &path, catalog))
        } else {
            (old_offset, old_seq, checkpoint.cloned().unwrap())
        };
        pending_batch.push(FileScanTask {
            kind,
            path,
            path_str,
            size,
            mtime_ms,
            source_id,
            reset,
            start_offset,
            start_seq,
            state,
        });

        if pending_batch.len() >= SCAN_BATCH_SIZE {
            let batch = std::mem::replace(&mut pending_batch, Vec::with_capacity(SCAN_BATCH_SIZE));
            let outcomes = parse_batch(batch, catalog, cancel);
            commit_batch(
                conn,
                outcomes,
                &mut cached_sources,
                cancel,
                &mut result,
                &mut done,
                total,
                on_progress,
            )?;
        }
    }

    if !pending_batch.is_empty() && !cancel.load(Ordering::Relaxed) {
        let outcomes = parse_batch(pending_batch, catalog, cancel);
        commit_batch(
            conn,
            outcomes,
            &mut cached_sources,
            cancel,
            &mut result,
            &mut done,
            total,
            on_progress,
        )?;
    }

    Ok(result)
}

fn millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn parse_batch(
    tasks: Vec<FileScanTask>,
    catalog: &ModelPriceCatalog,
    cancel: &AtomicBool,
) -> Vec<Result<Option<FileScanOutcome>, String>> {
    let len = tasks.len();
    if len <= 1 {
        return tasks
            .into_iter()
            .map(|task| parse_file_task(task, catalog, cancel))
            .collect();
    }
    let worker_count = std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(2)
        .clamp(2, MAX_SCAN_WORKERS)
        .min(len);
    let slots: Vec<Mutex<Option<FileScanTask>>> =
        tasks.into_iter().map(|t| Mutex::new(Some(t))).collect();
    let results: Vec<Mutex<Option<Result<Option<FileScanOutcome>, String>>>> =
        (0..len).map(|_| Mutex::new(None)).collect();
    let next_idx = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let slots = &slots;
            let results = &results;
            let next_idx = &next_idx;
            scope.spawn(move || {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= len {
                        break;
                    }
                    let Some(task) = slots[idx].lock().unwrap().take() else {
                        continue;
                    };
                    let outcome = parse_file_task(task, catalog, cancel);
                    *results[idx].lock().unwrap() = Some(outcome);
                }
            });
        }
    });

    results
        .into_iter()
        .map(|slot| slot.into_inner().unwrap().unwrap_or(Ok(None)))
        .collect()
}

fn parse_file_task(
    mut task: FileScanTask,
    catalog: &ModelPriceCatalog,
    cancel: &AtomicBool,
) -> Result<Option<FileScanOutcome>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let Ok(mut file) = File::open(&task.path) else {
        return Ok(None);
    };
    let mut offset = task.start_offset;
    let mut seq = task.start_seq;
    let size = task.size;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("读取用量 {} 失败: {e}", task.path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(size.saturating_sub(offset)));
    let mut line = Vec::new();
    let mut events = Vec::new();
    let limit = offset.saturating_add(MAX_SESSION_FILE_BYTES);

    while offset < size && offset < limit {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        line.clear();
        let n = reader
            .by_ref()
            .take(MAX_JSONL_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("读取用量 {} 失败: {e}", task.path.display()))?;
        if n == 0 {
            break;
        }
        if n > MAX_JSONL_LINE_BYTES || task.state.discarding_line {
            task.state.skipped_line = true;
            task.state.discarding_line = !line.ends_with(b"\n");
            offset += n as u64;
            if !task.state.discarding_line {
                seq += 1;
            }
            continue;
        }
        // Writers can pause mid-record. Never checkpoint an incomplete line.
        if !line.ends_with(b"\n") {
            break;
        }
        offset += n as u64;
        seq += 1;
        if line_may_be_relevant(task.kind, &line)
            && let Ok(v) = serde_json::from_slice::<Value>(&line)
            && let Some(req) = task.state.parse(task.kind, &v, seq)
        {
            events.push(task.state.prepare_event(catalog, task.kind, req));
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let capped = offset < size && offset >= limit;
    let checkpoint_json = serde_json::to_string(&task.state)
        .map_err(|e| format!("读取用量 {} 失败: {e}", task.path.display()))?;
    Ok(Some(FileScanOutcome {
        kind: task.kind,
        path_str: task.path_str,
        size,
        mtime_ms: task.mtime_ms,
        source_id: task.source_id,
        reset: task.reset,
        end_offset: offset,
        end_seq: seq,
        truncated: task.state.skipped_line || capped,
        state: task.state,
        checkpoint_json,
        events,
    }))
}

#[allow(clippy::too_many_arguments)]
fn commit_batch(
    conn: &mut Connection,
    outcomes: Vec<Result<Option<FileScanOutcome>, String>>,
    cached_sources: &mut HashMap<String, CachedSource>,
    cancel: &AtomicBool,
    result: &mut UsageScanSummary,
    done: &mut usize,
    total: usize,
    on_progress: &mut dyn FnMut(UsageScanProgress),
) -> Result<(), String> {
    if outcomes.is_empty() {
        return Ok(());
    }
    let mut parsed = Vec::with_capacity(outcomes.len());
    for item in outcomes {
        parsed.push(item?);
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }

    let now_ms = millis(SystemTime::now());
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut batch_counts = Vec::with_capacity(parsed.len());
    {
        let mut insert_source_stmt = tx
            .prepare("INSERT INTO usage_sources(harness,path) VALUES (?,?)")
            .map_err(|e| e.to_string())?;
        let mut delete_events_stmt = tx
            .prepare("DELETE FROM usage_events WHERE source_id=?")
            .map_err(|e| e.to_string())?;
        let mut insert_event_stmt = tx
            .prepare(
                "INSERT INTO usage_events
                (source_id,native_session,seq,ts_ms,harness,project,raw_model,model,
                input_uncached,cache_read,cache_write,output,duration_ms,cost_micros,price_rev,
                cost_in,cost_cache,cost_out,cache_saved)
                VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT DO NOTHING",
            )
            .map_err(|e| e.to_string())?;
        let mut update_source_stmt = tx
            .prepare(
                "UPDATE usage_sources SET size=?,mtime_ms=?,byte_offset=?,last_seq=?,truncated=?,
                scanned_at_ms=?,checkpoint=? WHERE id=?",
            )
            .map_err(|e| e.to_string())?;

        for outcome in parsed {
            let Some(outcome) = outcome else {
                batch_counts.push(None);
                continue;
            };
            let source_id = if outcome.source_id == 0 {
                insert_source_stmt
                    .execute(params![outcome.kind.code(), outcome.path_str])
                    .map_err(|e| format!("读取用量 {} 失败: {e}", outcome.path_str))?;
                tx.last_insert_rowid()
            } else {
                if outcome.reset {
                    delete_events_stmt
                        .execute([outcome.source_id])
                        .map_err(|e| format!("读取用量 {} 失败: {e}", outcome.path_str))?;
                }
                outcome.source_id
            };

            let mut count = 0usize;
            for ev in &outcome.events {
                count += insert_event_stmt
                    .execute(params![
                        source_id,
                        ev.session,
                        ev.seq,
                        ev.ts_ms,
                        ev.harness,
                        ev.project,
                        ev.raw_model,
                        ev.model,
                        ev.input_uncached,
                        ev.cache_read,
                        ev.cache_write,
                        ev.output,
                        ev.duration_ms,
                        ev.cost_micros,
                        ev.price_rev,
                        ev.cost_in,
                        ev.cost_cache,
                        ev.cost_out,
                        ev.cache_saved,
                    ])
                    .map_err(|e| format!("读取用量 {} 失败: {e}", outcome.path_str))?;
            }

            update_source_stmt
                .execute(params![
                    u64_to_i64(outcome.size),
                    outcome.mtime_ms,
                    u64_to_i64(outcome.end_offset),
                    outcome.end_seq,
                    outcome.truncated,
                    now_ms,
                    outcome.checkpoint_json,
                    source_id,
                ])
                .map_err(|e| format!("读取用量 {} 失败: {e}", outcome.path_str))?;

            cached_sources.insert(
                outcome.path_str,
                CachedSource {
                    id: source_id,
                    size: outcome.size,
                    mtime_ms: outcome.mtime_ms,
                    byte_offset: outcome.end_offset,
                    last_seq: outcome.end_seq,
                    checkpoint: Some(outcome.state),
                },
            );
            batch_counts.push(Some(count));
        }
    }
    tx.commit().map_err(|e| e.to_string())?;

    for item in batch_counts {
        match item {
            Some(count) => {
                result.scanned_files += 1;
                result.new_events += count;
            }
            None => {
                result.skipped_files += 1;
            }
        }
        *done += 1;
        on_progress(UsageScanProgress {
            done: *done,
            total,
            new_events: result.new_events,
        });
    }
    Ok(())
}

// Use SQLite's Gregorian calendar on shifted UTC seconds. Never depend on the
// process timezone, locale, or platform-specific localtime implementations.
fn make_buckets(conn: &Connection, q: &UsageQuery, now: i64) -> Result<Vec<UsageBucket>, String> {
    let offset = i64::from(q.tz_offset_secs) * 1000;
    let start = q.start_ms.checked_add(offset).ok_or("开始时间超出范围")?;
    let end = q.end_ms.checked_add(offset).ok_or("结束时间超出范围")?;
    let mut calendar = conn
        .prepare(
            "SELECT strftime('%Y-%m-%d',?1,'unixepoch'),
        CAST(strftime('%s',?1,'unixepoch','start of month','+1 month') AS INTEGER)",
        )
        .map_err(|e| e.to_string())?;
    let mut buckets = Vec::new();
    let mut cursor = start;
    // A non-aligned 31-day range can touch 745 clock hours. Anchor at the
    // requested minute in that case to retain both edges within 744 hours.
    let rolling = (end - 1).div_euclid(HOUR) - start.div_euclid(HOUR) >= 744;
    while cursor < end {
        let (date, next_month) = calendar
            .query_row([cursor.div_euclid(1000)], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
            })
            .map_err(|_| "日期超出日历范围".to_owned())?;
        let (next, label, full_label) = match q.precision {
            BucketPrecision::Hour => {
                let minute = cursor.rem_euclid(DAY) / 60_000;
                let minute = if rolling { minute } else { minute / 60 * 60 };
                let label = format!("{:02}:{:02}", minute / 60, minute % 60);
                let next = if rolling {
                    cursor + HOUR
                } else {
                    (cursor.div_euclid(HOUR) + 1) * HOUR
                };
                (next, label.clone(), format!("{date} {label}"))
            }
            BucketPrecision::Day => (
                (cursor.div_euclid(DAY) + 1) * DAY,
                date[date.len() - 5..].into(),
                date,
            ),
            BucketPrecision::Month => {
                let month = date[..date.len() - 3].to_string();
                (
                    next_month.ok_or("月份超出日历范围")? * 1000,
                    month.clone(),
                    month,
                )
            }
        };
        let end_ms = next - offset;
        buckets.push(UsageBucket {
            start_ms: cursor - offset,
            end_ms,
            label,
            full_label,
            partial: end_ms > now,
            agg: UsageAgg::default(),
        });
        cursor = next;
    }
    Ok(buckets)
}

#[derive(Default)]
struct Group {
    agg: UsageAgg,
    sessions: HashSet<usize>,
    harness: Option<String>,
}

impl Group {
    fn record(&mut self, session: usize, harness: &str, agg: &UsageAgg) {
        if self.agg.requests == 0 {
            self.harness = Some(harness.to_owned());
        } else if self.harness.as_deref() != Some(harness) {
            self.harness = None;
        }
        self.sessions.insert(session);
        self.agg.add(agg);
    }
}

fn row(
    key: String,
    label: String,
    subtitle: Option<String>,
    harness: Option<String>,
    agg: UsageAgg,
    totals: &UsageAgg,
) -> UsageBreakdownRow {
    UsageBreakdownRow {
        key,
        label,
        subtitle,
        harness,
        share_cost_permille: permille(agg.cost_micros, totals.cost_micros),
        share_token_permille: permille(agg.total_tokens(), totals.total_tokens()),
        all_unpriced: agg.requests > 0 && agg.unpriced_requests == agg.requests,
        agg,
    }
}

fn sort_rows(rows: &mut [UsageBreakdownRow]) {
    rows.sort_by(|a, b| {
        b.agg
            .cost_micros
            .cmp(&a.agg.cost_micros)
            .then_with(|| b.agg.total_tokens().cmp(&a.agg.total_tokens()))
            .then_with(|| a.key.cmp(&b.key))
    });
}

fn breakdown(
    groups: BTreeMap<String, Group>,
    totals: &UsageAgg,
    harness_labels: bool,
) -> Vec<UsageBreakdownRow> {
    let mut rows: Vec<_> = groups
        .into_iter()
        .map(|(key, mut group)| {
            let label = if harness_labels {
                HarnessKind::from_code(&key)
                    .map(|h| h.label().to_owned())
                    .unwrap_or_else(|| key.clone())
            } else if key.is_empty() {
                "未知".into()
            } else {
                key.clone()
            };
            group.agg.session_count = group.sessions.len() as u64;
            row(key, label, None, group.harness, group.agg, totals)
        })
        .collect();
    sort_rows(&mut rows);
    rows
}

fn read_agg(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageAgg> {
    Ok(UsageAgg {
        requests: read_u64(r, 0)?,
        input_uncached: read_u64(r, 1)?,
        cache_read: read_u64(r, 2)?,
        cache_write: read_u64(r, 3)?,
        output: read_u64(r, 4)?,
        duration_ms: read_u64(r, 5)?,
        cost_micros: read_u64(r, 6)?,
        unpriced_requests: read_u64(r, 7)?,
        cost_in_micros: read_u64(r, 8)?,
        cost_cache_micros: read_u64(r, 9)?,
        cost_out_micros: read_u64(r, 10)?,
        cache_saved_micros: read_u64(r, 11)?,
        session_count: 0,
    })
}

const FILTER_SQL: &str = " AND (?3 IS NULL OR machine=?3) AND (?4 IS NULL OR harness=?4)
    AND (?5 IS NULL OR model=?5) AND (?6 IS NULL OR project=?6)";

const EVENT_METRICS: &str =
    "1,input_uncached,cache_read,cache_write,output,coalesce(duration_ms,0),
    coalesce(cost_micros,0),cost_micros IS NULL,cost_in,cost_cache,cost_out,cache_saved";

fn previous_totals(conn: &Connection, q: &UsageQuery) -> rusqlite::Result<Option<UsageAgg>> {
    let Some(start) = q.start_ms.checked_sub(q.end_ms - q.start_ms) else {
        return Ok(None);
    };
    let f = &q.filter;
    let args = params![start, q.start_ms, f.machine, f.harness, f.model, f.project];
    let mut total = UsageAgg::default();
    let aligned = start.rem_euclid(HOUR) == 0 && q.start_ms.rem_euclid(HOUR) == 0;
    let sql = if aligned {
        format!(
            "SELECT requests,input_uncached,cache_read,cache_write,output,duration_ms,
            cost_micros,unpriced_requests,cost_in,cost_cache,cost_out,cache_saved
            FROM usage_hourly WHERE hour_utc>=?1 AND hour_utc<?2 {FILTER_SQL}"
        )
    } else {
        format!(
            "SELECT {EVENT_METRICS} FROM usage_events WHERE ts_ms>=?1 AND ts_ms<?2 {FILTER_SQL}"
        )
    };
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(args)?;
    while let Some(r) = rows.next()? {
        total.add(&read_agg(r)?);
    }
    if total.requests > 0 {
        total.session_count = conn
            .prepare(&format!(
                "SELECT count(*) FROM (
            SELECT DISTINCT machine,harness,native_session FROM usage_events
            WHERE ts_ms>=?1 AND ts_ms<?2 {FILTER_SQL})"
            ))?
            .query_row(args, |r| read_u64(r, 0))?;
    }
    Ok(Some(total))
}

pub fn query_usage_analytics(
    conn: &Connection,
    query: &UsageQuery,
    now_ms: i64,
) -> Result<UsageQueryResult, String> {
    query.validate()?;
    let buckets = make_buckets(conn, query, now_ms)?;
    // A concurrent scanner may commit between SELECTs. Keep all dimensions
    // and the comparison period on the same snapshot.
    if !conn.is_autocommit() {
        return report(conn, query, buckets).map_err(|e| e.to_string());
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let report = report(&tx, query, buckets).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(report)
}

fn report(
    conn: &Connection,
    q: &UsageQuery,
    mut buckets: Vec<UsageBucket>,
) -> rusqlite::Result<UsageQueryResult> {
    let mut machines = BTreeSet::new();
    let mut harnesses = BTreeSet::new();
    let mut models = BTreeSet::new();
    let mut projects = BTreeSet::new();
    // Choices are independent of active filters but must respect exact time bounds.
    let choices_sql = if q.start_ms.rem_euclid(HOUR) == 0 && q.end_ms.rem_euclid(HOUR) == 0 {
        "SELECT DISTINCT machine,harness,model,project FROM usage_hourly
         WHERE hour_utc>=?1 AND hour_utc<?2"
    } else {
        "SELECT DISTINCT machine,harness,model,project FROM usage_events
         WHERE ts_ms>=?1 AND ts_ms<?2"
    };
    let mut choices = conn.prepare(choices_sql)?;
    let mut choices = choices.query(params![q.start_ms, q.end_ms])?;
    while let Some(r) = choices.next()? {
        machines.insert(r.get::<_, String>(0)?);
        harnesses.insert(r.get::<_, String>(1)?);
        models.insert(r.get::<_, String>(2)?);
        projects.insert(r.get::<_, String>(3)?);
    }

    let f = &q.filter;
    let mut totals = UsageAgg::default();
    let mut unpriced = BTreeSet::new();
    let mut by_harness = BTreeMap::<String, Group>::new();
    let mut by_model = BTreeMap::<String, Group>::new();
    let mut by_project = BTreeMap::<String, Group>::new();
    let mut sessions = BTreeMap::new();
    let mut bucket_sessions = HashSet::new();
    let mut bucket_index = 0;
    // Top sessions and distinct counts need the original session IDs. Fold
    // every dimension in that same ordered index pass, even for fractional
    // timezones and ranges ending partway through a UTC hour.
    let mut stmt = conn.prepare(&format!(
        "SELECT {EVENT_METRICS},
        ts_ms,machine,harness,native_session,project,model FROM usage_events
        WHERE ts_ms>=?1 AND ts_ms<?2 {FILTER_SQL} ORDER BY ts_ms"
    ))?;
    let mut rows = stmt.query(params![
        q.start_ms, q.end_ms, f.machine, f.harness, f.model, f.project
    ])?;
    while let Some(r) = rows.next()? {
        let metrics = read_agg(r)?;
        let ts: i64 = r.get(12)?;
        let machine: String = r.get(13)?;
        let harness: String = r.get(14)?;
        let native: String = r.get(15)?;
        let project: String = r.get(16)?;
        let model: String = r.get(17)?;
        let id = sessions.len();
        let (session, agg, _) = sessions
            .entry((machine, harness.clone(), native))
            .or_insert_with(|| (id, UsageAgg::default(), project.clone()));
        agg.add(&metrics);
        agg.session_count = 1;
        totals.add(&metrics);
        while ts >= buckets[bucket_index].end_ms {
            bucket_index += 1;
            bucket_sessions.clear();
        }
        let b = &mut buckets[bucket_index].agg;
        b.add(&metrics);
        if bucket_sessions.insert(*session) {
            b.session_count += 1;
        }
        if metrics.unpriced_requests != 0 {
            unpriced.insert(model.clone());
        }
        by_harness
            .entry(harness.clone())
            .or_default()
            .record(*session, &harness, &metrics);
        by_model
            .entry(model)
            .or_default()
            .record(*session, &harness, &metrics);
        by_project
            .entry(project)
            .or_default()
            .record(*session, &harness, &metrics);
    }
    totals.session_count = sessions.len() as u64;
    let mut top_sessions: Vec<_> = sessions
        .into_iter()
        .map(|((_, harness, native), (_, agg, project))| {
            row(
                native.clone(),
                native,
                Some(project),
                Some(harness),
                agg,
                &totals,
            )
        })
        .collect();
    sort_rows(&mut top_sessions);
    top_sessions.truncate(20);
    Ok(UsageQueryResult {
        by_harness: breakdown(by_harness, &totals, true),
        by_model: breakdown(by_model, &totals, false),
        by_project: breakdown(by_project, &totals, false),
        totals,
        previous: previous_totals(conn, q)?,
        buckets,
        top_sessions,
        unpriced_models: unpriced.into_iter().collect(),
        available_machines: machines.into_iter().collect(),
        available_harnesses: harnesses.into_iter().collect(),
        available_models: models.into_iter().collect(),
        available_projects: projects.into_iter().collect(),
    })
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.into()
    }
}

pub fn export_usage_rows_csv(rows: &[UsageBreakdownRow], dimension_label: &str) -> String {
    use std::fmt::Write;
    let mut csv = format!(
        "\u{feff}{},请求数,输入,缓存读取,缓存写入,输出,总 Token,命中率(%),费用(USD),未定价请求数\r\n",
        csv_field(dimension_label)
    );
    for r in rows {
        let a = &r.agg;
        let cost = if r.all_unpriced || (a.requests > 0 && a.requests == a.unpriced_requests) {
            "未定价".to_owned()
        } else {
            let rounded = (u128::from(a.cost_micros) + 50) / 100;
            format!("{}.{:04}", rounded / 10000, rounded % 10000)
        };
        let hit = a.cache_hit_permille();
        let _ = write!(
            csv,
            "{},{},{},{},{},{},{},{}.{},{},{}\r\n",
            csv_field(&r.label),
            a.requests,
            a.input_uncached,
            a.cache_read,
            a.cache_write,
            a.output,
            a.total_tokens(),
            hit / 10,
            hit % 10,
            cost,
            a.unpriced_requests
        );
    }
    csv
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        ensure_usage_ledger_schema(&conn).unwrap();
        ensure_usage_ledger_schema(&conn).unwrap();
        conn
    }

    fn query(start_ms: i64, end_ms: i64, precision: BucketPrecision) -> UsageQuery {
        UsageQuery {
            start_ms,
            end_ms,
            precision,
            tz_offset_secs: 0,
            filter: UsageFilter::default(),
        }
    }

    fn seed(conn: &Connection) {
        conn.execute_batch("
            INSERT INTO usage_sources(id,harness,path) VALUES (1,'codex','a'),(2,'pi','b');
            INSERT INTO usage_events(source_id,native_session,seq,ts_ms,harness,machine,project,model,
                input_uncached,cache_read,cache_write,output,cost_micros) VALUES
                (1,'a',1,-1,'codex','local','x','m',1,2,0,3,17),
                (1,'a',2,0,'codex','local','x','m',20,10,1,4,100),
                (2,'b',1,1800000,'pi','local','y','unknown',5,0,0,6,NULL),
                (1,'a',3,3600000,'codex','local','x','n',7,5,0,2,11),
                (2,'b',2,7200000,'pi','local','y','excluded',1,1,1,1,1);
        ").unwrap();
    }

    #[test]
    fn hour_day_month_buckets_and_dimensions_conserve_totals() {
        let conn = db();
        seed(&conn);
        for precision in [
            BucketPrecision::Hour,
            BucketPrecision::Day,
            BucketPrecision::Month,
        ] {
            let mut q = query(0, 2 * HOUR, precision);
            q.tz_offset_secs = -1800;
            let r = query_usage_analytics(&conn, &q, 2 * HOUR).unwrap();
            let metrics = |a: &UsageAgg| (a.requests, a.total_tokens(), a.cost_micros);
            let expected = (3, 60, 111);
            assert_eq!(metrics(&r.totals), expected);
            assert_eq!(r.totals.session_count, 2);
            assert_eq!(r.previous.unwrap().cost_micros, 17);
            assert_eq!(r.buckets[0].agg.requests, 1);
            assert!(r.buckets.windows(2).all(|b| b[0].end_ms == b[1].start_ms));
            let sum = |items: Vec<&UsageAgg>| {
                items.into_iter().fold((0, 0, 0), |(n, t, c), a| {
                    (n + a.requests, t + a.total_tokens(), c + a.cost_micros)
                })
            };
            assert_eq!(sum(r.buckets.iter().map(|b| &b.agg).collect()), expected);
            for rows in [&r.by_harness, &r.by_model, &r.by_project, &r.top_sessions] {
                assert_eq!(sum(rows.iter().map(|b| &b.agg).collect()), expected);
            }
            q.filter.harness = Some("codex".into());
            let filtered = query_usage_analytics(&conn, &q, 2 * HOUR).unwrap();
            assert_eq!(metrics(&filtered.totals), (2, 49, 111));
            assert_eq!(filtered.totals.cache_hit_permille(), 357);
            assert_eq!(filtered.top_sessions[0].key, "a");
            assert!(filtered.available_harnesses.contains(&"pi".to_string()));
        }
    }

    #[test]
    fn hour_precision_rejects_spans_over_31_days_and_marks_partial_bucket() {
        let conn = db();
        let mut q = query(1, 31 * DAY + 2, BucketPrecision::Hour);
        assert!(q.validate().is_err());
        q.end_ms -= 1;
        let r = query_usage_analytics(&conn, &q, 31 * DAY).unwrap();
        assert_eq!(r.buckets.len(), 744);
        assert!(r.buckets.last().unwrap().partial);
        assert!(!r.buckets[742].partial);
        assert_eq!(r.buckets.iter().map(|b| b.agg.requests).sum::<u64>(), 0);
        q.end_ms = q.start_ms;
        assert!(q.validate().is_err());
    }

    #[test]
    fn calendar_months_include_leap_day_and_cross_year() {
        let start = parse_timestamp_to_ms("2023-12-31T23:00:00Z").unwrap();
        let end = parse_timestamp_to_ms("2024-03-01T00:00:00Z").unwrap();
        let conn = db();
        let mut q = query(start, end, BucketPrecision::Month);
        let r = query_usage_analytics(&conn, &q, end).unwrap();
        // The exclusive end at midnight on March 1 belongs to the next range.
        assert_eq!(r.buckets.len(), 3);
        assert_eq!(r.buckets[0].label, "2023-12");
        assert_eq!(r.buckets[1].label, "2024-01");
        assert_eq!(r.buckets[2].label, "2024-02");
        assert_eq!(r.buckets[2].end_ms - r.buckets[2].start_ms, 29 * DAY);
        assert_eq!(r.buckets[2].end_ms, end);

        q.end_ms += 1;
        let r = query_usage_analytics(&conn, &q, q.end_ms).unwrap();
        assert_eq!(r.buckets.len(), 4);
        assert_eq!(r.buckets[3].label, "2024-03");
        assert_eq!(r.buckets[3].start_ms, end);
    }

    struct Logs(PathBuf);
    impl Logs {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "wo082-{name}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&root).unwrap();
            Self(root.canonicalize().unwrap())
        }
        fn write(&self, path: &str, data: &str) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, data).unwrap();
            path
        }
        fn scan(&self, conn: &mut Connection) -> UsageScanSummary {
            self.scan_with_catalog(conn, &ModelPriceCatalog::builtin())
        }
        fn scan_with_catalog(
            &self,
            conn: &mut Connection,
            catalog: &ModelPriceCatalog,
        ) -> UsageScanSummary {
            let roots = ResolvedLocalScanRoots {
                codex_home: self.0.join("codex"),
                pi_sessions_dir: self.0.join("pi"),
                agy_cli_root: self.0.join("agy"),
            };
            let mut progress = Vec::new();
            let summary = scan_roots(
                conn,
                &roots,
                catalog,
                &AtomicBool::new(false),
                &mut |p| progress.push(p),
            )
            .unwrap();
            assert_eq!(
                progress.len(),
                summary.scanned_files + summary.skipped_files
            );
            assert_eq!(progress.last().unwrap().done, progress.len());
            summary
        }
    }
    impl Drop for Logs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn incremental_scan_is_idempotent_and_handles_append_and_truncation() {
        let logs = Logs::new("scan");
        let mut conn = db();
        let path = logs.write("codex/sessions/2026/rollout-a.jsonl",r#"{"type":"session_meta","payload":{"id":"native","cwd":"C:\\src\\example"}}
{"type":"turn_context","payload":{"model":"gpt-5.4"}}
{"timestamp":"1970-01-01T00:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":10}}}}
"#);
        assert_eq!(logs.scan(&mut conn).new_events, 1);
        assert_eq!(logs.scan(&mut conn).skipped_files, 1);
        let append = |data: &str| {
            fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(data.as_bytes())
                .unwrap()
        };
        append(
            r#"{"timestamp":"1970-01-01T00:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":120,"cached_input_tokens":50,"output_tokens":12}}}"#,
        );
        assert_eq!(logs.scan(&mut conn).new_events, 0);
        append("}\n");
        assert_eq!(logs.scan(&mut conn).new_events, 1);
        let read = |c: &Connection| {
            query_usage_analytics(c, &query(0, HOUR, BucketPrecision::Hour), HOUR).unwrap()
        };
        let mut full = db();
        logs.scan(&mut full);
        let r = read(&conn);
        assert_eq!(r, read(&full));
        assert_eq!(r.totals.input_uncached, 70);
        assert_eq!(r.totals.cache_read, 50);
        assert_eq!(r.totals.cost_micros, 368);
        assert_eq!(r.by_project[0].key, "example");
        assert_eq!(r.top_sessions[0].key, "native");
        fs::write(&path, "").unwrap();
        logs.scan(&mut conn);
        assert_eq!(read(&conn).totals.requests, 0);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM usage_hourly", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn unpriced_models_never_fabricate_zero_cost() {
        let logs = Logs::new("price");
        logs.write("pi/--src-demo--/a.jsonl",r#"{"timestamp":1000,"message":{"model":"mystery","usage":{"input":7,"output":9,"cacheRead":2,"cacheWrite":1}}}
"#);
        let mut conn = db();
        logs.scan(&mut conn);
        let r = query_usage_analytics(&conn, &query(0, HOUR, BucketPrecision::Day), HOUR).unwrap();
        assert_eq!(r.unpriced_models, ["mystery"]);
        assert_eq!(r.totals.unpriced_requests, 1);
        assert_eq!(r.totals.total_tokens(), 19);
        assert_eq!(r.by_project[0].key, "demo");
        assert!(r.by_model[0].all_unpriced);
        assert_eq!(
            conn.query_row("SELECT cost_micros FROM usage_events", [], |r| r
                .get::<_, Option<i64>>(0))
                .unwrap(),
            None
        );
        assert!(!export_usage_rows_csv(&r.by_model, "模型").contains("0.0000"));
    }

    #[test]
    fn agy_steps_deduplicate_and_codex_counts_cached_input_once() {
        let logs = Logs::new("formats");
        let step = r#"{"timestamp":"1970-01-01T00:01:00Z","type":"PLANNER_RESPONSE","step_index":9,"model":"gpt-6.1-terra","input_tokens":10,"cache_read_tokens":20,"cache_write_tokens":4,"output_tokens":2}"#;
        logs.write(
            "agy/brain/sid/.system_generated/logs/transcript.jsonl",
            &format!("{step}\n{step}\n"),
        );
        logs.write("codex/archived_sessions/rollout-b.jsonl",r#"{"timestamp":1000,"model":"gpt-5.4","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"cached_input_tokens":5,"output_tokens":2}}}}
"#);
        let mut conn = db();
        assert_eq!(logs.scan(&mut conn).new_events, 2);
        let r = query_usage_analytics(&conn, &query(0, HOUR, BucketPrecision::Hour), HOUR).unwrap();
        assert_eq!(r.totals.total_tokens(), 48);
        assert_eq!(r.totals.input_uncached, 15);
        assert_eq!(r.totals.cache_write, 4);
        assert_eq!(r.totals.unpriced_requests, 0);
    }

    #[test]
    fn session_top_twenty_respects_all_filters_and_falls_back_to_tokens() {
        let conn = db();
        seed(&conn);
        for i in 1..=25 {
            conn.execute(
                "INSERT INTO usage_events(source_id,native_session,seq,ts_ms,harness,
                machine,project,model,output,cost_micros)
                VALUES (2,?1,1,50,'pi','peer','demo','m',?2,?3)",
                params![format!("s{i}"), i, (i == 1).then_some(20)],
            )
            .unwrap();
        }
        let mut q = query(1, 100, BucketPrecision::Hour);
        q.filter = UsageFilter {
            machine: Some("peer".into()),
            harness: Some("pi".into()),
            model: Some("m".into()),
            project: Some("demo".into()),
        };
        let r = query_usage_analytics(&conn, &q, HOUR).unwrap();
        assert_eq!(r.totals.session_count, 25);
        assert_eq!(r.totals.unpriced_requests, 24);
        assert_eq!(r.available_machines, ["peer"]);
        assert_eq!(r.top_sessions.len(), 20);
        assert_eq!(r.top_sessions[0].key, "s1");
        assert_eq!(r.top_sessions[1].key, "s25");
        assert_eq!(r.top_sessions[19].key, "s7");
        assert_eq!(r.previous.unwrap().requests, 0);
    }

    #[test]
    fn oversized_line_is_skipped_without_losing_the_next_record() {
        let logs = Logs::new("long");
        let data = format!(
            "{}\n{}\n",
            "x".repeat(MAX_JSONL_LINE_BYTES + 128),
            r#"{"timestamp":1000,"model":"gpt-5.4","usage":{"input":7,"output":9}}"#
        );
        logs.write("pi/--demo--/a.jsonl", &data);
        let mut conn = db();
        assert_eq!(logs.scan(&mut conn).new_events, 1);
        assert_eq!(logs.scan(&mut conn).skipped_files, 1);
        assert!(
            conn.query_row("SELECT truncated FROM usage_sources", [], |r| r
                .get::<_, bool>(0))
                .unwrap()
        );
    }

    #[test]
    fn csv_export_includes_bom_and_escapes_commas_and_quotes() {
        let conn = db();
        seed(&conn);
        let mut r =
            query_usage_analytics(&conn, &query(0, HOUR, BucketPrecision::Hour), HOUR).unwrap();
        r.by_model[0].label = "m,\"abc\"\r\nx".into();
        let csv = export_usage_rows_csv(&r.by_model, "模型,名称");
        assert!(csv.starts_with("\u{feff}\"模型,名称\""));
        assert!(csv.contains("未定价请求数"));
        assert!(csv.contains("\"m,\"\"abc\"\"\r\nx\""));
        assert!(csv.contains("0.0001"));
    }

    #[test]
    fn batched_parallel_scan_matches_incremental_truncation_and_price_rev_recalculation() {
        let logs = Logs::new("batch_parallel");
        let mut codex_append_path = PathBuf::new();
        let mut pi_truncate_path = PathBuf::new();

        // Create 70 files (> SCAN_BATCH_SIZE = 64) across all three harnesses to exercise
        // multi-batch commits and parallel worker threads.
        for i in 0..70usize {
            match i % 3 {
                0 => {
                    let p = logs.write(
                        &format!("codex/sessions/2026/rollout-{i:03}.jsonl"),
                        &format!(
                            concat!(
                                r#"{{"type":"session_meta","payload":{{"id":"codex-{i}","cwd":"C:\\work\\proj-a"}}}}"#,
                                "\n",
                                r#"{{"type":"response_item","payload":{{"text":"irrelevant noise payload without keywords"}}}}"#,
                                "\n",
                                r#"{{"type":"turn_context","payload":{{"model":"gpt-5.4"}}}}"#,
                                "\n",
                                r#"{{"timestamp":1000,"payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10}}}}}}}}"#,
                                "\n"
                            ),
                            i = i,
                        ),
                    );
                    if i == 0 {
                        codex_append_path = p;
                    }
                }
                1 => {
                    let p = logs.write(
                        &format!("pi/--work-proj-b--/s-{i:03}.jsonl"),
                        concat!(
                            r#"{"type":"assistant_chunk","text":"noise line"}"#,
                            "\n",
                            r#"{"timestamp":2000,"message":{"model":"mystery-batch-model","usage":{"input":40,"output":20,"cacheRead":10,"cacheWrite":0}}}"#,
                            "\n"
                        ),
                    );
                    if i == 1 {
                        pi_truncate_path = p;
                    }
                }
                _ => {
                    logs.write(
                        &format!("agy/brain/sid-{i:03}/.system_generated/logs/transcript.jsonl"),
                        concat!(
                            r#"{"type":"UI_EVENT","note":"noise"}"#,
                            "\n",
                            r#"{"timestamp":3000,"step_index":1,"model":"gpt-5.4","promptTokenCount":60,"cachedContentTokenCount":10,"candidatesTokenCount":15}"#,
                            "\n"
                        ),
                    );
                }
            }
        }

        let mut conn = db();
        let first = logs.scan(&mut conn);
        assert_eq!(first.scanned_files, 70);
        assert_eq!(first.skipped_files, 0);
        assert_eq!(first.new_events, 70);

        // Second scan must O(1) skip every unchanged file.
        let second = logs.scan(&mut conn);
        assert_eq!(second.scanned_files, 0);
        assert_eq!(second.skipped_files, 70);
        assert_eq!(second.new_events, 0);

        let before = query_usage_analytics(&conn, &query(0, HOUR, BucketPrecision::Hour), HOUR)
            .unwrap();
        assert_eq!(before.totals.requests, 70);
        assert_eq!(before.unpriced_models, vec!["mystery-batch-model"]);

        // Append to one Codex file and truncate one Pi file.
        fs::OpenOptions::new()
            .append(true)
            .open(&codex_append_path)
            .unwrap()
            .write_all(
                br#"{"timestamp":4000,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"cached_input_tokens":30,"output_tokens":20}}}}
"#,
            )
            .unwrap();
        fs::write(&pi_truncate_path, "").unwrap();

        let third = logs.scan(&mut conn);
        assert_eq!(third.scanned_files, 2);
        assert_eq!(third.skipped_files, 68);
        assert_eq!(third.new_events, 1);

        // Compare incremental result against a fresh full scan into a brand-new DB.
        let mut fresh = db();
        logs.scan(&mut fresh);
        let inc_report =
            query_usage_analytics(&conn, &query(0, HOUR, BucketPrecision::Hour), HOUR).unwrap();
        let fresh_report =
            query_usage_analytics(&fresh, &query(0, HOUR, BucketPrecision::Hour), HOUR).unwrap();
        assert_eq!(inc_report, fresh_report);
        assert_eq!(inc_report.totals.requests, 70);

        // Changing price_rev must trigger full repricing and price previously unpriced models.
        let updated_catalog = ModelPriceCatalog::from_models_dev_json(
            r#"{
                "providers": {
                    "custom": {
                        "mystery-batch-model": [2.0, 8.0, 0.2, null, true]
                    }
                }
            }"#,
            "models-dev.json",
        )
        .unwrap();
        let repriced_scan = logs.scan_with_catalog(&mut conn, &updated_catalog);
        assert_eq!(repriced_scan.scanned_files, 70);
        assert_eq!(repriced_scan.skipped_files, 0);
        assert_eq!(repriced_scan.new_events, 70);

        let repriced_report =
            query_usage_analytics(&conn, &query(0, HOUR, BucketPrecision::Hour), HOUR).unwrap();
        assert!(repriced_report.unpriced_models.is_empty());
        assert_eq!(repriced_report.totals.unpriced_requests, 0);
        assert!(repriced_report.totals.cost_micros > inc_report.totals.cost_micros);

        // Re-scanning with the same updated catalog must O(1) skip all 70 files again.
        let stable = logs.scan_with_catalog(&mut conn, &updated_catalog);
        assert_eq!(stable.scanned_files, 0);
        assert_eq!(stable.skipped_files, 70);
    }

    #[test]
    fn byte_prefilter_retains_all_codex_pi_and_agy_relevant_lines() {
        for line in [
            br#"{"type":"session_meta","payload":{"id":"s1"}}"#.as_slice(),
            br#"{"type":"session","id":"s2"}"#.as_slice(),
            br#"{"payload":{"cwd":"C:\\repo\\demo"}}"#.as_slice(),
            br#"{"payload":{"model":"gpt-5.4"}}"#.as_slice(),
            br#"{"payload":{"modelId":"gpt-5.4"}}"#.as_slice(),
            br#"{"payload":{"provider":"openai"}}"#.as_slice(),
            br#"{"payload":{"model_provider":"openai"}}"#.as_slice(),
            br#"{"payload":{"type":"token_count","info":{"usage":{"input_tokens":1}}}}"#.as_slice(),
            br#"{"payload":{"type":" token_count ","info":{}}}"#.as_slice(),
        ] {
            assert!(
                line_may_be_relevant(HarnessKind::Codex, line),
                "codex prefilter missed: {}",
                String::from_utf8_lossy(line)
            );
        }
        assert!(!line_may_be_relevant(
            HarnessKind::Codex,
            br#"{"type":"response_item","payload":{"text":"hello world 12345"}}"#
        ));

        for line in [
            br#"{"type":"session","id":"p1"}"#.as_slice(),
            br#"{"cwd":"/home/dev/app"}"#.as_slice(),
            br#"{"message":{"model":"claude-sonnet-4-6"}}"#.as_slice(),
            br#"{"message":{"provider":"anthropic"}}"#.as_slice(),
            br#"{"timestamp":1000,"message":{"usage":{"input":1,"output":2}}}"#.as_slice(),
        ] {
            assert!(
                line_may_be_relevant(HarnessKind::Pi, line),
                "pi prefilter missed: {}",
                String::from_utf8_lossy(line)
            );
        }
        assert!(!line_may_be_relevant(
            HarnessKind::Pi,
            br#"{"type":"message_delta","text":"plain text"}"#
        ));

        for line in [
            br#"{"type":"session","id":"a1"}"#.as_slice(),
            br#"{"cwd":"/tmp/agy"}"#.as_slice(),
            br#"{"model":"gemini-2.5-pro"}"#.as_slice(),
            br#"{"provider":"google"}"#.as_slice(),
            br#"{"usage":{"input":1}}"#.as_slice(),
            br#"{"usageMetadata":{"promptTokenCount":5}}"#.as_slice(),
            br#"{"timestamp":1,"input_tokens":1}"#.as_slice(),
            br#"{"timestamp":1,"input":1}"#.as_slice(),
            br#"{"timestamp":1,"inputTokens":1}"#.as_slice(),
            br#"{"timestamp":1,"promptTokenCount":1}"#.as_slice(),
            br#"{"timestamp":1,"output_tokens":1}"#.as_slice(),
            br#"{"timestamp":1,"output":1}"#.as_slice(),
            br#"{"timestamp":1,"outputTokens":1}"#.as_slice(),
            br#"{"timestamp":1,"candidatesTokenCount":1}"#.as_slice(),
            br#"{"timestamp":1,"cached_input_tokens":1}"#.as_slice(),
            br#"{"timestamp":1,"cache_read_tokens":1}"#.as_slice(),
            br#"{"timestamp":1,"cacheRead":1}"#.as_slice(),
            br#"{"timestamp":1,"cachedContentTokenCount":1}"#.as_slice(),
            br#"{"timestamp":1,"cache_write_tokens":1}"#.as_slice(),
            br#"{"timestamp":1,"cacheWrite":1}"#.as_slice(),
        ] {
            assert!(
                line_may_be_relevant(HarnessKind::Agy, line),
                "agy prefilter missed: {}",
                String::from_utf8_lossy(line)
            );
        }
        assert!(!line_may_be_relevant(
            HarnessKind::Agy,
            br#"{"type":"TOOL_STDOUT","content":"ok"}"#
        ));
    }
}
