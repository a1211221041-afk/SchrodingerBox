//! SQLite local persistence layer for M1-02 (`rusqlite` bundled, WAL + foreign keys).
//!
//! Persists:
//! - Local workspace `projects`
//! - `threads` (including `native_session_id`, `harness`, per-thread `model_id` / `thinking_level`,
//!   run state, pending interaction index, and turn metrics)
//! - `transcript_items` with monotonic per-thread `item_seq` for tail loading and upward `before_seq` pagination
//! - `payload_blobs` for out-of-line large command outputs and unified Diffs with on-demand byte/line slicing
//! - `event_journal` for incremental event persistence
//! - `drafts` keyed by thread ID (or empty string `""` for the centered empty-state composer)

pub mod peer_grants;
pub mod schema;
pub mod search;

pub use peer_grants::{
    CreatePeerInviteParams, PeerInviteRecord, PeerInviteStatus, RedeemPeerInviteParams,
};

use search::{escape_like_pattern, insert_transcript_fts_with_stmt, sync_transcript_fts_row};

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::delegation::DelegationPhase;
use crate::model::{
    AgySlashCommand, ArchivedThreadRecord, DEFAULT_TRANSCRIPT_PAGE_SIZE, DraftAnnotation,
    DraftPayload, ForkMode, HarnessDefaultConfig, HarnessKind, ImageAttachment,
    InitialStoreSnapshot, InteractionPayload, InteractionResolution, LongSessionPolicyConfig,
    MIN_INITIAL_TRANSCRIPT_ITEMS, PayloadBlobKind,
    PayloadBlobMeta, PayloadSlice, PayloadSliceRange, PendingInteractionRef,
    PinnedMessageCandidate, SequencedTranscriptItem, SlashPromptTemplate, StopTurnOutcome,
    SubmitOrigin, ThinkingLevel, ThreadForkInfo, ThreadPromptAnchor, ThreadReference,
    ThreadRunState, ThreadSummary, ThreadWorktreeInfo, ToolPayload, ToolStatus, TranscriptItem,
    TranscriptPage, TurnMetrics, UNCATEGORIZED_WORKSPACE_ID, UNCATEGORIZED_WORKSPACE_NAME,
    UnifiedDiffFile, WorkspaceProject, WorktreePolicy, attachments_dir_for_db_path,
    build_prompt_anchors_from_items, compact_pinned_message_preview,
    decode_draft_attachments_with_files_json, default_uncategorized_workspace_dir,
    detect_unity_project, encode_draft_attachments_with_files_json, format_fork_thread_title,
    is_draft_attachments_json_empty, is_uncategorized_workspace_id,
    is_user_or_parent_prompt_item, normalize_agy_slash_commands, normalize_slash_command_name,
    snap_to_char_boundary, validate_image_attachments_batch,
};
use crate::peer::{
    AuthorizedSharedWorkspace, PairedPeerRecord, SharedWorkspaceRecord, normalize_sha256_hex,
    sha256_hex,
};

/// Maximum inline byte budget for tool command output / text / diff previews inside `transcript_items`.
/// Payloads exceeding this threshold are automatically stored in `payload_blobs` for on-demand slicing.
pub const INLINE_PAYLOAD_PREVIEW_BYTES: usize = 8 * 1024;

/// Preference key in `app_preferences` controlling optional close-to-tray background host mode (`M5-04`).
pub const PREF_BACKGROUND_HOST_MODE: &str = "background_host_mode";
/// Preference key in `app_preferences` storing the local host's default cloud Relay WSS URL (`M7-03`).
pub const PREF_PEER_RELAY_URL: &str = "peer_relay_url";
/// Preference key prefix in `app_preferences` storing workspace-cached `agy` slash commands (`V3-10`).
pub const PREF_AGY_WORKSPACE_COMMANDS_PREFIX: &str = "agy_workspace_commands:";
/// Preference key in `app_preferences` storing user-authored local `/` 3-field prompt templates (`V3-10`).
pub const PREF_SLASH_PROMPT_TEMPLATES: &str = "slash_prompt_templates";
/// Preference key in `app_preferences` storing per-harness default model & thinking level (`WO-012`).
pub const PREF_HARNESS_DEFAULTS: &str = "harness_defaults";
/// Preference key in `app_preferences` storing the long-session auto-maintenance policy (`WO-125`).
pub const PREF_LONG_SESSION_POLICY_JSON: &str = "long_session_policy_json";
/// Preference key in `app_preferences` storing sorted unique local thread IDs with long-session
/// auto-maintenance enabled (`WO-127`).
pub const PREF_LONG_SESSION_ENABLED_THREADS_JSON: &str = "long_session_enabled_threads_json";

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Error returned by [`WorkbenchDb`] SQLite operations.
#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    Io(std::io::Error),
    InvalidInput(String),
    NotFound(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(err) => write!(f, "sqlite error: {err}"),
            Self::Json(err) => write!(f, "json serialization error: {err}"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl From<std::io::Error> for StoreError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

/// One row read back from `event_journal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub seq: i64,
    pub thread_id: Option<String>,
    pub event_type: String,
    pub payload_json: String,
    pub created_at_ms: i64,
}

/// Parent-child lineage metadata persisted on `threads` since SQLite Schema v4 (`M4-02`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ThreadLineage {
    pub parent_thread_id: Option<String>,
    pub delegation_request_id: Option<String>,
}

/// Resolved target user message metadata for `agy` edit-rollback-rerun (`WO-029`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyRollbackTargetInfo {
    /// Persisted `item_seq` of the target `UserMessage` (inclusive truncation boundary).
    pub target_item_seq: i64,
    /// Number of non-empty sent `UserMessage` items strictly before `target_item_seq`.
    pub keep_user_turns_before: usize,
    /// Whether the target `UserMessage` itself is a `[workbench thread watch]` wake prompt.
    pub target_is_watch_wake: bool,
}

/// Versioned draft row persisted in `drafts` since SQLite Schema v4 (`M4-02`/`M4-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftRecord {
    pub draft_key: String,
    pub text: String,
    pub version: i64,
    pub references_json: String,
    pub updated_at_ms: i64,
}

/// Finalized assistant message returned by `thread read --view result` (`M4-09` / `V3-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReadResultItem {
    pub item_seq: i64,
    pub item_id: String,
    pub content: String,
    #[serde(default)]
    pub content_sha256: String,
    pub timestamp: String,
    pub byte_len: usize,
    #[serde(default)]
    pub full_byte_len: usize,
    pub truncated: bool,
}

/// Output of [`WorkbenchDb::read_thread_result`] (`M4-09`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReadResultView {
    pub latest_seq: Option<i64>,
    pub max_bytes: usize,
    pub result: Option<ThreadReadResultItem>,
}

/// Pinned single user or finalized assistant message returned by [`WorkbenchDb::read_thread_item_at_seq`] (`V3-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReadPinnedItem {
    pub item_seq: i64,
    pub item_id: String,
    pub role: String,
    pub content: String,
    pub content_sha256: String,
    pub timestamp: String,
    pub byte_len: usize,
    pub full_byte_len: usize,
    pub truncated: bool,
}

/// Output of [`WorkbenchDb::read_thread_item_at_seq`] (`V3-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReadPinnedView {
    pub requested_seq: i64,
    pub latest_seq: Option<i64>,
    pub max_bytes: usize,
    pub item: Option<ThreadReadPinnedItem>,
}

/// Single user or finalized assistant message returned by `thread read --view messages` (`M4-09` / `V3-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReadMessageItem {
    pub item_seq: i64,
    pub item_id: String,
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub content_sha256: String,
    pub timestamp: String,
    pub byte_len: usize,
    #[serde(default)]
    pub full_byte_len: usize,
    pub truncated: bool,
}

/// Output of [`WorkbenchDb::read_thread_messages`] using `item_seq` cursor + strict byte budget (`M4-09`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadReadMessagesView {
    pub earliest_seq: Option<i64>,
    pub latest_seq: Option<i64>,
    pub next_before_seq: Option<i64>,
    pub next_after_seq: Option<i64>,
    pub has_more: bool,
    pub total_bytes: usize,
    pub max_bytes: usize,
    pub truncated: bool,
    pub messages: Vec<ThreadReadMessageItem>,
}

/// Action requested against a pending interaction card stored in SQLite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractionResolveAction {
    Approval {
        approved: bool,
        note: Option<String>,
    },
    Question {
        selected_options: Vec<String>,
        free_text: Option<String>,
    },
    MultiQuestion {
        answers: Vec<crate::model::QuestionPromptAnswer>,
    },
    CancelQuestion,
    /// Automatically settles any pending interaction (approval or question) with an audit reason.
    Settle {
        reason: String,
    },
}

/// Current Unix epoch time in milliseconds.
pub fn unix_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Formats a concise human-readable relative timestamp label for sidebar metadata rows.
pub fn format_relative_time_label(updated_at_ms: i64, now_ms: i64) -> String {
    let diff_secs = now_ms.saturating_sub(updated_at_ms) / 1000;
    if diff_secs < 60 {
        "刚刚".to_string()
    } else if diff_secs < 3600 {
        format!("{} 分钟前", diff_secs / 60)
    } else if diff_secs < 86_400 {
        format!("{} 小时前", diff_secs / 3600)
    } else {
        format!("{} 天前", diff_secs / 86_400)
    }
}

#[cfg(unix)]
fn calendar_parts_for_epoch_ms(epoch_ms: i64) -> Option<(i32, u32, u32, u32, u32)> {
    let secs = epoch_ms.div_euclid(1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return None;
    }
    Some((
        tm.tm_year + 1900,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
    ))
}

#[cfg(windows)]
fn calendar_parts_for_epoch_ms(epoch_ms: i64) -> Option<(i32, u32, u32, u32, u32)> {
    use std::ffi::c_void;
    use std::ptr::null;

    #[repr(C)]
    struct WinFileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct WinSystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(
            lp_file_time: *const WinFileTime,
            lp_system_time: *mut WinSystemTime,
        ) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            lp_time_zone_information: *const c_void,
            lp_universal_time: *const WinSystemTime,
            lp_local_time: *mut WinSystemTime,
        ) -> i32;
    }

    const UNIX_TO_WINDOWS_EPOCH_MS: i128 = 11_644_473_600_000;
    let win_ms = i128::from(epoch_ms) + UNIX_TO_WINDOWS_EPOCH_MS;
    if win_ms < 0 {
        return None;
    }
    let ticks = u64::try_from(win_ms.checked_mul(10_000)?).ok()?;
    let ft = WinFileTime {
        dw_low_date_time: (ticks & 0xFFFF_FFFF) as u32,
        dw_high_date_time: (ticks >> 32) as u32,
    };
    let mut utc_st = WinSystemTime::default();
    let mut local_st = WinSystemTime::default();
    // SAFETY: `ft`, `utc_st`, and `local_st` are valid stack structs; null TZ uses current local TZ.
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc_st) == 0 {
            return None;
        }
        if SystemTimeToTzSpecificLocalTime(null(), &utc_st, &mut local_st) == 0 {
            return None;
        }
    }
    Some((
        i32::from(local_st.year),
        u32::from(local_st.month),
        u32::from(local_st.day),
        u32::from(local_st.hour),
        u32::from(local_st.minute),
    ))
}

#[cfg(not(any(unix, windows)))]
fn calendar_parts_for_epoch_ms(epoch_ms: i64) -> Option<(i32, u32, u32, u32, u32)> {
    let secs = epoch_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = (sod / 3600) as u32;
    let min = ((sod % 3600) / 60) as u32;
    // Howard Hinnant civil-from-days algorithm (UTC fallback on non-Unix).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    Some((year, m, d, hour, min))
}

/// Formats a transcript message timestamp from its persisted `created_at_ms`:
/// - Same local calendar day as `now_ms`: `HH:MM`
/// - Same year, different day: `MM-DD HH:MM`
/// - Different year: `YYYY-MM-DD HH:MM`
pub fn format_transcript_timestamp_label(created_at_ms: i64, now_ms: i64) -> String {
    if created_at_ms <= 0 {
        return format_relative_time_label(created_at_ms, now_ms);
    }
    let Some((y, m, d, hh, mm)) = calendar_parts_for_epoch_ms(created_at_ms) else {
        return format_relative_time_label(created_at_ms, now_ms);
    };
    if let Some((ny, nm, nd, _, _)) = calendar_parts_for_epoch_ms(now_ms) {
        if y == ny && m == nm && d == nd {
            return format!("{hh:02}:{mm:02}");
        }
        if y == ny {
            return format!("{m:02}-{d:02} {hh:02}:{mm:02}");
        }
    }
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Replaces legacy hardcoded `"刚刚"` / empty placeholder timestamps with the real formatted
/// `created_at_ms` stored in `transcript_items`, while preserving explicit custom labels.
fn hydrate_transcript_item_timestamp(
    mut item: TranscriptItem,
    created_at_ms: i64,
    now_ms: i64,
) -> TranscriptItem {
    if created_at_ms <= 0 {
        return item;
    }
    let should_replace = |ts: &str| {
        let trimmed = ts.trim();
        trimmed.is_empty() || trimmed == "刚刚"
    };
    match &mut item {
        TranscriptItem::UserMessage { timestamp, .. }
        | TranscriptItem::AssistantMessage { timestamp, .. }
        | TranscriptItem::SystemNotice { timestamp, .. } => {
            if should_replace(timestamp) {
                *timestamp = format_transcript_timestamp_label(created_at_ms, now_ms);
            }
        }
        TranscriptItem::ToolCall(_) | TranscriptItem::Interaction { .. } => {}
    }
    item
}

fn parse_transcript_item_with_timestamp(
    payload_json: &str,
    created_at_ms: i64,
    now_ms: i64,
) -> Result<TranscriptItem, serde_json::Error> {
    let item: TranscriptItem = serde_json::from_str(payload_json)?;
    Ok(hydrate_transcript_item_timestamp(item, created_at_ms, now_ms))
}

fn next_unique_id(prefix: &str, now_ms: i64) -> String {
    let n = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{now_ms:x}-{n}")
}

fn clone_transcript_item_with_id(item: &TranscriptItem, new_id: String) -> TranscriptItem {
    match item {
        TranscriptItem::UserMessage {
            content,
            timestamp,
            references,
            annotations,
            images,
            ..
        } => TranscriptItem::UserMessage {
            id: new_id,
            content: content.clone(),
            timestamp: timestamp.clone(),
            references: references.clone(),
            annotations: annotations.clone(),
            images: images.clone(),
        },
        TranscriptItem::AssistantMessage {
            content,
            timestamp,
            is_streaming,
            ..
        } => TranscriptItem::assistant(new_id, content.clone(), timestamp.clone(), *is_streaming),
        TranscriptItem::ToolCall(rec) => {
            let mut cloned = rec.clone();
            cloned.id = new_id;
            TranscriptItem::ToolCall(cloned)
        }
        TranscriptItem::Interaction { card, .. } => TranscriptItem::Interaction {
            item_id: new_id,
            card: card.clone(),
        },
        TranscriptItem::SystemNotice {
            content, timestamp, ..
        } => TranscriptItem::SystemNotice {
            id: new_id,
            content: content.clone(),
            timestamp: timestamp.clone(),
        },
    }
}

type RawPairedPeerRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    i64,
    i64,
    i64,
);

fn decode_paired_peer_row(row: RawPairedPeerRow) -> Result<PairedPeerRecord, StoreError> {
    let (
        host_id,
        display_name,
        cert_sha256,
        endpoints_json,
        relay_url,
        paired_at_ms,
        revoked_int,
        updated_at_ms,
    ) = row;
    let endpoints: Vec<String> = serde_json::from_str(&endpoints_json)?;
    Ok(PairedPeerRecord {
        host_id,
        display_name,
        cert_sha256,
        endpoints,
        relay_url,
        paired_at_ms,
        revoked: revoked_int != 0,
        updated_at_ms,
    })
}

fn validate_shared_workspace_id(raw: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(StoreError::InvalidInput(
            "shared_workspace_id must be between 1 and 128 characters".into(),
        ));
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains(':')
        || trimmed.starts_with('.')
        || trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(StoreError::InvalidInput(format!(
            "shared_workspace_id '{trimmed}' must be an opaque ID without path characters"
        )));
    }
    Ok(trimmed.to_string())
}

/// Single-owner SQLite database handle managed by the dedicated `CoreRuntime` background thread.
pub struct WorkbenchDb {
    conn: Connection,
    journal_mode: String,
    schema_version: i64,
    attachments_dir: PathBuf,
}

/// Paginated thread summaries strictly scoped to enabled shared workspaces (`M6-04`/`M6-05`).
#[derive(Debug, Clone)]
pub struct SharedWorkspaceThreadsPage {
    pub threads: Vec<(String, ThreadSummary)>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// Per-workspace active (non-archived) thread counts queried from SQLite (`WO-112`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkspaceThreadCounts {
    /// All active (non-archived) threads in the workspace (roots + descendants).
    pub total_threads: usize,
    /// Active (non-archived) root threads in the workspace (matching sidebar family roots).
    pub root_threads: usize,
}

impl WorkbenchDb {
    /// Opens an existing file-backed SQLite database in read-only mode without running migrations
    /// or creating missing files, safe for concurrent WAL background readers (`WO-112`).
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch("PRAGMA busy_timeout = 1500; PRAGMA query_only = ON;")?;
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
            .unwrap_or_else(|_| "unknown".to_string());
        let schema_version: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let attachments_dir = attachments_dir_for_db_path(path);
        Ok(Self {
            conn,
            journal_mode,
            schema_version,
            attachments_dir,
        })
    }

    /// Opens (or creates) a file-backed SQLite database, creating parent directories if missing,
    /// enabling WAL mode + foreign keys, and applying pending schema migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        let journal_mode = schema::apply_pragmas(&conn)?;
        let schema_version = schema::migrate(&mut conn, unix_epoch_ms())?;
        let attachments_dir = attachments_dir_for_db_path(path);
        Ok(Self {
            conn,
            journal_mode,
            schema_version,
            attachments_dir,
        })
    }

    /// Opens an isolated in-memory SQLite database with full schema migrations applied.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-mem-attachments-{}-{seq}",
            std::process::id()
        ));
        Self::open_in_memory_with_attachments_dir(dir)
    }

    /// Opens an isolated in-memory SQLite database backed by an explicit local `attachments/` dir.
    pub fn open_in_memory_with_attachments_dir(
        attachments_dir: impl AsRef<Path>,
    ) -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory()?;
        let journal_mode = schema::apply_pragmas(&conn)?;
        let schema_version = schema::migrate(&mut conn, unix_epoch_ms())?;
        Ok(Self {
            conn,
            journal_mode,
            schema_version,
            attachments_dir: attachments_dir.as_ref().to_path_buf(),
        })
    }

    pub fn journal_mode(&self) -> &str {
        &self.journal_mode
    }

    pub fn schema_version(&self) -> i64 {
        self.schema_version
    }

    /// Local directory storing original image attachments and thumbnails alongside the database.
    pub fn attachments_dir(&self) -> &Path {
        &self.attachments_dir
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub(crate) fn next_id(prefix: &str, now_ms: i64) -> String {
        next_unique_id(prefix, now_ms)
    }

    /// Associates `thread_id` with an optional parent thread and delegation request (`Schema v4`).
    pub fn set_thread_lineage(
        &mut self,
        thread_id: &str,
        parent_thread_id: Option<&str>,
        delegation_request_id: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE threads
             SET parent_thread_id = ?1,
                 delegation_request_id = ?2,
                 updated_at_ms = ?3
             WHERE id = ?4",
            params![parent_thread_id, delegation_request_id, now_ms, thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Reads the persisted parent-child lineage columns for `thread_id` (`Schema v4`).
    pub fn get_thread_lineage(&self, thread_id: &str) -> Result<Option<ThreadLineage>, StoreError> {
        self.conn
            .query_row(
                "SELECT parent_thread_id, delegation_request_id FROM threads WHERE id = ?1",
                params![thread_id],
                |row| {
                    Ok(ThreadLineage {
                        parent_thread_id: row.get(0)?,
                        delegation_request_id: row.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Lists direct child thread IDs ordered by most recently updated first (`idx_threads_parent`).
    pub fn list_child_thread_ids(&self, parent_thread_id: &str) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id
             FROM threads
             WHERE parent_thread_id = ?1
             ORDER BY updated_at_ms DESC, id ASC",
        )?;
        let rows = stmt.query_map(params![parent_thread_id], |row| row.get(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        Ok(ids)
    }

    /// Inserts or updates a workspace project record.
    pub fn upsert_project(
        &mut self,
        project: &WorkspaceProject,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms, worktree_policy)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                path = excluded.path,
                short_badge = excluded.short_badge,
                last_active_at_ms = excluded.last_active_at_ms,
                worktree_policy = excluded.worktree_policy",
            params![
                project.id,
                project.name,
                project.path,
                project.short_badge,
                now_ms,
                project.worktree_policy.code(),
            ],
        )?;
        Ok(())
    }

    /// Opens an existing local directory project (case-insensitive path match on Windows)
    /// or creates a new project row and returns it.
    pub fn open_or_create_project(
        &mut self,
        raw_path: &str,
        now_ms: i64,
    ) -> Result<WorkspaceProject, StoreError> {
        let normalized = crate::model::normalize_local_workspace_path(raw_path);
        if normalized.is_empty() {
            return Err(StoreError::InvalidInput(
                "workspace path must not be empty".into(),
            ));
        }

        let existing: Option<(String, String, String, String, String)> = self
            .conn
            .query_row(
                "SELECT id, name, path, short_badge, worktree_policy
                 FROM projects
                 WHERE path = ?1 COLLATE NOCASE",
                params![normalized],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;

        if let Some((id, name, path, short_badge, policy_code)) = existing {
            let is_uncategorized = is_uncategorized_workspace_id(&id);
            let display_name = if is_uncategorized {
                UNCATEGORIZED_WORKSPACE_NAME.to_string()
            } else {
                name
            };
            self.conn.execute(
                "UPDATE projects SET name = ?1, last_active_at_ms = ?2 WHERE id = ?3",
                params![display_name, now_ms, id],
            )?;
            let is_unity_project = !is_uncategorized && detect_unity_project(&path);
            return Ok(WorkspaceProject {
                id,
                name: display_name,
                path,
                short_badge,
                last_active_label: "刚刚".to_string(),
                worktree_policy: WorktreePolicy::from_code(&policy_code).unwrap_or_default(),
                is_unity_project,
            });
        }

        let id = next_unique_id("ws", now_ms);
        let project = WorkspaceProject::from_local_path(id, &normalized);
        self.upsert_project(&project, now_ms)?;
        Ok(project)
    }

    /// Opens or creates the built-in「未分类」default workspace backed by
    /// [`default_uncategorized_workspace_dir`] (`WO-113`).
    pub fn open_or_create_uncategorized_project(
        &self,
        now_ms: i64,
    ) -> Result<WorkspaceProject, StoreError> {
        let dir = default_uncategorized_workspace_dir();
        self.open_or_create_uncategorized_project_at(&dir, now_ms)
    }

    /// Opens or creates the built-in「未分类」default workspace at an explicit directory path
    /// (ensuring the directory exists on disk and upserting fixed ID `ws-uncategorized`
    /// idempotently without ever inserting duplicate rows) (`WO-113`).
    pub fn open_or_create_uncategorized_project_at(
        &self,
        dir: &Path,
        now_ms: i64,
    ) -> Result<WorkspaceProject, StoreError> {
        ensure_uncategorized_project_in_conn(&self.conn, dir, now_ms)
    }

    /// Atomically migrates ALL threads (both active and archived) under `project_id` to the
    /// built-in「未分类」workspace (`ws-uncategorized`), then deletes the `projects` row in the
    /// same SQLite transaction so `ON DELETE CASCADE` never destroys chat history (`WO-118`).
    ///
    /// Strictly refuses to remove `UNCATEGORIZED_WORKSPACE_ID`.
    pub fn remove_workspace_migrate_to_uncategorized(
        &mut self,
        project_id: &str,
        now_ms: i64,
    ) -> Result<(usize, Vec<WorkspaceProject>), StoreError> {
        let dir = default_uncategorized_workspace_dir();
        self.remove_workspace_migrate_to_uncategorized_at(project_id, &dir, now_ms)
    }

    /// Same as [`Self::remove_workspace_migrate_to_uncategorized`] with an explicit directory for
    /// the built-in「未分类」workspace (useful for isolated tests) (`WO-118`).
    pub fn remove_workspace_migrate_to_uncategorized_at(
        &mut self,
        project_id: &str,
        uncategorized_dir: &Path,
        now_ms: i64,
    ) -> Result<(usize, Vec<WorkspaceProject>), StoreError> {
        let trimmed = project_id.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput(
                "workspace project_id must not be empty".into(),
            ));
        }
        if is_uncategorized_workspace_id(trimmed) {
            return Err(StoreError::InvalidInput(
                "不能移除内置「未分类」工作区".into(),
            ));
        }

        let exists: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM projects WHERE id = ?1",
                params![trimmed],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(StoreError::NotFound(format!(
                "workspace '{trimmed}' not found"
            )));
        }

        let tx = self.conn.transaction()?;
        let _ = ensure_uncategorized_project_in_conn(&tx, uncategorized_dir, now_ms)?;
        let migrated_threads = tx.execute(
            "UPDATE threads SET project_id = ?1 WHERE project_id = ?2",
            params![UNCATEGORIZED_WORKSPACE_ID, trimmed],
        )?;
        let _ = tx.execute(
            "UPDATE delegation_requests SET workspace_id = ?1 WHERE workspace_id = ?2",
            params![UNCATEGORIZED_WORKSPACE_ID, trimmed],
        )?;
        let _ = peer_grants::invalidate_peer_grant_workspaces_for_project_in_conn(
            &tx, trimmed, now_ms,
        )?;
        tx.execute("DELETE FROM projects WHERE id = ?1", params![trimmed])?;
        tx.commit()?;

        let projects = self.list_projects(now_ms)?;
        Ok((migrated_threads, projects))
    }

    /// Touches `last_active_at_ms` for an existing project so recently used projects stay on top.
    pub fn touch_project(&mut self, project_id: &str, now_ms: i64) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE projects SET last_active_at_ms = ?1 WHERE id = ?2",
            params![now_ms, project_id],
        )?;
        Ok(rows > 0)
    }

    /// Fetches a persisted project's local directory path by `project_id`.
    pub fn get_project_path(&self, project_id: &str) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT path FROM projects WHERE id = ?1",
                params![project_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Fetches a persisted project record by `project_id`, refreshing `is_unity_project` (`V3-07`).
    pub fn get_project(
        &self,
        project_id: &str,
        now_ms: i64,
    ) -> Result<Option<WorkspaceProject>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, name, path, short_badge, last_active_at_ms, worktree_policy
                 FROM projects
                 WHERE id = ?1",
                params![project_id],
                |row| {
                    let id: String = row.get(0)?;
                    let raw_name: String = row.get(1)?;
                    let path: String = row.get(2)?;
                    let last_active_at_ms: i64 = row.get(4)?;
                    let policy_code: String = row.get(5)?;
                    let is_uncategorized = is_uncategorized_workspace_id(&id);
                    let name = if is_uncategorized {
                        UNCATEGORIZED_WORKSPACE_NAME.to_string()
                    } else {
                        raw_name
                    };
                    let is_unity_project = !is_uncategorized && detect_unity_project(&path);
                    Ok(WorkspaceProject {
                        id,
                        name,
                        path,
                        short_badge: row.get(3)?,
                        last_active_label: format_relative_time_label(last_active_at_ms, now_ms),
                        worktree_policy: WorktreePolicy::from_code(&policy_code)
                            .unwrap_or_default(),
                        is_unity_project,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Reads the persisted [`WorktreePolicy`] for `project_id` (`Schema v9`, `V3-07`).
    pub fn get_project_worktree_policy(
        &self,
        project_id: &str,
    ) -> Result<Option<WorktreePolicy>, StoreError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT worktree_policy FROM projects WHERE id = ?1",
                params![project_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.map(|code| WorktreePolicy::from_code(&code).unwrap_or_default()))
    }

    /// Resolves the effective [`WorktreePolicy`] for any filesystem path `target_path` by checking
    /// exact matches and all registered ancestor project directories (case-insensitive on Windows,
    /// trailing separators stripped). If `target_path` itself or any registered ancestor has
    /// `WorktreePolicy::Forbid`, always returns `Some(WorktreePolicy::Forbid)` (`WO-061`).
    pub fn resolve_effective_worktree_policy_for_path(
        &self,
        target_path: &str,
    ) -> Result<Option<WorktreePolicy>, StoreError> {
        let target_variants = normalized_path_component_variants(target_path);
        if target_variants.is_empty() {
            return Ok(None);
        }
        let mut stmt = self
            .conn
            .prepare("SELECT path, worktree_policy FROM projects")?;
        let rows = stmt.query_map([], |row| {
            let path: String = row.get(0)?;
            let policy_code: String = row.get(1)?;
            Ok((
                path,
                WorktreePolicy::from_code(&policy_code).unwrap_or_default(),
            ))
        })?;

        let mut best_match: Option<(usize, WorktreePolicy)> = None;
        for row in rows {
            let (proj_path, policy) = row?;
            let proj_variants = normalized_path_component_variants(&proj_path);
            let mut matched_len: Option<usize> = None;
            for p_comps in &proj_variants {
                for t_comps in &target_variants {
                    if is_same_or_ancestor_components(p_comps, t_comps) {
                        matched_len = Some(matched_len.map_or(p_comps.len(), |m| m.max(p_comps.len())));
                    }
                }
            }
            if let Some(depth) = matched_len {
                if policy == WorktreePolicy::Forbid {
                    return Ok(Some(WorktreePolicy::Forbid));
                }
                if best_match.is_none_or(|(best_depth, _)| depth >= best_depth) {
                    best_match = Some((depth, policy));
                }
            }
        }
        Ok(best_match.map(|(_, policy)| policy))
    }

    /// Resolves the effective [`WorktreePolicy`] for `project_id`, enforcing ancestor `Forbid`
    /// inheritance across all registered ancestor project directories (`WO-061`).
    pub fn resolve_effective_worktree_policy_for_project(
        &self,
        project_id: &str,
    ) -> Result<Option<WorktreePolicy>, StoreError> {
        let own = self.get_project_worktree_policy(project_id)?;
        if own == Some(WorktreePolicy::Forbid) {
            return Ok(Some(WorktreePolicy::Forbid));
        }
        if let Some(path) = self.get_project_path(project_id)?
            && let Some(resolved) = self.resolve_effective_worktree_policy_for_path(&path)?
        {
            if resolved == WorktreePolicy::Forbid {
                return Ok(Some(WorktreePolicy::Forbid));
            }
            if own.is_none() {
                return Ok(Some(resolved));
            }
        }
        Ok(own)
    }

    /// Collects all registered `WorktreePolicy::Forbid` project directory paths related to
    /// `workspace_cwd` (exact match, registered ancestors, and registered descendant sub-projects),
    /// sorted deterministically (`WO-061`).
    pub fn collect_related_forbid_worktree_dirs(
        &self,
        workspace_cwd: &str,
    ) -> Result<Vec<String>, StoreError> {
        let ws_variants = normalized_path_component_variants(workspace_cwd);
        if ws_variants.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM projects WHERE worktree_policy = 'forbid'")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;

        let mut matched: Vec<String> = Vec::new();
        for row in rows {
            let proj_path = row?;
            let proj_variants = normalized_path_component_variants(&proj_path);
            let is_related = proj_variants.iter().any(|p_comps| {
                ws_variants.iter().any(|w_comps| {
                    is_same_or_ancestor_components(p_comps, w_comps)
                        || is_same_or_ancestor_components(w_comps, p_comps)
                })
            });
            if is_related {
                let display = crate::model::normalize_local_workspace_path(&proj_path);
                if !display.is_empty() && !matched.contains(&display) {
                    matched.push(display);
                }
            }
        }
        matched.sort();
        Ok(matched)
    }

    /// Persists a project's `worktree_policy` (`allow` / `prefer` / `forbid`) in SQLite (`V3-07`).
    pub fn set_project_worktree_policy(
        &mut self,
        project_id: &str,
        policy: WorktreePolicy,
        now_ms: i64,
    ) -> Result<WorkspaceProject, StoreError> {
        let changed = self.conn.execute(
            "UPDATE projects SET worktree_policy = ?1 WHERE id = ?2",
            params![policy.code(), project_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "project '{project_id}' not found"
            )));
        }
        self.get_project(project_id, now_ms)?
            .ok_or_else(|| StoreError::NotFound(format!("project '{project_id}' not found")))
    }

    /// Lists all persisted local workspace projects ordered by most recently active first.
    pub fn list_projects(&self, now_ms: i64) -> Result<Vec<WorkspaceProject>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, path, short_badge, last_active_at_ms, worktree_policy
             FROM projects
             ORDER BY last_active_at_ms DESC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let raw_name: String = row.get(1)?;
            let path: String = row.get(2)?;
            let last_active_at_ms: i64 = row.get(4)?;
            let policy_code: String = row.get(5)?;
            let is_uncategorized = is_uncategorized_workspace_id(&id);
            let name = if is_uncategorized {
                UNCATEGORIZED_WORKSPACE_NAME.to_string()
            } else {
                raw_name
            };
            let is_unity_project = !is_uncategorized && detect_unity_project(&path);
            Ok(WorkspaceProject {
                id,
                name,
                path,
                short_badge: row.get(3)?,
                last_active_label: format_relative_time_label(last_active_at_ms, now_ms),
                worktree_policy: WorktreePolicy::from_code(&policy_code).unwrap_or_default(),
                is_unity_project,
            })
        })?;
        let mut projects = Vec::new();
        for row in rows {
            projects.push(row?);
        }
        Ok(projects)
    }

    /// Inserts or updates a thread's metadata row (does not overwrite `transcript_items`).
    pub fn upsert_thread(
        &mut self,
        thread: &ThreadSummary,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let (status_kind, status_summary) = encode_thread_run_state(&thread.state);
        let pending_json = serde_json::to_string(&thread.pending_interactions)?;
        let pending_count = thread.pending_interactions.len() as i64;
        let updated_at_ms = if thread.updated_at_ms > 0 {
            thread.updated_at_ms
        } else {
            now_ms
        };
        let thinking_code = thread.thinking_level.map(ThinkingLevel::code);
        let turn_changes_json = serde_json::to_string(&thread.turn_changes)?;
        let has_unread_changes = if thread.has_unread_changes { 1_i64 } else { 0_i64 };

        self.conn.execute(
            "INSERT INTO threads (
                id, project_id, title, harness, native_session_id,
                model_id, thinking_level, status_kind, status_summary,
                pending_interactions_json, pending_count,
                elapsed_secs, context_used_tokens, context_window_tokens,
                created_at_ms, updated_at_ms,
                turn_changes_json, has_unread_changes,
                parent_thread_id, delegation_request_id, permission_mode
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9,
                ?10, ?11,
                ?12, ?13, ?14,
                ?15, ?16,
                ?17, ?18,
                ?19, ?20, ?21
             )
             ON CONFLICT(id) DO UPDATE SET
                project_id = excluded.project_id,
                title = excluded.title,
                harness = excluded.harness,
                native_session_id = excluded.native_session_id,
                model_id = excluded.model_id,
                thinking_level = excluded.thinking_level,
                status_kind = excluded.status_kind,
                status_summary = excluded.status_summary,
                pending_interactions_json = excluded.pending_interactions_json,
                pending_count = excluded.pending_count,
                elapsed_secs = excluded.elapsed_secs,
                context_used_tokens = excluded.context_used_tokens,
                context_window_tokens = excluded.context_window_tokens,
                updated_at_ms = excluded.updated_at_ms,
                turn_changes_json = CASE
                    WHEN excluded.turn_changes_json != '[]' THEN excluded.turn_changes_json
                    ELSE threads.turn_changes_json
                END,
                has_unread_changes = excluded.has_unread_changes,
                parent_thread_id = COALESCE(excluded.parent_thread_id, threads.parent_thread_id),
                delegation_request_id = COALESCE(excluded.delegation_request_id, threads.delegation_request_id),
                permission_mode = COALESCE(excluded.permission_mode, threads.permission_mode)",
            params![
                thread.id,
                thread.workspace_id,
                thread.title,
                thread.harness.code(),
                thread.native_session_id,
                thread.model_id,
                thinking_code,
                status_kind,
                status_summary,
                pending_json,
                pending_count,
                thread.turn_metrics.elapsed_secs.map(|v| v as i64),
                thread.turn_metrics.context_used_tokens.map(|v| v as i64),
                thread.turn_metrics.context_window_tokens.map(|v| v as i64),
                updated_at_ms,
                updated_at_ms,
                turn_changes_json,
                has_unread_changes,
                thread.parent_thread_id,
                thread.delegation_request_id,
                thread.permission_mode,
            ],
        )?;
        Ok(())
    }

    /// Creates a new thread belonging to `workspace_id` and persists it in SQLite.
    #[allow(clippy::too_many_arguments)]
    pub fn create_thread(
        &mut self,
        workspace_id: &str,
        title: &str,
        harness: HarnessKind,
        model_id: Option<&str>,
        thinking_level: Option<ThinkingLevel>,
        native_session_id: Option<&str>,
        now_ms: i64,
    ) -> Result<ThreadSummary, StoreError> {
        let trimmed_title = title.trim();
        let final_title = if trimmed_title.is_empty() {
            "新会话".to_string()
        } else {
            trimmed_title.to_string()
        };
        let explicit_model = model_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let defaults = if explicit_model.is_none() || thinking_level.is_none() {
            self.get_harness_default_config(harness)?
        } else {
            HarnessDefaultConfig::default()
        };
        let effective_model_id = explicit_model.or(defaults.model_id);
        let effective_thinking_level = thinking_level.or(defaults.thinking_level);
        let thread = ThreadSummary {
            id: next_unique_id("thr", now_ms),
            workspace_id: workspace_id.to_string(),
            title: final_title,
            harness,
            native_session_id: native_session_id.map(str::to_string),
            model_id: effective_model_id,
            thinking_level: effective_thinking_level,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".to_string(),
            updated_at_ms: now_ms,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: 0,
            earliest_loaded_seq: None,
            latest_loaded_seq: None,
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        };
        self.upsert_thread(&thread, now_ms)?;
        let _ = self.touch_project(workspace_id, now_ms);
        Ok(thread)
    }

    /// Lists thread IDs belonging to `harness` that currently appear running or have unresolved
    /// pending interactions in SQLite (used as a persistence-level safety net by the reclaim gate).
    pub fn list_active_or_pending_thread_ids_for_harness(
        &self,
        harness: HarnessKind,
    ) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id
             FROM threads
             WHERE harness = ?1
               AND archived_at_ms IS NULL
               AND (status_kind IN ('running', 'needs_attention') OR pending_count > 0)
             ORDER BY updated_at_ms DESC, id ASC",
        )?;
        let rows = stmt.query_map(params![harness.code()], |row| row.get(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        Ok(ids)
    }

    /// Fetches lightweight metadata for a single thread (without loading its transcript items).
    pub fn get_thread_metadata(
        &self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<Option<ThreadSummary>, StoreError> {
        self.conn
            .query_row(
                "SELECT
                    t.id, t.project_id, t.title, t.harness, t.native_session_id,
                    t.model_id, t.thinking_level, t.status_kind, t.status_summary,
                    t.pending_interactions_json, t.elapsed_secs,
                    t.context_used_tokens, t.context_window_tokens, t.updated_at_ms,
                    (SELECT COUNT(*) FROM transcript_items ti WHERE ti.thread_id = t.id),
                    t.has_unread_changes,
                    t.parent_thread_id,
                    t.delegation_request_id,
                    (SELECT dr.phase
                     FROM delegation_requests dr
                     WHERE (t.delegation_request_id IS NOT NULL
                            AND (dr.id = t.delegation_request_id OR dr.request_id = t.delegation_request_id))
                        OR dr.child_thread_id = t.id
                     ORDER BY dr.updated_at_ms DESC
                     LIMIT 1),
                    t.permission_mode
                 FROM threads t
                 WHERE t.id = ?1",
                params![thread_id],
                |row| parse_thread_summary_row(row, now_ms),
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Finds a local thread ID by its persisted `native_session_id`.
    pub fn find_thread_id_by_native_session(
        &self,
        native_session_id: &str,
    ) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT id FROM threads WHERE native_session_id = ?1 ORDER BY updated_at_ms DESC LIMIT 1",
                params![native_session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Finds a local thread ID strictly scoped by `(harness, native_session_id)` for idempotent import.
    pub fn find_thread_id_by_harness_and_native_session(
        &self,
        harness: HarnessKind,
        native_session_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let trimmed = native_session_id.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT id
                 FROM threads
                 WHERE harness = ?1 AND native_session_id = ?2
                 ORDER BY updated_at_ms DESC
                 LIMIT 1",
                params![harness.code(), trimmed],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Returns a map of `(harness, native_session_id) -> ImportedSessionRecord` for all persisted
    /// local threads (including archived ones) carrying a non-empty `native_session_id`.
    pub fn list_imported_native_session_map(
        &self,
    ) -> Result<
        BTreeMap<(HarnessKind, String), crate::harness::local_sessions::ImportedSessionRecord>,
        StoreError,
    > {
        let mut stmt = self.conn.prepare(
            "SELECT harness, native_session_id, id, archived_at_ms
             FROM threads
             WHERE native_session_id IS NOT NULL AND TRIM(native_session_id) != ''
             ORDER BY updated_at_ms DESC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })?;
        let mut map = BTreeMap::new();
        for row in rows {
            let (harness_code, native_sid, thread_id, archived_at_ms) = row?;
            let Some(harness) = HarnessKind::from_code(&harness_code) else {
                continue;
            };
            let trimmed_sid = native_sid.trim();
            if trimmed_sid.is_empty() {
                continue;
            }
            map.entry((harness, trimmed_sid.to_string())).or_insert(
                crate::harness::local_sessions::ImportedSessionRecord {
                    thread_id,
                    archived: archived_at_ms.is_some(),
                },
            );
        }
        Ok(map)
    }

    /// Idempotently imports one external local Harness session into SQLite inside a single
    /// atomic transaction:
    /// - Rejects empty `external_session_id`, missing/empty `workspace_path` (never silently
    ///   binds to an unrelated project), and empty `transcript_items` (never occupies the dedupe
    ///   key with a 0-message stub).
    /// - Inside one SQLite transaction: checks `(harness, external_session_id)` deduplication,
    ///   matches or creates the workspace project, inserts the thread row (with
    ///   `native_session_file` for Pi), deduplicates any duplicate `item_id`s, and writes all
    ///   transcript items + FTS5 entries so any failure rolls back completely without leaving
    ///   orphan workspaces.
    #[allow(clippy::too_many_arguments)]
    pub fn import_local_session(
        &mut self,
        item: &crate::model::LocalSessionImportItem,
        transcript_items: &[TranscriptItem],
        now_ms: i64,
    ) -> Result<Option<(ThreadSummary, Option<WorkspaceProject>)>, StoreError> {
        let external_id = item.external_session_id.trim();
        if external_id.is_empty() {
            return Err(StoreError::InvalidInput(
                "external_session_id must not be empty".into(),
            ));
        }
        let normalized_ws = crate::model::normalize_local_workspace_path(&item.workspace_path);
        if normalized_ws.is_empty() {
            return Err(StoreError::InvalidInput(
                "会话缺少有效工作区路径，无法自动归属项目".into(),
            ));
        }
        if transcript_items.is_empty() {
            return Err(StoreError::InvalidInput(
                "会话没有可导入的有效对话正文（0 条消息）".into(),
            ));
        }

        let effective_updated_ms = if item.updated_at_ms > 0 {
            item.updated_at_ms
        } else {
            now_ms
        };

        let trimmed_title = item.title.trim();
        let final_title = if trimmed_title.is_empty() {
            format!("{} 会话", item.harness.label())
        } else {
            trimmed_title.to_string()
        };
        let model_id = item
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let native_session_file = if item.harness == HarnessKind::Pi {
            item.source_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        };

        let thread_id = next_unique_id("thr", now_ms);
        let thinking_code = item.thinking_level.map(ThinkingLevel::code);

        let tx = self.conn.transaction()?;

        // 1. Atomic dedupe check strictly by `(harness, external_session_id)`.
        let existing_tid: Option<String> = tx
            .query_row(
                "SELECT id
                 FROM threads
                 WHERE harness = ?1 AND native_session_id = ?2
                 ORDER BY updated_at_ms DESC
                 LIMIT 1",
                params![item.harness.code(), external_id],
                |row| row.get(0),
            )
            .optional()?;
        if existing_tid.is_some() {
            return Ok(None);
        }

        // 2. Match existing workspace or create a new one inside the SAME transaction.
        let existing_ws_id: Option<String> = tx
            .query_row(
                "SELECT id FROM projects WHERE path = ?1 COLLATE NOCASE",
                params![normalized_ws],
                |row| row.get(0),
            )
            .optional()?;
        let (workspace_id, created_workspace) = if let Some(id) = existing_ws_id {
            (id, None)
        } else {
            let new_ws_id = next_unique_id("ws", now_ms);
            let mut project = WorkspaceProject::from_local_path(new_ws_id, &normalized_ws);
            project.is_unity_project = detect_unity_project(&project.path);
            project.last_active_label = format_relative_time_label(effective_updated_ms, now_ms);
            tx.execute(
                "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms, worktree_policy)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    project.id,
                    project.name,
                    project.path,
                    project.short_badge,
                    effective_updated_ms,
                    project.worktree_policy.code(),
                ],
            )?;
            let pid = project.id.clone();
            (pid, Some(project))
        };

        // 3. Insert thread row.
        tx.execute(
            "INSERT INTO threads (
                id, project_id, title, harness, native_session_id, native_session_file,
                model_id, thinking_level, status_kind, status_summary,
                pending_interactions_json, pending_count,
                elapsed_secs, context_used_tokens, context_window_tokens,
                created_at_ms, updated_at_ms,
                turn_changes_json, has_unread_changes,
                parent_thread_id, delegation_request_id, permission_mode
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, 'idle', NULL,
                '[]', 0,
                NULL, NULL, NULL,
                ?9, ?10,
                '[]', 0,
                NULL, NULL, NULL
             )",
            params![
                thread_id,
                workspace_id,
                final_title,
                item.harness.code(),
                external_id,
                native_session_file,
                model_id,
                thinking_code,
                effective_updated_ms,
                effective_updated_ms,
            ],
        )?;

        // 4. Write all transcript items + FTS5 rows, guaranteeing unique `item_id` within thread.
        let mut used_item_ids = std::collections::HashSet::<String>::with_capacity(transcript_items.len());
        let mut dup_counter = 1usize;
        for t_item in transcript_items {
            let owned_item = if used_item_ids.contains(t_item.id()) {
                let mut candidate = format!("{}-dup{}", t_item.id(), dup_counter);
                while used_item_ids.contains(&candidate) {
                    dup_counter += 1;
                    candidate = format!("{}-dup{}", t_item.id(), dup_counter);
                }
                dup_counter += 1;
                used_item_ids.insert(candidate.clone());
                clone_transcript_item_with_id(t_item, candidate)
            } else {
                used_item_ids.insert(t_item.id().to_string());
                t_item.clone()
            };
            insert_transcript_item_in_tx(&tx, &thread_id, &owned_item, effective_updated_ms)?;
        }

        tx.commit()?;

        let summary = ThreadSummary {
            id: thread_id,
            workspace_id,
            title: final_title,
            harness: item.harness,
            native_session_id: Some(external_id.to_string()),
            model_id,
            thinking_level: item.thinking_level,
            state: ThreadRunState::Idle,
            updated_label: format_relative_time_label(effective_updated_ms, now_ms),
            updated_at_ms: effective_updated_ms,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: transcript_items.len(),
            earliest_loaded_seq: None,
            latest_loaded_seq: None,
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: false,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        };
        Ok(Some((summary, created_workspace)))
    }

    /// Loads confirmed turn-level file changes persisted for `thread_id` (on-demand; excluded from
    /// cold-start/sidebar listings to keep memory bounded).
    pub fn load_thread_turn_changes(
        &self,
        thread_id: &str,
    ) -> Result<Vec<UnifiedDiffFile>, StoreError> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT turn_changes_json FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = json else {
            return Ok(Vec::new());
        };
        let parsed: Vec<UnifiedDiffFile> = serde_json::from_str(&raw).unwrap_or_default();
        Ok(parsed
            .into_iter()
            .filter(|f| f.confirmed && !f.path.trim().is_empty())
            .collect())
    }

    /// Persists confirmed turn-level file changes for `thread_id` and optionally updates `has_unread_changes`.
    pub fn update_thread_turn_changes(
        &mut self,
        thread_id: &str,
        changes: &[UnifiedDiffFile],
        unread_flag: Option<bool>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let confirmed: Vec<UnifiedDiffFile> = changes
            .iter()
            .filter(|f| f.confirmed && !f.path.trim().is_empty())
            .cloned()
            .collect();
        let json = serde_json::to_string(&confirmed)?;
        let rows = match unread_flag {
            Some(unread) => self.conn.execute(
                "UPDATE threads
                 SET turn_changes_json = ?1,
                     has_unread_changes = ?2,
                     updated_at_ms = ?3
                 WHERE id = ?4",
                params![json, if unread { 1_i64 } else { 0_i64 }, now_ms, thread_id],
            )?,
            None => self.conn.execute(
                "UPDATE threads
                 SET turn_changes_json = ?1,
                     updated_at_ms = ?2
                 WHERE id = ?3",
                params![json, now_ms, thread_id],
            )?,
        };
        Ok(rows > 0)
    }

    /// Marks `thread_id`'s confirmed changes as read (`has_unread_changes = 0`).
    pub fn mark_thread_changes_read(&mut self, thread_id: &str) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE threads SET has_unread_changes = 0 WHERE id = ?1 AND has_unread_changes != 0",
            params![thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Persists per-thread `model_id` and `thinking_level` overrides.
    pub fn update_thread_config(
        &mut self,
        thread_id: &str,
        model_id: Option<&str>,
        thinking_level: Option<ThinkingLevel>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE threads
             SET model_id = ?1, thinking_level = ?2, updated_at_ms = ?3
             WHERE id = ?4",
            params![
                model_id,
                thinking_level.map(ThinkingLevel::code),
                now_ms,
                thread_id
            ],
        )?;
        Ok(rows > 0)
    }

    /// Persists or clears a thread's execution/permission mode (`Schema v14`, `WO-026`).
    pub fn update_thread_permission_mode(
        &self,
        thread_id: &str,
        permission_mode: Option<&str>,
        updated_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let normalized = permission_mode
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(crate::model::AgyModeOption::normalize_mode_id);
        let rows = self.conn.execute(
            "UPDATE threads
             SET permission_mode = ?1,
                 updated_at_ms = MAX(updated_at_ms, ?2)
             WHERE id = ?3",
            params![normalized, updated_at_ms, thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Reads the persisted `permission_mode` for `thread_id`, if any (`Schema v14`, `WO-026`).
    pub fn get_thread_permission_mode(
        &self,
        thread_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let raw: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT permission_mode FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()))
    }

    /// Updates a thread's title automatically from a Harness (e.g. agy ACP `session_info_update`).
    ///
    /// Respects user manual renames: when `title_locked != 0`, this is a no-op returning `Ok(false)`.
    pub fn update_thread_title(
        &mut self,
        thread_id: &str,
        title: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let rows = self.conn.execute(
            "UPDATE threads
             SET title = ?1, updated_at_ms = ?2
             WHERE id = ?3 AND title_locked = 0",
            params![trimmed, now_ms, thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Manually renames a thread and locks its title (`title_locked = 1`) so subsequent automatic
    /// Harness title updates (`session_info_update`) will never overwrite it (`WO-007`).
    pub fn rename_thread(
        &mut self,
        thread_id: &str,
        new_title: &str,
        now_ms: i64,
    ) -> Result<Option<String>, StoreError> {
        let cleaned: String = new_title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput("会话标题不能为空".into()));
        }
        let final_title: String = trimmed.chars().take(160).collect();
        let tx = self.conn.transaction()?;
        let existing_title: Option<String> = tx
            .query_row(
                "SELECT title FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current_title) = existing_title else {
            return Ok(None);
        };
        if current_title == final_title {
            return Ok(Some(current_title));
        }
        tx.execute(
            "UPDATE threads
             SET title = ?1, title_locked = 1, updated_at_ms = ?2
             WHERE id = ?3",
            params![final_title, now_ms, thread_id],
        )?;
        tx.execute(
            "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                thread_id,
                "thread.renamed",
                serde_json::json!({ "title": final_title, "title_locked": true }).to_string(),
                now_ms,
            ],
        )?;
        tx.commit()?;
        Ok(Some(final_title))
    }

    /// Returns `true` when `thread_id` has been manually renamed (`title_locked != 0`, `WO-007`).
    pub fn is_thread_title_locked(&self, thread_id: &str) -> Result<bool, StoreError> {
        let locked: Option<i64> = self
            .conn
            .query_row(
                "SELECT title_locked FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(locked.unwrap_or(0) != 0)
    }

    /// Recursively collects all descendant child/grandchild/great-grandchild thread IDs beneath
    /// `root_thread_id` in breadth-first order, guarded against cycles (`WO-007`).
    pub fn collect_descendant_thread_ids(
        &self,
        root_thread_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let mut visited: BTreeSet<String> = BTreeSet::new();
        visited.insert(root_thread_id.to_string());
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(root_thread_id.to_string());
        let mut descendants: Vec<String> = Vec::new();
        let mut stmt = self.conn.prepare(
            "SELECT id
             FROM threads
             WHERE parent_thread_id = ?1
             ORDER BY updated_at_ms DESC, id ASC",
        )?;
        while let Some(curr) = queue.pop_front() {
            let rows = stmt.query_map(params![curr], |row| row.get::<_, String>(0))?;
            for row in rows {
                let kid = row?;
                if visited.insert(kid.clone()) {
                    descendants.push(kid.clone());
                    queue.push_back(kid);
                }
            }
        }
        Ok(descendants)
    }

    /// Recursively counts currently active (`archived_at_ms IS NULL`) descendant threads beneath
    /// `root_thread_id` across the full SQLite table using cycle-safe BFS (`WO-007`, B-1).
    ///
    /// Traverses through all `parent_thread_id` edges (even if an intermediate descendant is
    /// already archived) so active deeper descendants that will be newly archived by
    /// [`Self::archive_thread_cascade`] are counted accurately without double-counting already
    /// archived nodes.
    pub fn count_active_descendant_threads(
        &self,
        root_thread_id: &str,
    ) -> Result<usize, StoreError> {
        let mut visited: BTreeSet<String> = BTreeSet::new();
        visited.insert(root_thread_id.to_string());
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(root_thread_id.to_string());
        let mut active_count = 0usize;
        let mut stmt = self.conn.prepare(
            "SELECT id, archived_at_ms
             FROM threads
             WHERE parent_thread_id = ?1
             ORDER BY updated_at_ms DESC, id ASC",
        )?;
        while let Some(curr) = queue.pop_front() {
            let rows = stmt.query_map(params![curr], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
            })?;
            for row in rows {
                let (kid, archived_at) = row?;
                if visited.insert(kid.clone()) {
                    if archived_at.is_none() {
                        active_count += 1;
                    }
                    queue.push_back(kid);
                }
            }
        }
        Ok(active_count)
    }

    /// Returns the persisted `archived_at_ms` timestamp for `thread_id`, or `None` when active (`WO-007`).
    pub fn get_thread_archived_at_ms(&self, thread_id: &str) -> Result<Option<i64>, StoreError> {
        let raw: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT archived_at_ms FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.flatten())
    }

    /// Atomically archives `root_thread_id` together with ALL recursive descendant sub-threads
    /// (children, grandchildren, great-grandchildren, ...) in a single SQLite transaction (`WO-007`).
    ///
    /// Clears transient running/pending status on archived rows and returns metadata for every
    /// thread in the archived subtree (root first, followed by BFS descendants).
    pub fn archive_thread_cascade(
        &mut self,
        root_thread_id: &str,
        now_ms: i64,
    ) -> Result<Vec<ThreadSummary>, StoreError> {
        let Some(root_meta) = self.get_thread_metadata(root_thread_id, now_ms)? else {
            return Err(StoreError::NotFound(format!(
                "thread '{root_thread_id}' not found"
            )));
        };
        let descendants = self.collect_descendant_thread_ids(root_thread_id)?;
        let mut subtree_ids = Vec::with_capacity(1 + descendants.len());
        subtree_ids.push(root_meta.id.clone());
        subtree_ids.extend(descendants);

        let mut subtree_metas = Vec::with_capacity(subtree_ids.len());
        subtree_metas.push(root_meta);
        for tid in subtree_ids.iter().skip(1) {
            if let Some(meta) = self.get_thread_metadata(tid, now_ms)? {
                subtree_metas.push(meta);
            }
        }

        let tx = self.conn.transaction()?;
        for tid in &subtree_ids {
            tx.execute(
                "UPDATE threads
                 SET archived_at_ms = COALESCE(archived_at_ms, ?1),
                     status_kind = CASE
                         WHEN status_kind IN ('running', 'needs_attention') THEN 'idle'
                         ELSE status_kind
                     END,
                     status_summary = CASE
                         WHEN status_kind IN ('running', 'needs_attention') THEN NULL
                         ELSE status_summary
                     END,
                     pending_interactions_json = '[]',
                     pending_count = 0,
                     updated_at_ms = MAX(updated_at_ms, ?1)
                 WHERE id = ?2",
                params![now_ms, tid],
            )?;
        }
        tx.execute(
            "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                root_thread_id,
                "thread.archived",
                serde_json::json!({
                    "root_thread_id": root_thread_id,
                    "archived_ids": subtree_ids,
                    "archived_at_ms": now_ms,
                })
                .to_string(),
                now_ms,
            ],
        )?;
        tx.commit()?;
        Ok(subtree_metas)
    }

    /// Restores (unarchives) `thread_id` (and optionally all of its archived recursive descendants)
    /// back to the active main sidebar list (`WO-007`).
    pub fn unarchive_thread(
        &mut self,
        thread_id: &str,
        include_descendants: bool,
        now_ms: i64,
    ) -> Result<Vec<ThreadSummary>, StoreError> {
        if self.get_thread_metadata(thread_id, now_ms)?.is_none() {
            return Err(StoreError::NotFound(format!(
                "thread '{thread_id}' not found"
            )));
        }
        let mut target_ids = vec![thread_id.to_string()];
        if include_descendants {
            target_ids.extend(self.collect_descendant_thread_ids(thread_id)?);
        }

        let mut restored_ids = Vec::new();
        let tx = self.conn.transaction()?;
        for tid in &target_ids {
            let changed = tx.execute(
                "UPDATE threads
                 SET archived_at_ms = NULL,
                     updated_at_ms = ?1
                 WHERE id = ?2 AND archived_at_ms IS NOT NULL",
                params![now_ms, tid],
            )?;
            if changed > 0 {
                restored_ids.push(tid.clone());
            }
        }
        if !restored_ids.is_empty() {
            tx.execute(
                "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    thread_id,
                    "thread.unarchived",
                    serde_json::json!({
                        "root_thread_id": thread_id,
                        "restored_ids": restored_ids,
                    })
                    .to_string(),
                    now_ms,
                ],
            )?;
        }
        tx.commit()?;

        let mut restored = Vec::with_capacity(restored_ids.len());
        for tid in &restored_ids {
            if let Some(meta) = self.get_thread_metadata(tid, now_ms)? {
                restored.push(meta);
            }
        }
        Ok(restored)
    }

    /// Permanently deletes all archived threads (`archived_at_ms IS NOT NULL`) inside a single
    /// SQLite transaction, cascading to `transcript_items`, `transcript_fts`, `payload_blobs`,
    /// `event_journal`, `message_attachments`, and cleaning their `drafts` (`WO-118`).
    ///
    /// Active threads (`archived_at_ms IS NULL`) are strictly untouched.
    pub fn purge_all_archived_threads(&mut self) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM drafts
             WHERE draft_key IN (SELECT id FROM threads WHERE archived_at_ms IS NOT NULL)",
            [],
        )?;
        let deleted = tx.execute("DELETE FROM threads WHERE archived_at_ms IS NOT NULL", [])?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Lists all archived local threads ordered with root archived sessions (newest `archived_at_ms`
    /// first) immediately followed by their nested archived descendants (`WO-007`).
    pub fn list_archived_threads(
        &self,
        now_ms: i64,
    ) -> Result<Vec<ArchivedThreadRecord>, StoreError> {
        struct RawArchivedRow {
            thread: ThreadSummary,
            workspace_name: String,
            workspace_path: String,
            archived_at_ms: i64,
            parent_title: Option<String>,
        }

        let mut stmt = self.conn.prepare(
            "SELECT
                t.id, t.project_id, t.title, t.harness, t.native_session_id,
                t.model_id, t.thinking_level, t.status_kind, t.status_summary,
                t.pending_interactions_json, t.elapsed_secs,
                t.context_used_tokens, t.context_window_tokens, t.updated_at_ms,
                (SELECT COUNT(*) FROM transcript_items ti WHERE ti.thread_id = t.id),
                t.has_unread_changes,
                t.parent_thread_id,
                t.delegation_request_id,
                (SELECT dr.phase
                 FROM delegation_requests dr
                 WHERE (t.delegation_request_id IS NOT NULL
                        AND (dr.id = t.delegation_request_id OR dr.request_id = t.delegation_request_id))
                    OR dr.child_thread_id = t.id
                 ORDER BY dr.updated_at_ms DESC
                 LIMIT 1),
                t.permission_mode,
                p.name,
                p.path,
                t.archived_at_ms,
                parent.title
             FROM threads t
             INNER JOIN projects p ON p.id = t.project_id
             LEFT JOIN threads parent ON parent.id = t.parent_thread_id
             WHERE t.archived_at_ms IS NOT NULL
             ORDER BY t.archived_at_ms DESC, t.updated_at_ms DESC, t.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let thread = parse_thread_summary_row(row, now_ms)?;
            let workspace_name: String = row.get(20)?;
            let workspace_path: String = row.get(21)?;
            let archived_at_ms: i64 = row.get(22)?;
            let parent_title: Option<String> = row.get(23)?;
            Ok(RawArchivedRow {
                thread,
                workspace_name,
                workspace_path,
                archived_at_ms,
                parent_title,
            })
        })?;

        let mut by_id: BTreeMap<String, RawArchivedRow> = BTreeMap::new();
        let mut ordered_ids: Vec<String> = Vec::new();
        for row in rows {
            let raw = row?;
            let id = raw.thread.id.clone();
            ordered_ids.push(id.clone());
            by_id.insert(id, raw);
        }

        let archived_id_set: BTreeSet<String> = ordered_ids.iter().cloned().collect();
        let mut children_by_parent: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut roots: Vec<String> = Vec::new();
        for id in &ordered_ids {
            let parent_in_archived = by_id
                .get(id)
                .and_then(|r| r.thread.parent_thread_id.as_deref())
                .filter(|pid| *pid != id.as_str() && archived_id_set.contains(*pid))
                .map(str::to_string);
            if let Some(pid) = parent_in_archived {
                children_by_parent.entry(pid).or_default().push(id.clone());
            } else {
                roots.push(id.clone());
            }
        }

        fn count_archived_descendants(
            id: &str,
            children_by_parent: &BTreeMap<String, Vec<String>>,
            visited: &mut BTreeSet<String>,
        ) -> usize {
            let mut total = 0usize;
            if let Some(kids) = children_by_parent.get(id) {
                for kid in kids {
                    if visited.insert(kid.clone()) {
                        total += 1 + count_archived_descendants(kid, children_by_parent, visited);
                    }
                }
            }
            total
        }

        fn emit_tree_preorder(
            id: &str,
            depth: usize,
            by_id: &BTreeMap<String, RawArchivedRow>,
            children_by_parent: &BTreeMap<String, Vec<String>>,
            emitted: &mut BTreeSet<String>,
            out: &mut Vec<ArchivedThreadRecord>,
            now_ms: i64,
        ) {
            if !emitted.insert(id.to_string()) {
                return;
            }
            if let Some(raw) = by_id.get(id) {
                let mut desc_visited = BTreeSet::new();
                desc_visited.insert(id.to_string());
                let desc_count =
                    count_archived_descendants(id, children_by_parent, &mut desc_visited);
                out.push(ArchivedThreadRecord {
                    thread: raw.thread.clone(),
                    workspace_name: raw.workspace_name.clone(),
                    workspace_path: raw.workspace_path.clone(),
                    archived_at_ms: raw.archived_at_ms,
                    archived_label: format_relative_time_label(raw.archived_at_ms, now_ms),
                    parent_title: raw.parent_title.clone(),
                    archived_descendant_count: desc_count,
                    hierarchy_depth: depth,
                });
            }
            if let Some(kids) = children_by_parent.get(id) {
                for kid in kids {
                    emit_tree_preorder(
                        kid,
                        depth + 1,
                        by_id,
                        children_by_parent,
                        emitted,
                        out,
                        now_ms,
                    );
                }
            }
        }

        let mut emitted = BTreeSet::new();
        let mut out = Vec::with_capacity(ordered_ids.len());
        for root_id in &roots {
            emit_tree_preorder(
                root_id,
                0,
                &by_id,
                &children_by_parent,
                &mut emitted,
                &mut out,
                now_ms,
            );
        }
        // Fallback for any disconnected cycle in archived parent pointers so zero rows are dropped.
        for id in &ordered_ids {
            if !emitted.contains(id) {
                emit_tree_preorder(
                    id,
                    0,
                    &by_id,
                    &children_by_parent,
                    &mut emitted,
                    &mut out,
                    now_ms,
                );
            }
        }
        Ok(out)
    }

    /// Persists or updates a thread's native Harness session identifier (for M1-03/04 cold resume).
    pub fn update_thread_native_session(
        &mut self,
        thread_id: &str,
        native_session_id: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE threads
             SET native_session_id = ?1, updated_at_ms = ?2
             WHERE id = ?3",
            params![native_session_id, now_ms, thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Clears a thread's native session binding and current context-window watermark in place
    /// for seamless session relay (`WO-126`), preserving all `transcript_items`,
    /// `delegation_watches`, title, workspace, lineage, and model/thinking configuration.
    pub fn clear_thread_native_session_for_relay(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let updated_usage_json = match self.load_thread_usage_metrics(thread_id)? {
            Some(mut usage) => {
                usage.context_used_tokens = None;
                usage.context_usage_permille = None;
                Some(serde_json::to_string(&usage)?)
            }
            None => None,
        };
        let rows = if let Some(usage_json) = updated_usage_json {
            self.conn.execute(
                "UPDATE threads
                 SET native_session_id = NULL,
                     native_session_file = NULL,
                     context_used_tokens = NULL,
                     usage_metrics_json = ?1,
                     updated_at_ms = ?2
                 WHERE id = ?3",
                params![usage_json, now_ms, thread_id],
            )?
        } else {
            self.conn.execute(
                "UPDATE threads
                 SET native_session_id = NULL,
                     native_session_file = NULL,
                     context_used_tokens = NULL,
                     updated_at_ms = ?1
                 WHERE id = ?2",
                params![now_ms, thread_id],
            )?
        };
        if rows == 0 {
            return Err(StoreError::NotFound(format!("thread '{thread_id}'")));
        }
        Ok(())
    }

    /// Persists or updates both `native_session_id` and `native_session_file` for a thread
    /// (used by M2-01 Pi RPC JSONL v3 session persistence).
    pub fn update_thread_native_session_with_file(
        &mut self,
        thread_id: &str,
        native_session_id: Option<&str>,
        native_session_file: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE threads
             SET native_session_id = ?1,
                 native_session_file = ?2,
                 updated_at_ms = ?3
             WHERE id = ?4",
            params![native_session_id, native_session_file, now_ms, thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Persists or updates only `native_session_file` for a thread.
    pub fn update_thread_native_session_file(
        &mut self,
        thread_id: &str,
        native_session_file: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE threads
             SET native_session_file = ?1, updated_at_ms = ?2
             WHERE id = ?3",
            params![native_session_file, now_ms, thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Reads the persisted `native_session_file` path for `thread_id`, if any.
    pub fn get_thread_native_session_file(
        &self,
        thread_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let raw: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT native_session_file FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()))
    }

    /// Lists all non-empty `(thread_id -> native_session_file)` bindings persisted in SQLite.
    pub fn list_thread_native_session_files(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, native_session_file
             FROM threads
             WHERE native_session_file IS NOT NULL AND TRIM(native_session_file) != ''",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (id, path) = row?;
            out.insert(id, path);
        }
        Ok(out)
    }

    /// Persists managed Git worktree metadata (`worktree_path`, `worktree_branch`,
    /// `worktree_base_ref`) on an existing thread (`Schema v9`, `V3-07`).
    pub fn set_thread_worktree(
        &mut self,
        thread_id: &str,
        worktree_path: &str,
        worktree_branch: &str,
        worktree_base_ref: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let path = worktree_path.trim();
        let branch = worktree_branch.trim();
        if path.is_empty() || branch.is_empty() {
            return Err(StoreError::InvalidInput(
                "worktree_path and worktree_branch must not be empty".into(),
            ));
        }
        let base_ref = worktree_base_ref
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let rows = self.conn.execute(
            "UPDATE threads
             SET worktree_path = ?1,
                 worktree_branch = ?2,
                 worktree_base_ref = ?3,
                 updated_at_ms = MAX(updated_at_ms, ?4)
             WHERE id = ?5",
            params![path, branch, base_ref, now_ms, thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Reads the persisted managed Git worktree metadata bound to `thread_id`, if any (`V3-07`).
    pub fn get_thread_worktree(
        &self,
        thread_id: &str,
    ) -> Result<Option<ThreadWorktreeInfo>, StoreError> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT worktree_path, worktree_branch, worktree_base_ref
                 FROM threads
                 WHERE id = ?1",
                params![thread_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((path, branch, base_ref)) = row else {
            return Ok(None);
        };
        let path = path.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let branch = branch
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let base_ref = base_ref
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        match (path, branch) {
            (Some(path), Some(branch)) => Ok(Some(ThreadWorktreeInfo {
                path,
                branch,
                base_ref,
            })),
            _ => Ok(None),
        }
    }

    /// Lists all persisted `(thread_id -> ThreadWorktreeInfo)` bindings in SQLite (`V3-07`).
    pub fn list_thread_worktrees(
        &self,
    ) -> Result<BTreeMap<String, ThreadWorktreeInfo>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, worktree_path, worktree_branch, worktree_base_ref
             FROM threads
             WHERE worktree_path IS NOT NULL AND TRIM(worktree_path) != ''
               AND worktree_branch IS NOT NULL AND TRIM(worktree_branch) != ''",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let path: String = row.get(1)?;
            let branch: String = row.get(2)?;
            let base_ref: Option<String> = row
                .get::<_, Option<String>>(3)?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            Ok((
                id,
                ThreadWorktreeInfo {
                    path,
                    branch,
                    base_ref,
                },
            ))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (id, info) = row?;
            out.insert(id, info);
        }
        Ok(out)
    }

    /// Resolves the effective working directory (`cwd`) for `thread_id`: returns its bound
    /// `threads.worktree_path` when present, otherwise falls back to its project's root `path` (`V3-07`).
    pub fn get_thread_working_dir(&self, thread_id: &str) -> Result<Option<String>, StoreError> {
        let row: Option<(Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT t.worktree_path, p.path
                 FROM threads t
                 INNER JOIN projects p ON p.id = t.project_id
                 WHERE t.id = ?1",
                params![thread_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(wt_path, proj_path)| {
            wt_path
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or(proj_path)
        }))
    }

    /// Persists dedicated fork origin metadata (`forked_from_*`, `fork_mode`) on `thread_id`
    /// (`Schema v12`, `V3-19`). Strictly independent of `parent_thread_id` / `delegation_request_id`.
    pub fn set_thread_fork_metadata(
        &mut self,
        thread_id: &str,
        info: &ThreadForkInfo,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE threads
             SET forked_from_thread_id = ?1,
                 forked_from_item_seq = ?2,
                 forked_from_title = ?3,
                 fork_mode = ?4,
                 updated_at_ms = ?5
             WHERE id = ?6",
            params![
                info.forked_from_thread_id.as_deref(),
                info.forked_from_item_seq,
                info.forked_from_title.as_str(),
                info.fork_mode.code(),
                now_ms,
                thread_id,
            ],
        )?;
        Ok(rows > 0)
    }

    /// Reads the persisted fork origin metadata for `thread_id` (`Schema v12`, `V3-19`).
    pub fn get_thread_fork_metadata(
        &self,
        thread_id: &str,
    ) -> Result<Option<ThreadForkInfo>, StoreError> {
        type RawThreadForkRow = (Option<String>, Option<i64>, Option<String>, Option<String>);
        let row: Option<RawThreadForkRow> = self
            .conn
            .query_row(
                "SELECT forked_from_thread_id, forked_from_item_seq, forked_from_title, fork_mode
                 FROM threads
                 WHERE id = ?1",
                params![thread_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((from_tid, from_seq, from_title, mode_code)) = row else {
            return Ok(None);
        };
        let Some(fork_mode) = mode_code.as_deref().and_then(ForkMode::from_code) else {
            return Ok(None);
        };
        Ok(Some(ThreadForkInfo {
            forked_from_thread_id: from_tid
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            forked_from_item_seq: from_seq,
            forked_from_title: from_title.unwrap_or_default(),
            fork_mode,
            fallback_reason: None,
        }))
    }

    /// Lists all persisted `(thread_id -> ThreadForkInfo)` records in SQLite (`Schema v12`, `V3-19`).
    pub fn list_thread_forks(&self) -> Result<BTreeMap<String, ThreadForkInfo>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, forked_from_thread_id, forked_from_item_seq, forked_from_title, fork_mode
             FROM threads
             WHERE fork_mode IS NOT NULL AND TRIM(fork_mode) != ''",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let from_tid: Option<String> = row.get(1)?;
            let from_seq: Option<i64> = row.get(2)?;
            let from_title: Option<String> = row.get(3)?;
            let mode_code: String = row.get(4)?;
            Ok((id, from_tid, from_seq, from_title, mode_code))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (id, from_tid, from_seq, from_title, mode_code) = row?;
            let Some(fork_mode) = ForkMode::from_code(&mode_code) else {
                continue;
            };
            out.insert(
                id,
                ThreadForkInfo {
                    forked_from_thread_id: from_tid
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    forked_from_item_seq: from_seq,
                    forked_from_title: from_title.unwrap_or_default(),
                    fork_mode,
                    fallback_reason: None,
                },
            );
        }
        Ok(out)
    }

    /// Atomically creates a new forked local thread in SQLite (`Schema v12`, `V3-19`):
    /// - Strictly sets `parent_thread_id = NULL` and `delegation_request_id = NULL` (never impersonates delegation);
    /// - Keeps `transcript_items` empty (only post-fork messages are persisted; zero FTS5 duplication);
    /// - Never inherits `pending_interactions`, Watch subscriptions, or `payload_blobs`;
    /// - Persists `forked_from_*`, `fork_mode`, optional `native_session_id` / `native_session_file`,
    ///   optional inherited `worktree`, and optional degraded `excerpt_draft_text`.
    #[allow(clippy::too_many_arguments)]
    pub fn create_forked_thread(
        &mut self,
        source: &ThreadSummary,
        fork_info: &ThreadForkInfo,
        native_session_id: Option<&str>,
        native_session_file: Option<&str>,
        inherited_worktree: Option<&ThreadWorktreeInfo>,
        excerpt_draft_text: Option<&str>,
        now_ms: i64,
    ) -> Result<ThreadSummary, StoreError> {
        let new_id = next_unique_id("thr", now_ms);
        let title = format_fork_thread_title(&source.title);
        let thinking_code = source.thinking_level.map(ThinkingLevel::code);
        let clean_native_sid = native_session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let clean_native_file = native_session_file
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO threads (
                id, project_id, title, harness, native_session_id,
                model_id, thinking_level, status_kind, status_summary,
                pending_interactions_json, pending_count,
                elapsed_secs, context_used_tokens, context_window_tokens,
                created_at_ms, updated_at_ms,
                turn_changes_json, has_unread_changes,
                native_session_file,
                parent_thread_id, delegation_request_id,
                worktree_path, worktree_branch, worktree_base_ref,
                forked_from_thread_id, forked_from_item_seq, forked_from_title, fork_mode,
                permission_mode
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, 'idle', NULL,
                '[]', 0,
                NULL, NULL, NULL,
                ?8, ?8,
                '[]', 0,
                ?9,
                NULL, NULL,
                ?10, ?11, ?12,
                ?13, ?14, ?15, ?16,
                ?17
             )",
            params![
                new_id,
                source.workspace_id,
                title,
                source.harness.code(),
                clean_native_sid,
                source.model_id,
                thinking_code,
                now_ms,
                clean_native_file,
                inherited_worktree.map(|w| w.path.as_str()),
                inherited_worktree.map(|w| w.branch.as_str()),
                inherited_worktree.and_then(|w| w.base_ref.as_deref()),
                fork_info.forked_from_thread_id.as_deref(),
                fork_info.forked_from_item_seq,
                fork_info.forked_from_title.as_str(),
                fork_info.fork_mode.code(),
                source.permission_mode.as_deref(),
            ],
        )?;
        if let Some(draft_text) = excerpt_draft_text.filter(|s| !s.trim().is_empty()) {
            tx.execute(
                "INSERT INTO drafts (draft_key, text, version, references_json, updated_at_ms)
                 VALUES (?1, ?2, 1, '[]', ?3)
                 ON CONFLICT(draft_key) DO UPDATE SET
                    text = excluded.text,
                    version = drafts.version + 1,
                    updated_at_ms = excluded.updated_at_ms",
                params![new_id, draft_text, now_ms],
            )?;
        }
        tx.execute(
            "UPDATE projects SET last_active_at_ms = ?1 WHERE id = ?2",
            params![now_ms, source.workspace_id],
        )?;
        tx.commit()?;

        Ok(ThreadSummary {
            id: new_id,
            workspace_id: source.workspace_id.clone(),
            title,
            harness: source.harness,
            native_session_id: clean_native_sid,
            model_id: source.model_id.clone(),
            thinking_level: source.thinking_level,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".to_string(),
            updated_at_ms: now_ms,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: 0,
            earliest_loaded_seq: None,
            latest_loaded_seq: None,
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: source.permission_mode.clone(),
        })
    }

    /// Persists a harness-native `native_message_id` (e.g. `agy` ACP `messageId`) onto an existing
    /// `transcript_items` row identified by `(thread_id, item_id)` (`Schema v12`, `V3-19`).
    pub fn set_transcript_item_native_message_id(
        &mut self,
        thread_id: &str,
        item_id: &str,
        native_message_id: &str,
    ) -> Result<bool, StoreError> {
        let trimmed = native_message_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let rows = self.conn.execute(
            "UPDATE transcript_items
             SET native_message_id = ?1
             WHERE thread_id = ?2 AND item_id = ?3",
            params![trimmed, thread_id, item_id],
        )?;
        Ok(rows > 0)
    }

    /// Resolves the most recent non-empty `native_message_id` for `thread_id` at or before
    /// `up_to_seq` (or across the entire thread when `up_to_seq` is `None`) (`Schema v12`, `V3-19`).
    pub fn get_transcript_item_native_message_id(
        &self,
        thread_id: &str,
        up_to_seq: Option<i64>,
    ) -> Result<Option<String>, StoreError> {
        let res = match up_to_seq {
            Some(seq) => self
                .conn
                .query_row(
                    "SELECT native_message_id
                     FROM transcript_items
                     WHERE thread_id = ?1
                       AND item_seq <= ?2
                       AND native_message_id IS NOT NULL
                       AND TRIM(native_message_id) != ''
                     ORDER BY item_seq DESC
                     LIMIT 1",
                    params![thread_id, seq],
                    |row| row.get::<_, String>(0),
                )
                .optional()?,
            None => self
                .conn
                .query_row(
                    "SELECT native_message_id
                     FROM transcript_items
                     WHERE thread_id = ?1
                       AND native_message_id IS NOT NULL
                       AND TRIM(native_message_id) != ''
                     ORDER BY item_seq DESC
                     LIMIT 1",
                    params![thread_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?,
        };
        Ok(res.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
    }

    /// Returns the largest persisted `item_seq` for `thread_id`, if any (`V3-19`).
    pub fn get_latest_transcript_seq(&self, thread_id: &str) -> Result<Option<i64>, StoreError> {
        let seq: Option<i64> = self.conn.query_row(
            "SELECT MAX(item_seq) FROM transcript_items WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )?;
        Ok(seq)
    }

    /// Looks up the `item_seq` of a specific `item_id` within `thread_id` (`V3-19`).
    pub fn get_transcript_item_seq_by_id(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<Option<i64>, StoreError> {
        self.conn
            .query_row(
                "SELECT item_seq FROM transcript_items WHERE thread_id = ?1 AND item_id = ?2",
                params![thread_id, item_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Resolves a target `UserMessage` in `thread_id` by `item_id` for `agy` rollback/rerun (`WO-029`).
    ///
    /// Returns `Ok(None)` when `item_id` does not exist in `thread_id` or is not a `UserMessage`.
    /// Counts all non-empty sent `UserMessage` items strictly preceding `target_item_seq` so
    /// `keep_user_turns_before` aligns 1:1 with `agy` native `steps WHERE step_type = 14`.
    pub fn resolve_agy_rollback_target(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<Option<AgyRollbackTargetInfo>, StoreError> {
        let target_row: Option<(i64, String, String)> = self
            .conn
            .query_row(
                "SELECT item_seq, item_kind, payload_json
                 FROM transcript_items
                 WHERE thread_id = ?1 AND item_id = ?2",
                params![thread_id, item_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((target_item_seq, item_kind, payload_json)) = target_row else {
            return Ok(None);
        };
        if item_kind != "user" {
            return Ok(None);
        }
        let target_item: TranscriptItem = serde_json::from_str(&payload_json)?;
        let TranscriptItem::UserMessage { content, .. } = target_item else {
            return Ok(None);
        };
        let target_is_watch_wake = crate::model::is_system_watch_wake_message(&content);

        let mut stmt = self.conn.prepare(
            "SELECT payload_json
             FROM transcript_items
             WHERE thread_id = ?1 AND item_kind = 'user' AND item_seq < ?2
             ORDER BY item_seq ASC",
        )?;
        let rows = stmt.query_map(params![thread_id, target_item_seq], |row| {
            row.get::<_, String>(0)
        })?;
        let mut keep_user_turns_before = 0usize;
        for row in rows {
            let json = row?;
            let item: TranscriptItem = serde_json::from_str(&json)?;
            if let TranscriptItem::UserMessage {
                content,
                annotations,
                images,
                ..
            } = item
                && (!content.trim().is_empty() || !annotations.is_empty() || !images.is_empty())
            {
                keep_user_turns_before += 1;
            }
        }

        Ok(Some(AgyRollbackTargetInfo {
            target_item_seq,
            keep_user_turns_before,
            target_is_watch_wake,
        }))
    }

    /// Atomically truncates `transcript_items` for `thread_id` starting from `from_item_seq`
    /// (inclusive), cleans up associated `payload_blobs` and dangling `pending_interactions`,
    /// and updates `threads.updated_at_ms` (`WO-029`).
    ///
    /// Returns the number of deleted `transcript_items` rows.
    pub fn truncate_thread_transcript_from_seq(
        &self,
        thread_id: &str,
        from_item_seq: i64,
        now: i64,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.unchecked_transaction()?;

        let thread_row: Option<(String, Option<String>, String)> = tx
            .query_row(
                "SELECT status_kind, status_summary, pending_interactions_json
                 FROM threads
                 WHERE id = ?1",
                params![thread_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((status_kind, status_summary, pending_json)) = thread_row else {
            return Err(StoreError::NotFound(format!(
                "thread '{thread_id}' not found"
            )));
        };

        tx.execute(
            "DELETE FROM payload_blobs
             WHERE thread_id = ?1
               AND item_id IN (
                   SELECT item_id FROM transcript_items
                   WHERE thread_id = ?1 AND item_seq >= ?2
               )",
            params![thread_id, from_item_seq],
        )?;

        let deleted = tx.execute(
            "DELETE FROM transcript_items
             WHERE thread_id = ?1 AND item_seq >= ?2",
            params![thread_id, from_item_seq],
        )?;

        let surviving_interaction_ids: BTreeSet<String> = {
            let mut stmt = tx.prepare(
                "SELECT payload_json
                 FROM transcript_items
                 WHERE thread_id = ?1 AND item_kind = 'interaction'",
            )?;
            let rows = stmt.query_map(params![thread_id], |row| row.get::<_, String>(0))?;
            let mut ids = BTreeSet::new();
            for row in rows {
                let json = row?;
                if let Ok(item) = serde_json::from_str::<TranscriptItem>(&json)
                    && let Some(iid) = item.interaction_id()
                {
                    ids.insert(iid.to_string());
                }
            }
            ids
        };

        let mut pending: Vec<PendingInteractionRef> =
            serde_json::from_str(&pending_json).unwrap_or_default();
        pending.retain(|p| surviving_interaction_ids.contains(&p.id));
        let next_pending_json = serde_json::to_string(&pending)?;
        let next_pending_count = pending.len() as i64;
        let (next_status_kind, next_status_summary) =
            if next_pending_count == 0 && status_kind == "needs_attention" {
                ("idle".to_string(), None)
            } else {
                (status_kind, status_summary)
            };

        tx.execute(
            "UPDATE threads
             SET status_kind = ?1,
                 status_summary = ?2,
                 pending_interactions_json = ?3,
                 pending_count = ?4,
                 updated_at_ms = ?5
             WHERE id = ?6",
            params![
                next_status_kind,
                next_status_summary,
                next_pending_json,
                next_pending_count,
                now,
                thread_id,
            ],
        )?;

        tx.commit()?;
        Ok(deleted)
    }

    /// Reads up to `max_messages` most recent user / finalized assistant messages at or before
    /// `up_to_seq` in chronological order, used to construct explicit `ExcerptFallback` prefixes (`V3-19`).
    pub fn read_fork_excerpt_messages(
        &self,
        thread_id: &str,
        up_to_seq: Option<i64>,
        max_messages: usize,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let max_messages = max_messages.max(1);
        let mut stmt = match up_to_seq {
            Some(_) => self.conn.prepare(
                "SELECT payload_json
                 FROM transcript_items
                 WHERE thread_id = ?1
                   AND item_seq <= ?2
                   AND item_kind IN ('user', 'assistant')
                 ORDER BY item_seq DESC
                 LIMIT ?3",
            )?,
            None => self.conn.prepare(
                "SELECT payload_json
                 FROM transcript_items
                 WHERE thread_id = ?1
                   AND item_kind IN ('user', 'assistant')
                 ORDER BY item_seq DESC
                 LIMIT ?2",
            )?,
        };
        let fetch_limit = (max_messages.saturating_mul(2)).max(max_messages) as i64;
        let rows: Vec<String> = match up_to_seq {
            Some(seq) => {
                let iter = stmt.query_map(params![thread_id, seq, fetch_limit], |r| r.get(0))?;
                iter.collect::<Result<Vec<_>, _>>()?
            }
            None => {
                let iter = stmt.query_map(params![thread_id, fetch_limit], |r| r.get(0))?;
                iter.collect::<Result<Vec<_>, _>>()?
            }
        };
        let mut collected = Vec::new();
        for json in rows {
            if let Ok(item) = serde_json::from_str::<TranscriptItem>(&json) {
                match item {
                    TranscriptItem::UserMessage { content, .. } if !content.trim().is_empty() => {
                        collected.push(("user".to_string(), content));
                    }
                    TranscriptItem::AssistantMessage {
                        content,
                        is_streaming: false,
                        ..
                    } if !content.trim().is_empty() => {
                        collected.push(("assistant".to_string(), content));
                    }
                    _ => {}
                }
            }
            if collected.len() >= max_messages {
                break;
            }
        }
        collected.reverse();
        Ok(collected)
    }

    /// Cold start only: the previous runtime's local processes are gone.
    pub fn reconcile_stale_running_threads_on_startup(
        &mut self,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        self.conn
            .execute(
                "UPDATE threads
                 SET status_kind = 'idle', status_summary = NULL, updated_at_ms = ?1
                 WHERE status_kind = 'running'",
                params![now_ms],
            )
            .map_err(StoreError::from)
    }

    /// Updates a thread's run state and turn metrics in SQLite, returning the refreshed metadata.
    pub fn update_thread_state_and_metrics(
        &mut self,
        thread_id: &str,
        state: &ThreadRunState,
        metrics: &TurnMetrics,
        now_ms: i64,
    ) -> Result<Option<ThreadSummary>, StoreError> {
        let (status_kind, status_summary) = encode_thread_run_state(state);
        let rows = self.conn.execute(
            "UPDATE threads
             SET status_kind = ?1,
                 status_summary = ?2,
                 elapsed_secs = ?3,
                 context_used_tokens = ?4,
                 context_window_tokens = ?5,
                 updated_at_ms = ?6
             WHERE id = ?7",
            params![
                status_kind,
                status_summary,
                metrics.elapsed_secs.map(|v| v as i64),
                metrics.context_used_tokens.map(|v| v as i64),
                metrics.context_window_tokens.map(|v| v as i64),
                now_ms,
                thread_id,
            ],
        )?;
        if rows == 0 {
            return Ok(None);
        }
        self.get_thread_metadata(thread_id, now_ms)
    }

    /// Updates only a thread's measured turn metrics (`elapsed_secs`, context tokens) in SQLite.
    pub fn update_thread_turn_metrics(
        &mut self,
        thread_id: &str,
        metrics: &TurnMetrics,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE threads
             SET elapsed_secs = ?1,
                 context_used_tokens = ?2,
                 context_window_tokens = ?3,
                 updated_at_ms = ?4
             WHERE id = ?5",
            params![
                metrics.elapsed_secs.map(|v| v as i64),
                metrics.context_used_tokens.map(|v| v as i64),
                metrics.context_window_tokens.map(|v| v as i64),
                now_ms,
                thread_id,
            ],
        )?;
        Ok(rows > 0)
    }

    /// Persists a thread's rich usage/performance/cache/cost snapshot in SQLite (`Schema v15`).
    ///
    /// Intentionally does NOT modify `updated_at_ms` so viewing or refreshing telemetry on an
    /// older thread never alters sidebar recency ordering (R-007 P2).
    pub fn update_thread_usage_metrics(
        &mut self,
        thread_id: &str,
        usage: &crate::model::SessionUsageSnapshot,
    ) -> Result<bool, StoreError> {
        let json = serde_json::to_string(usage)?;
        let rows = self.conn.execute(
            "UPDATE threads
             SET usage_metrics_json = ?1
             WHERE id = ?2",
            params![json, thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Updates only `context_window_tokens` without modifying `updated_at_ms` so asynchronous
    /// native context-window discovery on historical threads never reorders the sidebar (R-007 round-2).
    pub fn update_thread_context_window_without_touching_recency(
        &mut self,
        thread_id: &str,
        context_window_tokens: u64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE threads
             SET context_window_tokens = ?1
             WHERE id = ?2",
            params![context_window_tokens as i64, thread_id],
        )?;
        Ok(rows > 0)
    }

    /// Loads a thread's persisted rich usage snapshot from SQLite (`Schema v15`).
    pub fn load_thread_usage_metrics(
        &self,
        thread_id: &str,
    ) -> Result<Option<crate::model::SessionUsageSnapshot>, StoreError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT usage_metrics_json FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(raw
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| serde_json::from_str::<crate::model::SessionUsageSnapshot>(s).ok()))
    }

    /// Appends one transcript item to `thread_id`, assigning the next monotonic per-thread
    /// `item_seq`. Oversized tool outputs/Diffs are automatically offloaded to `payload_blobs`.
    pub fn append_transcript_item(
        &mut self,
        thread_id: &str,
        item: &TranscriptItem,
        now_ms: i64,
    ) -> Result<i64, StoreError> {
        let tx = self.conn.transaction()?;
        let seq = insert_transcript_item_in_tx(&tx, thread_id, item, now_ms)?;
        tx.execute(
            "UPDATE threads SET updated_at_ms = ?1 WHERE id = ?2",
            params![now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(seq)
    }

    /// Appends multiple transcript items inside a single SQLite transaction.
    pub fn append_transcript_items_batch(
        &mut self,
        thread_id: &str,
        items: &[TranscriptItem],
        now_ms: i64,
    ) -> Result<Vec<i64>, StoreError> {
        let tx = self.conn.transaction()?;
        let mut seqs = Vec::with_capacity(items.len());
        for item in items {
            let seq = insert_transcript_item_in_tx(&tx, thread_id, item, now_ms)?;
            seqs.push(seq);
        }
        tx.execute(
            "UPDATE threads SET updated_at_ms = ?1 WHERE id = ?2",
            params![now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(seqs)
    }

    /// Updates the serialized payload of an existing transcript item by `(thread_id, item_id)` and
    /// synchronizes its `transcript_fts` index row inside the same transaction.
    pub fn update_transcript_item(
        &mut self,
        thread_id: &str,
        item: &TranscriptItem,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let existing: Option<(i64, i64)> = tx
            .query_row(
                "SELECT rowid, item_seq FROM transcript_items WHERE thread_id = ?1 AND item_id = ?2",
                params![thread_id, item.id()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((rowid, item_seq)) = existing else {
            return Ok(false);
        };
        let payload_json = serde_json::to_string(item)?;
        tx.execute(
            "UPDATE transcript_items
             SET payload_json = ?1
             WHERE rowid = ?2",
            params![payload_json, rowid],
        )?;
        sync_transcript_fts_row(&tx, rowid, thread_id, item_seq, item)?;
        tx.commit()?;
        Ok(true)
    }

    /// Inserts or updates a transcript item by `(thread_id, item_id)` inside a single transaction,
    /// automatically offloading oversized tool outputs/Diffs into `payload_blobs` and synchronizing
    /// `transcript_fts` for clean `user` / finalized `assistant` bodies.
    pub fn upsert_transcript_item(
        &mut self,
        thread_id: &str,
        item: &TranscriptItem,
        now_ms: i64,
    ) -> Result<(SequencedTranscriptItem, Option<PayloadBlobMeta>), StoreError> {
        let tx = self.conn.transaction()?;
        let existing: Option<(i64, i64)> = tx
            .query_row(
                "SELECT rowid, item_seq FROM transcript_items WHERE thread_id = ?1 AND item_id = ?2",
                params![thread_id, item.id()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        let (stored_item, offloaded_blob) = split_oversized_tool_payload(item);
        let item_kind = transcript_item_kind(&stored_item);
        let payload_json = serde_json::to_string(&stored_item)?;

        let (rowid, item_seq) = if let Some((existing_rowid, seq)) = existing {
            tx.execute(
                "UPDATE transcript_items
                 SET item_kind = ?1, payload_json = ?2
                 WHERE rowid = ?3",
                params![item_kind, payload_json, existing_rowid],
            )?;
            (existing_rowid, seq)
        } else {
            let next_seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(item_seq), 0) + 1
                 FROM transcript_items
                 WHERE thread_id = ?1",
                params![thread_id],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO transcript_items (
                    thread_id, item_seq, item_id, item_kind, payload_json, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    thread_id,
                    next_seq,
                    stored_item.id(),
                    item_kind,
                    payload_json,
                    now_ms,
                ],
            )?;
            (tx.last_insert_rowid(), next_seq)
        };
        sync_transcript_fts_row(&tx, rowid, thread_id, item_seq, &stored_item)?;

        let mut blob_meta = None;
        if let Some((kind, full_content)) = offloaded_blob {
            let byte_len = full_content.len();
            let line_count = count_text_lines(&full_content);
            tx.execute(
                "INSERT INTO payload_blobs (
                    thread_id, item_id, kind, content, byte_len, line_count, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(thread_id, item_id) DO UPDATE SET
                    kind = excluded.kind,
                    content = excluded.content,
                    byte_len = excluded.byte_len,
                    line_count = excluded.line_count,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    thread_id,
                    stored_item.id(),
                    kind.code(),
                    full_content,
                    byte_len as i64,
                    line_count as i64,
                    now_ms,
                ],
            )?;
            blob_meta = Some(PayloadBlobMeta {
                item_id: stored_item.id().to_string(),
                thread_id: thread_id.to_string(),
                kind,
                byte_len,
                line_count,
            });
        }

        tx.execute(
            "UPDATE threads SET updated_at_ms = ?1 WHERE id = ?2",
            params![now_ms, thread_id],
        )?;
        tx.commit()?;

        Ok((
            SequencedTranscriptItem {
                item_seq,
                item: stored_item,
            },
            blob_meta,
        ))
    }

    /// Loads only the tail page (default [`DEFAULT_TRANSCRIPT_PAGE_SIZE`] = 40 items) for `thread_id`.
    pub fn load_transcript_tail(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> Result<TranscriptPage, StoreError> {
        let limit = limit.max(1);
        let total_items: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM transcript_items WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok(r.get::<_, i64>(0)? as usize),
        )?;

        let now_ms = current_epoch_ms();
        let mut stmt = self.conn.prepare(
            "SELECT item_seq, payload_json, created_at_ms
             FROM transcript_items
             WHERE thread_id = ?1
             ORDER BY item_seq DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![thread_id, limit as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;

        let mut items = Vec::new();
        for row in rows {
            let (item_seq, json, created_at_ms) = row?;
            let item = parse_transcript_item_with_timestamp(&json, created_at_ms, now_ms)?;
            items.push(SequencedTranscriptItem { item_seq, item });
        }
        items.reverse();

        self.build_transcript_page(thread_id, items, total_items)
    }

    /// Loads the initial tail window when opening an unloaded thread (`WO-014`):
    /// - Enforces a minimum window floor of [`MIN_INITIAL_TRANSCRIPT_ITEMS`] (20) items while
    ///   honoring any larger `tail_limit` (such as [`DEFAULT_TRANSCRIPT_PAGE_SIZE`] = 40);
    /// - If the initial tail window does not yet include any real user / parent-session prompt
    ///   message and older history remains, expands backward to include the most recent such
    ///   prompt, bounded by `max_backfill_items` (at least `effective_min`) so logs with no user
    ///   messages never exhaust memory.
    pub fn load_transcript_tail_to_latest_user(
        &self,
        thread_id: &str,
        tail_limit: usize,
        max_backfill_items: usize,
    ) -> Result<TranscriptPage, StoreError> {
        let min_limit = tail_limit.max(MIN_INITIAL_TRANSCRIPT_ITEMS);
        let max_limit = min_limit.max(max_backfill_items);

        let initial = self.load_transcript_tail(thread_id, min_limit)?;
        if !initial.has_more
            || initial
                .items
                .iter()
                .any(|entry| is_user_or_parent_prompt_item(&entry.item))
        {
            return Ok(initial);
        }

        let Some(earliest_seq) = initial.earliest_seq else {
            return Ok(initial);
        };

        let mut target_user_seq: Option<i64> = None;
        {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, payload_json
                 FROM transcript_items
                 WHERE thread_id = ?1 AND item_kind = 'user' AND item_seq < ?2
                 ORDER BY item_seq DESC",
            )?;
            let mut rows = stmt.query(params![thread_id, earliest_seq])?;
            while let Some(row) = rows.next()? {
                let seq: i64 = row.get(0)?;
                let json: String = row.get(1)?;
                let item: TranscriptItem = serde_json::from_str(&json)?;
                if is_user_or_parent_prompt_item(&item) {
                    target_user_seq = Some(seq);
                    break;
                }
            }
        }

        let expanded_limit = match target_user_seq {
            Some(user_seq) => {
                let extra_count: usize = self.conn.query_row(
                    "SELECT COUNT(*)
                     FROM transcript_items
                     WHERE thread_id = ?1 AND item_seq >= ?2 AND item_seq < ?3",
                    params![thread_id, user_seq, earliest_seq],
                    |r| Ok(r.get::<_, i64>(0)? as usize),
                )?;
                initial
                    .items
                    .len()
                    .saturating_add(extra_count)
                    .min(max_limit)
            }
            None => max_limit,
        };

        if expanded_limit <= initial.items.len() {
            return Ok(initial);
        }

        self.load_transcript_tail(thread_id, expanded_limit)
    }

    /// Loads up to `limit` older transcript items strictly preceding `before_seq` (upward pagination).
    pub fn load_transcript_before(
        &self,
        thread_id: &str,
        before_seq: i64,
        limit: usize,
    ) -> Result<TranscriptPage, StoreError> {
        let limit = limit.max(1);
        let total_items: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM transcript_items WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok(r.get::<_, i64>(0)? as usize),
        )?;

        let now_ms = current_epoch_ms();
        let mut stmt = self.conn.prepare(
            "SELECT item_seq, payload_json, created_at_ms
             FROM transcript_items
             WHERE thread_id = ?1 AND item_seq < ?2
             ORDER BY item_seq DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![thread_id, before_seq, limit as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;

        let mut items = Vec::new();
        for row in rows {
            let (item_seq, json, created_at_ms) = row?;
            let item = parse_transcript_item_with_timestamp(&json, created_at_ms, now_ms)?;
            items.push(SequencedTranscriptItem { item_seq, item });
        }
        items.reverse();

        self.build_transcript_page(thread_id, items, total_items)
    }

    /// Loads all transcript items in `[target_seq, before_seq)` chronologically ascending in a
    /// single batch so clicking an unloaded Prompt Anchor prepends the full history up to
    /// `target_seq` and computes accurate `earliest_seq` / `has_more` metadata (`WO-028`).
    pub fn load_transcript_page_until_seq(
        &self,
        thread_id: &str,
        target_seq: i64,
        before_seq: i64,
    ) -> Result<TranscriptPage, StoreError> {
        let total_items: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM transcript_items WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok(r.get::<_, i64>(0)? as usize),
        )?;

        if target_seq >= before_seq {
            let has_more = self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM transcript_items
                    WHERE thread_id = ?1 AND item_seq < ?2
                )",
                params![thread_id, before_seq],
                |r| r.get::<_, bool>(0),
            )?;
            return Ok(TranscriptPage {
                thread_id: thread_id.to_string(),
                items: Vec::new(),
                earliest_seq: None,
                latest_seq: None,
                total_items,
                has_more,
                has_newer: false,
                payload_blobs: Vec::new(),
            });
        }

        let now_ms = current_epoch_ms();
        let mut stmt = self.conn.prepare(
            "SELECT item_seq, payload_json, created_at_ms
             FROM transcript_items
             WHERE thread_id = ?1 AND item_seq >= ?2 AND item_seq < ?3
             ORDER BY item_seq ASC",
        )?;
        let rows = stmt.query_map(params![thread_id, target_seq, before_seq], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;

        let mut items = Vec::new();
        for row in rows {
            let (item_seq, json, created_at_ms) = row?;
            let item = parse_transcript_item_with_timestamp(&json, created_at_ms, now_ms)?;
            items.push(SequencedTranscriptItem { item_seq, item });
        }

        let mut page = self.build_transcript_page(thread_id, items, total_items)?;
        if page.earliest_seq.is_none() {
            page.has_more = self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM transcript_items
                    WHERE thread_id = ?1 AND item_seq < ?2
                )",
                params![thread_id, before_seq],
                |r| r.get::<_, bool>(0),
            )?;
        }
        Ok(page)
    }

    /// Lists all real user-prompt navigation anchors for `thread_id` across the entire persisted
    /// transcript (including unloaded history), strictly excluding `thread watch` wake messages
    /// and attaching the last non-empty assistant reply preview per turn (`WO-028`).
    pub fn list_thread_user_prompt_anchors(
        &self,
        thread_id: &str,
    ) -> Result<Vec<ThreadPromptAnchor>, StoreError> {
        let now_ms = current_epoch_ms();
        let mut stmt = self.conn.prepare(
            "SELECT item_seq, payload_json, created_at_ms
             FROM transcript_items
             WHERE thread_id = ?1
               AND item_kind IN ('user', 'assistant')
             ORDER BY item_seq ASC",
        )?;
        let rows = stmt.query_map(params![thread_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;

        let mut parsed: Vec<(i64, TranscriptItem)> = Vec::new();
        for row in rows {
            let (item_seq, json, created_at_ms) = row?;
            let item = parse_transcript_item_with_timestamp(&json, created_at_ms, now_ms)?;
            parsed.push((item_seq, item));
        }

        Ok(build_prompt_anchors_from_items(
            parsed.iter().map(|(seq, item)| (*seq, item)),
        ))
    }

    /// Loads up to `limit` newer transcript items strictly following `after_seq` (`item_seq > after_seq`,
    /// ordered chronologically ascending) for incremental snapshot resynchronization (`M6-05`).
    pub fn load_transcript_after(
        &self,
        thread_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<TranscriptPage, StoreError> {
        let limit = limit.max(1);
        let total_items: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM transcript_items WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok(r.get::<_, i64>(0)? as usize),
        )?;

        let now_ms = current_epoch_ms();
        let mut stmt = self.conn.prepare(
            "SELECT item_seq, payload_json, created_at_ms
             FROM transcript_items
             WHERE thread_id = ?1 AND item_seq > ?2
             ORDER BY item_seq ASC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![thread_id, after_seq, (limit + 1) as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;

        let mut items = Vec::new();
        let mut has_more_after = false;
        for row in rows {
            let (item_seq, json, created_at_ms) = row?;
            if items.len() >= limit {
                has_more_after = true;
                break;
            }
            let item = parse_transcript_item_with_timestamp(&json, created_at_ms, now_ms)?;
            items.push(SequencedTranscriptItem { item_seq, item });
        }

        let mut page = self.build_transcript_page(thread_id, items, total_items)?;
        page.has_more = has_more_after;
        Ok(page)
    }

    pub(super) fn build_transcript_page(
        &self,
        thread_id: &str,
        items: Vec<SequencedTranscriptItem>,
        total_items: usize,
    ) -> Result<TranscriptPage, StoreError> {
        let earliest_seq = items.first().map(|s| s.item_seq);
        let latest_seq = items.last().map(|s| s.item_seq);
        let has_more = if let Some(earliest) = earliest_seq {
            self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM transcript_items
                    WHERE thread_id = ?1 AND item_seq < ?2
                )",
                params![thread_id, earliest],
                |r| r.get::<_, bool>(0),
            )?
        } else {
            false
        };
        let has_newer = if let Some(latest) = latest_seq {
            self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM transcript_items
                    WHERE thread_id = ?1 AND item_seq > ?2
                )",
                params![thread_id, latest],
                |r| r.get::<_, bool>(0),
            )?
        } else {
            false
        };

        let mut payload_blobs = Vec::new();
        for seq_item in &items {
            if let Some(meta) = self.get_payload_blob_meta(thread_id, seq_item.item.id())? {
                payload_blobs.push(meta);
            }
        }

        Ok(TranscriptPage {
            thread_id: thread_id.to_string(),
            items,
            earliest_seq,
            latest_seq,
            total_items,
            has_more,
            has_newer,
            payload_blobs,
        })
    }

    /// Reads the latest committed (`is_streaming == false`) assistant final reply for `thread_id`,
    /// strictly excluding tool calls/outputs, interaction cards, system notices, and `payload_blobs`,
    /// bounded by UTF-8 `max_bytes` (`M4-09`).
    pub fn read_thread_result(
        &self,
        thread_id: &str,
        max_bytes: usize,
    ) -> Result<ThreadReadResultView, StoreError> {
        let budget = max_bytes.max(1);
        let latest_seq: Option<i64> = self.conn.query_row(
            "SELECT MAX(item_seq) FROM transcript_items WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )?;

        let now_ms = current_epoch_ms();
        let mut stmt = self.conn.prepare(
            "SELECT item_seq, payload_json, created_at_ms
             FROM transcript_items
             WHERE thread_id = ?1 AND item_kind = 'assistant'
             ORDER BY item_seq DESC",
        )?;
        let mut rows = stmt.query(params![thread_id])?;
        let mut result = None;
        while let Some(row) = rows.next()? {
            let item_seq: i64 = row.get(0)?;
            let payload_json: String = row.get(1)?;
            let created_at_ms: i64 = row.get(2)?;
            let item = parse_transcript_item_with_timestamp(&payload_json, created_at_ms, now_ms)?;
            if let TranscriptItem::AssistantMessage {
                id,
                content,
                timestamp,
                is_streaming: false,
                ..
            } = item
            {
                let content_sha256 = sha256_hex(content.as_bytes());
                let full_byte_len = content.len();
                let (snippet, truncated) = truncate_utf8_bytes(&content, budget);
                let byte_len = snippet.len();
                result = Some(ThreadReadResultItem {
                    item_seq,
                    item_id: id,
                    content: snippet.to_string(),
                    content_sha256,
                    timestamp,
                    byte_len,
                    full_byte_len,
                    truncated,
                });
                break;
            }
        }

        Ok(ThreadReadResultView {
            latest_seq,
            max_bytes: budget,
            result,
        })
    }

    /// Reads one exact pinned user or finalized (`is_streaming == false`) assistant message at
    /// `item_seq` for `thread_id`, returning its full-content SHA-256 digest (`content_sha256`)
    /// computed prior to any `max_bytes` truncation (`V3-05`).
    pub fn read_thread_item_at_seq(
        &self,
        thread_id: &str,
        item_seq: i64,
        max_bytes: usize,
    ) -> Result<ThreadReadPinnedView, StoreError> {
        let budget = max_bytes.max(1);
        let latest_seq: Option<i64> = self.conn.query_row(
            "SELECT MAX(item_seq) FROM transcript_items WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )?;

        let now_ms = current_epoch_ms();
        let row_opt: Option<(i64, String, i64)> = self
            .conn
            .query_row(
                "SELECT item_seq, payload_json, created_at_ms
                 FROM transcript_items
                 WHERE thread_id = ?1 AND item_seq = ?2",
                params![thread_id, item_seq],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        let Some((seq, payload_json, created_at_ms)) = row_opt else {
            return Ok(ThreadReadPinnedView {
                requested_seq: item_seq,
                latest_seq,
                max_bytes: budget,
                item: None,
            });
        };

        let parsed = parse_transcript_item_with_timestamp(&payload_json, created_at_ms, now_ms)?;
        let (id, role, content, timestamp) = match parsed {
            TranscriptItem::UserMessage {
                id,
                content,
                timestamp,
                ..
            } => (id, "user", content, timestamp),
            TranscriptItem::AssistantMessage {
                id,
                content,
                timestamp,
                is_streaming: false,
                ..
            } => (id, "assistant", content, timestamp),
            TranscriptItem::AssistantMessage {
                is_streaming: true, ..
            } => {
                return Err(StoreError::InvalidInput(format!(
                    "item_seq {seq} is still streaming and not yet finalized"
                )));
            }
            _ => {
                return Err(StoreError::InvalidInput(format!(
                    "item_seq {seq} is not a readable user or finalized assistant message"
                )));
            }
        };

        let content_sha256 = sha256_hex(content.as_bytes());
        let full_byte_len = content.len();
        let (snippet, truncated) = truncate_utf8_bytes(&content, budget);
        let byte_len = snippet.len();

        Ok(ThreadReadPinnedView {
            requested_seq: item_seq,
            latest_seq,
            max_bytes: budget,
            item: Some(ThreadReadPinnedItem {
                item_seq: seq,
                item_id: id,
                role: role.to_string(),
                content: snippet.to_string(),
                content_sha256,
                timestamp,
                byte_len,
                full_byte_len,
                truncated,
            }),
        })
    }

    /// Read-only helper listing recent user and finalized (`is_streaming == false`) assistant
    /// messages across current and historical local threads for the composer `@` pinned-message
    /// completion overlay (`V3-15`). Zero schema changes; returns compact previews only.
    pub fn list_recent_pinnable_messages(
        &self,
        workspace_id: Option<&str>,
        active_thread_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PinnedMessageCandidate>, StoreError> {
        let cap = limit.clamp(1, 64);
        let ws_key = workspace_id.unwrap_or("").trim();
        let active_key = active_thread_id.unwrap_or("").trim();
        let fetch_limit = (cap * 3) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT ti.thread_id, t.title, t.harness, ti.item_seq, ti.payload_json
             FROM transcript_items ti
             INNER JOIN threads t ON t.id = ti.thread_id
             WHERE ti.item_kind IN ('user', 'assistant')
               AND t.archived_at_ms IS NULL
             ORDER BY
                 CASE WHEN ti.thread_id = ?1 THEN 0 ELSE 1 END ASC,
                 CASE WHEN ?2 != '' AND t.project_id = ?2 THEN 0 ELSE 1 END ASC,
                 t.updated_at_ms DESC,
                 ti.item_seq DESC
             LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![active_key, ws_key, fetch_limit])?;
        let mut out = Vec::with_capacity(cap);
        while let Some(row) = rows.next()? {
            if out.len() >= cap {
                break;
            }
            let thread_id: String = row.get(0)?;
            let thread_title: String = row.get(1)?;
            let harness_code: String = row.get(2)?;
            let item_seq: i64 = row.get(3)?;
            let payload_json: String = row.get(4)?;
            let Ok(item) = serde_json::from_str::<TranscriptItem>(&payload_json) else {
                continue;
            };
            let (role, content, timestamp) = match item {
                TranscriptItem::UserMessage {
                    content, timestamp, ..
                } if !content.trim().is_empty() => ("user", content, timestamp),
                TranscriptItem::AssistantMessage {
                    content,
                    timestamp,
                    is_streaming: false,
                    ..
                } if !content.trim().is_empty() => ("assistant", content, timestamp),
                _ => continue,
            };
            let harness = HarnessKind::from_code(&harness_code).unwrap_or(HarnessKind::Codex);
            out.push(PinnedMessageCandidate {
                is_current_thread: !active_key.is_empty() && thread_id == active_key,
                thread_id,
                host_id: None,
                host_display_name: None,
                thread_title,
                harness,
                item_seq,
                role: role.to_string(),
                preview: compact_pinned_message_preview(&content),
                timestamp,
            });
        }
        Ok(out)
    }

    /// Paginates user and finalized (`is_streaming == false`) assistant messages for `thread_id`
    /// using SQLite `item_seq` cursors (`before_seq` or `after_seq`) and a strict UTF-8 `max_bytes`
    /// budget (`M4-09`). Strictly excludes tool outputs, interaction cards, notices, and blobs,
    /// and never fabricates turn counts.
    pub fn read_thread_messages(
        &self,
        thread_id: &str,
        before_seq: Option<i64>,
        after_seq: Option<i64>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<ThreadReadMessagesView, StoreError> {
        if before_seq.is_some() && after_seq.is_some() {
            return Err(StoreError::InvalidInput(
                "before_seq and after_seq cannot be specified together".into(),
            ));
        }

        let effective_limit = limit.max(1);
        let budget = max_bytes.max(1);
        let mut messages: Vec<ThreadReadMessageItem> = Vec::new();
        let mut total_bytes = 0usize;
        let mut has_more = false;
        let mut view_truncated = false;

        let now_ms = current_epoch_ms();
        let mut push_candidate =
            |item_seq: i64, payload_json: &str, created_at_ms: i64| -> Result<bool, StoreError> {
                let item =
                    parse_transcript_item_with_timestamp(payload_json, created_at_ms, now_ms)?;
            let (id, role, content, timestamp) = match item {
                TranscriptItem::UserMessage {
                    id,
                    content,
                    timestamp,
                    ..
                } => (id, "user", content, timestamp),
                TranscriptItem::AssistantMessage {
                    id,
                    content,
                    timestamp,
                    is_streaming: false,
                    ..
                } => (id, "assistant", content, timestamp),
                _ => return Ok(true),
            };

            if messages.len() >= effective_limit
                || messages.first().is_some_and(|m| m.truncated)
            {
                has_more = true;
                return Ok(false);
            }

            let content_sha256 = sha256_hex(content.as_bytes());
            let content_len = content.len();
            if total_bytes.saturating_add(content_len) <= budget {
                total_bytes += content_len;
                messages.push(ThreadReadMessageItem {
                    item_seq,
                    item_id: id,
                    role: role.to_string(),
                    content,
                    content_sha256,
                    timestamp,
                    byte_len: content_len,
                    full_byte_len: content_len,
                    truncated: false,
                });
                return Ok(true);
            }

            if messages.is_empty() {
                // Single message exceeds the entire page budget: truncate cleanly on UTF-8 boundary
                // so cursor pagination always makes forward progress.
                let (snippet, was_truncated) = truncate_utf8_bytes(&content, budget);
                let byte_len = snippet.len();
                total_bytes = byte_len;
                view_truncated |= was_truncated;
                messages.push(ThreadReadMessageItem {
                    item_seq,
                    item_id: id,
                    role: role.to_string(),
                    content: snippet.to_string(),
                    content_sha256,
                    timestamp,
                    byte_len,
                    full_byte_len: content_len,
                    truncated: was_truncated,
                });
                return Ok(true);
            }

            has_more = true;
            view_truncated = true;
            Ok(false)
        };

        if let Some(after) = after_seq {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, payload_json, created_at_ms
                 FROM transcript_items
                 WHERE thread_id = ?1
                   AND item_kind IN ('user', 'assistant')
                   AND item_seq > ?2
                 ORDER BY item_seq ASC",
            )?;
            let mut rows = stmt.query(params![thread_id, after])?;
            while let Some(row) = rows.next()? {
                let item_seq: i64 = row.get(0)?;
                let payload_json: String = row.get(1)?;
                let created_at_ms: i64 = row.get(2)?;
                if !push_candidate(item_seq, &payload_json, created_at_ms)? {
                    break;
                }
            }
        } else if let Some(before) = before_seq {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, payload_json, created_at_ms
                 FROM transcript_items
                 WHERE thread_id = ?1
                   AND item_kind IN ('user', 'assistant')
                   AND item_seq < ?2
                 ORDER BY item_seq DESC",
            )?;
            let mut rows = stmt.query(params![thread_id, before])?;
            while let Some(row) = rows.next()? {
                let item_seq: i64 = row.get(0)?;
                let payload_json: String = row.get(1)?;
                let created_at_ms: i64 = row.get(2)?;
                if !push_candidate(item_seq, &payload_json, created_at_ms)? {
                    break;
                }
            }
            messages.reverse();
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, payload_json, created_at_ms
                 FROM transcript_items
                 WHERE thread_id = ?1
                   AND item_kind IN ('user', 'assistant')
                 ORDER BY item_seq DESC",
            )?;
            let mut rows = stmt.query(params![thread_id])?;
            while let Some(row) = rows.next()? {
                let item_seq: i64 = row.get(0)?;
                let payload_json: String = row.get(1)?;
                let created_at_ms: i64 = row.get(2)?;
                if !push_candidate(item_seq, &payload_json, created_at_ms)? {
                    break;
                }
            }
            messages.reverse();
        }

        let earliest_seq = messages.first().map(|m| m.item_seq);
        let latest_seq = messages.last().map(|m| m.item_seq);
        let next_before_seq = if after_seq.is_none() && has_more {
            earliest_seq
        } else {
            None
        };
        let next_after_seq = latest_seq;

        Ok(ThreadReadMessagesView {
            earliest_seq,
            latest_seq,
            next_before_seq,
            next_after_seq,
            has_more,
            total_bytes,
            max_bytes: budget,
            truncated: view_truncated,
            messages,
        })
    }

    /// Stores a large command output or unified Diff out-of-line in `payload_blobs`.
    pub fn put_payload_blob(
        &mut self,
        item_id: &str,
        thread_id: &str,
        kind: PayloadBlobKind,
        content: &str,
        now_ms: i64,
    ) -> Result<PayloadBlobMeta, StoreError> {
        let byte_len = content.len();
        let line_count = count_text_lines(content);
        self.conn.execute(
            "INSERT INTO payload_blobs (
                thread_id, item_id, kind, content, byte_len, line_count, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(thread_id, item_id) DO UPDATE SET
                kind = excluded.kind,
                content = excluded.content,
                byte_len = excluded.byte_len,
                line_count = excluded.line_count,
                updated_at_ms = excluded.updated_at_ms",
            params![
                thread_id,
                item_id,
                kind.code(),
                content,
                byte_len as i64,
                line_count as i64,
                now_ms,
            ],
        )?;
        Ok(PayloadBlobMeta {
            item_id: item_id.to_string(),
            thread_id: thread_id.to_string(),
            kind,
            byte_len,
            line_count,
        })
    }

    /// Reads lightweight metadata for a stored payload blob scoped by `(thread_id, item_id)`
    /// without reading its content.
    pub fn get_payload_blob_meta(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<Option<PayloadBlobMeta>, StoreError> {
        self.conn
            .query_row(
                "SELECT item_id, thread_id, kind, byte_len, line_count
                 FROM payload_blobs
                 WHERE thread_id = ?1 AND item_id = ?2",
                params![thread_id, item_id],
                |row| {
                    let kind_code: String = row.get(2)?;
                    let kind = PayloadBlobKind::from_code(&kind_code)
                        .unwrap_or(PayloadBlobKind::TextDetail);
                    Ok(PayloadBlobMeta {
                        item_id: row.get(0)?,
                        thread_id: row.get(1)?,
                        kind,
                        byte_len: row.get::<_, i64>(3)? as usize,
                        line_count: row.get::<_, i64>(4)? as usize,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Reads an on-demand byte range or line range slice from `payload_blobs` scoped strictly
    /// by `(thread_id, item_id)`.
    ///
    /// Byte ranges use SQLite `SUBSTR(CAST(content AS BLOB), ...)` so multi-megabyte blobs
    /// are never loaded whole into RAM, and snap cleanly to UTF-8 character boundaries.
    pub fn read_payload_slice(
        &self,
        thread_id: &str,
        item_id: &str,
        range: PayloadSliceRange,
    ) -> Result<Option<PayloadSlice>, StoreError> {
        let Some(meta) = self.get_payload_blob_meta(thread_id, item_id)? else {
            return Ok(None);
        };

        match range {
            PayloadSliceRange::Bytes { offset, limit } => {
                if offset >= meta.byte_len || limit == 0 {
                    return Ok(Some(PayloadSlice {
                        item_id: meta.item_id,
                        thread_id: meta.thread_id,
                        kind: meta.kind,
                        content: String::new(),
                        range,
                        next_cursor: offset.min(meta.byte_len),
                        total_bytes: meta.byte_len,
                        total_lines: meta.line_count,
                        has_more: offset < meta.byte_len,
                    }));
                }

                // Read up to `limit + 6` bytes from SQLite so UTF-8 boundaries at both ends snap cleanly.
                let sql_start = (offset as i64).saturating_add(1);
                let sql_len = (limit.saturating_add(6)) as i64;
                let raw: Vec<u8> = self.conn.query_row(
                    "SELECT SUBSTR(CAST(content AS BLOB), ?1, ?2)
                     FROM payload_blobs
                     WHERE thread_id = ?3 AND item_id = ?4",
                    params![sql_start, sql_len, thread_id, item_id],
                    |row| row.get(0),
                )?;

                let (text, start_skip, byte_len_taken) = slice_utf8_bytes(&raw, limit);
                let next_cursor = offset
                    .saturating_add(start_skip)
                    .saturating_add(byte_len_taken)
                    .min(meta.byte_len);

                Ok(Some(PayloadSlice {
                    item_id: meta.item_id,
                    thread_id: meta.thread_id,
                    kind: meta.kind,
                    content: text,
                    range,
                    next_cursor,
                    total_bytes: meta.byte_len,
                    total_lines: meta.line_count,
                    has_more: next_cursor < meta.byte_len,
                }))
            }
            PayloadSliceRange::Lines {
                start_line,
                line_count,
            } => {
                if start_line >= meta.line_count || line_count == 0 {
                    return Ok(Some(PayloadSlice {
                        item_id: meta.item_id,
                        thread_id: meta.thread_id,
                        kind: meta.kind,
                        content: String::new(),
                        range,
                        next_cursor: start_line.min(meta.line_count),
                        total_bytes: meta.byte_len,
                        total_lines: meta.line_count,
                        has_more: start_line < meta.line_count,
                    }));
                }

                let full: String = self.conn.query_row(
                    "SELECT content FROM payload_blobs WHERE thread_id = ?1 AND item_id = ?2",
                    params![thread_id, item_id],
                    |row| row.get(0),
                )?;

                let selected: Vec<&str> = full.lines().skip(start_line).take(line_count).collect();
                let returned_lines = selected.len();
                let next_cursor = start_line.saturating_add(returned_lines);

                Ok(Some(PayloadSlice {
                    item_id: meta.item_id,
                    thread_id: meta.thread_id,
                    kind: meta.kind,
                    content: selected.join("\n"),
                    range,
                    next_cursor,
                    total_bytes: meta.byte_len,
                    total_lines: meta.line_count,
                    has_more: next_cursor < meta.line_count,
                }))
            }
        }
    }

    /// Saves or clears a versioned [`DraftPayload`] (`Schema v4`/`v10`, `M4-06`/`V3-14`).
    ///
    /// Strictly enforces `WHERE excluded.version >= drafts.version` (or `version <= ?2` on empty
    /// delete), silently ignoring stale older versions. Image attachment rows in
    /// `draft_attachments` share the exact same `draft_version` optimistic lock transactionally.
    pub fn save_draft(&mut self, payload: &DraftPayload, now_ms: i64) -> Result<bool, StoreError> {
        if !payload.images.is_empty() {
            validate_image_attachments_batch(&payload.images, None)
                .map_err(StoreError::InvalidInput)?;
        }
        let key = payload.thread_id().unwrap_or("");
        let version = payload.version as i64;
        let refs_json = encode_draft_attachments_with_files_json(
            &payload.references,
            &payload.annotations,
            &payload.files,
        )?;
        let refs = if refs_json.trim().is_empty() {
            "[]"
        } else {
            refs_json.trim()
        };
        let is_empty_draft = payload.text.is_empty()
            && is_draft_attachments_json_empty(refs)
            && payload.images.is_empty()
            && payload.files.is_empty();

        let tx = self.conn.transaction()?;
        if is_empty_draft {
            let deleted = tx.execute(
                "DELETE FROM drafts WHERE draft_key = ?1 AND version <= ?2",
                params![key, version],
            )?;
            tx.commit()?;
            return Ok(deleted > 0);
        }

        let changed = tx.execute(
            "INSERT INTO drafts (draft_key, text, version, references_json, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(draft_key) DO UPDATE SET
                text = excluded.text,
                version = excluded.version,
                references_json = excluded.references_json,
                updated_at_ms = excluded.updated_at_ms
             WHERE excluded.version >= drafts.version",
            params![key, payload.text, version, refs, now_ms],
        )?;
        if changed > 0 {
            tx.execute(
                "DELETE FROM draft_attachments WHERE draft_key = ?1",
                params![key],
            )?;
            for (ordinal, img) in payload.images.iter().enumerate() {
                tx.execute(
                    "INSERT INTO draft_attachments (
                        draft_key, ordinal, attachment_id, rel_path, mime_type,
                        byte_len, width, height, sha256, file_name, created_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        key,
                        ordinal as i64,
                        img.id,
                        img.rel_path,
                        img.mime_type,
                        img.byte_len as i64,
                        img.width as i64,
                        img.height as i64,
                        img.sha256,
                        img.file_name,
                        now_ms,
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Lists persisted [`ImageAttachment`] rows for one `draft_key` (`Schema v10`).
    pub fn list_draft_attachments(
        &self,
        draft_key: &str,
    ) -> Result<Vec<ImageAttachment>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT attachment_id, rel_path, mime_type, byte_len, width, height, sha256, file_name
             FROM draft_attachments
             WHERE draft_key = ?1
             ORDER BY ordinal ASC",
        )?;
        let rows = stmt.query_map(params![draft_key], |row| {
            Ok(ImageAttachment {
                id: row.get(0)?,
                rel_path: row.get(1)?,
                mime_type: row.get(2)?,
                byte_len: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                width: u32::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                height: u32::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                sha256: row.get(6)?,
                file_name: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Lists persisted [`ImageAttachment`] rows for one `(thread_id, item_id)` (`Schema v10`).
    pub fn list_message_attachments(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<Vec<ImageAttachment>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT attachment_id, rel_path, mime_type, byte_len, width, height, sha256, file_name
             FROM message_attachments
             WHERE thread_id = ?1 AND item_id = ?2
             ORDER BY ordinal ASC",
        )?;
        let rows = stmt.query_map(params![thread_id, item_id], |row| {
            Ok(ImageAttachment {
                id: row.get(0)?,
                rel_path: row.get(1)?,
                mime_type: row.get(2)?,
                byte_len: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                width: u32::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                height: u32::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                sha256: row.get(6)?,
                file_name: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Loads one versioned [`DraftPayload`] by `thread_id` (`None` = empty-state draft).
    pub fn load_draft(&self, thread_id: Option<&str>) -> Result<Option<DraftPayload>, StoreError> {
        let Some(rec) = self.load_draft_record(thread_id)? else {
            return Ok(None);
        };
        let (references, annotations, files) =
            decode_draft_attachments_with_files_json(&rec.references_json);
        let images = self.list_draft_attachments(&rec.draft_key)?;
        Ok(Some(DraftPayload {
            draft_key: rec.draft_key,
            text: rec.text,
            references,
            annotations,
            images,
            files,
            version: u64::try_from(rec.version).unwrap_or(0),
        }))
    }

    /// Loads all persisted drafts as legacy text map (both per-thread and empty-state `None` key).
    pub fn load_all_drafts(&self) -> Result<BTreeMap<Option<String>, String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT draft_key, text FROM drafts ORDER BY draft_key ASC")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut drafts = BTreeMap::new();
        for row in rows {
            let (key, text) = row?;
            let map_key = if key.is_empty() { None } else { Some(key) };
            drafts.insert(map_key, text);
        }
        Ok(drafts)
    }

    /// Loads all persisted versioned [`DraftPayload`] rows (`Schema v4`, `M4-06`).
    pub fn load_all_draft_payloads(
        &self,
    ) -> Result<BTreeMap<Option<String>, DraftPayload>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT draft_key, text, version, references_json
             FROM drafts
             ORDER BY draft_key ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut payloads = BTreeMap::new();
        for row in rows {
            let (draft_key, text, version, references_json) = row?;
            let (references, annotations, files) =
                decode_draft_attachments_with_files_json(&references_json);
            let images = self.list_draft_attachments(&draft_key)?;
            let map_key = if draft_key.is_empty() {
                None
            } else {
                Some(draft_key.clone())
            };
            payloads.insert(
                map_key,
                DraftPayload {
                    draft_key,
                    text,
                    references,
                    annotations,
                    images,
                    files,
                    version: u64::try_from(version).unwrap_or(0),
                },
            );
        }
        Ok(payloads)
    }

    /// Saves or clears a versioned draft row (`Schema v4`), ignoring stale writes whose
    /// `version` is older than the currently persisted row. Returns `true` if applied.
    pub fn save_draft_versioned(
        &mut self,
        thread_id: Option<&str>,
        text: &str,
        version: i64,
        references_json: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let key = thread_id.unwrap_or("");
        let refs = if references_json.trim().is_empty() {
            "[]"
        } else {
            references_json.trim()
        };
        let is_empty_draft = text.is_empty() && is_draft_attachments_json_empty(refs);
        if is_empty_draft {
            let deleted = self.conn.execute(
                "DELETE FROM drafts WHERE draft_key = ?1 AND version <= ?2",
                params![key, version],
            )?;
            return Ok(deleted > 0);
        }
        let changed = self.conn.execute(
            "INSERT INTO drafts (draft_key, text, version, references_json, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(draft_key) DO UPDATE SET
                text = excluded.text,
                version = excluded.version,
                references_json = excluded.references_json,
                updated_at_ms = excluded.updated_at_ms
             WHERE excluded.version >= drafts.version",
            params![key, text, version, refs, now_ms],
        )?;
        Ok(changed > 0)
    }

    /// Loads one versioned draft record (`Schema v4`).
    pub fn load_draft_record(
        &self,
        thread_id: Option<&str>,
    ) -> Result<Option<DraftRecord>, StoreError> {
        let key = thread_id.unwrap_or("");
        self.conn
            .query_row(
                "SELECT draft_key, text, version, references_json, updated_at_ms
                 FROM drafts
                 WHERE draft_key = ?1",
                params![key],
                |row| {
                    Ok(DraftRecord {
                        draft_key: row.get(0)?,
                        text: row.get(1)?,
                        version: row.get(2)?,
                        references_json: row.get(3)?,
                        updated_at_ms: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Appends one incremental event record into `event_journal`.
    pub fn append_journal_event(
        &mut self,
        thread_id: Option<&str>,
        event_type: &str,
        payload_json: &str,
        now_ms: i64,
    ) -> Result<i64, StoreError> {
        self.conn.execute(
            "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![thread_id, event_type, payload_json, now_ms],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Reads incremental journal entries after `after_seq` (optionally scoped to `thread_id`).
    pub fn read_journal_events(
        &self,
        thread_id: Option<&str>,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, StoreError> {
        let limit = limit.max(1) as i64;
        let mut entries = Vec::new();
        if let Some(tid) = thread_id {
            let mut stmt = self.conn.prepare(
                "SELECT seq, thread_id, event_type, payload_json, created_at_ms
                 FROM event_journal
                 WHERE thread_id = ?1 AND seq > ?2
                 ORDER BY seq ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![tid, after_seq, limit], |row| {
                Ok(JournalEntry {
                    seq: row.get(0)?,
                    thread_id: row.get(1)?,
                    event_type: row.get(2)?,
                    payload_json: row.get(3)?,
                    created_at_ms: row.get(4)?,
                })
            })?;
            for row in rows {
                entries.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT seq, thread_id, event_type, payload_json, created_at_ms
                 FROM event_journal
                 WHERE seq > ?1
                 ORDER BY seq ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![after_seq, limit], |row| {
                Ok(JournalEntry {
                    seq: row.get(0)?,
                    thread_id: row.get(1)?,
                    event_type: row.get(2)?,
                    payload_json: row.get(3)?,
                    created_at_ms: row.get(4)?,
                })
            })?;
            for row in rows {
                entries.push(row?);
            }
        }
        Ok(entries)
    }

    /// Reads a raw key-value preference from `app_preferences` (`Schema v6`, `M5-04`).
    pub fn get_preference(&self, key: &str) -> Result<Option<String>, StoreError> {
        let key = key.trim();
        if key.is_empty() {
            return Err(StoreError::InvalidInput(
                "preference key must not be empty".into(),
            ));
        }
        let value = self
            .conn
            .query_row(
                "SELECT value FROM app_preferences WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(value)
    }

    /// Upserts a raw key-value preference in `app_preferences` (`Schema v6`, `M5-04`).
    pub fn set_preference(
        &mut self,
        key: &str,
        value: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let key = key.trim();
        if key.is_empty() {
            return Err(StoreError::InvalidInput(
                "preference key must not be empty".into(),
            ));
        }
        self.conn.execute(
            "INSERT INTO app_preferences (key, value, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                value = excluded.value,
                updated_at_ms = excluded.updated_at_ms",
            params![key, value, now_ms],
        )?;
        Ok(())
    }

    /// Reads the persisted `background_host_mode` flag (defaults to `false` = `DesktopCoupled`, `M5-04`).
    pub fn get_background_host_mode(&self) -> Result<bool, StoreError> {
        let raw = self.get_preference(PREF_BACKGROUND_HOST_MODE)?;
        Ok(matches!(
            raw.as_deref().map(str::trim),
            Some("true" | "1" | "TRUE" | "yes")
        ))
    }

    /// Persists the explicit user `background_host_mode` preference (`M5-04`).
    pub fn set_background_host_mode(
        &mut self,
        enabled: bool,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let encoded = if enabled { "true" } else { "false" };
        self.set_preference(PREF_BACKGROUND_HOST_MODE, encoded, now_ms)?;
        Ok(enabled)
    }

    /// Reads the persisted long-session auto-maintenance policy from `app_preferences` (`WO-125`).
    ///
    /// Missing keys, empty strings, or corrupted JSON safely fall back to
    /// [`LongSessionPolicyConfig::default`] (`enabled: false`).
    pub fn get_long_session_policy(&self) -> Result<LongSessionPolicyConfig, StoreError> {
        let Some(raw) = self.get_preference(PREF_LONG_SESSION_POLICY_JSON)? else {
            return Ok(LongSessionPolicyConfig::default());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(LongSessionPolicyConfig::default());
        }
        match serde_json::from_str::<LongSessionPolicyConfig>(trimmed) {
            Ok(parsed) => Ok(parsed.normalized()),
            Err(_) => Ok(LongSessionPolicyConfig::default()),
        }
    }

    /// Normalizes and persists the long-session auto-maintenance policy into `app_preferences` (`WO-125`).
    pub fn set_long_session_policy(
        &mut self,
        policy: LongSessionPolicyConfig,
        now_ms: i64,
    ) -> Result<LongSessionPolicyConfig, StoreError> {
        let normalized = policy.normalized();
        let encoded = serde_json::to_string(&normalized)?;
        self.set_preference(PREF_LONG_SESSION_POLICY_JSON, &encoded, now_ms)?;
        Ok(normalized)
    }

    /// Reads sorted, deduplicated local thread IDs with long-session auto-maintenance enabled (`WO-127`).
    ///
    /// Missing keys, empty strings, or corrupted JSON safely fall back to an empty list.
    pub fn get_long_session_enabled_threads(&self) -> Result<Vec<String>, StoreError> {
        let Some(raw) = self.get_preference(PREF_LONG_SESSION_ENABLED_THREADS_JSON)? else {
            return Ok(Vec::new());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed) else {
            return Ok(Vec::new());
        };
        let mut set = std::collections::BTreeSet::new();
        for id in parsed {
            let clean = id.trim();
            if !clean.is_empty() {
                set.insert(clean.to_string());
            }
        }
        Ok(set.into_iter().collect())
    }

    /// Toggles long-session auto-maintenance for `thread_id` and persists the sorted unique list (`WO-127`).
    pub fn set_thread_long_session_enabled(
        &mut self,
        thread_id: &str,
        enabled: bool,
        now_ms: i64,
    ) -> Result<Vec<String>, StoreError> {
        let tid = thread_id.trim();
        if tid.is_empty() {
            return Err(StoreError::InvalidInput("thread_id must not be empty".into()));
        }
        let mut set: std::collections::BTreeSet<String> =
            self.get_long_session_enabled_threads()?.into_iter().collect();
        if enabled {
            set.insert(tid.to_string());
        } else {
            set.remove(tid);
        }
        let list: Vec<String> = set.into_iter().collect();
        let encoded = serde_json::to_string(&list)?;
        self.set_preference(PREF_LONG_SESSION_ENABLED_THREADS_JSON, &encoded, now_ms)?;
        Ok(list)
    }

    /// Reads the persisted default cloud Relay WSS URL from `app_preferences` (`M7-03`).
    pub fn get_peer_relay_url(&self) -> Result<Option<String>, StoreError> {
        let raw = self.get_preference(PREF_PEER_RELAY_URL)?;
        Ok(raw
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()))
    }

    /// Persists or clears the default cloud Relay WSS URL in `app_preferences` (`M7-03`).
    pub fn set_peer_relay_url(
        &mut self,
        relay_url: Option<&str>,
        now_ms: i64,
    ) -> Result<Option<String>, StoreError> {
        match relay_url.map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => {
                let normalized = crate::peer::validate_relay_url(url)
                    .map_err(|err| StoreError::InvalidInput(err.to_string()))?;
                self.set_preference(PREF_PEER_RELAY_URL, &normalized, now_ms)?;
                Ok(Some(normalized))
            }
            None => {
                self.conn.execute(
                    "DELETE FROM app_preferences WHERE key = ?1",
                    params![PREF_PEER_RELAY_URL],
                )?;
                Ok(None)
            }
        }
    }

    fn agy_workspace_commands_pref_key(workspace_id: &str) -> Result<String, StoreError> {
        let ws = workspace_id.trim();
        if ws.is_empty() {
            return Err(StoreError::InvalidInput(
                "workspace_id must not be empty".into(),
            ));
        }
        Ok(format!("{PREF_AGY_WORKSPACE_COMMANDS_PREFIX}{ws}"))
    }

    /// Persists the latest `agy` ACP `available_commands_update` list for `workspace_id` in
    /// `app_preferences` so blank/unstarted sessions can display cached `/` commands without
    /// spawning `agy.EXE` (`V3-10`, zero Schema version bump).
    pub fn save_agy_workspace_commands(
        &mut self,
        workspace_id: &str,
        commands: &[AgySlashCommand],
        now_ms: i64,
    ) -> Result<Vec<AgySlashCommand>, StoreError> {
        let key = Self::agy_workspace_commands_pref_key(workspace_id)?;
        let normalized = normalize_agy_slash_commands(commands.to_vec());
        let encoded = serde_json::to_string(&normalized)?;
        self.set_preference(&key, &encoded, now_ms)?;
        Ok(normalized)
    }

    /// Loads cached `agy` slash commands for one `workspace_id` from `app_preferences` (`V3-10`).
    pub fn load_agy_workspace_commands(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<AgySlashCommand>, StoreError> {
        let key = Self::agy_workspace_commands_pref_key(workspace_id)?;
        let Some(raw) = self.get_preference(&key)? else {
            return Ok(Vec::new());
        };
        let parsed: Vec<AgySlashCommand> = serde_json::from_str(&raw).unwrap_or_default();
        Ok(normalize_agy_slash_commands(parsed))
    }

    /// Loads all workspace-scoped `agy` slash command caches from `app_preferences` (`V3-10`).
    pub fn load_all_agy_workspace_commands(
        &self,
    ) -> Result<BTreeMap<String, Vec<AgySlashCommand>>, StoreError> {
        let like_pattern = format!("{PREF_AGY_WORKSPACE_COMMANDS_PREFIX}%");
        let mut stmt = self.conn.prepare(
            "SELECT key, value FROM app_preferences WHERE key LIKE ?1 ORDER BY key ASC",
        )?;
        let rows = stmt.query_map(params![like_pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (key, raw) = row?;
            let Some(ws_id) = key.strip_prefix(PREF_AGY_WORKSPACE_COMMANDS_PREFIX) else {
                continue;
            };
            if ws_id.trim().is_empty() {
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<Vec<AgySlashCommand>>(&raw) {
                let normalized = normalize_agy_slash_commands(parsed);
                if !normalized.is_empty() {
                    out.insert(ws_id.to_string(), normalized);
                }
            }
        }
        Ok(out)
    }

    /// Loads persisted local `/` 3-field prompt templates from `app_preferences` (`V3-10`).
    pub fn load_slash_templates(&self) -> Result<Vec<SlashPromptTemplate>, StoreError> {
        let Some(raw) = self.get_preference(PREF_SLASH_PROMPT_TEMPLATES)? else {
            return Ok(Vec::new());
        };
        let parsed: Vec<SlashPromptTemplate> = serde_json::from_str(&raw)?;
        let mut out = Vec::with_capacity(parsed.len());
        for tpl in parsed {
            if let Ok(valid) = tpl.validated() {
                out.push(valid);
            }
        }
        out.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
        Ok(out)
    }

    /// Validates and upserts a local `/` 3-field prompt template into `app_preferences` (`V3-10`).
    pub fn upsert_slash_template(
        &mut self,
        template: SlashPromptTemplate,
        now_ms: i64,
    ) -> Result<Vec<SlashPromptTemplate>, StoreError> {
        let validated = template.validated().map_err(StoreError::InvalidInput)?;
        let mut templates = self.load_slash_templates()?;
        let key = validated.name.to_ascii_lowercase();
        if let Some(existing) = templates
            .iter_mut()
            .find(|t| t.name.to_ascii_lowercase() == key)
        {
            *existing = validated;
        } else {
            templates.push(validated);
        }
        templates.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
        let encoded = serde_json::to_string(&templates)?;
        self.set_preference(PREF_SLASH_PROMPT_TEMPLATES, &encoded, now_ms)?;
        Ok(templates)
    }

    /// Deletes a local `/` prompt template by name from `app_preferences` (`V3-10`).
    pub fn delete_slash_template(
        &mut self,
        name: &str,
        now_ms: i64,
    ) -> Result<Vec<SlashPromptTemplate>, StoreError> {
        let key = normalize_slash_command_name(name).to_ascii_lowercase();
        if key.is_empty() {
            return Err(StoreError::InvalidInput("模板命令名不能为空".into()));
        }
        let mut templates = self.load_slash_templates()?;
        templates.retain(|t| t.name.to_ascii_lowercase() != key);
        let encoded = serde_json::to_string(&templates)?;
        self.set_preference(PREF_SLASH_PROMPT_TEMPLATES, &encoded, now_ms)?;
        Ok(templates)
    }

    /// Loads per-harness default model & thinking level settings from `app_preferences` (`WO-012`).
    pub fn load_harness_defaults(&self) -> Result<BTreeMap<HarnessKind, HarnessDefaultConfig>, StoreError> {
        let Some(raw) = self.get_preference(PREF_HARNESS_DEFAULTS)? else {
            return Ok(BTreeMap::new());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(BTreeMap::new());
        }
        let parsed: BTreeMap<String, HarnessDefaultConfig> = serde_json::from_str(trimmed)?;
        let mut out = BTreeMap::new();
        for (raw_key, cfg) in parsed {
            let Some(harness) = HarnessKind::from_code(&raw_key) else {
                continue;
            };
            let normalized = cfg.normalized();
            if !normalized.is_empty() {
                out.insert(harness, normalized);
            }
        }
        Ok(out)
    }

    /// Reads the persisted default model & thinking level for a single `harness` (`WO-012`).
    pub fn get_harness_default_config(
        &self,
        harness: HarnessKind,
    ) -> Result<HarnessDefaultConfig, StoreError> {
        Ok(self
            .load_harness_defaults()?
            .remove(&harness)
            .unwrap_or_default())
    }

    /// Updates the persisted default model & thinking level for one `harness` in `app_preferences` (`WO-012`).
    pub fn set_harness_defaults(
        &mut self,
        harness: HarnessKind,
        model_id: Option<&str>,
        thinking_level: Option<ThinkingLevel>,
        now_ms: i64,
    ) -> Result<BTreeMap<HarnessKind, HarnessDefaultConfig>, StoreError> {
        let mut current = self.load_harness_defaults()?;
        let normalized = HarnessDefaultConfig {
            model_id: model_id.map(str::to_string),
            thinking_level,
        }
        .normalized();
        if normalized.is_empty() {
            current.remove(&harness);
        } else {
            current.insert(harness, normalized);
        }
        self.replace_all_harness_defaults(&current, now_ms)
    }

    /// Replaces all persisted per-harness default model & thinking level entries in `app_preferences` (`WO-012`).
    pub fn replace_all_harness_defaults(
        &mut self,
        defaults: &BTreeMap<HarnessKind, HarnessDefaultConfig>,
        now_ms: i64,
    ) -> Result<BTreeMap<HarnessKind, HarnessDefaultConfig>, StoreError> {
        let mut normalized_map = BTreeMap::new();
        let mut encoded_map: BTreeMap<String, HarnessDefaultConfig> = BTreeMap::new();
        for (&harness, cfg) in defaults {
            let clean = cfg.clone().normalized();
            if !clean.is_empty() {
                encoded_map.insert(harness.code().to_string(), clean.clone());
                normalized_map.insert(harness, clean);
            }
        }
        let encoded = serde_json::to_string(&encoded_map)?;
        self.set_preference(PREF_HARNESS_DEFAULTS, &encoded, now_ms)?;
        Ok(normalized_map)
    }

    /// Inserts or updates a paired remote host in `paired_peers` (`Schema v7`, `M6-01`).
    pub fn upsert_paired_peer(
        &mut self,
        peer: &PairedPeerRecord,
    ) -> Result<PairedPeerRecord, StoreError> {
        let host_id = peer.host_id.trim();
        let display_name = peer.display_name.trim();
        if host_id.is_empty() {
            return Err(StoreError::InvalidInput("host_id must not be empty".into()));
        }
        if display_name.is_empty() {
            return Err(StoreError::InvalidInput(
                "display_name must not be empty".into(),
            ));
        }
        let cert_sha256 = normalize_sha256_hex(&peer.cert_sha256)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;
        let endpoints_json = serde_json::to_string(&peer.endpoints)?;
        let relay_url = peer
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let revoked_int: i64 = i64::from(peer.revoked);

        self.conn.execute(
            "INSERT INTO paired_peers (
                host_id, display_name, cert_sha256, endpoints_json, relay_url,
                paired_at_ms, revoked, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(host_id) DO UPDATE SET
                display_name = excluded.display_name,
                cert_sha256 = excluded.cert_sha256,
                endpoints_json = excluded.endpoints_json,
                relay_url = excluded.relay_url,
                revoked = excluded.revoked,
                updated_at_ms = excluded.updated_at_ms",
            params![
                host_id,
                display_name,
                cert_sha256,
                endpoints_json,
                relay_url,
                peer.paired_at_ms,
                revoked_int,
                peer.updated_at_ms
            ],
        )?;

        self.get_paired_peer(host_id)?
            .ok_or_else(|| StoreError::NotFound(format!("paired peer '{host_id}'")))
    }

    /// Reads one paired peer by `host_id` (`Schema v7`, `M6-01`).
    pub fn get_paired_peer(&self, host_id: &str) -> Result<Option<PairedPeerRecord>, StoreError> {
        let host_id = host_id.trim();
        let row = self
            .conn
            .query_row(
                "SELECT host_id, display_name, cert_sha256, endpoints_json, relay_url,
                        paired_at_ms, revoked, updated_at_ms
                 FROM paired_peers
                 WHERE host_id = ?1",
                params![host_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()?;
        row.map(decode_paired_peer_row).transpose()
    }

    /// Reads one paired peer by its lowercase DER SHA-256 certificate fingerprint (`Schema v7`).
    pub fn get_paired_peer_by_fingerprint(
        &self,
        cert_sha256: &str,
    ) -> Result<Option<PairedPeerRecord>, StoreError> {
        let normalized = normalize_sha256_hex(cert_sha256)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;
        let row = self
            .conn
            .query_row(
                "SELECT host_id, display_name, cert_sha256, endpoints_json, relay_url,
                        paired_at_ms, revoked, updated_at_ms
                 FROM paired_peers
                 WHERE cert_sha256 = ?1",
                params![normalized],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()?;
        row.map(decode_paired_peer_row).transpose()
    }

    /// Lists paired peers ordered by `updated_at_ms DESC` (`Schema v7`, `M6-01`).
    pub fn list_paired_peers(
        &self,
        include_revoked: bool,
    ) -> Result<Vec<PairedPeerRecord>, StoreError> {
        let sql = if include_revoked {
            "SELECT host_id, display_name, cert_sha256, endpoints_json, relay_url,
                    paired_at_ms, revoked, updated_at_ms
             FROM paired_peers
             ORDER BY revoked ASC, updated_at_ms DESC, host_id ASC"
        } else {
            "SELECT host_id, display_name, cert_sha256, endpoints_json, relay_url,
                    paired_at_ms, revoked, updated_at_ms
             FROM paired_peers
             WHERE revoked = 0
             ORDER BY updated_at_ms DESC, host_id ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_paired_peer_row(row?)?);
        }
        Ok(out)
    }

    /// Revokes (`revoked = true`) or restores (`revoked = false`) a paired peer (`Schema v7`).
    pub fn set_paired_peer_revoked(
        &mut self,
        host_id: &str,
        revoked: bool,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE paired_peers
             SET revoked = ?1, updated_at_ms = ?2
             WHERE host_id = ?3",
            params![i64::from(revoked), now_ms, host_id.trim()],
        )?;
        Ok(changed > 0)
    }

    /// Permanently removes a paired peer row (unpair, `Schema v7`).
    pub fn remove_paired_peer(&mut self, host_id: &str) -> Result<bool, StoreError> {
        let deleted = self.conn.execute(
            "DELETE FROM paired_peers WHERE host_id = ?1",
            params![host_id.trim()],
        )?;
        Ok(deleted > 0)
    }

    /// Enables, disables, or creates a shared workspace whitelist entry mapped to local `project_id`
    /// (`Schema v7`, `M6-03`).
    pub fn upsert_shared_workspace(
        &mut self,
        project_id: &str,
        explicit_shared_workspace_id: Option<&str>,
        enabled: bool,
        now_ms: i64,
    ) -> Result<SharedWorkspaceRecord, StoreError> {
        let project_id = project_id.trim();
        if project_id.is_empty() {
            return Err(StoreError::InvalidInput(
                "project_id must not be empty".into(),
            ));
        }
        let project_exists: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM projects WHERE id = ?1",
                params![project_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !project_exists {
            return Err(StoreError::NotFound(format!(
                "local project '{project_id}' not found"
            )));
        }

        if let Some(existing) = self.get_shared_workspace_by_project(project_id)? {
            if let Some(explicit) = explicit_shared_workspace_id
                && explicit.trim() != existing.shared_workspace_id
            {
                let validated = validate_shared_workspace_id(explicit)?;
                let _ = peer_grants::invalidate_peer_grant_workspaces_for_shared_id_in_conn(
                    &self.conn,
                    &existing.shared_workspace_id,
                    now_ms,
                )?;
                self.conn.execute(
                    "UPDATE shared_workspaces
                     SET shared_workspace_id = ?1, enabled = ?2, updated_at_ms = ?3
                     WHERE project_id = ?4",
                    params![validated, i64::from(enabled), now_ms, project_id],
                )?;
            } else {
                if !enabled {
                    let _ = peer_grants::invalidate_peer_grant_workspaces_for_shared_id_in_conn(
                        &self.conn,
                        &existing.shared_workspace_id,
                        now_ms,
                    )?;
                }
                self.conn.execute(
                    "UPDATE shared_workspaces
                     SET enabled = ?1, updated_at_ms = ?2
                     WHERE project_id = ?3",
                    params![i64::from(enabled), now_ms, project_id],
                )?;
            }
            return self
                .get_shared_workspace_by_project(project_id)?
                .ok_or_else(|| StoreError::NotFound(format!("shared workspace for '{project_id}'")));
        }

        let shared_workspace_id = match explicit_shared_workspace_id {
            Some(raw) => validate_shared_workspace_id(raw)?,
            None => next_unique_id("sws", now_ms),
        };
        self.conn.execute(
            "INSERT INTO shared_workspaces (shared_workspace_id, project_id, enabled, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![shared_workspace_id, project_id, i64::from(enabled), now_ms],
        )?;
        self.get_shared_workspace(&shared_workspace_id)?
            .ok_or_else(|| StoreError::NotFound(format!("shared workspace '{shared_workspace_id}'")))
    }

    /// Reads one shared workspace whitelist entry by `shared_workspace_id` (`Schema v7`).
    pub fn get_shared_workspace(
        &self,
        shared_workspace_id: &str,
    ) -> Result<Option<SharedWorkspaceRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT shared_workspace_id, project_id, enabled, updated_at_ms
                 FROM shared_workspaces
                 WHERE shared_workspace_id = ?1",
                params![shared_workspace_id.trim()],
                |row| {
                    Ok(SharedWorkspaceRecord {
                        shared_workspace_id: row.get(0)?,
                        project_id: row.get(1)?,
                        enabled: row.get::<_, i64>(2)? != 0,
                        updated_at_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Reads one shared workspace whitelist entry by local `project_id` (`Schema v7`).
    pub fn get_shared_workspace_by_project(
        &self,
        project_id: &str,
    ) -> Result<Option<SharedWorkspaceRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT shared_workspace_id, project_id, enabled, updated_at_ms
                 FROM shared_workspaces
                 WHERE project_id = ?1",
                params![project_id.trim()],
                |row| {
                    Ok(SharedWorkspaceRecord {
                        shared_workspace_id: row.get(0)?,
                        project_id: row.get(1)?,
                        enabled: row.get::<_, i64>(2)? != 0,
                        updated_at_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Lists shared workspace whitelist entries (`Schema v7`, `M6-03`).
    pub fn list_shared_workspaces(
        &self,
        only_enabled: bool,
    ) -> Result<Vec<SharedWorkspaceRecord>, StoreError> {
        let sql = if only_enabled {
            "SELECT shared_workspace_id, project_id, enabled, updated_at_ms
             FROM shared_workspaces
             WHERE enabled = 1
             ORDER BY updated_at_ms DESC, shared_workspace_id ASC"
        } else {
            "SELECT shared_workspace_id, project_id, enabled, updated_at_ms
             FROM shared_workspaces
             ORDER BY enabled DESC, updated_at_ms DESC, shared_workspace_id ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            Ok(SharedWorkspaceRecord {
                shared_workspace_id: row.get(0)?,
                project_id: row.get(1)?,
                enabled: row.get::<_, i64>(2)? != 0,
                updated_at_ms: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Toggles `enabled` on an existing `shared_workspace_id` (`Schema v7`, `M6-03`).
    pub fn set_shared_workspace_enabled(
        &mut self,
        shared_workspace_id: &str,
        enabled: bool,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        if !enabled {
            let _ = peer_grants::invalidate_peer_grant_workspaces_for_shared_id_in_conn(
                &self.conn,
                shared_workspace_id,
                now_ms,
            )?;
        }
        let changed = self.conn.execute(
            "UPDATE shared_workspaces
             SET enabled = ?1, updated_at_ms = ?2
             WHERE shared_workspace_id = ?3",
            params![i64::from(enabled), now_ms, shared_workspace_id.trim()],
        )?;
        Ok(changed > 0)
    }

    /// Resolves an enabled `shared_workspace_id` to its backing local project (`Schema v7`, `M6-03`).
    ///
    /// Returns `Ok(None)` if the ID is unknown, disabled (`enabled = 0`), or orphaned.
    pub fn resolve_authorized_shared_workspace(
        &self,
        shared_workspace_id: &str,
    ) -> Result<Option<AuthorizedSharedWorkspace>, StoreError> {
        self.conn
            .query_row(
                "SELECT sw.shared_workspace_id, p.id, p.name, p.path
                 FROM shared_workspaces sw
                 INNER JOIN projects p ON p.id = sw.project_id
                 WHERE sw.shared_workspace_id = ?1 AND sw.enabled = 1",
                params![shared_workspace_id.trim()],
                |row| {
                    Ok(AuthorizedSharedWorkspace {
                        shared_workspace_id: row.get(0)?,
                        project_id: row.get(1)?,
                        project_name: row.get(2)?,
                        local_path: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Resolves the enabled shared workspace whitelist entry backing `project_id`, if any (`M6-04`).
    pub fn resolve_authorized_shared_workspace_for_project(
        &self,
        project_id: &str,
    ) -> Result<Option<AuthorizedSharedWorkspace>, StoreError> {
        self.conn
            .query_row(
                "SELECT sw.shared_workspace_id, p.id, p.name, p.path
                 FROM shared_workspaces sw
                 INNER JOIN projects p ON p.id = sw.project_id
                 WHERE sw.project_id = ?1 AND sw.enabled = 1",
                params![project_id.trim()],
                |row| {
                    Ok(AuthorizedSharedWorkspace {
                        shared_workspace_id: row.get(0)?,
                        project_id: row.get(1)?,
                        project_name: row.get(2)?,
                        local_path: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Lists all currently enabled shared workspaces joined with their local project metadata (`M6-04`).
    pub fn list_authorized_shared_workspaces(
        &self,
    ) -> Result<Vec<AuthorizedSharedWorkspace>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT sw.shared_workspace_id, p.id, p.name, p.path
             FROM shared_workspaces sw
             INNER JOIN projects p ON p.id = sw.project_id
             WHERE sw.enabled = 1
             ORDER BY sw.updated_at_ms DESC, sw.shared_workspace_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(AuthorizedSharedWorkspace {
                shared_workspace_id: row.get(0)?,
                project_id: row.get(1)?,
                project_name: row.get(2)?,
                local_path: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Paginates lightweight thread summaries strictly scoped to enabled shared workspaces (`M6-04`/`M6-05`).
    ///
    /// - When `shared_workspace_id` is `Some`, filters strictly to that enabled shared workspace.
    /// - When `shared_workspace_id` is `None`, returns threads across all enabled shared workspaces
    ///   (NEVER exposing threads from unshared or disabled projects).
    /// - Cursor pagination orders by `(updated_at_ms DESC, id ASC)` using cursor `"<updated_at_ms>:<id>"`.
    pub fn list_shared_workspace_threads(
        &self,
        shared_workspace_id: Option<&str>,
        search: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        now_ms: i64,
    ) -> Result<SharedWorkspaceThreadsPage, StoreError> {
        let limit = limit.clamp(1, 100);
        let sw_filter = shared_workspace_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let search_trimmed = search.map(str::trim).filter(|s| !s.is_empty());
        let like_pattern = search_trimmed.map(|q| format!("%{}%", escape_like_pattern(q)));

        let parsed_cursor: Option<(i64, String)> = match cursor.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(raw) => {
                let Some((ts_str, id_str)) = raw.split_once(':') else {
                    return Err(StoreError::InvalidInput(format!(
                        "invalid thread pagination cursor '{raw}'"
                    )));
                };
                let ts = ts_str.parse::<i64>().map_err(|_| {
                    StoreError::InvalidInput(format!("invalid cursor timestamp in '{raw}'"))
                })?;
                if id_str.is_empty() {
                    return Err(StoreError::InvalidInput(format!(
                        "invalid cursor thread id in '{raw}'"
                    )));
                }
                Some((ts, id_str.to_string()))
            }
        };

        let cursor_ts = parsed_cursor.as_ref().map(|(ts, _)| *ts);
        let cursor_id = parsed_cursor.as_ref().map(|(_, id)| id.as_str());

        let mut stmt = self.conn.prepare(
            "SELECT
                t.id, t.project_id, t.title, t.harness, t.native_session_id,
                t.model_id, t.thinking_level, t.status_kind, t.status_summary,
                t.pending_interactions_json, t.elapsed_secs,
                t.context_used_tokens, t.context_window_tokens, t.updated_at_ms,
                (SELECT COUNT(*) FROM transcript_items ti WHERE ti.thread_id = t.id),
                t.has_unread_changes,
                t.parent_thread_id,
                t.delegation_request_id,
                (SELECT dr.phase
                 FROM delegation_requests dr
                 WHERE (t.delegation_request_id IS NOT NULL
                        AND (dr.id = t.delegation_request_id OR dr.request_id = t.delegation_request_id))
                    OR dr.child_thread_id = t.id
                 ORDER BY dr.updated_at_ms DESC
                 LIMIT 1),
                t.permission_mode,
                sw.shared_workspace_id
             FROM threads t
             INNER JOIN shared_workspaces sw ON sw.project_id = t.project_id AND sw.enabled = 1
             WHERE t.archived_at_ms IS NULL
               AND (?1 IS NULL OR sw.shared_workspace_id = ?1)
               AND (?2 IS NULL OR t.title LIKE ?2 ESCAPE '\\' COLLATE NOCASE)
               AND (?3 IS NULL OR (t.updated_at_ms < ?3 OR (t.updated_at_ms = ?3 AND t.id > ?4)))
             ORDER BY t.updated_at_ms DESC, t.id ASC
             LIMIT ?5",
        )?;

        let rows = stmt.query_map(
            params![sw_filter, like_pattern, cursor_ts, cursor_id, (limit + 1) as i64],
            |row| {
                let summary = parse_thread_summary_row(row, now_ms)?;
                let shared_ws_id: String = row.get(20)?;
                Ok((shared_ws_id, summary))
            },
        )?;

        let mut items = Vec::new();
        let mut has_more = false;
        for row in rows {
            let entry = row?;
            if items.len() >= limit {
                has_more = true;
                break;
            }
            items.push(entry);
        }

        let next_cursor = if has_more {
            items
                .last()
                .map(|(_, s)| format!("{}:{}", s.updated_at_ms, s.id))
        } else {
            None
        };

        Ok(SharedWorkspaceThreadsPage {
            threads: items,
            next_cursor,
            has_more,
        })
    }

    /// Loads cold-start metadata snapshot: projects, first page of lightweight thread summaries,
    /// saved drafts, persisted preferences, paired peers, and shared workspace whitelist
    /// (zero transcript rows loaded).
    pub fn load_initial_snapshot(
        &self,
        thread_page_size: usize,
        now_ms: i64,
    ) -> Result<InitialStoreSnapshot, StoreError> {
        let projects = self.list_projects(now_ms)?;
        let threads_page = self.search_threads("", false, 0, thread_page_size, now_ms)?;
        let draft_payloads = self.load_all_draft_payloads()?;
        let drafts = draft_payloads
            .iter()
            .map(|(k, v)| (k.clone(), v.text.clone()))
            .collect();
        let native_session_files = self.list_thread_native_session_files()?;
        let thread_worktrees = self.list_thread_worktrees()?;
        let thread_forks = self.list_thread_forks()?;
        let background_host_mode = self.get_background_host_mode()?;
        let peer_relay_url = self.get_peer_relay_url()?;
        let paired_peers = self.list_paired_peers(true)?;
        let shared_workspaces = self.list_shared_workspaces(false)?;
        let agy_workspace_commands = self.load_all_agy_workspace_commands()?;
        let slash_templates = self.load_slash_templates()?;
        let harness_defaults = self.load_harness_defaults()?;
        let long_session_policy = self.get_long_session_policy()?;
        let long_session_enabled_threads = self.get_long_session_enabled_threads()?;
        Ok(InitialStoreSnapshot {
            projects,
            threads_page,
            drafts,
            draft_payloads,
            native_session_files,
            thread_worktrees,
            thread_forks,
            background_host_mode,
            local_host_identity: None,
            paired_peers,
            shared_workspaces,
            peer_relay_url,
            agy_workspace_commands,
            slash_templates,
            harness_defaults,
            long_session_policy,
            long_session_enabled_threads,
        })
    }

    /// Atomically submits a prompt: creates a new thread when `thread_id` is `None` or appends
    /// the message to an existing thread, conditionally clears the matching draft ONLY when
    /// `origin` is [`SubmitOrigin::User`] with `version <= draft_version`, records parent-child
    /// lineage for [`SubmitOrigin::Delegation`] child threads, and journals the event (`M4-06`).
    #[allow(clippy::too_many_arguments)]
    pub fn submit_prompt(
        &mut self,
        workspace_id: &str,
        thread_id: Option<&str>,
        raw_content: &str,
        harness: HarnessKind,
        model_id: Option<&str>,
        thinking_level: Option<ThinkingLevel>,
        origin: &SubmitOrigin,
        now_ms: i64,
    ) -> Result<(ThreadSummary, SequencedTranscriptItem, bool), StoreError> {
        self.submit_prompt_with_references(
            workspace_id,
            thread_id,
            raw_content,
            harness,
            model_id,
            thinking_level,
            origin,
            &[],
            now_ms,
        )
    }

    /// Atomically submits a prompt together with attached read-only [`ThreadReference`] chips,
    /// persisting `references` inside the `TranscriptItem::UserMessage` payload while keeping
    /// `content` strictly equal to the raw trimmed user text (`WO-032`).
    #[allow(clippy::too_many_arguments)]
    pub fn submit_prompt_with_references(
        &mut self,
        workspace_id: &str,
        thread_id: Option<&str>,
        raw_content: &str,
        harness: HarnessKind,
        model_id: Option<&str>,
        thinking_level: Option<ThinkingLevel>,
        origin: &SubmitOrigin,
        references: &[ThreadReference],
        now_ms: i64,
    ) -> Result<(ThreadSummary, SequencedTranscriptItem, bool), StoreError> {
        self.submit_prompt_with_attachments(
            workspace_id,
            thread_id,
            raw_content,
            harness,
            model_id,
            thinking_level,
            origin,
            references,
            &[],
            &[],
            now_ms,
        )
    }

    /// Atomically submits a prompt together with attached [`ThreadReference`] chips,
    /// [`DraftAnnotation`] cards (`V3-11`), and local [`ImageAttachment`] metadata (`V3-14`).
    ///
    /// Strictly keeps `UserMessage.content` equal to the clean trimmed user text (never embedding
    /// the escaped annotation wrapper sent to the Harness) and persists only lightweight image
    /// metadata in `message_attachments` (never writing image binaries into `payload_blobs`).
    #[allow(clippy::too_many_arguments)]
    pub fn submit_prompt_with_attachments(
        &mut self,
        workspace_id: &str,
        thread_id: Option<&str>,
        raw_content: &str,
        harness: HarnessKind,
        model_id: Option<&str>,
        thinking_level: Option<ThinkingLevel>,
        origin: &SubmitOrigin,
        references: &[ThreadReference],
        annotations: &[DraftAnnotation],
        images: &[ImageAttachment],
        now_ms: i64,
    ) -> Result<(ThreadSummary, SequencedTranscriptItem, bool), StoreError> {
        let content = raw_content.trim();
        if content.is_empty() && annotations.is_empty() && images.is_empty() {
            return Err(StoreError::InvalidInput("prompt must not be empty".into()));
        }
        if !images.is_empty() {
            validate_image_attachments_batch(images, None).map_err(StoreError::InvalidInput)?;
        }

        let created_new;
        let target_thread_id;
        if let Some(tid) = thread_id {
            if self.get_thread_metadata(tid, now_ms)?.is_none() {
                return Err(StoreError::NotFound(format!("thread '{tid}' not found")));
            }
            created_new = false;
            target_thread_id = tid.to_string();
        } else {
            let ws_exists: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
                params![workspace_id],
                |r| r.get(0),
            )?;
            if !ws_exists {
                return Err(StoreError::NotFound(format!(
                    "workspace '{workspace_id}' not found"
                )));
            }
            created_new = true;
            target_thread_id = next_unique_id("thr", now_ms);
        }

        let (parent_thread_id, delegation_request_id) = match origin.delegation_lineage() {
            Some((parent_id, req_id)) => {
                let p = (!parent_id.trim().is_empty()).then_some(parent_id);
                let r = (!req_id.trim().is_empty()).then_some(req_id);
                (p, r)
            }
            None => (None, None),
        };

        let explicit_model = model_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let (effective_model_id, effective_thinking_level) = if created_new {
            let defaults = if explicit_model.is_none() || thinking_level.is_none() {
                self.get_harness_default_config(harness)?
            } else {
                HarnessDefaultConfig::default()
            };
            (
                explicit_model.or(defaults.model_id),
                thinking_level.or(defaults.thinking_level),
            )
        } else {
            (explicit_model, thinking_level)
        };

        let tx = self.conn.transaction()?;
        if created_new {
            let image_fallback_title = if images.len() == 1 {
                format!("截图 · {}", images[0].display_name())
            } else if !images.is_empty() {
                format!("截图（{} 张图片）", images.len())
            } else {
                String::new()
            };
            let title_source = if !content.is_empty() {
                content
            } else if !annotations.is_empty() {
                annotations
                    .first()
                    .map(|ann| {
                        let note = ann.note.trim();
                        if !note.is_empty() {
                            note
                        } else {
                            ann.quote.trim()
                        }
                    })
                    .unwrap_or("行内批注")
            } else if !image_fallback_title.is_empty() {
                image_fallback_title.as_str()
            } else {
                "图片消息"
            };
            let title = derive_thread_title(title_source);
            let status_summary = format!("已创建会话，准备派发给 {}…", harness.label());
            tx.execute(
                "INSERT INTO threads (
                    id, project_id, title, harness, native_session_id,
                    model_id, thinking_level, status_kind, status_summary,
                    pending_interactions_json, pending_count,
                    elapsed_secs, context_used_tokens, context_window_tokens,
                    created_at_ms, updated_at_ms,
                    parent_thread_id, delegation_request_id
                 ) VALUES (
                    ?1, ?2, ?3, ?4, NULL,
                    ?5, ?6, 'running', ?7,
                    '[]', 0,
                    0, NULL, NULL,
                    ?8, ?8,
                    ?9, ?10
                 )",
                params![
                    target_thread_id,
                    workspace_id,
                    title,
                    harness.code(),
                    effective_model_id.as_deref(),
                    effective_thinking_level.map(ThinkingLevel::code),
                    status_summary,
                    now_ms,
                    parent_thread_id,
                    delegation_request_id,
                ],
            )?;
        } else {
            tx.execute(
                "UPDATE threads
                 SET status_kind = CASE WHEN status_kind IN ('idle', 'completed') THEN 'running' ELSE status_kind END,
                     status_summary = CASE WHEN status_kind IN ('idle', 'completed') THEN '已发送，等待 Harness 响应…' ELSE status_summary END,
                     elapsed_secs = CASE WHEN status_kind IN ('idle', 'completed') THEN 0 ELSE elapsed_secs END,
                     updated_at_ms = ?1
                 WHERE id = ?2",
                params![now_ms, target_thread_id],
            )?;
        }

        // Strict M4-06 contract: ONLY `SubmitOrigin::User` may delete a draft, and ONLY when
        // `drafts.version <= draft_version`. Non-User submissions NEVER delete any draft.
        if let Some((draft_key, draft_version)) = origin.user_draft_key_and_version() {
            tx.execute(
                "DELETE FROM drafts WHERE draft_key = ?1 AND version <= ?2",
                params![draft_key, draft_version as i64],
            )?;
        }

        let msg_id = next_unique_id("msg-u", now_ms);
        let ts = format_transcript_timestamp_label(now_ms, now_ms);
        let user_item = TranscriptItem::user_with_media(
            msg_id.clone(),
            content,
            ts,
            references.to_vec(),
            annotations.to_vec(),
            images.to_vec(),
        );
        let item_seq = insert_transcript_item_in_tx(&tx, &target_thread_id, &user_item, now_ms)?;
        for (ordinal, img) in images.iter().enumerate() {
            tx.execute(
                "INSERT INTO message_attachments (
                    thread_id, item_id, ordinal, attachment_id, rel_path, mime_type,
                    byte_len, width, height, sha256, file_name, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    target_thread_id,
                    msg_id,
                    ordinal as i64,
                    img.id,
                    img.rel_path,
                    img.mime_type,
                    img.byte_len as i64,
                    img.width as i64,
                    img.height as i64,
                    img.sha256,
                    img.file_name,
                    now_ms,
                ],
            )?;
        }
        let journal_payload = serde_json::json!({
            "item_id": user_item.id(),
            "item_seq": item_seq,
            "created_new_thread": created_new,
            "origin": origin,
        })
        .to_string();
        tx.execute(
            "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
             VALUES (?1, 'prompt.submitted', ?2, ?3)",
            params![target_thread_id, journal_payload, now_ms],
        )?;
        tx.execute(
            "UPDATE projects SET last_active_at_ms = ?1
             WHERE id = (SELECT project_id FROM threads WHERE id = ?2)",
            params![now_ms, target_thread_id],
        )?;
        tx.commit()?;

        let updated_thread = self
            .get_thread_metadata(&target_thread_id, now_ms)?
            .ok_or_else(|| StoreError::NotFound(target_thread_id.clone()))?;

        Ok((
            updated_thread,
            SequencedTranscriptItem {
                item_seq,
                item: user_item,
            },
            created_new,
        ))
    }

    /// Stops an active running turn in SQLite, settling any running tools/streaming items,
    /// appending a permanent `SystemNotice` audit entry, and journaling the stop event.
    pub fn stop_turn(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<Option<(ThreadSummary, StopTurnOutcome, SequencedTranscriptItem)>, StoreError> {
        self.stop_turn_with_force(thread_id, false, now_ms)
    }

    /// Stops an active running turn (or force-finalizes a turn that was paused on pending
    /// interactions just settled by `CoreRuntime`), settling any running tools/streaming items.
    pub fn stop_turn_with_force(
        &mut self,
        thread_id: &str,
        force: bool,
        now_ms: i64,
    ) -> Result<Option<(ThreadSummary, StopTurnOutcome, SequencedTranscriptItem)>, StoreError> {
        let Some(meta) = self.get_thread_metadata(thread_id, now_ms)? else {
            return Ok(None);
        };
        let tail = self.load_transcript_tail(thread_id, DEFAULT_TRANSCRIPT_PAGE_SIZE)?;
        let had_streaming = tail.items.iter().any(|s| {
            matches!(
                s.item,
                TranscriptItem::AssistantMessage {
                    is_streaming: true,
                    ..
                }
            )
        });
        if !force
            && !meta.state.is_running()
            && meta.state != ThreadRunState::NeedsAttention
            && !had_streaming
        {
            return Ok(None);
        }

        let mut stopped_streaming_items = 0usize;
        let mut interrupted_tool_indices = Vec::new();
        let mut updated_items = Vec::new();

        for (idx, seq_item) in tail.items.into_iter().enumerate() {
            let seq = seq_item.item_seq;
            let mut item = seq_item.item;
            match &mut item {
                TranscriptItem::AssistantMessage {
                    is_streaming: true, ..
                } => {
                    item.finish_streaming();
                    stopped_streaming_items += 1;
                    updated_items.push((seq, item));
                }
                TranscriptItem::ToolCall(rec) if rec.status == ToolStatus::Running => {
                    rec.status = ToolStatus::Failed;
                    interrupted_tool_indices.push(idx);
                    updated_items.push((seq, item));
                }
                _ => {}
            }
        }

        let elapsed_suffix = meta
            .turn_metrics
            .format_elapsed()
            .map(|e| format!("（运行 {e}）"))
            .unwrap_or_default();
        let notice_id = next_unique_id("stop-notice", now_ms);
        let notice_item = TranscriptItem::system_notice(
            notice_id.clone(),
            format!("已手动停止当前回合{elapsed_suffix}，保留已生成内容。"),
            "刚刚",
        );

        let next_status = if meta.has_pending_interactions() {
            "needs_attention"
        } else {
            "idle"
        };

        let tx = self.conn.transaction()?;
        for (seq, item) in &updated_items {
            let json = serde_json::to_string(item)?;
            tx.execute(
                "UPDATE transcript_items SET payload_json = ?1
                 WHERE thread_id = ?2 AND item_id = ?3",
                params![json, thread_id, item.id()],
            )?;
            if let Some(rowid) = tx
                .query_row(
                    "SELECT rowid FROM transcript_items WHERE thread_id = ?1 AND item_id = ?2",
                    params![thread_id, item.id()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
            {
                sync_transcript_fts_row(&tx, rowid, thread_id, *seq, item)?;
            }
        }
        let item_seq = insert_transcript_item_in_tx(&tx, thread_id, &notice_item, now_ms)?;
        tx.execute(
            "UPDATE threads
             SET status_kind = ?1, status_summary = NULL, updated_at_ms = ?2
             WHERE id = ?3",
            params![next_status, now_ms, thread_id],
        )?;
        let journal_payload = serde_json::json!({
            "notice_id": notice_id,
            "item_seq": item_seq,
            "stopped_streaming_items": stopped_streaming_items,
        })
        .to_string();
        tx.execute(
            "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
             VALUES (?1, 'turn.stopped', ?2, ?3)",
            params![thread_id, journal_payload, now_ms],
        )?;
        tx.commit()?;

        let updated_thread = self
            .get_thread_metadata(thread_id, now_ms)?
            .ok_or_else(|| StoreError::NotFound(thread_id.to_string()))?;
        let outcome = StopTurnOutcome {
            thread_id: thread_id.to_string(),
            notice_index: updated_thread.total_transcript_items.saturating_sub(1),
            notice_id,
            stopped_streaming_items,
            interrupted_tool_indices,
        };

        Ok(Some((
            updated_thread,
            outcome,
            SequencedTranscriptItem {
                item_seq,
                item: notice_item,
            },
        )))
    }

    /// Persists a newly received blocking interaction card (approval, question, elicitation, or
    /// permission grant) in SQLite, registers it in `pending_interactions_json`, sets the thread
    /// state to `NeedsAttention`, and appends an audit journal entry.
    pub fn record_pending_interaction(
        &mut self,
        thread_id: &str,
        item: &TranscriptItem,
        pending_ref: PendingInteractionRef,
        now_ms: i64,
    ) -> Result<Option<(ThreadSummary, SequencedTranscriptItem)>, StoreError> {
        let Some(mut meta) = self.get_thread_metadata(thread_id, now_ms)? else {
            return Ok(None);
        };

        let tx = self.conn.transaction()?;
        let item_seq = insert_transcript_item_in_tx(&tx, thread_id, item, now_ms)?;
        if !meta.pending_interactions.iter().any(|p| p.id == pending_ref.id) {
            meta.pending_interactions.push(pending_ref.clone());
        }
        meta.state = ThreadRunState::NeedsAttention;

        let (status_kind, status_summary) = encode_thread_run_state(&meta.state);
        let pending_json = serde_json::to_string(&meta.pending_interactions)?;
        let pending_count = meta.pending_interactions.len() as i64;
        let journal_payload = serde_json::json!({
            "interaction_id": pending_ref.id,
            "kind": pending_ref.kind,
            "item_seq": item_seq,
        })
        .to_string();

        tx.execute(
            "UPDATE threads
             SET status_kind = ?1,
                 status_summary = ?2,
                 pending_interactions_json = ?3,
                 pending_count = ?4,
                 updated_at_ms = ?5
             WHERE id = ?6",
            params![
                status_kind,
                status_summary,
                pending_json,
                pending_count,
                now_ms,
                thread_id,
            ],
        )?;
        tx.execute(
            "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
             VALUES (?1, 'interaction.requested', ?2, ?3)",
            params![thread_id, journal_payload, now_ms],
        )?;
        tx.commit()?;

        let updated_thread = self
            .get_thread_metadata(thread_id, now_ms)?
            .ok_or_else(|| StoreError::NotFound(thread_id.to_string()))?;
        Ok(Some((
            updated_thread,
            SequencedTranscriptItem {
                item_seq,
                item: item.clone(),
            },
        )))
    }

    /// Marks every still-`Running` tool call card in `thread_id` as `Failed` (used when a turn
    /// fails, is interrupted, or the Codex transport closes unexpectedly).
    pub fn fail_running_tool_calls(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<Vec<SequencedTranscriptItem>, StoreError> {
        let rows: Vec<(i64, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, payload_json
                 FROM transcript_items
                 WHERE thread_id = ?1 AND item_kind = 'tool_call'
                 ORDER BY item_seq ASC",
            )?;
            let mapped = stmt.query_map(params![thread_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in mapped {
                out.push(row?);
            }
            out
        };

        let mut updated = Vec::new();
        for (item_seq, json) in rows {
            let Ok(mut item) = serde_json::from_str::<TranscriptItem>(&json) else {
                continue;
            };
            if let TranscriptItem::ToolCall(ref mut rec) = item
                && rec.status == ToolStatus::Running
            {
                rec.status = ToolStatus::Failed;
                updated.push(SequencedTranscriptItem { item_seq, item });
            }
        }

        if updated.is_empty() {
            return Ok(updated);
        }

        let tx = self.conn.transaction()?;
        for seq_item in &updated {
            let json = serde_json::to_string(&seq_item.item)?;
            tx.execute(
                "UPDATE transcript_items SET payload_json = ?1
                 WHERE thread_id = ?2 AND item_seq = ?3",
                params![json, thread_id, seq_item.item_seq],
            )?;
        }
        tx.execute(
            "UPDATE threads SET updated_at_ms = ?1 WHERE id = ?2",
            params![now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically settles every unresolved pending interaction in `thread_id` with `reason`,
    /// zeroing `pending_interactions_json` / `pending_count` and returning each settled item
    /// together with the updated thread snapshot.
    pub fn settle_all_pending_interactions(
        &mut self,
        thread_id: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<Vec<(ThreadSummary, String, InteractionResolution)>, StoreError> {
        let Some(meta) = self.get_thread_metadata(thread_id, now_ms)? else {
            return Ok(Vec::new());
        };
        let pending_ids: Vec<String> = meta
            .pending_interactions
            .iter()
            .map(|p| p.id.clone())
            .collect();
        let mut results = Vec::new();
        for interaction_id in pending_ids {
            if let Some((updated_thread, resolution)) = self.resolve_interaction(
                thread_id,
                &interaction_id,
                InteractionResolveAction::Settle {
                    reason: reason.to_string(),
                },
                now_ms,
            )? {
                results.push((updated_thread, interaction_id, resolution));
            }
        }
        // If any stale pending_interactions entry had no matching transcript row, clear it cleanly.
        if let Some(after) = self.get_thread_metadata(thread_id, now_ms)?
            && !after.pending_interactions.is_empty()
        {
            let next_status = if after.state == ThreadRunState::NeedsAttention {
                "idle"
            } else {
                encode_thread_run_state(&after.state).0
            };
            self.conn.execute(
                "UPDATE threads
                 SET status_kind = ?1,
                     pending_interactions_json = '[]',
                     pending_count = 0,
                     updated_at_ms = ?2
                 WHERE id = ?3",
                params![next_status, now_ms, thread_id],
            )?;
        }
        Ok(results)
    }

    /// Resolves a pending approval or structured question card strictly once in SQLite,
    /// updating the transcript item, clearing it from `pending_interactions_json`, and journaling.
    pub fn resolve_interaction(
        &mut self,
        thread_id: &str,
        interaction_id: &str,
        action: InteractionResolveAction,
        now_ms: i64,
    ) -> Result<Option<(ThreadSummary, InteractionResolution)>, StoreError> {
        let Some(mut meta) = self.get_thread_metadata(thread_id, now_ms)? else {
            return Ok(None);
        };

        // Locate matching interaction transcript row.
        let candidate_rows: Vec<(i64, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, payload_json
                 FROM transcript_items
                 WHERE thread_id = ?1 AND item_kind = 'interaction'
                 ORDER BY item_seq DESC",
            )?;
            let rows = stmt.query_map(params![thread_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let mut target: Option<(i64, TranscriptItem)> = None;
        for (seq, json) in candidate_rows {
            let item: TranscriptItem = serde_json::from_str(&json)?;
            if item.interaction_id() == Some(interaction_id) {
                target = Some((seq, item));
                break;
            }
        }

        let Some((item_seq, mut item)) = target else {
            return Ok(None);
        };

        let resolution = match &mut item {
            TranscriptItem::Interaction { card, .. } => {
                if card.is_resolved() {
                    return Ok(None);
                }
                match (&mut card.payload, action) {
                    (
                        InteractionPayload::Approval(_),
                        InteractionResolveAction::Approval { approved, note },
                    ) => {
                        let normalized = note
                            .map(|n| n.trim().to_string())
                            .filter(|n| !n.is_empty());
                        let res = if approved {
                            InteractionResolution::Approved { note: normalized }
                        } else {
                            InteractionResolution::Rejected { note: normalized }
                        };
                        card.resolution = Some(res.clone());
                        res
                    }
                    (
                        InteractionPayload::Question(detail),
                        InteractionResolveAction::Question {
                            selected_options,
                            free_text,
                        },
                    ) => {
                        let mut valid_selected = Vec::new();
                        for opt_id in selected_options {
                            if detail.options.iter().any(|o| o.id == opt_id)
                                && !valid_selected.contains(&opt_id)
                            {
                                valid_selected.push(opt_id);
                                if !detail.multi_select {
                                    break;
                                }
                            }
                        }
                        let final_text = if detail.allow_free_text {
                            free_text.and_then(|s| {
                                if s.trim().is_empty() {
                                    None
                                } else if detail.multiline {
                                    Some(s)
                                } else {
                                    Some(s.trim().to_string())
                                }
                            })
                        } else {
                            None
                        };
                        if valid_selected.is_empty() && final_text.is_none() {
                            return Ok(None);
                        }
                        detail.draft_selected = valid_selected.clone();
                        detail.draft_free_text = final_text.clone().unwrap_or_default();
                        let res = InteractionResolution::Submitted {
                            selected_options: valid_selected,
                            free_text: final_text,
                        };
                        card.resolution = Some(res.clone());
                        res
                    }
                    (
                        InteractionPayload::Question(detail),
                        InteractionResolveAction::MultiQuestion { answers },
                    ) => {
                        let Some(normalized) = detail.validate_and_apply_multi_answers(&answers)
                        else {
                            return Ok(None);
                        };
                        let res = InteractionResolution::SubmittedMulti {
                            answers: normalized,
                        };
                        card.resolution = Some(res.clone());
                        res
                    }
                    (
                        InteractionPayload::Question(_),
                        InteractionResolveAction::CancelQuestion,
                    ) => {
                        let res = InteractionResolution::Cancelled;
                        card.resolution = Some(res.clone());
                        res
                    }
                    (_, InteractionResolveAction::Settle { reason }) => {
                        let res = InteractionResolution::Settled { reason };
                        card.resolution = Some(res.clone());
                        res
                    }
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        };

        let summary_text = match &item {
            TranscriptItem::Interaction { card, .. } => card.resolution_summary(),
            _ => None,
        };

        meta.pending_interactions
            .retain(|p| p.id != interaction_id);
        if meta.pending_interactions.is_empty() && meta.state == ThreadRunState::NeedsAttention {
            meta.state = if resolution.is_positive() {
                ThreadRunState::Running {
                    action_summary: summary_text
                        .unwrap_or_else(|| "交互已处理，继续执行…".to_string()),
                }
            } else {
                ThreadRunState::Idle
            };
        }

        let (status_kind, status_summary) = encode_thread_run_state(&meta.state);
        let pending_json = serde_json::to_string(&meta.pending_interactions)?;
        let pending_count = meta.pending_interactions.len() as i64;
        let updated_item_json = serde_json::to_string(&item)?;
        let journal_payload = serde_json::json!({
            "interaction_id": interaction_id,
            "resolution": resolution,
        })
        .to_string();

        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE transcript_items SET payload_json = ?1
             WHERE thread_id = ?2 AND item_seq = ?3",
            params![updated_item_json, thread_id, item_seq],
        )?;
        tx.execute(
            "UPDATE threads
             SET status_kind = ?1,
                 status_summary = ?2,
                 pending_interactions_json = ?3,
                 pending_count = ?4,
                 updated_at_ms = ?5
             WHERE id = ?6",
            params![
                status_kind,
                status_summary,
                pending_json,
                pending_count,
                now_ms,
                thread_id,
            ],
        )?;
        tx.execute(
            "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
             VALUES (?1, 'interaction.resolved', ?2, ?3)",
            params![thread_id, journal_payload, now_ms],
        )?;
        tx.commit()?;

        let updated_thread = self
            .get_thread_metadata(thread_id, now_ms)?
            .ok_or_else(|| StoreError::NotFound(thread_id.to_string()))?;

        Ok(Some((updated_thread, resolution)))
    }

    /// Executes a high-throughput single-transaction bulk seed of projects, threads,
    /// `transcript_items`, and out-of-line `payload_blobs` (`M1-10` 50×2000 stress generator).
    pub fn bulk_seed_stress_dataset<F>(
        &mut self,
        projects: &[(WorkspaceProject, i64)],
        threads: &[ThreadSummary],
        mut populate_thread: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(&mut StressBatchWriter<'_, '_>, usize, &ThreadSummary) -> Result<(), StoreError>,
    {
        let tx = self.conn.transaction()?;
        {
            let mut proj_stmt = tx.prepare(
                "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (project, active_ms) in projects {
                proj_stmt.execute(params![
                    project.id,
                    project.name,
                    project.path,
                    project.short_badge,
                    active_ms,
                ])?;
            }

            let mut thread_stmt = tx.prepare(
                "INSERT INTO threads (
                    id, project_id, title, harness, native_session_id,
                    model_id, thinking_level, status_kind, status_summary,
                    pending_interactions_json, pending_count,
                    elapsed_secs, context_used_tokens, context_window_tokens,
                    created_at_ms, updated_at_ms,
                    turn_changes_json, has_unread_changes
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5,
                    ?6, ?7, ?8, ?9,
                    '[]', 0,
                    ?10, ?11, ?12,
                    ?13, ?13,
                    ?14, 0
                 )",
            )?;
            for thread in threads {
                let (status_kind, status_summary) = encode_thread_run_state(&thread.state);
                let turn_changes_json = serde_json::to_string(&thread.turn_changes)?;
                thread_stmt.execute(params![
                    thread.id,
                    thread.workspace_id,
                    thread.title,
                    thread.harness.code(),
                    thread.native_session_id,
                    thread.model_id,
                    thread.thinking_level.map(ThinkingLevel::code),
                    status_kind,
                    status_summary,
                    thread.turn_metrics.elapsed_secs.map(|v| v as i64),
                    thread.turn_metrics.context_used_tokens.map(|v| v as i64),
                    thread.turn_metrics.context_window_tokens.map(|v| v as i64),
                    thread.updated_at_ms,
                    turn_changes_json,
                ])?;
            }

            let mut item_stmt = tx.prepare(
                "INSERT INTO transcript_items (
                    thread_id, item_seq, item_id, item_kind, payload_json, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 RETURNING rowid",
            )?;
            let mut fts_stmt = tx.prepare(
                "INSERT INTO transcript_fts (
                    rowid, thread_id, item_seq, item_id, role, content
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut blob_stmt = tx.prepare(
                "INSERT INTO payload_blobs (
                    thread_id, item_id, kind, content, byte_len, line_count, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;

            let mut writer = StressBatchWriter {
                item_stmt: &mut item_stmt,
                fts_stmt: &mut fts_stmt,
                blob_stmt: &mut blob_stmt,
            };
            for (idx, thread) in threads.iter().enumerate() {
                populate_thread(&mut writer, idx, thread)?;
            }
        }
        tx.commit()?;
        // Merge WAL back into the main DB file so cold startup and file size measurements are deterministic.
        let _ = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok(())
    }
}

/// Prepared-statement writer passed to [`WorkbenchDb::bulk_seed_stress_dataset`].
pub struct StressBatchWriter<'stmt, 'tx> {
    item_stmt: &'stmt mut rusqlite::Statement<'tx>,
    fts_stmt: &'stmt mut rusqlite::Statement<'tx>,
    blob_stmt: &'stmt mut rusqlite::Statement<'tx>,
}

impl StressBatchWriter<'_, '_> {
    pub fn insert_item(
        &mut self,
        thread_id: &str,
        item_seq: i64,
        item: &TranscriptItem,
        created_at_ms: i64,
    ) -> Result<(), StoreError> {
        let item_kind = transcript_item_kind(item);
        let payload_json = serde_json::to_string(item)?;
        let rowid: i64 = self.item_stmt.query_row(
            params![
                thread_id,
                item_seq,
                item.id(),
                item_kind,
                payload_json,
                created_at_ms,
            ],
            |row| row.get(0),
        )?;
        insert_transcript_fts_with_stmt(self.fts_stmt, rowid, thread_id, item_seq, item)?;
        Ok(())
    }

    pub fn insert_blob(
        &mut self,
        item_id: &str,
        thread_id: &str,
        kind: PayloadBlobKind,
        content: &str,
        updated_at_ms: i64,
    ) -> Result<(), StoreError> {
        let byte_len = content.len() as i64;
        let line_count = count_text_lines(content) as i64;
        self.blob_stmt.execute(params![
            thread_id,
            item_id,
            kind.code(),
            content,
            byte_len,
            line_count,
            updated_at_ms,
        ])?;
        Ok(())
    }
}

fn insert_transcript_item_in_tx(
    tx: &rusqlite::Transaction<'_>,
    thread_id: &str,
    item: &TranscriptItem,
    now_ms: i64,
) -> Result<i64, StoreError> {
    let next_seq: i64 = tx.query_row(
        "SELECT COALESCE(MAX(item_seq), 0) + 1
         FROM transcript_items
         WHERE thread_id = ?1",
        params![thread_id],
        |row| row.get(0),
    )?;

    let (stored_item, offloaded_blob) = split_oversized_tool_payload(item);
    let item_kind = transcript_item_kind(&stored_item);
    let payload_json = serde_json::to_string(&stored_item)?;

    tx.execute(
        "INSERT INTO transcript_items (
            thread_id, item_seq, item_id, item_kind, payload_json, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            thread_id,
            next_seq,
            stored_item.id(),
            item_kind,
            payload_json,
            now_ms,
        ],
    )?;
    let rowid = tx.last_insert_rowid();
    sync_transcript_fts_row(tx, rowid, thread_id, next_seq, &stored_item)?;

    if let Some((kind, full_content)) = offloaded_blob {
        let byte_len = full_content.len() as i64;
        let line_count = count_text_lines(&full_content) as i64;
        tx.execute(
            "INSERT INTO payload_blobs (
                thread_id, item_id, kind, content, byte_len, line_count, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(thread_id, item_id) DO UPDATE SET
                kind = excluded.kind,
                content = excluded.content,
                byte_len = excluded.byte_len,
                line_count = excluded.line_count,
                updated_at_ms = excluded.updated_at_ms",
            params![
                thread_id,
                stored_item.id(),
                kind.code(),
                full_content,
                byte_len,
                line_count,
                now_ms,
            ],
        )?;
    }

    Ok(next_seq)
}

fn split_oversized_tool_payload(
    item: &TranscriptItem,
) -> (TranscriptItem, Option<(PayloadBlobKind, String)>) {
    let TranscriptItem::ToolCall(rec) = item else {
        return (item.clone(), None);
    };

    match &rec.payload {
        ToolPayload::Command {
            command,
            output,
            exit_code,
            cwd,
        } if output.len() > INLINE_PAYLOAD_PREVIEW_BYTES => {
            let mut compact = rec.clone();
            compact.payload = ToolPayload::Command {
                command: command.clone(),
                output: truncate_inline_preview(output, INLINE_PAYLOAD_PREVIEW_BYTES),
                exit_code: *exit_code,
                cwd: cwd.clone(),
            };
            (
                TranscriptItem::ToolCall(compact),
                Some((PayloadBlobKind::CommandOutput, output.clone())),
            )
        }
        ToolPayload::ReadResult {
            path,
            line_range,
            preview,
        } if preview.len() > INLINE_PAYLOAD_PREVIEW_BYTES => {
            let mut compact = rec.clone();
            compact.payload = ToolPayload::ReadResult {
                path: path.clone(),
                line_range: line_range.clone(),
                preview: truncate_inline_preview(preview, INLINE_PAYLOAD_PREVIEW_BYTES),
            };
            (
                TranscriptItem::ToolCall(compact),
                Some((PayloadBlobKind::ReadPreview, preview.clone())),
            )
        }
        ToolPayload::Text { detail } if detail.len() > INLINE_PAYLOAD_PREVIEW_BYTES => {
            let mut compact = rec.clone();
            compact.payload = ToolPayload::Text {
                detail: truncate_inline_preview(detail, INLINE_PAYLOAD_PREVIEW_BYTES),
            };
            (
                TranscriptItem::ToolCall(compact),
                Some((PayloadBlobKind::TextDetail, detail.clone())),
            )
        }
        ToolPayload::Diff { files } => {
            let serialized_len = serde_json::to_string(files).map_or(0, |s| s.len());
            if serialized_len > INLINE_PAYLOAD_PREVIEW_BYTES {
                let full_json = serde_json::to_string(files).unwrap_or_default();
                let mut compact = rec.clone();
                let preview_files: Vec<UnifiedDiffFile> = files
                    .iter()
                    .map(|f| UnifiedDiffFile {
                        path: f.path.clone(),
                        hunks: f
                            .hunks
                            .iter()
                            .take(1)
                            .map(|h| crate::model::DiffHunk {
                                header: h.header.clone(),
                                lines: h.lines.iter().take(12).cloned().collect(),
                            })
                            .collect(),
                        additions: f.additions,
                        deletions: f.deletions,
                        confirmed: f.confirmed,
                    })
                    .collect();
                compact.payload = ToolPayload::Diff {
                    files: preview_files,
                };
                (
                    TranscriptItem::ToolCall(compact),
                    Some((PayloadBlobKind::UnifiedDiff, full_json)),
                )
            } else {
                (item.clone(), None)
            }
        }
        _ => (item.clone(), None),
    }
}

fn truncate_inline_preview(text: &str, max_bytes: usize) -> String {
    let end = snap_to_char_boundary(text, max_bytes.min(text.len()));
    let lines = count_text_lines(text);
    format!(
        "{}\n… [已截断，共 {} 字节 / {} 行，按需读取完整输出]",
        &text[..end],
        text.len(),
        lines
    )
}

/// Truncates `input` at the largest valid UTF-8 character boundary `<= max_bytes`.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> (&str, bool) {
    if input.len() <= max_bytes {
        return (input, false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (&input[..end], true)
}

fn transcript_item_kind(item: &TranscriptItem) -> &'static str {
    match item {
        TranscriptItem::UserMessage { .. } => "user",
        TranscriptItem::AssistantMessage { .. } => "assistant",
        TranscriptItem::ToolCall(_) => "tool_call",
        TranscriptItem::Interaction { .. } => "interaction",
        TranscriptItem::SystemNotice { .. } => "system_notice",
    }
}

fn encode_thread_run_state(state: &ThreadRunState) -> (&'static str, Option<&str>) {
    match state {
        ThreadRunState::Idle => ("idle", None),
        ThreadRunState::Running { action_summary } => ("running", Some(action_summary.as_str())),
        ThreadRunState::NeedsAttention => ("needs_attention", None),
        ThreadRunState::Completed => ("completed", None),
    }
}

fn decode_thread_run_state(kind: &str, summary: Option<String>) -> ThreadRunState {
    match kind {
        "running" => ThreadRunState::Running {
            action_summary: summary.unwrap_or_else(|| "执行中…".to_string()),
        },
        "needs_attention" => ThreadRunState::NeedsAttention,
        "completed" => ThreadRunState::Completed,
        _ => ThreadRunState::Idle,
    }
}

pub(super) fn parse_thread_summary_row(
    row: &rusqlite::Row<'_>,
    now_ms: i64,
) -> rusqlite::Result<ThreadSummary> {
    let harness_code: String = row.get(3)?;
    let thinking_code: Option<String> = row.get(6)?;
    let status_kind: String = row.get(7)?;
    let status_summary: Option<String> = row.get(8)?;
    let pending_json: String = row.get(9)?;
    let elapsed_secs: Option<i64> = row.get(10)?;
    let context_used_tokens: Option<i64> = row.get(11)?;
    let context_window_tokens: Option<i64> = row.get(12)?;
    let updated_at_ms: i64 = row.get(13)?;
    let total_items = row.get::<_, i64>(14)?.max(0) as usize;
    let has_unread_changes = row.get::<_, i64>(15)? != 0;
    let parent_thread_id: Option<String> = row.get(16)?;
    let delegation_request_id: Option<String> = row.get(17)?;
    let delegation_phase_code: Option<String> = row.get(18)?;
    let permission_mode: Option<String> = row
        .get::<_, Option<String>>(19)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let pending_interactions: Vec<PendingInteractionRef> =
        serde_json::from_str(&pending_json).unwrap_or_default();

    Ok(ThreadSummary {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        title: row.get(2)?,
        harness: HarnessKind::from_code(&harness_code).unwrap_or_default(),
        native_session_id: row.get(4)?,
        model_id: row.get(5)?,
        thinking_level: thinking_code.as_deref().and_then(ThinkingLevel::from_code),
        state: decode_thread_run_state(&status_kind, status_summary),
        updated_label: format_relative_time_label(updated_at_ms, now_ms),
        updated_at_ms,
        turn_metrics: TurnMetrics {
            elapsed_secs: elapsed_secs.and_then(|v| u64::try_from(v).ok()),
            context_used_tokens: context_used_tokens.and_then(|v| u64::try_from(v).ok()),
            context_window_tokens: context_window_tokens.and_then(|v| u64::try_from(v).ok()),
        },
        pending_interactions,
        transcript: Vec::new(),
        archived_history_pages: Vec::new(),
        total_transcript_items: total_items,
        earliest_loaded_seq: None,
        latest_loaded_seq: None,
        has_older_history: total_items > 0,
        has_newer_history: false,
        transcript_loaded: false,
        turn_changes: Vec::new(),
        has_unread_changes,
        parent_thread_id,
        delegation_request_id,
        delegation_phase: delegation_phase_code
            .as_deref()
            .and_then(DelegationPhase::from_code),
        permission_mode,
    })
}

fn count_text_lines(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.lines().count()
    }
}

/// Decodes a UTF-8 byte window starting at `raw` (which may begin/end mid-codepoint due to
/// SQLite byte slicing) into a valid UTF-8 string of at most `limit` bytes (or 1 complete
/// character if `limit` is smaller than the first character's UTF-8 byte width).
///
/// Returns `(decoded_string, leading_bytes_skipped, decoded_byte_len)`.
fn slice_utf8_bytes(raw: &[u8], limit: usize) -> (String, usize, usize) {
    let mut start_skip = 0usize;
    while start_skip < raw.len() && (raw[start_skip] & 0b1100_0000) == 0b1000_0000 {
        start_skip += 1;
    }
    let slice = &raw[start_skip..];
    if slice.is_empty() {
        return (String::new(), start_skip, 0);
    }

    // Determine valid UTF-8 prefix of `slice`.
    let valid_prefix = match std::str::from_utf8(slice) {
        Ok(s) => s,
        Err(err) => std::str::from_utf8(&slice[..err.valid_up_to()]).unwrap_or(""),
    };

    if valid_prefix.len() <= limit {
        return (valid_prefix.to_string(), start_skip, valid_prefix.len());
    }

    let mut cut = 0usize;
    for (idx, ch) in valid_prefix.char_indices() {
        let next = idx + ch.len_utf8();
        if next > limit {
            if cut == 0 {
                // Guarantee forward progress when `limit` is smaller than a single multi-byte char.
                cut = next;
            }
            break;
        }
        cut = next;
    }
    let taken = &valid_prefix[..cut];
    (taken.to_string(), start_skip, taken.len())
}

fn derive_thread_title(content: &str) -> String {
    let first_line = content
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(content)
        .trim();
    const MAX_CHARS: usize = 36;
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn strip_windows_verbatim_for_policy(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

fn normalize_path_components_for_policy(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let cleaned = strip_windows_verbatim_for_policy(trimmed);
    let is_windows_style = cfg!(windows)
        || (cleaned.len() >= 2
            && cleaned.as_bytes()[0].is_ascii_alphabetic()
            && cleaned.as_bytes()[1] == b':')
        || cleaned.starts_with(r"\\");

    let has_drive_prefix = cleaned.len() >= 2
        && cleaned.as_bytes()[0].is_ascii_alphabetic()
        && cleaned.as_bytes()[1] == b':';
    let is_unc = cleaned.starts_with(r"\\") || cleaned.starts_with("//");
    let has_posix_root =
        !has_drive_prefix && !is_unc && (cleaned.starts_with('/') || cleaned.starts_with('\\'));

    let mut stack: Vec<String> = Vec::new();
    if has_posix_root {
        stack.push("/".to_string());
    } else if is_unc {
        stack.push("//".to_string());
    }
    let min_len = usize::from(has_drive_prefix || has_posix_root || is_unc);

    for seg in cleaned.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if stack.len() > min_len {
                stack.pop();
            }
            continue;
        }
        let normalized_seg = if is_windows_style {
            seg.to_ascii_lowercase()
        } else {
            seg.to_string()
        };
        stack.push(normalized_seg);
    }
    stack
}

fn normalized_path_component_variants(raw: &str) -> Vec<Vec<String>> {
    let lexical = normalize_path_components_for_policy(raw);
    if lexical.is_empty() {
        return Vec::new();
    }
    let mut variants = vec![lexical];
    if let Ok(canon) = std::fs::canonicalize(raw.trim()) {
        let canon_comps = normalize_path_components_for_policy(&canon.to_string_lossy());
        if !canon_comps.is_empty() && !variants.contains(&canon_comps) {
            variants.push(canon_comps);
        }
    }
    variants
}

fn is_same_or_ancestor_components(ancestor: &[String], target: &[String]) -> bool {
    !ancestor.is_empty()
        && target.len() >= ancestor.len()
        && target[..ancestor.len()] == ancestor[..]
}

fn ensure_uncategorized_project_in_conn(
    conn: &Connection,
    dir: &Path,
    now_ms: i64,
) -> Result<WorkspaceProject, StoreError> {
    std::fs::create_dir_all(dir)?;
    let normalized = crate::model::normalize_local_workspace_path(&dir.to_string_lossy());
    if normalized.is_empty() {
        return Err(StoreError::InvalidInput(
            "uncategorized workspace path must not be empty".into(),
        ));
    }

    let existing: Option<(String, String, String)> = conn
        .query_row(
            "SELECT path, short_badge, worktree_policy
             FROM projects
             WHERE id = ?1",
            params![UNCATEGORIZED_WORKSPACE_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;

    if let Some((existing_path, short_badge, policy_code)) = existing {
        let final_path = if existing_path.trim().is_empty() {
            normalized
        } else {
            existing_path
        };
        let _ = std::fs::create_dir_all(&final_path);
        conn.execute(
            "UPDATE projects
             SET name = ?1, path = ?2, last_active_at_ms = ?3
             WHERE id = ?4",
            params![
                UNCATEGORIZED_WORKSPACE_NAME,
                final_path,
                now_ms,
                UNCATEGORIZED_WORKSPACE_ID,
            ],
        )?;
        return Ok(WorkspaceProject {
            id: UNCATEGORIZED_WORKSPACE_ID.to_string(),
            name: UNCATEGORIZED_WORKSPACE_NAME.to_string(),
            path: final_path,
            short_badge,
            last_active_label: "刚刚".to_string(),
            worktree_policy: WorktreePolicy::from_code(&policy_code).unwrap_or_default(),
            is_unity_project: false,
        });
    }

    let project = WorkspaceProject::uncategorized_at(&normalized);
    conn.execute(
        "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms, worktree_policy)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            last_active_at_ms = excluded.last_active_at_ms",
        params![
            project.id,
            project.name,
            project.path,
            project.short_badge,
            now_ms,
            project.worktree_policy.code(),
        ],
    )?;
    Ok(project)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ToolCallRecord, UnifiedDiffFile};
    use crate::theme::ToolCategory;

    fn temp_db_path(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-store-test-{label}-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        dir.join("workbench.db")
    }

    #[test]
    fn sqlite_wal_migrations_and_cold_restart_recover_projects_native_session_config_and_drafts() {
        let db_path = temp_db_path("cold-restart");
        let t0 = 1_700_000_000_000_i64;

        let (project_id, thread_id) = {
            let mut db = WorkbenchDb::open(&db_path).expect("open file-backed sqlite db");
            assert_eq!(db.journal_mode(), "wal");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);

            let project = db
                .open_or_create_project(r"D:\Projects\alpha-repo\", t0)
                .expect("create project");
            assert_eq!(project.name, "alpha-repo");

            // Re-opening same path case-insensitively reuses the same project row.
            let reopened = db
                .open_or_create_project(r"d:\projects\ALPHA-REPO", t0 + 1000)
                .expect("reuse existing project");
            assert_eq!(reopened.id, project.id);

            let thread = db
                .create_thread(
                    &project.id,
                    "Codex 原生会话冷启恢复校验",
                    HarnessKind::Codex,
                    Some("gpt-5.3-codex"),
                    Some(ThinkingLevel::Max),
                    Some("codex-native-thr-019a"),
                    t0 + 2000,
                )
                .expect("create thread");

            db.append_transcript_item(
                &thread.id,
                &TranscriptItem::user("m-1", "检查 cold resume 契约", "10:00"),
                t0 + 2100,
            )
            .expect("append user msg");
            db.append_transcript_item(
                &thread.id,
                &TranscriptItem::assistant("m-2", "已持久化 `native_session_id`。", "10:01", false),
                t0 + 2200,
            )
            .expect("append assistant msg");

            // Persist both thread-scoped draft and empty-state draft.
            db.save_draft(
                &DraftPayload {
                    draft_key: thread.id.clone(),
                    text: "继续追问 Job Object 退出超时".into(),
                    references: Vec::new(),
                    annotations: Vec::new(),
                    images: Vec::new(),
                    files: Vec::new(),
                    version: 1,
                },
                t0 + 2300,
            )
            .expect("save thread draft");
            db.save_draft(
                &DraftPayload {
                    draft_key: String::new(),
                    text: "新建会话草稿：校验中文输入".into(),
                    references: Vec::new(),
                    annotations: Vec::new(),
                    images: Vec::new(),
                    files: Vec::new(),
                    version: 1,
                },
                t0 + 2400,
            )
            .expect("save empty draft");
            db.append_journal_event(
                Some(&thread.id),
                "session.linked",
                r#"{"native_session_id":"codex-native-thr-019a"}"#,
                t0 + 2500,
            )
            .expect("append journal event");

            (project.id, thread.id)
        };

        // Reopen the exact same SQLite DB file from scratch (simulating full app restart).
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen sqlite db");
            assert_eq!(db.journal_mode(), "wal");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);

            let snap = db
                .load_initial_snapshot(20, t0 + 10_000)
                .expect("load initial snapshot");
            assert_eq!(snap.projects.len(), 1);
            assert_eq!(snap.projects[0].id, project_id);
            assert_eq!(snap.threads_page.threads.len(), 1);

            let meta = &snap.threads_page.threads[0];
            assert_eq!(meta.id, thread_id);
            assert_eq!(
                meta.native_session_id.as_deref(),
                Some("codex-native-thr-019a")
            );
            assert_eq!(meta.model_id.as_deref(), Some("gpt-5.3-codex"));
            assert_eq!(meta.thinking_level, Some(ThinkingLevel::Max));
            assert_eq!(meta.total_transcript_items, 2);
            // Cold-start snapshot loads lightweight metadata only (zero transcript items in RAM).
            assert!(meta.transcript.is_empty());
            assert!(!meta.transcript_loaded);

            assert_eq!(
                snap.drafts.get(&Some(thread_id.clone())).map(String::as_str),
                Some("继续追问 Job Object 退出超时")
            );
            assert_eq!(
                snap.drafts.get(&None).map(String::as_str),
                Some("新建会话草稿：校验中文输入")
            );

            let tail = db.load_transcript_tail(&thread_id, 40).expect("load tail");
            assert_eq!(tail.items.len(), 2);
            assert_eq!(tail.items[0].item.id(), "m-1");
            assert_eq!(tail.items[1].item.id(), "m-2");
            assert!(!tail.has_more);

            let journal = db
                .read_journal_events(Some(&thread_id), 0, 10)
                .expect("read journal");
            assert_eq!(journal.len(), 1);
            assert_eq!(journal[0].event_type, "session.linked");
        }

        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn sqlite_paginated_title_search_and_inbox_filter_work_without_loading_transcripts() {
        let mut db = WorkbenchDb::open_in_memory().expect("in-memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\WorkSpace\search-lab", t0)
            .unwrap();

        for i in 0..12 {
            let title = if i % 2 == 0 {
                format!("Codex 审批链路优化 #{i:02}")
            } else {
                format!("普通架构整理 #{i:02}")
            };
            let mut thr = db
                .create_thread(
                    &ws.id,
                    &title,
                    HarnessKind::Codex,
                    None,
                    None,
                    None,
                    t0 + (i as i64) * 1000,
                )
                .unwrap();
            if i == 4 || i == 10 {
                thr.state = ThreadRunState::NeedsAttention;
                thr.pending_interactions.push(PendingInteractionRef {
                    id: format!("req-{i}"),
                    kind: crate::model::PendingInteractionKind::Approval,
                    summary: "批准执行".into(),
                });
                db.upsert_thread(&thr, t0 + (i as i64) * 1000).unwrap();
            }
        }

        // Case-insensitive paginated title search: 6 matches for "codex", page size 4 -> page 0 (4) + page 1 (2).
        let p0 = db
            .search_threads("CODEX", false, 0, 4, t0 + 99_000)
            .unwrap();
        assert_eq!(p0.total_matches, 6);
        assert_eq!(p0.threads.len(), 4);
        assert!(p0.has_more);
        assert_eq!(p0.threads[0].title, "Codex 审批链路优化 #10");

        let p1 = db
            .search_threads("codex", false, 1, 4, t0 + 99_000)
            .unwrap();
        assert_eq!(p1.total_matches, 6);
        assert_eq!(p1.threads.len(), 2);
        assert!(!p1.has_more);
        assert_eq!(p1.threads[1].title, "Codex 审批链路优化 #00");

        // Inbox-only filter returns only threads with pending interactions.
        let inbox = db
            .search_threads("", true, 0, 10, t0 + 99_000)
            .unwrap();
        assert_eq!(inbox.total_matches, 2);
        assert_eq!(inbox.threads.len(), 2);
        assert!(inbox.threads.iter().all(|t| t.has_pending_interactions()));
    }

    #[test]
    fn transcript_tail_load_and_before_seq_upward_pagination_preserve_exact_order() {
        let mut db = WorkbenchDb::open_in_memory().expect("in-memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\WorkSpace\history-lab", t0)
            .unwrap();
        let thr = db
            .create_thread(&ws.id, "长历史分页会话", HarnessKind::Codex, None, None, None, t0)
            .unwrap();

        let items: Vec<TranscriptItem> = (1..=95)
            .map(|n| TranscriptItem::user(format!("item-{n:03}"), format!("消息 #{n}"), "10:00"))
            .collect();
        let seqs = db
            .append_transcript_items_batch(&thr.id, &items, t0 + 1000)
            .unwrap();
        assert_eq!(seqs.len(), 95);
        assert_eq!(seqs[0], 1);
        assert_eq!(seqs[94], 95);

        // Tail page (40 items) returns seq 56..=95 with has_more = true.
        let tail = db.load_transcript_tail(&thr.id, 40).unwrap();
        assert_eq!(tail.total_items, 95);
        assert_eq!(tail.items.len(), 40);
        assert_eq!(tail.earliest_seq, Some(56));
        assert_eq!(tail.latest_seq, Some(95));
        assert!(tail.has_more);
        assert_eq!(tail.items.first().unwrap().item.id(), "item-056");
        assert_eq!(tail.items.last().unwrap().item.id(), "item-095");

        // Upward page 1 (`before_seq = 56`, limit 40) returns seq 16..=55 with has_more = true.
        let older1 = db.load_transcript_before(&thr.id, 56, 40).unwrap();
        assert_eq!(older1.items.len(), 40);
        assert_eq!(older1.earliest_seq, Some(16));
        assert_eq!(older1.latest_seq, Some(55));
        assert!(older1.has_more);

        // Upward page 2 (`before_seq = 16`, limit 40) returns seq 1..=15 with has_more = false.
        let older2 = db.load_transcript_before(&thr.id, 16, 40).unwrap();
        assert_eq!(older2.items.len(), 15);
        assert_eq!(older2.earliest_seq, Some(1));
        assert_eq!(older2.latest_seq, Some(15));
        assert!(!older2.has_more);
        assert_eq!(older2.items.first().unwrap().item.id(), "item-001");
    }

    #[test]
    fn payload_blob_auto_offload_and_on_demand_byte_and_line_slicing_are_utf8_lossless() {
        let mut db = WorkbenchDb::open_in_memory().expect("in-memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\WorkSpace\blob-lab", t0)
            .unwrap();
        let thr = db
            .create_thread(&ws.id, "大输出与大 Diff 按需切片", HarnessKind::Codex, None, None, None, t0)
            .unwrap();

        // Build a large UTF-8 command output (> 8 KiB) containing multi-byte Chinese characters.
        let mut full_output = String::new();
        for i in 0..320 {
            full_output.push_str(&format!("行 {i:03}: 编译校验日志 output-payload-segment\n"));
        }
        assert!(full_output.len() > INLINE_PAYLOAD_PREVIEW_BYTES);

        let tool_item = TranscriptItem::tool_call(ToolCallRecord {
            id: "tool-big-log".into(),
            category: ToolCategory::Exec,
            tool_name: "bash".into(),
            summary: "运行全量测试日志".into(),
            status: ToolStatus::Succeeded,
            line_count: Some(320),
            duration_ms: Some(1200),
            payload: ToolPayload::Command {
                command: "cargo test --workspace -- --nocapture".into(),
                output: full_output.clone(),
                exit_code: Some(0),
                cwd: Some(r"D:\WorkSpace\blob-lab".into()),
            },
            expanded: false,
        });
        db.append_transcript_item(&thr.id, &tool_item, t0 + 100)
            .unwrap();

        // Tail page keeps only the compact inline preview and exposes PayloadBlobMeta.
        let tail = db.load_transcript_tail(&thr.id, 10).unwrap();
        assert_eq!(tail.payload_blobs.len(), 1);
        assert_eq!(tail.payload_blobs[0].item_id, "tool-big-log");
        assert_eq!(tail.payload_blobs[0].byte_len, full_output.len());
        assert_eq!(tail.payload_blobs[0].line_count, 320);

        // Reconstruct entire blob via small UTF-8 byte slices (limit = 113 bytes, cutting mid-CJK).
        let mut reconstructed = String::new();
        let mut offset = 0usize;
        let mut chunks = 0usize;
        loop {
            let slice = db
                .read_payload_slice(
                    &thr.id,
                    "tool-big-log",
                    PayloadSliceRange::Bytes { offset, limit: 113 },
                )
                .unwrap()
                .expect("blob exists");
            reconstructed.push_str(&slice.content);
            chunks += 1;
            assert!(slice.next_cursor > offset || !slice.has_more);
            offset = slice.next_cursor;
            if !slice.has_more {
                break;
            }
        }
        assert!(chunks > 50);
        assert_eq!(reconstructed, full_output);

        // Also test explicit line-range slicing on a large unified diff blob.
        let diff_text = (0..50)
            .map(|n| format!("+pub const LINE_{n}: usize = {n};"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = UnifiedDiffFile::from_unified_diff("src/generated.rs", &diff_text, true);
        assert_eq!(parsed.additions, 50);

        db.put_payload_blob(
            "tool-big-diff",
            &thr.id,
            PayloadBlobKind::UnifiedDiff,
            &diff_text,
            t0 + 200,
        )
        .unwrap();
        let slice_lines = db
            .read_payload_slice(
                &thr.id,
                "tool-big-diff",
                PayloadSliceRange::Lines {
                    start_line: 10,
                    line_count: 5,
                },
            )
            .unwrap()
            .expect("diff blob exists");
        assert_eq!(slice_lines.total_lines, 50);
        assert_eq!(slice_lines.next_cursor, 15);
        assert!(slice_lines.has_more);
        let lines: Vec<&str> = slice_lines.content.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], "+pub const LINE_10: usize = 10;");
        assert_eq!(lines[4], "+pub const LINE_14: usize = 14;");
    }

    #[test]
    fn sqlite_migration_v1_to_v2_preserves_threads_and_persists_turn_changes_and_unread_flag() {
        let db_path = temp_db_path("v1-to-v2");
        let t0 = 1_700_000_000_000_i64;

        // Seed a v1-only SQLite database without the v2 columns.
        {
            std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1700000000000);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL);
                 CREATE TABLE threads (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL, harness TEXT NOT NULL,
                    native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT,
                    pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0,
                    elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, byte_len INTEGER NOT NULL, line_count INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 INSERT INTO projects VALUES ('ws-1', 'demo', 'D:\\demo', 'D', 1700000000000);
                 INSERT INTO threads VALUES ('thr-v1', 'ws-1', '旧版线程', 'codex', 'nat-1', NULL, NULL, 'idle', NULL, '[]', 0, NULL, NULL, NULL, 1700000000000, 1700000000000);",
            )
            .unwrap();
        }

        // Opening via WorkbenchDb upgrades cleanly to latest schema without losing existing rows.
        let mut db = WorkbenchDb::open(&db_path).expect("upgrade v1 to latest");
        assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
        let meta = db
            .get_thread_metadata("thr-v1", t0 + 1000)
            .unwrap()
            .expect("existing v1 thread survived");
        assert_eq!(meta.title, "旧版线程");
        assert!(!meta.has_unread_changes);
        assert!(db.load_thread_turn_changes("thr-v1").unwrap().is_empty());

        let diff = UnifiedDiffFile::from_unified_diff("src/v2.rs", "@@ -1,1 +1,2 @@\n a\n+b", true);
        assert!(
            db.update_thread_turn_changes("thr-v1", &[diff], Some(true), t0 + 2000)
                .unwrap()
        );
        let after = db.get_thread_metadata("thr-v1", t0 + 2000).unwrap().unwrap();
        assert!(after.has_unread_changes);
        assert_eq!(db.load_thread_turn_changes("thr-v1").unwrap().len(), 1);
        assert!(db.mark_thread_changes_read("thr-v1").unwrap());
        assert!(
            !db.get_thread_metadata("thr-v1", t0 + 3000)
                .unwrap()
                .unwrap()
                .has_unread_changes
        );

        drop(db);
        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn sqlite_migration_v2_to_v3_adds_native_session_file_and_persists_pi_session_binding() {
        let db_path = temp_db_path("v2-to-v3");
        let t0 = 1_700_000_000_000_i64;

        // Seed a schema v2 SQLite database (with v2 columns, without `native_session_file`).
        {
            std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1700000000000);
                 INSERT INTO schema_migrations VALUES (2, '002_turn_changes_and_unread_flag', 1700000000100);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL);
                 CREATE TABLE threads (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL, harness TEXT NOT NULL,
                    native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT,
                    pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0,
                    elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    turn_changes_json TEXT NOT NULL DEFAULT '[]', has_unread_changes INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, byte_len INTEGER NOT NULL, line_count INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 INSERT INTO projects VALUES ('ws-pi', 'pi-lab', 'D:\\pi-lab', 'P', 1700000000000);
                 INSERT INTO threads VALUES ('thr-pi-v2', 'ws-pi', 'Pi 历史会话', 'pi', 'pi-sess-legacy', 'anthropic/claude-sonnet-4', 'high', 'idle', NULL, '[]', 0, NULL, NULL, NULL, 1700000000000, 1700000000000, '[]', 0);",
            )
            .unwrap();
        }

        // Upgrade v2 -> latest and bind `native_session_id` + `native_session_file`.
        let session_file = r"C:\Users\demo\.pi\agent\sessions\pi-sess-01.jsonl";
        {
            let mut db = WorkbenchDb::open(&db_path).expect("upgrade v2 to latest");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert_eq!(db.get_thread_native_session_file("thr-pi-v2").unwrap(), None);

            assert!(
                db.update_thread_native_session_with_file(
                    "thr-pi-v2",
                    Some("pi-sess-01"),
                    Some(session_file),
                    t0 + 2000,
                )
                .unwrap()
            );
            assert_eq!(
                db.get_thread_native_session_file("thr-pi-v2")
                    .unwrap()
                    .as_deref(),
                Some(session_file)
            );
        }

        // Cold restart verifies `native_session_id` + `native_session_file` survive reload.
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen upgraded db");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            let meta = db
                .get_thread_metadata("thr-pi-v2", t0 + 3000)
                .unwrap()
                .expect("pi thread exists");
            assert_eq!(meta.harness, HarnessKind::Pi);
            assert_eq!(meta.native_session_id.as_deref(), Some("pi-sess-01"));
            assert_eq!(
                db.get_thread_native_session_file("thr-pi-v2")
                    .unwrap()
                    .as_deref(),
                Some(session_file)
            );
            let snap = db.load_initial_snapshot(20, t0 + 3000).unwrap();
            assert_eq!(
                snap.native_session_files
                    .get("thr-pi-v2")
                    .map(String::as_str),
                Some(session_file)
            );
        }

        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn sqlite_migration_v3_to_v4_is_lossless_and_enables_lineage_versioned_drafts_and_delegations()
    {
        let db_path = temp_db_path("migrate_v3_v4");
        let t0 = 1_750_000_000_000_i64;

        // Seed a realistic Schema v3 database prior to migration.
        {
            std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1700000000000);
                 INSERT INTO schema_migrations VALUES (2, '002_turn_changes_and_unread_flag', 1700000000100);
                 INSERT INTO schema_migrations VALUES (3, '003_native_session_file', 1700000000200);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL);
                 CREATE TABLE threads (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                    title TEXT NOT NULL, harness TEXT NOT NULL,
                    native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT,
                    pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0,
                    elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    turn_changes_json TEXT NOT NULL DEFAULT '[]', has_unread_changes INTEGER NOT NULL DEFAULT 0,
                    native_session_file TEXT
                 );
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, byte_len INTEGER NOT NULL, line_count INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 INSERT INTO projects VALUES ('ws-v3', 'v3-repo', 'D:\\v3-repo', 'V', 1700000000000);
                 INSERT INTO threads VALUES ('thr-parent', 'ws-v3', 'Parent Thread', 'codex', 'codex-native-1', 'gpt-5', 'high', 'idle', NULL, '[]', 0, NULL, NULL, NULL, 1700000000000, 1700000000500, '[]', 0, NULL);
                 INSERT INTO drafts VALUES ('thr-parent', 'legacy v3 draft text', 1700000000600);",
            )
            .unwrap();
        }

        // Open with v4 runtime: must migrate losslessly.
        {
            let mut db = WorkbenchDb::open(&db_path).expect("upgrade v3 to latest");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);

            // Legacy v3 thread and draft survive with default v4 columns.
            let parent = db
                .get_thread_metadata("thr-parent", t0)
                .unwrap()
                .expect("v3 parent preserved");
            assert_eq!(parent.title, "Parent Thread");
            assert_eq!(parent.native_session_id.as_deref(), Some("codex-native-1"));

            let legacy_draft = db
                .load_draft_record(Some("thr-parent"))
                .unwrap()
                .expect("v3 draft preserved");
            assert_eq!(legacy_draft.text, "legacy v3 draft text");
            assert_eq!(legacy_draft.version, 0);
            assert_eq!(legacy_draft.references_json, "[]");

            // Versioned draft writes reject older versions and accept newer versions.
            assert!(
                db.save_draft_versioned(
                    Some("thr-parent"),
                    "newer draft v2",
                    2,
                    r#"[{"thread_id":"thr-child"}]"#,
                    t0 + 10,
                )
                .unwrap()
            );
            assert!(
                !db.save_draft_versioned(Some("thr-parent"), "stale v1", 1, "[]", t0 + 20)
                    .unwrap()
            );
            let latest = db.load_draft_record(Some("thr-parent")).unwrap().unwrap();
            assert_eq!(latest.text, "newer draft v2");
            assert_eq!(latest.version, 2);
            assert_eq!(latest.references_json, r#"[{"thread_id":"thr-child"}]"#);

            // Versioned save_draft/load_draft work seamlessly on migrated DBs.
            assert!(
                db.save_draft(
                    &DraftPayload {
                        draft_key: String::new(),
                        text: "empty-state legacy compat".into(),
                        references: Vec::new(),
                        annotations: Vec::new(),
                        images: Vec::new(),
                        files: Vec::new(),
                        version: 1,
                    },
                    t0 + 30,
                )
                .unwrap()
            );
            assert_eq!(
                db.load_draft(None).unwrap().map(|d| d.text),
                Some("empty-state legacy compat".to_string())
            );

            // Parent-child thread lineage and `idx_threads_parent` index work.
            let child = db
                .create_thread("ws-v3", "Child Thread", HarnessKind::Codex, None, None, None, t0 + 40)
                .unwrap();
            assert!(
                db.set_thread_lineage(&child.id, Some("thr-parent"), Some("del-1"), t0 + 45)
                    .unwrap()
            );
            let lineage = db.get_thread_lineage(&child.id).unwrap().unwrap();
            assert_eq!(lineage.parent_thread_id.as_deref(), Some("thr-parent"));
            assert_eq!(lineage.delegation_request_id.as_deref(), Some("del-1"));
            assert_eq!(
                db.list_child_thread_ids("thr-parent").unwrap(),
                vec![child.id.clone()]
            );

            // Deleting parent sets `parent_thread_id = NULL` (`ON DELETE SET NULL`) without deleting child.
            db.conn_mut()
                .execute("DELETE FROM threads WHERE id = 'thr-parent'", [])
                .unwrap();
            let after_parent_delete = db.get_thread_lineage(&child.id).unwrap().unwrap();
            assert_eq!(after_parent_delete.parent_thread_id, None);
            assert_eq!(
                after_parent_delete.delegation_request_id.as_deref(),
                Some("del-1")
            );

            // `idx_threads_parent` index exists.
            let has_idx: bool = db
                .conn()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_threads_parent')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(has_idx);
        }

        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn m4_06_sqlite_draft_version_lock_and_submit_origin_isolation() {
        use crate::delegation::{
            DelegationPhase, RegisterDelegationRequest, mark_dispatching,
            reconcile_in_flight_delegations, register_delegation,
        };

        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\Projects\m4-06-store", t0)
            .expect("create project");
        let parent = db
            .create_thread(&ws.id, "父会话", HarnessKind::Codex, None, None, None, t0 + 10)
            .expect("create parent thread");

        let ref_chip = ThreadReference::local(&parent.id, "父会话", HarnessKind::Codex);

        // 1. Save v2 draft with text + reference chip, then reject stale v1 overwrite & stale v1 clear.
        let v2 = DraftPayload {
            draft_key: parent.id.clone(),
            text: "用户最新草稿 v2".into(),
            references: vec![ref_chip.clone()],
            annotations: Vec::new(),
            images: Vec::new(),
            files: Vec::new(),
            version: 2,
        };
        assert!(db.save_draft(&v2, t0 + 20).unwrap());

        let stale_v1 = DraftPayload {
            draft_key: parent.id.clone(),
            text: "迟到旧草稿 v1".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: Vec::new(),
            files: Vec::new(),
            version: 1,
        };
        assert!(!db.save_draft(&stale_v1, t0 + 25).unwrap());

        let stale_empty_v1 = DraftPayload::empty_for(Some(&parent.id), 1);
        assert!(!db.save_draft(&stale_empty_v1, t0 + 26).unwrap());

        let loaded = db.load_draft(Some(&parent.id)).unwrap().expect("draft kept");
        assert_eq!(loaded, v2);

        // Also save an empty-state draft at v3 to ensure background submits never touch it either.
        let empty_v3 = DraftPayload {
            draft_key: String::new(),
            text: "新会话空态草稿 v3".into(),
            references: vec![ref_chip.clone()],
            annotations: Vec::new(),
            images: Vec::new(),
            files: Vec::new(),
            version: 3,
        };
        assert!(db.save_draft(&empty_v3, t0 + 30).unwrap());

        // 2. Background Delegation submit creates a child thread with parent_thread_id + delegation_request_id
        //    and NEVER deletes either the empty-state draft or the parent thread's draft!
        let reg = register_delegation(
            &mut db,
            &RegisterDelegationRequest {
                caller_principal: format!("codex:{}", parent.id),
                request_id: "req-bg-child-1".into(),
                payload_hash: "hash-child-1".into(),
                parent_thread_id: Some(parent.id.clone()),
                target_host_id: None,
                workspace_id: ws.id.clone(),
                harness: HarnessKind::Pi,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            t0 + 40,
        )
        .expect("register delegation")
        .record()
        .clone();

        let delegation_origin = SubmitOrigin::Delegation {
            request_id: reg.id.clone(),
            parent_thread_id: parent.id.clone(),
        };
        let (child_meta, _, created_child) = db
            .submit_prompt(
                &ws.id,
                None,
                "后台子会话任务",
                HarnessKind::Pi,
                None,
                None,
                &delegation_origin,
                t0 + 50,
            )
            .expect("delegation submit_prompt");
        assert!(created_child);
        assert_eq!(child_meta.parent_thread_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(child_meta.delegation_request_id.as_deref(), Some(reg.id.as_str()));
        assert_eq!(child_meta.delegation_phase, Some(DelegationPhase::Registered));

        // Transition delegation to UnknownDispatch via crash reconciliation and verify
        // search_threads & get_thread_metadata project it.
        mark_dispatching(&mut db, &reg.id, Some(&child_meta.id), t0 + 55).unwrap();
        let reconciled =
            reconcile_in_flight_delegations(&mut db, "transport closed mid-dispatch", t0 + 60)
                .unwrap();
        assert_eq!(reconciled.len(), 1);
        assert_eq!(reconciled[0].phase, DelegationPhase::UnknownDispatch);
        let refreshed_child = db
            .get_thread_metadata(&child_meta.id, t0 + 65)
            .unwrap()
            .unwrap();
        assert_eq!(
            refreshed_child.delegation_phase,
            Some(DelegationPhase::UnknownDispatch)
        );
        let search_page = db.search_threads("", false, 0, 20, t0 + 65).unwrap();
        let found_child = search_page
            .threads
            .iter()
            .find(|t| t.id == child_meta.id)
            .expect("child in search page");
        assert_eq!(
            found_child.parent_thread_id.as_deref(),
            Some(parent.id.as_str())
        );
        assert_eq!(
            found_child.delegation_phase,
            Some(DelegationPhase::UnknownDispatch)
        );

        // Both drafts MUST still be completely intact after Delegation submit!
        assert_eq!(db.load_draft(Some(&parent.id)).unwrap(), Some(v2.clone()));
        assert_eq!(db.load_draft(None).unwrap(), Some(empty_v3.clone()));

        // 3. Background WatchWake submit to parent thread MUST NOT delete parent's draft!
        let watch_origin = SubmitOrigin::WatchWake {
            watch_ids: vec!["watch-01".into()],
        };
        let (_, _, created_watch) = db
            .submit_prompt(
                &ws.id,
                Some(&parent.id),
                "子任务已结束，汇总结果如下",
                HarnessKind::Codex,
                None,
                None,
                &watch_origin,
                t0 + 70,
            )
            .expect("watch wake submit_prompt");
        assert!(!created_watch);
        assert_eq!(db.load_draft(Some(&parent.id)).unwrap(), Some(v2.clone()));

        // 4. Late User submit carrying stale draft_version (1 < 2) MUST NOT delete v2 draft!
        let stale_user_origin = SubmitOrigin::user(Some(&parent.id), 1);
        db.submit_prompt(
            &ws.id,
            Some(&parent.id),
            "迟到发送",
            HarnessKind::Codex,
            None,
            None,
            &stale_user_origin,
            t0 + 80,
        )
        .expect("stale user submit");
        assert_eq!(db.load_draft(Some(&parent.id)).unwrap(), Some(v2));

        // 5. Matching User submit carrying current draft_version (2 >= 2) cleanly deletes the draft.
        let matching_user_origin = SubmitOrigin::user(Some(&parent.id), 2);
        db.submit_prompt(
            &ws.id,
            Some(&parent.id),
            "正式发送",
            HarnessKind::Codex,
            None,
            None,
            &matching_user_origin,
            t0 + 90,
        )
        .expect("matching user submit");
        assert_eq!(db.load_draft(Some(&parent.id)).unwrap(), None);
        // Empty-state draft remains untouched.
        assert_eq!(db.load_draft(None).unwrap(), Some(empty_v3));
    }

    #[test]
    fn sqlite_migration_v4_to_v5_is_lossless_and_enables_delegation_watches() {
        let db_path = temp_db_path("v4-to-v5");
        let t0 = 1_700_000_000_000_i64;

        // Seed an authentic Schema v4 database containing projects, parent/child threads,
        // versioned drafts, and delegation_requests (without `delegation_watches`).
        {
            std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1700000000000);
                 INSERT INTO schema_migrations VALUES (2, '002_turn_changes_and_unread_flag', 1700000000100);
                 INSERT INTO schema_migrations VALUES (3, '003_native_session_file', 1700000000200);
                 INSERT INTO schema_migrations VALUES (4, '004_delegation_state_machine_and_lineage', 1700000000300);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL);
                 CREATE TABLE threads (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL, harness TEXT NOT NULL,
                    native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT,
                    pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0,
                    elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    turn_changes_json TEXT NOT NULL DEFAULT '[]', has_unread_changes INTEGER NOT NULL DEFAULT 0,
                    native_session_file TEXT,
                    parent_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL,
                    delegation_request_id TEXT
                 );
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, byte_len INTEGER NOT NULL, line_count INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL, version INTEGER NOT NULL DEFAULT 0, references_json TEXT NOT NULL DEFAULT '[]');
                 CREATE TABLE delegation_requests (
                    id TEXT PRIMARY KEY, caller_principal TEXT NOT NULL, request_id TEXT NOT NULL, payload_hash TEXT NOT NULL,
                    parent_thread_id TEXT, child_thread_id TEXT, target_host_id TEXT, workspace_id TEXT NOT NULL,
                    harness TEXT NOT NULL, phase TEXT NOT NULL, native_acceptance_json TEXT, result_cursor_seq INTEGER,
                    error_message TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    UNIQUE (caller_principal, request_id)
                 );
                 INSERT INTO projects VALUES ('ws-v4', 'v4-repo', 'D:\\v4-repo', 'V', 1700000000000);
                 INSERT INTO threads VALUES ('thr-parent', 'ws-v4', '父会话', 'codex', 'nat-p', NULL, NULL, 'idle', NULL, '[]', 0, NULL, NULL, NULL, 1700000000000, 1700000000000, '[]', 0, NULL, NULL, NULL);
                 INSERT INTO threads VALUES ('thr-child', 'ws-v4', '子会话', 'pi', 'nat-c', NULL, NULL, 'running', '执行中', '[]', 0, NULL, NULL, NULL, 1700000000000, 1700000000100, '[]', 0, NULL, 'thr-parent', 'del-v4-1');
                 INSERT INTO drafts VALUES ('thr-parent', '父会话未发送草稿', 1700000000200, 4, '[]');
                 INSERT INTO delegation_requests VALUES ('del-v4-1', 'codex:thr-parent', 'req-v4-1', 'hash-1', 'thr-parent', 'thr-child', NULL, 'ws-v4', 'pi', 'accepted', NULL, NULL, NULL, 1700000000050, 1700000000100);",
            )
            .unwrap();
        }

        // Upgrade v4 -> v5 and verify zero data loss + full `delegation_watches` durability.
        let watch_id = {
            let mut db = WorkbenchDb::open(&db_path).expect("upgrade v4 to latest");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 5);

            // Existing v4 rows survived intact.
            let parent = db.get_thread_metadata("thr-parent", t0 + 1000).unwrap().expect("parent survived");
            let child = db.get_thread_metadata("thr-child", t0 + 1000).unwrap().expect("child survived");
            assert_eq!(parent.title, "父会话");
            assert_eq!(child.parent_thread_id.as_deref(), Some("thr-parent"));
            assert_eq!(child.delegation_request_id.as_deref(), Some("del-v4-1"));
            let draft = db.load_draft(Some("thr-parent")).unwrap().expect("draft survived");
            assert_eq!(draft.text, "父会话未发送草稿");
            assert_eq!(draft.version, 4);

            // Register and settle a watch in the new v5 table.
            let outcome = crate::watch::register_watch(
                &mut db,
                &crate::watch::RegisterWatchRequest {
                    delegation_request_id: Some("del-v4-1".into()),
                    target_thread_id: "thr-child".into(),
                    target_host_id: None,
                    notify_thread_id: "thr-parent".into(),
                    timeout_ms: Some(120_000),
                },
                None,
                t0 + 1000,
            )
            .expect("register watch in v5");
            let wid = outcome.record().id.clone();
            let settled = crate::watch::settle_armed_watches_for_target(
                &mut db,
                "thr-child",
                crate::watch::WatchTerminalOutcome::Succeeded,
                Some(9),
                None,
                t0 + 2000,
            )
            .expect("settle watch");
            assert_eq!(settled.len(), 1);
            assert_eq!(settled[0].state, crate::watch::WatchState::PendingDelivery);
            wid
        };

        // Reopen DB to confirm cold persistence of v5 watch row.
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen migrated db");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            let loaded = crate::watch::get_watch(&db, &watch_id)
                .unwrap()
                .expect("watch persisted across reopen");
            assert_eq!(loaded.state, crate::watch::WatchState::PendingDelivery);
            assert_eq!(
                loaded.terminal_outcome,
                Some(crate::watch::WatchTerminalOutcome::Succeeded)
            );
            assert_eq!(loaded.result_cursor_seq, Some(9));
        }

        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn schema_v5_migrates_losslessly_to_v6_and_persists_background_host_mode_preference() {
        let db_path = temp_db_path("migrate-v5-to-v6");
        let t0 = 1_700_000_000_000_i64;

        // Seed an authentic Schema v5 database (including delegation_watches, without app_preferences).
        {
            std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1700000000000);
                 INSERT INTO schema_migrations VALUES (2, '002_turn_changes_and_unread_flag', 1700000000100);
                 INSERT INTO schema_migrations VALUES (3, '003_native_session_file', 1700000000200);
                 INSERT INTO schema_migrations VALUES (4, '004_delegation_state_machine_and_lineage', 1700000000300);
                 INSERT INTO schema_migrations VALUES (5, '005_delegation_watches', 1700000000400);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL);
                 CREATE TABLE threads (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL, harness TEXT NOT NULL,
                    native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT,
                    pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0,
                    elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    turn_changes_json TEXT NOT NULL DEFAULT '[]', has_unread_changes INTEGER NOT NULL DEFAULT 0,
                    native_session_file TEXT,
                    parent_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL,
                    delegation_request_id TEXT
                 );
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, byte_len INTEGER NOT NULL, line_count INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL, version INTEGER NOT NULL DEFAULT 0, references_json TEXT NOT NULL DEFAULT '[]');
                 CREATE TABLE delegation_requests (
                    id TEXT PRIMARY KEY, caller_principal TEXT NOT NULL, request_id TEXT NOT NULL, payload_hash TEXT NOT NULL,
                    parent_thread_id TEXT, child_thread_id TEXT, target_host_id TEXT, workspace_id TEXT NOT NULL,
                    harness TEXT NOT NULL, phase TEXT NOT NULL, native_acceptance_json TEXT, result_cursor_seq INTEGER,
                    error_message TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    UNIQUE (caller_principal, request_id)
                 );
                 CREATE TABLE delegation_watches (
                    id TEXT PRIMARY KEY, delegation_request_id TEXT, target_thread_id TEXT NOT NULL, target_host_id TEXT,
                    notify_thread_id TEXT NOT NULL, state TEXT NOT NULL, terminal_outcome TEXT, result_cursor_seq INTEGER,
                    failure_reason TEXT, delivery_acceptance_json TEXT, created_at_ms INTEGER NOT NULL,
                    expires_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, delivered_at_ms INTEGER
                 );
                 INSERT INTO projects VALUES ('ws-v5', 'v5-repo', 'D:\\v5-repo', 'V', 1700000000000);
                 INSERT INTO threads VALUES ('thr-v5', 'ws-v5', '历史会话', 'codex', 'nat-5', NULL, NULL, 'idle', NULL, '[]', 0, NULL, NULL, NULL, 1700000000000, 1700000000000, '[]', 0, NULL, NULL, NULL);
                 INSERT INTO delegation_watches VALUES ('w-v5', NULL, 'thr-v5', NULL, 'thr-v5', 'armed', NULL, NULL, NULL, NULL, 1700000000400, 1700000900400, 1700000000400, NULL);",
            )
            .unwrap();
        }

        // Upgrade v5 -> current (>= v6): existing rows survive, default background_host_mode is false (DesktopCoupled).
        {
            let mut db = WorkbenchDb::open(&db_path).expect("upgrade v5 to current");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 6);

            let thread = db
                .get_thread_metadata("thr-v5", t0 + 1000)
                .unwrap()
                .expect("v5 thread survived");
            assert_eq!(thread.title, "历史会话");
            let watch = crate::watch::get_watch(&db, "w-v5")
                .unwrap()
                .expect("v5 watch survived");
            assert_eq!(watch.state, crate::watch::WatchState::Armed);

            assert!(!db.get_background_host_mode().unwrap());
            let snap0 = db.load_initial_snapshot(20, t0 + 1000).unwrap();
            assert!(!snap0.background_host_mode);

            // Toggle to true and verify immediate read + snapshot hydration.
            assert!(db.set_background_host_mode(true, t0 + 2000).unwrap());
            assert!(db.get_background_host_mode().unwrap());
            let snap1 = db.load_initial_snapshot(20, t0 + 2500).unwrap();
            assert!(snap1.background_host_mode);
        }

        // Cold reopen confirms persistence of background_host_mode = true, then toggle back to false.
        {
            let mut db = WorkbenchDb::open(&db_path).expect("reopen migrated db (enabled)");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.get_background_host_mode().unwrap());
            let snap = db.load_initial_snapshot(20, t0 + 3000).unwrap();
            assert!(snap.background_host_mode);

            assert!(!db.set_background_host_mode(false, t0 + 4000).unwrap());
            assert!(!db.get_background_host_mode().unwrap());
        }

        // Cold reopen again confirms false persists.
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen migrated db (disabled)");
            assert!(!db.get_background_host_mode().unwrap());
            let snap = db.load_initial_snapshot(20, t0 + 5000).unwrap();
            assert!(!snap.background_host_mode);
        }

        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn schema_v6_migrates_losslessly_to_v7_and_persists_peers_and_shared_workspaces() {
        let db_path = temp_db_path("migrate-v6-to-v7");
        let t0 = 1_750_000_000_000_i64;

        // Seed an authentic Schema v6 database (including app_preferences, without v7 peer tables).
        {
            std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1750000000000);
                 INSERT INTO schema_migrations VALUES (2, '002_turn_changes_and_unread_flag', 1750000000100);
                 INSERT INTO schema_migrations VALUES (3, '003_native_session_file', 1750000000200);
                 INSERT INTO schema_migrations VALUES (4, '004_delegation_state_machine_and_lineage', 1750000000300);
                 INSERT INTO schema_migrations VALUES (5, '005_delegation_watches', 1750000000400);
                 INSERT INTO schema_migrations VALUES (6, '006_app_preferences', 1750000000500);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL);
                 CREATE TABLE threads (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL, harness TEXT NOT NULL,
                    native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT,
                    pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0,
                    elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    turn_changes_json TEXT NOT NULL DEFAULT '[]', has_unread_changes INTEGER NOT NULL DEFAULT 0,
                    native_session_file TEXT,
                    parent_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL,
                    delegation_request_id TEXT
                 );
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, byte_len INTEGER NOT NULL, line_count INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL, version INTEGER NOT NULL DEFAULT 0, references_json TEXT NOT NULL DEFAULT '[]');
                 CREATE TABLE delegation_requests (
                    id TEXT PRIMARY KEY, caller_principal TEXT NOT NULL, request_id TEXT NOT NULL, payload_hash TEXT NOT NULL,
                    parent_thread_id TEXT, child_thread_id TEXT, target_host_id TEXT, workspace_id TEXT NOT NULL,
                    harness TEXT NOT NULL, phase TEXT NOT NULL, native_acceptance_json TEXT, result_cursor_seq INTEGER,
                    error_message TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    UNIQUE (caller_principal, request_id)
                 );
                 CREATE TABLE delegation_watches (
                    id TEXT PRIMARY KEY, delegation_request_id TEXT, target_thread_id TEXT NOT NULL, target_host_id TEXT,
                    notify_thread_id TEXT NOT NULL, state TEXT NOT NULL, terminal_outcome TEXT, result_cursor_seq INTEGER,
                    failure_reason TEXT, delivery_acceptance_json TEXT, created_at_ms INTEGER NOT NULL,
                    expires_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, delivered_at_ms INTEGER
                 );
                 CREATE TABLE app_preferences (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 INSERT INTO projects VALUES ('ws-v6', 'v6-repo', 'D:\\v6-repo', 'V', 1750000000000);
                 INSERT INTO threads VALUES ('thr-v6', 'ws-v6', 'v6会话', 'codex', 'nat-6', NULL, NULL, 'idle', NULL, '[]', 0, NULL, NULL, NULL, 1750000000000, 1750000000000, '[]', 0, NULL, NULL, NULL);
                 INSERT INTO app_preferences VALUES ('background_host_mode', 'true', 1750000000500);",
            )
            .unwrap();
        }

        // Upgrade v6 -> current (>= v7): existing rows survive, peer & shared workspace CRUD + revoke/restore work.
        let fp = "a1b2c3d4".repeat(8);
        {
            let mut db = WorkbenchDb::open(&db_path).expect("upgrade v6 to current");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 7);
            assert!(db.get_background_host_mode().unwrap());
            assert_eq!(
                db.get_thread_metadata("thr-v6", t0 + 1000)
                    .unwrap()
                    .expect("v6 thread survived")
                    .title,
                "v6会话"
            );

            let saved_peer = db
                .upsert_paired_peer(&PairedPeerRecord {
                    host_id: "wb-office-01".into(),
                    display_name: "Office Win".into(),
                    cert_sha256: fp.to_ascii_uppercase(),
                    endpoints: vec!["100.64.0.22:41234".into()],
                    relay_url: Some("wss://relay.example.com".into()),
                    paired_at_ms: t0 + 1000,
                    revoked: false,
                    updated_at_ms: t0 + 1000,
                })
                .expect("upsert paired peer");
            assert_eq!(saved_peer.cert_sha256, fp);
            assert!(!saved_peer.revoked);
            assert_eq!(
                db.get_paired_peer_by_fingerprint(&fp).unwrap().unwrap().host_id,
                "wb-office-01"
            );

            // Revoke -> excluded from active list, included when include_revoked = true -> restore.
            assert!(db.set_paired_peer_revoked("wb-office-01", true, t0 + 2000).unwrap());
            assert!(db.list_paired_peers(false).unwrap().is_empty());
            assert_eq!(db.list_paired_peers(true).unwrap().len(), 1);
            assert!(db.list_paired_peers(true).unwrap()[0].revoked);

            assert!(db.set_paired_peer_revoked("wb-office-01", false, t0 + 3000).unwrap());
            assert_eq!(db.list_paired_peers(false).unwrap().len(), 1);

            // Shared workspace whitelist CRUD & toggle.
            let sw = db
                .upsert_shared_workspace("ws-v6", Some("sws-v6-main"), true, t0 + 4000)
                .expect("enable shared workspace");
            assert_eq!(sw.shared_workspace_id, "sws-v6-main");
            assert!(sw.enabled);
            let resolved = db
                .resolve_authorized_shared_workspace("sws-v6-main")
                .unwrap()
                .expect("enabled shared workspace resolves");
            assert_eq!(resolved.project_id, "ws-v6");
            assert_eq!(resolved.local_path, r"D:\v6-repo");

            assert!(db.set_shared_workspace_enabled("sws-v6-main", false, t0 + 5000).unwrap());
            assert!(
                db.resolve_authorized_shared_workspace("sws-v6-main")
                    .unwrap()
                    .is_none()
            );
            assert!(db.set_shared_workspace_enabled("sws-v6-main", true, t0 + 6000).unwrap());
        }

        // Cold reopen confirms v7 tables persist cleanly and unpair removes peer.
        {
            let mut db = WorkbenchDb::open(&db_path).expect("reopen migrated db");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            let snap = db.load_initial_snapshot(20, t0 + 7000).unwrap();
            assert_eq!(snap.paired_peers.len(), 1);
            assert_eq!(snap.shared_workspaces.len(), 1);
            assert!(snap.shared_workspaces[0].enabled);

            assert!(db.remove_paired_peer("wb-office-01").unwrap());
            assert!(db.list_paired_peers(true).unwrap().is_empty());
        }

        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn peer_relay_url_persists_validates_and_clears_in_app_preferences() {
        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        let t0 = 1_750_000_100_000_i64;
        assert_eq!(db.get_peer_relay_url().unwrap(), None);

        let saved = db
            .set_peer_relay_url(Some("wss://Relay.Example.COM/"), t0)
            .expect("save wss relay url");
        assert_eq!(saved.as_deref(), Some("wss://relay.example.com"));
        assert_eq!(
            db.get_peer_relay_url().unwrap().as_deref(),
            Some("wss://relay.example.com")
        );
        let snap = db.load_initial_snapshot(10, t0 + 1).unwrap();
        assert_eq!(snap.peer_relay_url.as_deref(), Some("wss://relay.example.com"));

        // Non-loopback plaintext ws:// must be rejected without corrupting saved value.
        assert!(db.set_peer_relay_url(Some("ws://relay.example.com"), t0 + 2).is_err());
        assert_eq!(
            db.get_peer_relay_url().unwrap().as_deref(),
            Some("wss://relay.example.com")
        );

        // Clearing sets preference to None.
        assert_eq!(db.set_peer_relay_url(None, t0 + 3).unwrap(), None);
        assert_eq!(db.get_peer_relay_url().unwrap(), None);
    }

    #[test]
    fn wo_032_user_message_references_sqlite_roundtrip_and_legacy_json() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-wo032-store-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("workbench.db");
        let t0 = 1_750_000_200_000_i64;

        let local_ref = ThreadReference::local("thr-src-pi", "出一道高二物理题", HarnessKind::Pi);
        let remote_ref =
            ThreadReference::remote("wb-lab-02", "rthr-99", "远端性能压测记录", HarnessKind::Agy);
        let thread_id: String;

        {
            let mut db = WorkbenchDb::open(&db_path).expect("open file db");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            let ws = db
                .open_or_create_project(r"D:\wo032-ws", t0)
                .expect("open workspace");

            // 1. New thread via `submit_prompt_with_references` with local + remote chips.
            let (thread, first_item, created) = db
                .submit_prompt_with_references(
                    &ws.id,
                    None,
                    "总结会话",
                    HarnessKind::Codex,
                    Some("gpt-5.4"),
                    Some(ThinkingLevel::Medium),
                    &SubmitOrigin::user(None, 1),
                    &[local_ref.clone(), remote_ref.clone()],
                    t0 + 10,
                )
                .expect("submit new thread with references");
            assert!(created);
            thread_id = thread.id.clone();
            match &first_item.item {
                TranscriptItem::UserMessage {
                    content,
                    references,
                    ..
                } => {
                    assert_eq!(content, "总结会话");
                    assert_eq!(references, &vec![local_ref.clone(), remote_ref.clone()]);
                }
                other => panic!("expected UserMessage, got {other:?}"),
            }

            // 2. Inject a legacy row without `references` directly into SQLite `transcript_items`.
            let legacy_payload =
                r#"{"UserMessage":{"id":"msg-legacy-0","content":"旧版落库消息","timestamp":"09:59"}}"#;
            db.conn
                .execute(
                    "INSERT INTO transcript_items (thread_id, item_seq, item_id, item_kind, payload_json, created_at_ms)
                     VALUES (?1, 2, 'msg-legacy-0', 'user', ?2, ?3)",
                    params![thread_id, legacy_payload, t0 + 20],
                )
                .expect("insert legacy payload row");

            // 3. Follow-up message on the same thread with a single reference.
            let (_, second_item, created_again) = db
                .submit_prompt_with_references(
                    &ws.id,
                    Some(&thread_id),
                    "补充对比",
                    HarnessKind::Codex,
                    Some("gpt-5.4"),
                    Some(ThinkingLevel::Medium),
                    &SubmitOrigin::user(Some(&thread_id), 2),
                    std::slice::from_ref(&remote_ref),
                    t0 + 30,
                )
                .expect("submit follow-up with reference");
            assert!(!created_again);
            match &second_item.item {
                TranscriptItem::UserMessage {
                    content,
                    references,
                    ..
                } => {
                    assert_eq!(content, "补充对比");
                    assert_eq!(references, &vec![remote_ref.clone()]);
                }
                other => panic!("expected UserMessage, got {other:?}"),
            }
        }

        // Cold reopen confirms zero-migration compatibility + full references roundtrip.
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen file db");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            let page = db.load_transcript_tail(&thread_id, 20).expect("load tail");
            assert_eq!(page.items.len(), 3);

            match &page.items[0].item {
                TranscriptItem::UserMessage {
                    content,
                    references,
                    ..
                } => {
                    assert_eq!(content, "总结会话");
                    assert_eq!(references, &vec![local_ref, remote_ref.clone()]);
                }
                other => panic!("expected first UserMessage, got {other:?}"),
            }
            match &page.items[1].item {
                TranscriptItem::UserMessage {
                    content,
                    references,
                    ..
                } => {
                    assert_eq!(content, "旧版落库消息");
                    assert!(references.is_empty());
                }
                other => panic!("expected legacy UserMessage, got {other:?}"),
            }
            match &page.items[2].item {
                TranscriptItem::UserMessage {
                    content,
                    references,
                    ..
                } => {
                    assert_eq!(content, "补充对比");
                    assert_eq!(references, &vec![remote_ref]);
                }
                other => panic!("expected follow-up UserMessage, got {other:?}"),
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_v7_migrates_losslessly_to_v8_payload_blobs_composite_pk() {
        let db_path = temp_db_path("migrate-v7-to-v8-payload-blobs");
        let t0 = 1_760_000_000_000_i64;

        let legacy_cmd_content = (0..180)
            .map(|i| format!("旧库日志行 {i:03}: v7-legacy-command-output"))
            .collect::<Vec<_>>()
            .join("\n");
        let legacy_diff_content = (0..40)
            .map(|i| format!("+pub const LEGACY_V7_LINE_{i}: usize = {i};"))
            .collect::<Vec<_>>()
            .join("\n");

        // Seed an authentic Schema v7 database with single-column `item_id TEXT PRIMARY KEY`
        // and existing rows in `payload_blobs`.
        {
            std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1760000000000);
                 INSERT INTO schema_migrations VALUES (2, '002_turn_changes_and_unread_flag', 1760000000100);
                 INSERT INTO schema_migrations VALUES (3, '003_native_session_file', 1760000000200);
                 INSERT INTO schema_migrations VALUES (4, '004_delegation_state_machine_and_lineage', 1760000000300);
                 INSERT INTO schema_migrations VALUES (5, '005_delegation_watches', 1760000000400);
                 INSERT INTO schema_migrations VALUES (6, '006_app_preferences', 1760000000500);
                 INSERT INTO schema_migrations VALUES (7, '007_paired_peers_and_shared_workspaces', 1760000000600);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL);
                 CREATE TABLE threads (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, title TEXT NOT NULL, harness TEXT NOT NULL,
                    native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT,
                    pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0,
                    elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    turn_changes_json TEXT NOT NULL DEFAULT '[]', has_unread_changes INTEGER NOT NULL DEFAULT 0,
                    native_session_file TEXT,
                    parent_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL,
                    delegation_request_id TEXT
                 );
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (
                    item_id TEXT PRIMARY KEY,
                    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                    kind TEXT NOT NULL,
                    content TEXT NOT NULL,
                    byte_len INTEGER NOT NULL,
                    line_count INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                 );
                 CREATE INDEX idx_payload_blobs_thread ON payload_blobs (thread_id);
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT REFERENCES threads(id) ON DELETE CASCADE, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL, version INTEGER NOT NULL DEFAULT 0, references_json TEXT NOT NULL DEFAULT '[]');
                 CREATE TABLE delegation_requests (
                    id TEXT PRIMARY KEY, caller_principal TEXT NOT NULL, request_id TEXT NOT NULL, payload_hash TEXT NOT NULL,
                    parent_thread_id TEXT, child_thread_id TEXT, target_host_id TEXT, workspace_id TEXT NOT NULL,
                    harness TEXT NOT NULL, phase TEXT NOT NULL, native_acceptance_json TEXT, result_cursor_seq INTEGER,
                    error_message TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    UNIQUE (caller_principal, request_id)
                 );
                 CREATE TABLE delegation_watches (
                    id TEXT PRIMARY KEY, delegation_request_id TEXT, target_thread_id TEXT NOT NULL, target_host_id TEXT,
                    notify_thread_id TEXT NOT NULL, state TEXT NOT NULL, terminal_outcome TEXT, result_cursor_seq INTEGER,
                    failure_reason TEXT, delivery_acceptance_json TEXT, created_at_ms INTEGER NOT NULL,
                    expires_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, delivered_at_ms INTEGER
                 );
                 CREATE TABLE app_preferences (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE paired_peers (host_id TEXT PRIMARY KEY, display_name TEXT NOT NULL, cert_sha256 TEXT NOT NULL UNIQUE, endpoints_json TEXT NOT NULL, relay_url TEXT, paired_at_ms INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE shared_workspaces (shared_workspace_id TEXT PRIMARY KEY, project_id TEXT NOT NULL UNIQUE REFERENCES projects(id) ON DELETE CASCADE, enabled INTEGER NOT NULL DEFAULT 1, updated_at_ms INTEGER NOT NULL);
                 INSERT INTO projects VALUES ('ws-v7', 'v7-repo', 'D:\\v7-repo', 'V', 1760000000000);
                 INSERT INTO threads VALUES ('thr-v7-a', 'ws-v7', 'v7原会话', 'codex', 'nat-7a', NULL, NULL, 'idle', NULL, '[]', 0, NULL, NULL, NULL, 1760000000000, 1760000000000, '[]', 0, NULL, NULL, NULL);
                 INSERT INTO threads VALUES ('thr-v7-b', 'ws-v7', 'v7分叉会话', 'codex', 'nat-7b', NULL, NULL, 'idle', NULL, '[]', 0, NULL, NULL, NULL, 1760000000000, 1760000000100, '[]', 0, NULL, NULL, NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO payload_blobs (item_id, thread_id, kind, content, byte_len, line_count, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    "legacy-tool-1",
                    "thr-v7-a",
                    "command_output",
                    legacy_cmd_content,
                    legacy_cmd_content.len() as i64,
                    180_i64,
                    t0 + 10,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO payload_blobs (item_id, thread_id, kind, content, byte_len, line_count, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    "legacy-diff-1",
                    "thr-v7-a",
                    "unified_diff",
                    legacy_diff_content,
                    legacy_diff_content.len() as i64,
                    40_i64,
                    t0 + 20,
                ],
            )
            .unwrap();
        }

        // Open DB -> auto-upgrades v7 -> latest schema, preserving all legacy payload_blobs losslessly.
        {
            let mut db = WorkbenchDb::open(&db_path).expect("upgrade v7 to latest");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 8);

            // Inspect SQLite table metadata to confirm composite PRIMARY KEY (thread_id, item_id).
            let pk_cols: Vec<(String, i64)> = {
                let mut stmt = db
                    .conn()
                    .prepare("PRAGMA table_info(payload_blobs)")
                    .unwrap();
                stmt.query_map([], |row| Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?)))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .filter(|(_, pk)| *pk > 0)
                    .collect()
            };
            assert_eq!(
                pk_cols,
                vec![("thread_id".to_string(), 1), ("item_id".to_string(), 2)]
            );

            // Verify legacy byte-range slicing across multi-byte UTF-8 boundaries.
            let mut rebuilt = String::new();
            let mut offset = 0usize;
            loop {
                let slice = db
                    .read_payload_slice(
                        "thr-v7-a",
                        "legacy-tool-1",
                        PayloadSliceRange::Bytes { offset, limit: 97 },
                    )
                    .unwrap()
                    .expect("legacy command blob survived v7->v8 migration");
                assert_eq!(slice.thread_id, "thr-v7-a");
                assert_eq!(slice.kind, PayloadBlobKind::CommandOutput);
                rebuilt.push_str(&slice.content);
                offset = slice.next_cursor;
                if !slice.has_more {
                    break;
                }
            }
            assert_eq!(rebuilt, legacy_cmd_content);

            // Verify legacy line-range slicing.
            let diff_slice = db
                .read_payload_slice(
                    "thr-v7-a",
                    "legacy-diff-1",
                    PayloadSliceRange::Lines {
                        start_line: 5,
                        line_count: 3,
                    },
                )
                .unwrap()
                .expect("legacy diff blob survived v7->v8 migration");
            assert_eq!(diff_slice.total_lines, 40);
            assert_eq!(
                diff_slice.content,
                "+pub const LEGACY_V7_LINE_5: usize = 5;\n+pub const LEGACY_V7_LINE_6: usize = 6;\n+pub const LEGACY_V7_LINE_7: usize = 7;"
            );

            // Post-migration: another thread can now reuse `legacy-tool-1` without colliding!
            db.put_payload_blob(
                "legacy-tool-1",
                "thr-v7-b",
                PayloadBlobKind::CommandOutput,
                "forked-thread-b-independent-payload",
                t0 + 300,
            )
            .expect("insert same item_id on second thread after v8 migration");

            let slice_b = db
                .read_payload_slice(
                    "thr-v7-b",
                    "legacy-tool-1",
                    PayloadSliceRange::Bytes {
                        offset: 0,
                        limit: 1024,
                    },
                )
                .unwrap()
                .expect("thread b blob exists");
            assert_eq!(slice_b.content, "forked-thread-b-independent-payload");

            // Original thread A's legacy blob remains completely untouched.
            let meta_a = db
                .get_payload_blob_meta("thr-v7-a", "legacy-tool-1")
                .unwrap()
                .expect("thread a legacy blob still intact");
            assert_eq!(meta_a.byte_len, legacy_cmd_content.len());
        }

        // Cold reopen verifies migration idempotency and durability.
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen upgraded db");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 8);
            let total_rows: i64 = db
                .conn()
                .query_row("SELECT COUNT(*) FROM payload_blobs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(total_rows, 3);
            let slice_a = db
                .read_payload_slice(
                    "thr-v7-a",
                    "legacy-tool-1",
                    PayloadSliceRange::Lines {
                        start_line: 0,
                        line_count: 1,
                    },
                )
                .unwrap()
                .expect("thread a blob durable across reopen");
            assert_eq!(slice_a.content, "旧库日志行 000: v7-legacy-command-output");
            let slice_b = db
                .read_payload_slice(
                    "thr-v7-b",
                    "legacy-tool-1",
                    PayloadSliceRange::Bytes {
                        offset: 0,
                        limit: 1024,
                    },
                )
                .unwrap()
                .expect("thread b blob durable across reopen");
            assert_eq!(slice_b.content, "forked-thread-b-independent-payload");
        }

        let _ = std::fs::remove_dir_all(db_path.parent().unwrap());
    }

    #[test]
    fn payload_blobs_composite_pk_isolates_same_item_id_across_threads_and_cascades_delete() {
        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        let t0 = 1_760_100_000_000_i64;
        let ws = db.open_or_create_project(r"D:\WorkSpace\fork-iso", t0).unwrap();
        let thread_a = db
            .create_thread(&ws.id, "原线程 A", HarnessKind::Codex, None, None, None, t0 + 1)
            .unwrap();
        let thread_b = db
            .create_thread(&ws.id, "分叉线程 B", HarnessKind::Codex, None, None, None, t0 + 2)
            .unwrap();

        let shared_tool_id = "tool-fork-shared-01";
        let shared_diff_id = "diff-fork-shared-02";

        // 1. Oversized tool outputs with identical item_id appended/upserted into both threads.
        let output_a = (0..220)
            .map(|i| format!("线程A-日志-{i:03}: alpha-secret-payload-content"))
            .collect::<Vec<_>>()
            .join("\n");
        let output_b = (0..260)
            .map(|i| format!("线程B-日志-{i:03}: beta-independent-payload-content"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(output_a.len() > INLINE_PAYLOAD_PREVIEW_BYTES);
        assert!(output_b.len() > INLINE_PAYLOAD_PREVIEW_BYTES);

        let make_tool = |output: String| {
            TranscriptItem::tool_call(ToolCallRecord {
                id: shared_tool_id.into(),
                category: ToolCategory::Exec,
                tool_name: "bash".into(),
                summary: "run build".into(),
                status: ToolStatus::Succeeded,
                line_count: None,
                duration_ms: Some(42),
                payload: ToolPayload::Command {
                    command: "cargo test".into(),
                    output,
                    exit_code: Some(0),
                    cwd: None,
                },
                expanded: false,
            })
        };

        db.append_transcript_item(&thread_a.id, &make_tool(output_a.clone()), t0 + 10)
            .unwrap();
        db.append_transcript_item(&thread_b.id, &make_tool(output_b.clone()), t0 + 20)
            .unwrap();

        // 2. Direct put_payload_blob with identical item_id on both threads.
        let diff_a = "diff-a-line0\ndiff-a-line1\ndiff-a-line2";
        let diff_b = "diff-b-line0\ndiff-b-line1\ndiff-b-line2\ndiff-b-line3\ndiff-b-line4";
        db.put_payload_blob(
            shared_diff_id,
            &thread_a.id,
            PayloadBlobKind::UnifiedDiff,
            diff_a,
            t0 + 30,
        )
        .unwrap();
        db.put_payload_blob(
            shared_diff_id,
            &thread_b.id,
            PayloadBlobKind::UnifiedDiff,
            diff_b,
            t0 + 40,
        )
        .unwrap();

        // 3. Verify metadata, transcript tail page, byte slicing, and line slicing are strictly isolated.
        let meta_a = db
            .get_payload_blob_meta(&thread_a.id, shared_tool_id)
            .unwrap()
            .expect("thread_a tool blob meta");
        let meta_b = db
            .get_payload_blob_meta(&thread_b.id, shared_tool_id)
            .unwrap()
            .expect("thread_b tool blob meta");
        assert_eq!(meta_a.thread_id, thread_a.id);
        assert_eq!(meta_b.thread_id, thread_b.id);
        assert_eq!(meta_a.byte_len, output_a.len());
        assert_eq!(meta_b.byte_len, output_b.len());
        assert_eq!(meta_a.line_count, 220);
        assert_eq!(meta_b.line_count, 260);

        let tail_a = db.load_transcript_tail(&thread_a.id, 10).unwrap();
        let tail_b = db.load_transcript_tail(&thread_b.id, 10).unwrap();
        assert_eq!(tail_a.payload_blobs.len(), 1);
        assert_eq!(tail_a.payload_blobs[0].thread_id, thread_a.id);
        assert_eq!(tail_a.payload_blobs[0].byte_len, output_a.len());
        assert_eq!(tail_b.payload_blobs.len(), 1);
        assert_eq!(tail_b.payload_blobs[0].thread_id, thread_b.id);
        assert_eq!(tail_b.payload_blobs[0].byte_len, output_b.len());

        let slice_a_bytes = db
            .read_payload_slice(
                &thread_a.id,
                shared_tool_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 64 * 1024,
                },
            )
            .unwrap()
            .expect("thread_a tool slice");
        let slice_b_bytes = db
            .read_payload_slice(
                &thread_b.id,
                shared_tool_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 64 * 1024,
                },
            )
            .unwrap()
            .expect("thread_b tool slice");
        assert_eq!(slice_a_bytes.content, output_a);
        assert_eq!(slice_b_bytes.content, output_b);

        let slice_a_lines = db
            .read_payload_slice(
                &thread_a.id,
                shared_diff_id,
                PayloadSliceRange::Lines {
                    start_line: 1,
                    line_count: 2,
                },
            )
            .unwrap()
            .expect("thread_a diff lines");
        let slice_b_lines = db
            .read_payload_slice(
                &thread_b.id,
                shared_diff_id,
                PayloadSliceRange::Lines {
                    start_line: 1,
                    line_count: 3,
                },
            )
            .unwrap()
            .expect("thread_b diff lines");
        assert_eq!(slice_a_lines.content, "diff-a-line1\ndiff-a-line2");
        assert_eq!(slice_b_lines.content, "diff-b-line1\ndiff-b-line2\ndiff-b-line3");

        // 4. Upserting thread_b's tool item and overwriting thread_b's diff blob must never clobber thread_a.
        let output_b_v2 = format!("{output_b}\n线程B-追加最终行");
        db.upsert_transcript_item(&thread_b.id, &make_tool(output_b_v2.clone()), t0 + 50)
            .unwrap();
        db.put_payload_blob(
            shared_diff_id,
            &thread_b.id,
            PayloadBlobKind::UnifiedDiff,
            "diff-b-updated",
            t0 + 60,
        )
        .unwrap();

        assert_eq!(
            db.read_payload_slice(
                &thread_a.id,
                shared_tool_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 64 * 1024,
                },
            )
            .unwrap()
            .unwrap()
            .content,
            output_a
        );
        assert_eq!(
            db.read_payload_slice(
                &thread_b.id,
                shared_tool_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 64 * 1024,
                },
            )
            .unwrap()
            .unwrap()
            .content,
            output_b_v2
        );
        assert_eq!(
            db.read_payload_slice(
                &thread_a.id,
                shared_diff_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 1024,
                },
            )
            .unwrap()
            .unwrap()
            .content,
            diff_a
        );
        assert_eq!(
            db.read_payload_slice(
                &thread_b.id,
                shared_diff_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 1024,
                },
            )
            .unwrap()
            .unwrap()
            .content,
            "diff-b-updated"
        );

        // 5. Deleting thread_b cascades ONLY thread_b's payload_blobs, keeping thread_a intact.
        db.conn_mut()
            .execute("DELETE FROM threads WHERE id = ?1", params![thread_b.id])
            .unwrap();

        assert!(
            db.read_payload_slice(
                &thread_b.id,
                shared_tool_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 1024,
                },
            )
            .unwrap()
            .is_none()
        );
        assert!(
            db.read_payload_slice(
                &thread_b.id,
                shared_diff_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 1024,
                },
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            db.read_payload_slice(
                &thread_a.id,
                shared_tool_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 64 * 1024,
                },
            )
            .unwrap()
            .expect("thread_a tool blob must survive deleting thread_b")
            .content,
            output_a
        );
        assert_eq!(
            db.read_payload_slice(
                &thread_a.id,
                shared_diff_id,
                PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 1024,
                },
            )
            .unwrap()
            .expect("thread_a diff blob must survive deleting thread_b")
            .content,
            diff_a
        );
    }

    #[test]
    fn v3_11_draft_annotations_persist_on_v8_schema_and_submitted_content_never_pollutes_thread_read()
    {
        use crate::delegation::{VerifiedToolCaller, execute_dynamic_tool_call};

        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
        assert!(
            db.schema_version() >= 8,
            "V3-11 draft annotations require SQLite schema >= v8"
        );

        let t0 = 1_700_000_200_000_i64;
        let ws = db
            .open_or_create_project(r"D:\Projects\v3-11-annotations", t0)
            .expect("create workspace");
        let thread = db
            .create_thread(
                &ws.id,
                "跨块划词批注线程",
                HarnessKind::Codex,
                Some("gpt-5.3-codex"),
                Some(ThinkingLevel::High),
                None,
                t0 + 10,
            )
            .expect("create thread");

        let ref_chip = ThreadReference::local("thr-ref-1", "上下文参考", HarnessKind::Pi);
        let ann1 = DraftAnnotation::new(
            "ann-1",
            "msg-a-1",
            4..28,
            "fn parse(a < b) { </quoted_excerpt> }",
            "这里是否漏了边界检查？</annotation_note>",
        );
        let ann2 = DraftAnnotation::new(
            "ann-2",
            "msg-a-2",
            0..18,
            "evict_inactive_thread_caches",
            "确认切线程会同步释放 TextViewState",
        );

        let draft_v2 = DraftPayload {
            draft_key: thread.id.clone(),
            text: "请结合两条批注给出最小修改".into(),
            references: vec![ref_chip.clone()],
            annotations: vec![ann1.clone(), ann2.clone()],
            images: Vec::new(),
            files: Vec::new(),
            version: 2,
        };
        assert!(db.save_draft(&draft_v2, t0 + 20).unwrap());

        // Stale v1 draft write must be rejected.
        let stale_v1 = DraftPayload {
            draft_key: thread.id.clone(),
            text: "stale".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: Vec::new(),
            files: Vec::new(),
            version: 1,
        };
        assert!(!db.save_draft(&stale_v1, t0 + 25).unwrap());

        let loaded = db
            .load_draft(Some(&thread.id))
            .unwrap()
            .expect("persisted draft with annotations");
        assert_eq!(loaded, draft_v2);
        let all_payloads = db.load_all_draft_payloads().unwrap();
        assert_eq!(all_payloads.get(&Some(thread.id.clone())), Some(&draft_v2));

        // Submit with attachments: persisted `UserMessage.content` must stay strictly clean.
        let origin = SubmitOrigin::user(Some(&thread.id), 2);
        let (_updated_thread, user_item, created_new) = db
            .submit_prompt_with_attachments(
                &ws.id,
                Some(&thread.id),
                &draft_v2.text,
                HarnessKind::Codex,
                Some("gpt-5.3-codex"),
                Some(ThinkingLevel::High),
                &origin,
                &draft_v2.references,
                &draft_v2.annotations,
                &[],
                t0 + 30,
            )
            .expect("submit prompt with annotations");
        assert!(!created_new);
        assert!(
            db.load_draft(Some(&thread.id)).unwrap().is_none(),
            "matching draft_version must be cleared atomically on submit"
        );

        match &user_item.item {
            TranscriptItem::UserMessage {
                content,
                references,
                annotations,
                ..
            } => {
                assert_eq!(content, "请结合两条批注给出最小修改");
                assert!(!content.contains("<user_annotations>"));
                assert!(!content.contains("<quoted_excerpt>"));
                assert_eq!(references, &[ref_chip]);
                assert_eq!(annotations, &[ann1.clone(), ann2]);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }

        // Verify `read_thread_messages` and `delegation::tools` `thread_read` remain zero-pollution.
        let read_view = db
            .read_thread_messages(&thread.id, None, None, 10, 16 * 1024)
            .expect("read_thread_messages");
        assert_eq!(read_view.messages.len(), 1);
        assert_eq!(read_view.messages[0].content, "请结合两条批注给出最小修改");
        assert!(!read_view.messages[0].content.contains("<user_annotations>"));

        let caller = VerifiedToolCaller::for_codex("thr-caller", "native-caller", &ws.id);
        let tool_resp = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &serde_json::json!({
                "thread_id": thread.id,
                "view": "messages",
            }),
            t0 + 40,
        );
        assert!(tool_resp.success);
        let resp_text = match &tool_resp.content_items[0] {
            crate::harness::codex::CodexDynamicToolOutputItem::InputText { text } => text.as_str(),
        };
        let payload: serde_json::Value =
            serde_json::from_str(resp_text).expect("parse thread_read json");
        let tool_msg = payload["messages"][0]["content"]
            .as_str()
            .expect("user message content");
        assert_eq!(tool_msg, "请结合两条批注给出最小修改");
        assert!(!tool_msg.contains("<quoted_excerpt>"));

        // Annotation-only submission (empty body text) is also accepted cleanly.
        let origin_only = SubmitOrigin::user(Some(&thread.id), 3);
        let (_t2, ann_only_item, _) = db
            .submit_prompt_with_attachments(
                &ws.id,
                Some(&thread.id),
                "   ",
                HarnessKind::Pi,
                None,
                None,
                &origin_only,
                &[],
                &[ann1],
                &[],
                t0 + 50,
            )
            .expect("annotation-only submit must succeed");
        match ann_only_item.item {
            TranscriptItem::UserMessage {
                content,
                annotations,
                ..
            } => {
                assert!(content.is_empty());
                assert_eq!(annotations.len(), 1);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }

    #[test]
    fn v3_10_workspace_agy_commands_and_slash_templates_persist_in_app_preferences() {
        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        let now = 1_770_000_000_000i64;
        let ws_a = db.open_or_create_project(r"D:\ws\alpha", now).unwrap();
        let ws_b = db.open_or_create_project(r"D:\ws\beta", now + 1).unwrap();

        // Workspace A caches native commands; workspace B stays independent.
        let cmds_a = vec![
            AgySlashCommand::new("/plan", "Plan mode", Some("[goal]".into())),
            AgySlashCommand::new("swarm", "Swarm", None),
            AgySlashCommand::new("PLAN", "dup", None),
        ];
        let saved_a = db
            .save_agy_workspace_commands(&ws_a.id, &cmds_a, now + 10)
            .expect("save ws_a commands");
        assert_eq!(saved_a.len(), 2);
        assert_eq!(db.load_agy_workspace_commands(&ws_a.id).unwrap(), saved_a);
        assert!(db.load_agy_workspace_commands(&ws_b.id).unwrap().is_empty());

        // Local 3-field prompt templates persist cleanly and reject invalid inputs.
        let tpl1 = SlashPromptTemplate {
            name: "/review".into(),
            description: "代码评审".into(),
            body: "请重点检查边界条件。".into(),
            harness: Some(HarnessKind::Agy),
            model: Some("gemini-4-neon".into()),
            thinking: Some(ThinkingLevel::High),
        };
        let list1 = db
            .upsert_slash_template(tpl1, now + 20)
            .expect("upsert review template");
        assert_eq!(list1.len(), 1);
        assert_eq!(list1[0].name, "review");

        // Initial snapshot hydrates both caches with zero schema changes.
        let snap = db.load_initial_snapshot(20, now + 30).unwrap();
        assert_eq!(
            snap.agy_workspace_commands.get(&ws_a.id).unwrap().len(),
            2
        );
        assert!(!snap.agy_workspace_commands.contains_key(&ws_b.id));
        assert_eq!(snap.slash_templates.len(), 1);
        assert_eq!(snap.slash_templates[0].name, "review");

        // Delete removes template cleanly.
        let after_del = db.delete_slash_template("review", now + 40).unwrap();
        assert!(after_del.is_empty());
        assert!(db.load_slash_templates().unwrap().is_empty());
    }

    #[test]
    fn v3_07_schema_v8_to_v9_migration_preserves_data_and_defaults_worktree_policy() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-wb-v8-to-v9-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy-v8.sqlite");
        let t0 = 1_765_000_000_000_i64;

        // Seed an authentic Schema v8 database (without v9 worktree columns).
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1765000000000);
                 INSERT INTO schema_migrations VALUES (2, '002_turn_changes_and_unread_flag', 1765000000100);
                 INSERT INTO schema_migrations VALUES (3, '003_native_session_file', 1765000000200);
                 INSERT INTO schema_migrations VALUES (4, '004_delegation_state_machine_and_lineage', 1765000000300);
                 INSERT INTO schema_migrations VALUES (5, '005_delegation_watches', 1765000000400);
                 INSERT INTO schema_migrations VALUES (6, '006_app_preferences', 1765000000500);
                 INSERT INTO schema_migrations VALUES (7, '007_paired_peers_and_shared_workspaces', 1765000000600);
                 INSERT INTO schema_migrations VALUES (8, '008_payload_blobs_composite_pk', 1765000000700);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL);
                 CREATE TABLE threads (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, title TEXT NOT NULL, harness TEXT NOT NULL,
                    native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT,
                    pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0,
                    elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    turn_changes_json TEXT NOT NULL DEFAULT '[]', has_unread_changes INTEGER NOT NULL DEFAULT 0,
                    native_session_file TEXT,
                    parent_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL,
                    delegation_request_id TEXT
                 );
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (
                    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                    item_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL,
                    byte_len INTEGER NOT NULL, line_count INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (thread_id, item_id)
                 );
                 CREATE INDEX idx_payload_blobs_thread ON payload_blobs (thread_id);
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT REFERENCES threads(id) ON DELETE CASCADE, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL, version INTEGER NOT NULL DEFAULT 0, references_json TEXT NOT NULL DEFAULT '[]');
                 CREATE TABLE delegation_requests (
                    id TEXT PRIMARY KEY, caller_principal TEXT NOT NULL, request_id TEXT NOT NULL, payload_hash TEXT NOT NULL,
                    parent_thread_id TEXT, child_thread_id TEXT, target_host_id TEXT, workspace_id TEXT NOT NULL,
                    harness TEXT NOT NULL, phase TEXT NOT NULL, native_acceptance_json TEXT, result_cursor_seq INTEGER,
                    error_message TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    UNIQUE (caller_principal, request_id)
                 );
                 CREATE TABLE delegation_watches (
                    id TEXT PRIMARY KEY, delegation_request_id TEXT, target_thread_id TEXT NOT NULL, target_host_id TEXT,
                    notify_thread_id TEXT NOT NULL, state TEXT NOT NULL, terminal_outcome TEXT, result_cursor_seq INTEGER,
                    failure_reason TEXT, delivery_acceptance_json TEXT, created_at_ms INTEGER NOT NULL,
                    expires_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, delivered_at_ms INTEGER
                 );
                 CREATE TABLE app_preferences (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE paired_peers (host_id TEXT PRIMARY KEY, display_name TEXT NOT NULL, cert_sha256 TEXT NOT NULL UNIQUE, endpoints_json TEXT NOT NULL, relay_url TEXT, paired_at_ms INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE shared_workspaces (shared_workspace_id TEXT PRIMARY KEY, project_id TEXT NOT NULL UNIQUE REFERENCES projects(id) ON DELETE CASCADE, enabled INTEGER NOT NULL DEFAULT 1, updated_at_ms INTEGER NOT NULL);
                 INSERT INTO projects VALUES ('ws-v8', 'v8-repo', 'D:\\v8-repo', 'V', 1765000000000);
                 INSERT INTO threads VALUES ('thr-v8-1', 'ws-v8', 'v8历史会话', 'codex', 'nat-8', NULL, NULL, 'completed', NULL, '[]', 0, NULL, NULL, NULL, 1765000000000, 1765000000000, '[]', 0, NULL, NULL, NULL);
                 INSERT INTO delegation_requests VALUES ('del-v8-1', 'codex:thr-v8-1', 'req-v8-1', 'hash-v8-1', 'thr-v8-1', NULL, NULL, 'ws-v8', 'codex', 'succeeded', NULL, NULL, NULL, 1765000000000, 1765000000000);",
            )
            .unwrap();
        }

        // Open -> smoothly migrates v8 -> v9 losslessly.
        {
            let mut db = WorkbenchDb::open(&db_path).expect("migrate v8 -> v9");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 9);

            // Legacy project defaults to `allow` and preserves all fields.
            let proj = db.get_project("ws-v8", t0 + 10).unwrap().expect("legacy project");
            assert_eq!(proj.worktree_policy, WorktreePolicy::Allow);
            assert_eq!(db.get_project_worktree_policy("ws-v8").unwrap(), Some(WorktreePolicy::Allow));

            // Legacy thread and delegation preserved losslessly with None worktree fields.
            let thr = db.get_thread_metadata("thr-v8-1", t0 + 10).unwrap().expect("legacy thread");
            assert_eq!(thr.title, "v8历史会话");
            assert_eq!(db.get_thread_worktree("thr-v8-1").unwrap(), None);
            assert_eq!(
                db.get_thread_working_dir("thr-v8-1").unwrap().as_deref(),
                Some(r"D:\v8-repo")
            );
            let del = crate::delegation::get_delegation(&db, "del-v8-1")
                .unwrap()
                .expect("legacy delegation");
            assert_eq!(del.worktree_branch, None);
            assert_eq!(del.worktree_base_ref, None);
            assert_eq!(del.worktree_path, None);

            // Persist all 3 worktree policies and bind thread worktree metadata.
            for policy in [WorktreePolicy::Prefer, WorktreePolicy::Forbid, WorktreePolicy::Allow] {
                let updated = db
                    .set_project_worktree_policy("ws-v8", policy, t0 + 20)
                    .expect("update worktree_policy");
                assert_eq!(updated.worktree_policy, policy);
                assert_eq!(db.get_project_worktree_policy("ws-v8").unwrap(), Some(policy));
            }
            assert!(
                db.set_thread_worktree(
                    "thr-v8-1",
                    r"D:\v8-repo.worktrees\feat-a",
                    "feat-a",
                    Some("main"),
                    t0 + 30,
                )
                .unwrap()
            );
            assert_eq!(
                db.get_thread_working_dir("thr-v8-1").unwrap().as_deref(),
                Some(r"D:\v8-repo.worktrees\feat-a")
            );
        }

        // Re-open -> idempotent migration & persisted v9 data survive restart.
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen v9");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 9);
            let snap = db.load_initial_snapshot(20, t0 + 100).unwrap();
            let wt = snap
                .thread_worktrees
                .get("thr-v8-1")
                .expect("snapshot restores thread worktree");
            assert_eq!(wt.branch, "feat-a");
            assert_eq!(wt.base_ref.as_deref(), Some("main"));
            assert_eq!(wt.path, r"D:\v8-repo.worktrees\feat-a");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v3_07_detect_unity_project_requires_assets_dir_and_project_version_file() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-wb-unity-detect-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let unity_dir = dir.join("my-unity-game");
        let assets_only = dir.join("assets-only");
        let settings_only = dir.join("settings-only");
        let ordinary_dir = dir.join("ordinary-rust-app");

        std::fs::create_dir_all(unity_dir.join("Assets")).unwrap();
        std::fs::create_dir_all(unity_dir.join("ProjectSettings")).unwrap();
        std::fs::write(
            unity_dir.join("ProjectSettings").join("ProjectVersion.txt"),
            "m_EditorVersion: 2022.3.42f1\n",
        )
        .unwrap();

        std::fs::create_dir_all(assets_only.join("Assets")).unwrap();
        std::fs::create_dir_all(settings_only.join("ProjectSettings")).unwrap();
        std::fs::write(
            settings_only.join("ProjectSettings").join("ProjectVersion.txt"),
            "m_EditorVersion: 2022.3.42f1\n",
        )
        .unwrap();
        std::fs::create_dir_all(&ordinary_dir).unwrap();

        assert!(detect_unity_project(&unity_dir.to_string_lossy()));
        assert!(!detect_unity_project(&assets_only.to_string_lossy()));
        assert!(!detect_unity_project(&settings_only.to_string_lossy()));
        assert!(!detect_unity_project(&ordinary_dir.to_string_lossy()));

        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_765_100_000_000_i64;
        let p_unity = db
            .open_or_create_project(&unity_dir.to_string_lossy(), t0)
            .unwrap();
        let p_ordinary = db
            .open_or_create_project(&ordinary_dir.to_string_lossy(), t0 + 1)
            .unwrap();
        assert!(p_unity.is_unity_project);
        assert_eq!(p_unity.worktree_policy, WorktreePolicy::Allow);
        assert!(!p_ordinary.is_unity_project);

        let updated = db
            .set_project_worktree_policy(&p_unity.id, WorktreePolicy::Forbid, t0 + 2)
            .unwrap();
        assert!(updated.is_unity_project);
        assert_eq!(updated.worktree_policy, WorktreePolicy::Forbid);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v3_14_schema_v9_to_v10_migration_persists_attachments_with_zero_payload_blobs_and_cascade_delete()
    {
        use crate::model::{
            THUMBNAIL_MAX_EDGE, ingest_image_bytes, load_thumbnail_png_bytes,
        };
        use image::{ImageFormat as RasterFormat, ImageReader, Rgba, RgbaImage};
        use std::io::Cursor;

        let dir = std::env::temp_dir().join(format!(
            "gpui-wb-migrate-v9-to-v10-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy-v9.sqlite");
        let t0 = 1_766_000_000_000_i64;

        // 1. Seed a genuine Schema v9 database before opening with v10 WorkbenchDb.
        {
            let conn = Connection::open(&db_path).unwrap();
            schema::apply_pragmas(&conn).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL, worktree_policy TEXT NOT NULL DEFAULT 'allow');
                 CREATE TABLE threads (id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, title TEXT NOT NULL, harness TEXT NOT NULL, native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT, pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0, elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, turn_changes_json TEXT NOT NULL DEFAULT '[]', has_unread_changes INTEGER NOT NULL DEFAULT 0, native_session_file TEXT, parent_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL, delegation_request_id TEXT, worktree_path TEXT, worktree_branch TEXT, worktree_base_ref TEXT);
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, item_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, byte_len INTEGER NOT NULL, line_count INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_id));
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT REFERENCES threads(id) ON DELETE CASCADE, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL, version INTEGER NOT NULL DEFAULT 0, references_json TEXT NOT NULL DEFAULT '[]');
                 CREATE TABLE delegation_requests (id TEXT PRIMARY KEY, caller_principal TEXT NOT NULL, request_id TEXT NOT NULL, payload_hash TEXT NOT NULL, parent_thread_id TEXT, child_thread_id TEXT, target_host_id TEXT, workspace_id TEXT NOT NULL, harness TEXT NOT NULL, phase TEXT NOT NULL, native_acceptance_json TEXT, result_cursor_seq INTEGER, error_message TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, worktree_branch TEXT, worktree_base_ref TEXT, worktree_path TEXT, UNIQUE (caller_principal, request_id));
                 CREATE TABLE delegation_watches (id TEXT PRIMARY KEY, delegation_request_id TEXT, target_thread_id TEXT NOT NULL, target_host_id TEXT, notify_thread_id TEXT NOT NULL, state TEXT NOT NULL, terminal_outcome TEXT, result_cursor_seq INTEGER, failure_reason TEXT, delivery_acceptance_json TEXT, created_at_ms INTEGER NOT NULL, expires_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, delivered_at_ms INTEGER);
                 CREATE TABLE app_preferences (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE paired_peers (host_id TEXT PRIMARY KEY, display_name TEXT NOT NULL, cert_sha256 TEXT NOT NULL UNIQUE, endpoints_json TEXT NOT NULL, relay_url TEXT, paired_at_ms INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE shared_workspaces (shared_workspace_id TEXT PRIMARY KEY, project_id TEXT NOT NULL UNIQUE REFERENCES projects(id) ON DELETE CASCADE, enabled INTEGER NOT NULL DEFAULT 1, updated_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1,'001',1),(2,'002',1),(3,'003',1),(4,'004',1),(5,'005',1),(6,'006',1),(7,'007',1),(8,'008',1),(9,'009',1);
                 INSERT INTO projects VALUES ('ws-v9', 'v9-repo', 'D:\\v9-repo', 'V9', 1766000000000, 'allow');
                 INSERT INTO threads (id, project_id, title, harness, status_kind, created_at_ms, updated_at_ms) VALUES ('thr-v9-1', 'ws-v9', 'v9 历史会话', 'codex', 'idle', 1766000000000, 1766000000000);"
            ).unwrap();
        }

        // Helper PNG (600x300) representing a pasted screenshot.
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(600, 300, Rgba([16, 185, 129, 255])))
            .write_to(&mut Cursor::new(&mut png_bytes), RasterFormat::Png)
            .unwrap();

        let att_rel_path: String;
        let att_sha256: String;
        let submitted_item_id: String;

        // 2. Open with v10 WorkbenchDb -> upgrades v9 -> v10 transactionally & persists attachments.
        {
            let mut db = WorkbenchDb::open(&db_path).expect("migrate v9 -> v10");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 10);
            assert_eq!(db.attachments_dir(), dir.join("attachments"));

            let att = ingest_image_bytes(
                db.attachments_dir(),
                &png_bytes,
                Some("image/png"),
                Some("compile-err.png"),
                t0 + 10,
            )
            .expect("ingest screenshot png");
            att_rel_path = att.rel_path.clone();
            att_sha256 = att.sha256.clone();
            assert!(db.attachments_dir().join(&att_rel_path).is_file());

            // Verify thumbnail is bounded <= THUMBNAIL_MAX_EDGE.
            let thumb_bytes = load_thumbnail_png_bytes(db.attachments_dir(), &att).unwrap();
            let (tw, th) = ImageReader::new(Cursor::new(&thumb_bytes))
                .with_guessed_format()
                .unwrap()
                .into_dimensions()
                .unwrap();
            assert!(tw <= THUMBNAIL_MAX_EDGE && th <= THUMBNAIL_MAX_EDGE);

            // Draft image-only save at v2 + stale v1 rejection (shared `draft_version` lock).
            let draft_v2 = DraftPayload {
                draft_key: "thr-v9-1".into(),
                text: String::new(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: vec![att.clone()],
                files: Vec::new(),
                version: 2,
            };
            assert!(db.save_draft(&draft_v2, t0 + 20).unwrap());

            let stale_v1 = DraftPayload {
                draft_key: "thr-v9-1".into(),
                text: "stale overwrite".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
                files: Vec::new(),
                version: 1,
            };
            assert!(!db.save_draft(&stale_v1, t0 + 25).unwrap());
            let loaded_draft = db
                .load_draft(Some("thr-v9-1"))
                .unwrap()
                .expect("image-only draft must persist");
            assert_eq!(loaded_draft, draft_v2);
            assert_eq!(db.list_draft_attachments("thr-v9-1").unwrap(), vec![att.clone()]);

            // Empty text + no annotations + no images MUST still be rejected.
            let origin_empty = SubmitOrigin::user(Some("thr-v9-1"), 2);
            assert!(
                db.submit_prompt_with_attachments(
                    "ws-v9",
                    Some("thr-v9-1"),
                    "   ",
                    HarnessKind::Codex,
                    None,
                    None,
                    &origin_empty,
                    &[],
                    &[],
                    &[],
                    t0 + 28,
                )
                .is_err()
            );

            // Image-only submission (empty body + 1 image) MUST succeed, clear draft_attachments
            // via cascade, write `message_attachments`, and write ZERO rows to `payload_blobs`!
            let origin_img = SubmitOrigin::user(Some("thr-v9-1"), 2);
            let (_thr, seq_item, created_new) = db
                .submit_prompt_with_attachments(
                    "ws-v9",
                    Some("thr-v9-1"),
                    "   ",
                    HarnessKind::Codex,
                    Some("gpt-5.3-codex"),
                    Some(ThinkingLevel::High),
                    &origin_img,
                    &[],
                    &[],
                    std::slice::from_ref(&att),
                    t0 + 30,
                )
                .expect("image-only submit must succeed");
            assert!(!created_new);
            submitted_item_id = seq_item.item.id().to_string();

            assert!(db.load_draft(Some("thr-v9-1")).unwrap().is_none());
            assert!(db.list_draft_attachments("thr-v9-1").unwrap().is_empty());
            assert_eq!(
                db.list_message_attachments("thr-v9-1", &submitted_item_id)
                    .unwrap(),
                vec![att.clone()]
            );

            // Hard invariant: ZERO binary image payloads in `payload_blobs` TEXT table.
            let blob_count: i64 = db
                .conn()
                .query_row("SELECT COUNT(*) FROM payload_blobs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                blob_count, 0,
                "images MUST NEVER be written into payload_blobs TEXT table"
            );
        }

        // 3. Re-open upgraded v10 DB -> idempotent migration, persisted metadata survives, and
        //    deleting the thread cascades `message_attachments`.
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen v10");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 10);
            let rows = db
                .list_message_attachments("thr-v9-1", &submitted_item_id)
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].rel_path, att_rel_path);
            assert_eq!(rows[0].sha256, att_sha256);

            db.conn()
                .execute("DELETE FROM threads WHERE id = 'thr-v9-1'", [])
                .unwrap();
            let remaining: i64 = db
                .conn()
                .query_row("SELECT COUNT(*) FROM message_attachments", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                remaining, 0,
                "message_attachments must cascade delete when parent thread is deleted"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v3_19_schema_v11_to_v12_migration_idempotency_fork_isolation_and_native_message_id() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-wb-v11-to-v12-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy-v11.sqlite");
        let t0 = 1_766_000_000_000_i64;

        // 1. Seed a genuine Schema v11 database (without v12 fork / native_message_id columns).
        {
            let mut conn = Connection::open(&db_path).unwrap();
            let _ = schema::apply_pragmas(&conn).unwrap();
            let ver = schema::migrate(&mut conn, t0).unwrap();
            assert_eq!(ver, schema::CURRENT_SCHEMA_VERSION);
            // Simulate a real v11 DB by dropping the v12 columns & version row inside a fresh v11 file.
        }
        let _ = std::fs::remove_file(&db_path);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1766000000000);
                 INSERT INTO schema_migrations VALUES (2, '002_turn_changes_and_unread_flag', 1766000000100);
                 INSERT INTO schema_migrations VALUES (3, '003_native_session_file', 1766000000200);
                 INSERT INTO schema_migrations VALUES (4, '004_delegation_state_machine_and_lineage', 1766000000300);
                 INSERT INTO schema_migrations VALUES (5, '005_delegation_watches', 1766000000400);
                 INSERT INTO schema_migrations VALUES (6, '006_app_preferences', 1766000000500);
                 INSERT INTO schema_migrations VALUES (7, '007_paired_peers_and_shared_workspaces', 1766000000600);
                 INSERT INTO schema_migrations VALUES (8, '008_payload_blobs_composite_pk', 1766000000700);
                 INSERT INTO schema_migrations VALUES (9, '009_worktree_policy_and_thread_worktree_metadata', 1766000000800);
                 INSERT INTO schema_migrations VALUES (10, '010_local_image_attachment_indexes', 1766000000900);
                 INSERT INTO schema_migrations VALUES (11, '011_transcript_fts5_full_text_search', 1766000001000);
                 CREATE TABLE projects (
                     id TEXT PRIMARY KEY,
                     name TEXT NOT NULL,
                     path TEXT NOT NULL UNIQUE COLLATE NOCASE,
                     short_badge TEXT NOT NULL,
                     last_active_at_ms INTEGER NOT NULL,
                     worktree_policy TEXT NOT NULL DEFAULT 'allow'
                 );
                 CREATE TABLE threads (
                     id TEXT PRIMARY KEY,
                     project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                     title TEXT NOT NULL,
                     harness TEXT NOT NULL,
                     native_session_id TEXT,
                     model_id TEXT,
                     thinking_level TEXT,
                     status_kind TEXT NOT NULL,
                     status_summary TEXT,
                     pending_interactions_json TEXT NOT NULL DEFAULT '[]',
                     pending_count INTEGER NOT NULL DEFAULT 0,
                     elapsed_secs INTEGER,
                     context_used_tokens INTEGER,
                     context_window_tokens INTEGER,
                     created_at_ms INTEGER NOT NULL,
                     updated_at_ms INTEGER NOT NULL,
                     turn_changes_json TEXT NOT NULL DEFAULT '[]',
                     has_unread_changes INTEGER NOT NULL DEFAULT 0,
                     native_session_file TEXT,
                     parent_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL,
                     delegation_request_id TEXT,
                     worktree_path TEXT,
                     worktree_branch TEXT,
                     worktree_base_ref TEXT
                 );
                 CREATE TABLE transcript_items (
                     thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                     item_seq INTEGER NOT NULL,
                     item_id TEXT NOT NULL,
                     item_kind TEXT NOT NULL,
                     payload_json TEXT NOT NULL,
                     created_at_ms INTEGER NOT NULL,
                     PRIMARY KEY (thread_id, item_seq),
                     UNIQUE (thread_id, item_id)
                 );
                 CREATE TABLE payload_blobs (
                     thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                     item_id TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     content TEXT NOT NULL,
                     byte_len INTEGER NOT NULL,
                     line_count INTEGER NOT NULL,
                     updated_at_ms INTEGER NOT NULL,
                     PRIMARY KEY (thread_id, item_id)
                 );
                 CREATE TABLE event_journal (
                     seq INTEGER PRIMARY KEY AUTOINCREMENT,
                     thread_id TEXT REFERENCES threads(id) ON DELETE CASCADE,
                     event_type TEXT NOT NULL,
                     payload_json TEXT NOT NULL,
                     created_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE drafts (
                     draft_key TEXT PRIMARY KEY,
                     text TEXT NOT NULL,
                     updated_at_ms INTEGER NOT NULL,
                     version INTEGER NOT NULL DEFAULT 0,
                     references_json TEXT NOT NULL DEFAULT '[]'
                 );
                 CREATE TABLE delegation_requests (
                     id TEXT PRIMARY KEY,
                     caller_principal TEXT NOT NULL,
                     request_id TEXT NOT NULL,
                     payload_hash TEXT NOT NULL,
                     parent_thread_id TEXT,
                     child_thread_id TEXT,
                     target_host_id TEXT,
                     workspace_id TEXT NOT NULL,
                     harness TEXT NOT NULL,
                     phase TEXT NOT NULL,
                     native_acceptance_json TEXT,
                     result_cursor_seq INTEGER,
                     error_message TEXT,
                     created_at_ms INTEGER NOT NULL,
                     updated_at_ms INTEGER NOT NULL,
                     worktree_branch TEXT,
                     worktree_base_ref TEXT,
                     worktree_path TEXT,
                     UNIQUE (caller_principal, request_id)
                 );
                 CREATE TABLE delegation_watches (
                     id TEXT PRIMARY KEY,
                     delegation_request_id TEXT,
                     target_thread_id TEXT NOT NULL,
                     target_host_id TEXT,
                     notify_thread_id TEXT NOT NULL,
                     state TEXT NOT NULL,
                     terminal_outcome TEXT,
                     result_cursor_seq INTEGER,
                     failure_reason TEXT,
                     delivery_acceptance_json TEXT,
                     created_at_ms INTEGER NOT NULL,
                     expires_at_ms INTEGER NOT NULL,
                     updated_at_ms INTEGER NOT NULL,
                     delivered_at_ms INTEGER
                 );
                 CREATE TABLE app_preferences (
                     key TEXT PRIMARY KEY,
                     value TEXT NOT NULL,
                     updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE paired_peers (
                     host_id TEXT PRIMARY KEY,
                     display_name TEXT NOT NULL,
                     cert_sha256 TEXT NOT NULL UNIQUE,
                     endpoints_json TEXT NOT NULL,
                     relay_url TEXT,
                     paired_at_ms INTEGER NOT NULL,
                     revoked INTEGER NOT NULL DEFAULT 0,
                     updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE shared_workspaces (
                     shared_workspace_id TEXT PRIMARY KEY,
                     project_id TEXT NOT NULL UNIQUE REFERENCES projects(id) ON DELETE CASCADE,
                     enabled INTEGER NOT NULL DEFAULT 1,
                     updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE draft_attachments (
                     draft_key TEXT NOT NULL REFERENCES drafts(draft_key) ON DELETE CASCADE,
                     ordinal INTEGER NOT NULL,
                     attachment_id TEXT NOT NULL,
                     rel_path TEXT NOT NULL,
                     mime_type TEXT NOT NULL,
                     byte_len INTEGER NOT NULL,
                     width INTEGER NOT NULL,
                     height INTEGER NOT NULL,
                     sha256 TEXT NOT NULL,
                     file_name TEXT,
                     created_at_ms INTEGER NOT NULL,
                     PRIMARY KEY (draft_key, ordinal),
                     UNIQUE (draft_key, attachment_id)
                 );
                 CREATE TABLE message_attachments (
                     thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                     item_id TEXT NOT NULL,
                     ordinal INTEGER NOT NULL,
                     attachment_id TEXT NOT NULL,
                     rel_path TEXT NOT NULL,
                     mime_type TEXT NOT NULL,
                     byte_len INTEGER NOT NULL,
                     width INTEGER NOT NULL,
                     height INTEGER NOT NULL,
                     sha256 TEXT NOT NULL,
                     file_name TEXT,
                     created_at_ms INTEGER NOT NULL,
                     PRIMARY KEY (thread_id, item_id, ordinal),
                     UNIQUE (thread_id, item_id, attachment_id),
                     FOREIGN KEY (thread_id, item_id) REFERENCES transcript_items(thread_id, item_id) ON DELETE CASCADE
                 );
                 CREATE VIRTUAL TABLE transcript_fts USING fts5(
                     thread_id UNINDEXED,
                     item_seq UNINDEXED,
                     item_id UNINDEXED,
                     role UNINDEXED,
                     content,
                     tokenize = 'trigram'
                 );
                 INSERT INTO projects (id, name, path, short_badge, last_active_at_ms)
                 VALUES ('ws-v11', 'RepoV11', 'D:\\repo-v11', 'R', 1766000001000);
                 INSERT INTO threads (
                     id, project_id, title, harness, native_session_id, status_kind,
                     pending_interactions_json, pending_count, created_at_ms, updated_at_ms
                 ) VALUES (
                     'thr-v11-src', 'ws-v11', '源会话任务', 'agy', 'agy-sid-1', 'needs_attention',
                     '[{\"id\":\"int-1\",\"kind\":\"Approval\",\"summary\":\"待批准命令\"}]', 1, 1766000001000, 1766000001000
                 );",
            )
            .unwrap();
        }

        // 2. Open with WorkbenchDb -> migrates v11 -> latest cleanly and preserves V3-18 payload_blobs PK.
        let fork_id: String;
        {
            let mut db = WorkbenchDb::open(&db_path).expect("migrate v11 -> latest");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 12);

            let u1 = TranscriptItem::user("u-1", "分析原线程报错", "刚刚");
            let a1 = TranscriptItem::assistant("a-1", "已定位根因 UNIQUE_FORK_BODY_TOKEN", "刚刚", false);
            let seq_u1 = db.append_transcript_item("thr-v11-src", &u1, t0 + 10).unwrap();
            let seq_a1 = db.append_transcript_item("thr-v11-src", &a1, t0 + 20).unwrap();
            assert_eq!(seq_u1, 1);
            assert_eq!(seq_a1, 2);

            // Persist native_message_id on assistant message and query by exact/up-to seq.
            assert!(
                db.set_transcript_item_native_message_id("thr-v11-src", "a-1", "acp-msg-77")
                    .unwrap()
            );
            assert_eq!(
                db.get_transcript_item_native_message_id("thr-v11-src", Some(2))
                    .unwrap()
                    .as_deref(),
                Some("acp-msg-77")
            );
            assert_eq!(
                db.get_transcript_item_native_message_id("thr-v11-src", Some(1))
                    .unwrap(),
                None
            );

            // Put a large payload_blob on source thread with item_id = "shared-tool-1".
            db.put_payload_blob(
                "shared-tool-1",
                "thr-v11-src",
                PayloadBlobKind::CommandOutput,
                "SOURCE_BLOB_ORIGINAL_CONTENT",
                t0 + 25,
            )
            .unwrap();

            let src_meta = db
                .get_thread_metadata("thr-v11-src", t0 + 30)
                .unwrap()
                .unwrap();
            assert_eq!(src_meta.pending_interactions.len(), 1);

            let fork_info = ThreadForkInfo {
                forked_from_thread_id: Some("thr-v11-src".into()),
                forked_from_item_seq: Some(2),
                forked_from_title: src_meta.title.clone(),
                fork_mode: ForkMode::Native,
                fallback_reason: None,
            };
            let forked = db
                .create_forked_thread(
                    &src_meta,
                    &fork_info,
                    Some("agy-sid-forked-2"),
                    None,
                    None,
                    None,
                    t0 + 40,
                )
                .unwrap();
            fork_id = forked.id.clone();

            // Hard isolation assertions:
            assert!(forked.parent_thread_id.is_none());
            assert!(forked.delegation_request_id.is_none());
            assert!(forked.pending_interactions.is_empty());
            assert_eq!(forked.total_transcript_items, 0);
            assert_eq!(
                db.get_thread_lineage(&fork_id)
                    .unwrap()
                    .unwrap()
                    .parent_thread_id,
                None
            );

            // FTS5 search only matches source thread (no duplicated history in fork).
            let search = db
                .search_threads("UNIQUE_FORK_BODY_TOKEN", false, 0, 20, t0 + 45)
                .unwrap();
            assert_eq!(search.threads.len(), 1);
            assert_eq!(search.threads[0].id, "thr-v11-src");

            // V3-18 composite PK isolation: writing same item_id on fork NEVER steals source blob.
            db.put_payload_blob(
                "shared-tool-1",
                &fork_id,
                PayloadBlobKind::CommandOutput,
                "FORK_BLOB_SEPARATE_CONTENT",
                t0 + 50,
            )
            .unwrap();
            let src_slice = db
                .read_payload_slice("thr-v11-src", "shared-tool-1", PayloadSliceRange::Bytes { offset: 0, limit: 128 })
                .unwrap()
                .unwrap();
            let fork_slice = db
                .read_payload_slice(&fork_id, "shared-tool-1", PayloadSliceRange::Bytes { offset: 0, limit: 128 })
                .unwrap()
                .unwrap();
            assert_eq!(src_slice.content, "SOURCE_BLOB_ORIGINAL_CONTENT");
            assert_eq!(fork_slice.content, "FORK_BLOB_SEPARATE_CONTENT");

            let snap = db.load_initial_snapshot(20, t0 + 60).unwrap();
            let restored_fork = snap.thread_forks.get(&fork_id).expect("fork metadata in snapshot");
            assert_eq!(restored_fork.forked_from_thread_id.as_deref(), Some("thr-v11-src"));
            assert_eq!(restored_fork.forked_from_item_seq, Some(2));
            assert_eq!(restored_fork.forked_from_title, "源会话任务");
            assert_eq!(restored_fork.fork_mode, ForkMode::Native);
        }

        // 3. Re-open migrated DB -> idempotent, metadata intact, deleting source sets forked_from_thread_id=NULL.
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen idempotent");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert_eq!(
                db.get_transcript_item_native_message_id("thr-v11-src", Some(2))
                    .unwrap()
                    .as_deref(),
                Some("acp-msg-77")
            );
            db.conn()
                .execute("DELETE FROM threads WHERE id = 'thr-v11-src'", [])
                .unwrap();
            let after_del = db.get_thread_fork_metadata(&fork_id).unwrap().unwrap();
            assert_eq!(after_del.forked_from_thread_id, None);
            assert_eq!(after_del.forked_from_title, "源会话任务");
            assert_eq!(after_del.fork_mode, ForkMode::Native);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo061_worktree_policy_inherits_forbid_ancestors_and_collects_related_dirs() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_766_100_000_000_i64;

        let p_root = db
            .open_or_create_project(r"D:\WorkSpace\Everything\", t0)
            .unwrap();
        let p_child = db
            .open_or_create_project(r"D:\WorkSpace\Everything\codeg-src", t0 + 1)
            .unwrap();
        let p_sibling = db
            .open_or_create_project(r"D:\WorkSpace\Everything2\other", t0 + 2)
            .unwrap();

        // Child forbids worktree while parent is Allow -> parent workspace collects child forbid dir.
        db.set_project_worktree_policy(&p_child.id, WorktreePolicy::Forbid, t0 + 3)
            .unwrap();
        let related_from_parent = db
            .collect_related_forbid_worktree_dirs(r"d:/workspace/everything")
            .unwrap();
        assert_eq!(
            related_from_parent,
            vec![r"D:\WorkSpace\Everything\codeg-src".to_string()]
        );
        assert!(
            db.collect_related_forbid_worktree_dirs(r"D:\WorkSpace\Everything2")
                .unwrap()
                .is_empty(),
            "prefix-similar sibling directory must never match"
        );

        // Parent becomes Forbid, child is Allow -> child & deeper nested paths inherit Forbid!
        db.set_project_worktree_policy(&p_root.id, WorktreePolicy::Forbid, t0 + 4)
            .unwrap();
        db.set_project_worktree_policy(&p_child.id, WorktreePolicy::Allow, t0 + 5)
            .unwrap();

        assert_eq!(
            db.resolve_effective_worktree_policy_for_project(&p_child.id)
                .unwrap(),
            Some(WorktreePolicy::Forbid)
        );
        assert_eq!(
            db.resolve_effective_worktree_policy_for_path(
                r"d:/workspace/everything/codeg-src/crates/core/"
            )
            .unwrap(),
            Some(WorktreePolicy::Forbid)
        );
        assert_eq!(
            db.resolve_effective_worktree_policy_for_project(&p_sibling.id)
                .unwrap(),
            Some(WorktreePolicy::Allow)
        );
        assert_eq!(
            db.collect_related_forbid_worktree_dirs(r"d:\workspace\everything\codeg-src\")
                .unwrap(),
            vec![r"D:\WorkSpace\Everything".to_string()]
        );
    }

    #[test]
    fn wo007_rename_thread_persists_and_locks_against_auto_title_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-wo007-rename-{}",
            next_unique_id("db", unix_epoch_ms())
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("workbench.db");
        let t0 = 1_766_200_000_000_i64;

        let thread_id: String;
        {
            let mut db = WorkbenchDb::open(&db_path).expect("open db");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert!(db.schema_version() >= 13);

            let ws = db.open_or_create_project(r"D:\repo-wo007", t0).unwrap();
            let thread = db
                .create_thread(&ws.id, "初始自动标题", HarnessKind::Agy, None, None, None, t0 + 1)
                .unwrap();
            thread_id = thread.id.clone();

            assert!(!db.is_thread_title_locked(&thread_id).unwrap());

            // Before manual rename, auto title update succeeds.
            assert!(
                db.update_thread_title(&thread_id, "Harness 推导标题", t0 + 2)
                    .unwrap()
            );
            assert_eq!(
                db.get_thread_metadata(&thread_id, t0 + 3)
                    .unwrap()
                    .unwrap()
                    .title,
                "Harness 推导标题"
            );

            // Empty/whitespace manual rename is rejected.
            assert!(db.rename_thread(&thread_id, "   \t\n ", t0 + 4).is_err());

            // Submitting the exact unchanged title MUST NOT lock `title_locked = 1` (P3-1).
            let unchanged = db
                .rename_thread(&thread_id, "  Harness 推导标题  ", t0 + 4)
                .unwrap();
            assert_eq!(unchanged.as_deref(), Some("Harness 推导标题"));
            assert!(!db.is_thread_title_locked(&thread_id).unwrap());

            // Manual rename succeeds, normalizes internal whitespace, and locks the title.
            let renamed = db
                .rename_thread(&thread_id, "  核心架构   重构任务  ", t0 + 5)
                .unwrap();
            assert_eq!(renamed.as_deref(), Some("核心架构 重构任务"));
            assert!(db.is_thread_title_locked(&thread_id).unwrap());

            // Subsequent auto title derivation MUST NOT overwrite user's manual rename.
            assert!(
                !db.update_thread_title(&thread_id, "被覆盖的自动标题", t0 + 6)
                    .unwrap()
            );
            assert_eq!(
                db.get_thread_metadata(&thread_id, t0 + 7)
                    .unwrap()
                    .unwrap()
                    .title,
                "核心架构 重构任务"
            );
        }

        // Reopen database -> renamed title & title_locked remain persisted.
        {
            let mut db = WorkbenchDb::open(&db_path).expect("reopen db");
            assert!(db.is_thread_title_locked(&thread_id).unwrap());
            assert_eq!(
                db.get_thread_metadata(&thread_id, t0 + 10)
                    .unwrap()
                    .unwrap()
                    .title,
                "核心架构 重构任务"
            );
            assert!(
                !db.update_thread_title(&thread_id, "重启后的自动标题", t0 + 11)
                    .unwrap()
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo007_cascade_archive_four_level_tree_filters_search_and_restores_cleanly() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_766_300_000_000_i64;
        let ws = db.open_or_create_project(r"D:\repo-cascade", t0).unwrap();

        // Build a 4-level hierarchy: root -> child -> grandchild -> great_grandchild + unrelated active sibling.
        let root = db
            .create_thread(&ws.id, "根会话任务", HarnessKind::Codex, None, None, Some("codex-root"), t0 + 1)
            .unwrap();
        let child = db
            .create_thread(&ws.id, "子会话任务", HarnessKind::Pi, None, None, None, t0 + 2)
            .unwrap();
        let grandchild = db
            .create_thread(&ws.id, "孙会话任务", HarnessKind::Agy, None, None, None, t0 + 3)
            .unwrap();
        let great_grandchild = db
            .create_thread(&ws.id, "曾孙会话任务", HarnessKind::Codex, None, None, None, t0 + 4)
            .unwrap();
        let sibling = db
            .create_thread(&ws.id, "独立活跃会话", HarnessKind::Codex, None, None, None, t0 + 5)
            .unwrap();

        assert!(db.set_thread_lineage(&child.id, Some(&root.id), Some("del-1"), t0 + 6).unwrap());
        assert!(db.set_thread_lineage(&grandchild.id, Some(&child.id), Some("del-2"), t0 + 7).unwrap());
        assert!(db.set_thread_lineage(&great_grandchild.id, Some(&grandchild.id), Some("del-3"), t0 + 8).unwrap());

        // Add indexed FTS5 content to root and great_grandchild so we verify archive hides them from FTS5 search too.
        let _ = db
            .append_transcript_item(
                &root.id,
                &TranscriptItem::user("u-root", "UNIQUE_ARCHIVE_TOKEN_ALPHA", "刚刚"),
                t0 + 9,
            )
            .unwrap();
        let _ = db
            .append_transcript_item(
                &great_grandchild.id,
                &TranscriptItem::assistant("a-gg", "UNIQUE_ARCHIVE_TOKEN_DEEP", "刚刚", false),
                t0 + 10,
            )
            .unwrap();

        // Mark child as running so we verify archive clears active/pending status for reclaim gate.
        let _ = db
            .update_thread_state_and_metrics(
                &child.id,
                &ThreadRunState::Running {
                    action_summary: "运行中".into(),
                },
                &TurnMetrics::empty(),
                t0 + 11,
            )
            .unwrap();

        // 1. Recursive descendant discovery finds all 3 descendants (child, grandchild, great_grandchild).
        let descendants = db.collect_descendant_thread_ids(&root.id).unwrap();
        assert_eq!(descendants.len(), 3);
        assert!(descendants.contains(&child.id));
        assert!(descendants.contains(&grandchild.id));
        assert!(descendants.contains(&great_grandchild.id));

        // 2. Cascade archive root -> archives root + all 3 descendants, keeps sibling untouched.
        let archived_metas = db.archive_thread_cascade(&root.id, t0 + 100).unwrap();
        assert_eq!(archived_metas.len(), 4);
        assert_eq!(archived_metas[0].id, root.id);
        for tid in [&root.id, &child.id, &grandchild.id, &great_grandchild.id] {
            assert_eq!(db.get_thread_archived_at_ms(tid).unwrap(), Some(t0 + 100));
        }
        assert_eq!(db.get_thread_archived_at_ms(&sibling.id).unwrap(), None);

        // Archived running thread must not block idle process reclaim.
        assert!(
            db.list_active_or_pending_thread_ids_for_harness(HarnessKind::Pi)
                .unwrap()
                .is_empty()
        );

        // 3. Active sidebar listing & search strictly exclude all 4 archived threads.
        let snap = db.load_initial_snapshot(50, t0 + 110).unwrap();
        assert_eq!(snap.threads_page.total_matches, 1);
        assert_eq!(snap.threads_page.threads.len(), 1);
        assert_eq!(snap.threads_page.threads[0].id, sibling.id);

        let fts_root = db
            .search_threads("UNIQUE_ARCHIVE_TOKEN_ALPHA", false, 0, 20, t0 + 111)
            .unwrap();
        assert!(fts_root.threads.is_empty());
        let fts_deep = db
            .search_threads("UNIQUE_ARCHIVE_TOKEN_DEEP", false, 0, 20, t0 + 112)
            .unwrap();
        assert!(fts_deep.threads.is_empty());
        let title_search = db
            .search_threads("曾孙会话", false, 0, 20, t0 + 113)
            .unwrap();
        assert!(title_search.threads.is_empty());

        // 4. `list_archived_threads` returns hierarchical preorder with accurate depth & descendant counts.
        let archived_list = db.list_archived_threads(t0 + 120).unwrap();
        assert_eq!(archived_list.len(), 4);
        assert_eq!(archived_list[0].thread.id, root.id);
        assert_eq!(archived_list[0].hierarchy_depth, 0);
        assert_eq!(archived_list[0].archived_descendant_count, 3);
        assert_eq!(archived_list[0].workspace_name, ws.name);
        assert_eq!(archived_list[1].thread.id, child.id);
        assert_eq!(archived_list[1].hierarchy_depth, 1);
        assert_eq!(archived_list[1].archived_descendant_count, 2);
        assert_eq!(archived_list[1].parent_title.as_deref(), Some("根会话任务"));
        assert_eq!(archived_list[2].thread.id, grandchild.id);
        assert_eq!(archived_list[2].hierarchy_depth, 2);
        assert_eq!(archived_list[2].archived_descendant_count, 1);
        assert_eq!(archived_list[3].thread.id, great_grandchild.id);
        assert_eq!(archived_list[3].hierarchy_depth, 3);
        assert_eq!(archived_list[3].archived_descendant_count, 0);

        // 5. Single-node restore (`include_descendants = false`) restores only `grandchild`.
        let single_restored = db.unarchive_thread(&grandchild.id, false, t0 + 200).unwrap();
        assert_eq!(single_restored.len(), 1);
        assert_eq!(single_restored[0].id, grandchild.id);
        assert_eq!(db.get_thread_archived_at_ms(&grandchild.id).unwrap(), None);
        assert_eq!(db.get_thread_archived_at_ms(&great_grandchild.id).unwrap(), Some(t0 + 100));
        assert_eq!(db.list_archived_threads(t0 + 210).unwrap().len(), 3);

        // 6. Cascade restore from `root` (`include_descendants = true`) restores remaining 3 archived nodes.
        let cascade_restored = db.unarchive_thread(&root.id, true, t0 + 300).unwrap();
        assert_eq!(cascade_restored.len(), 3);
        assert!(db.list_archived_threads(t0 + 310).unwrap().is_empty());

        let snap_after = db.load_initial_snapshot(50, t0 + 320).unwrap();
        assert_eq!(snap_after.threads_page.total_matches, 5);
        let fts_after = db
            .search_threads("UNIQUE_ARCHIVE_TOKEN_DEEP", false, 0, 20, t0 + 330)
            .unwrap();
        assert_eq!(fts_after.threads.len(), 1);
        assert_eq!(fts_after.threads[0].id, great_grandchild.id);
    }

    #[test]
    fn wo007_count_active_descendant_threads_handles_mixed_archived_and_active_tree() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_766_350_000_000_i64;
        let ws = db.open_or_create_project(r"D:\repo-mixed-tree", t0).unwrap();

        // Tree structure:
        // root (active)
        //  ├─ child_a (active)
        //  │   └─ grand_a (archived)
        //  │       └─ great_a (active)   <-- active beneath an archived intermediate!
        //  └─ child_b (archived)
        //      └─ grand_b (archived)
        let root = db
            .create_thread(&ws.id, "根任务", HarnessKind::Codex, None, None, None, t0 + 1)
            .unwrap();
        let child_a = db
            .create_thread(&ws.id, "子任务A", HarnessKind::Pi, None, None, None, t0 + 2)
            .unwrap();
        let grand_a = db
            .create_thread(&ws.id, "孙任务A", HarnessKind::Agy, None, None, None, t0 + 3)
            .unwrap();
        let great_a = db
            .create_thread(&ws.id, "曾孙任务A", HarnessKind::Codex, None, None, None, t0 + 4)
            .unwrap();
        let child_b = db
            .create_thread(&ws.id, "子任务B", HarnessKind::Codex, None, None, None, t0 + 5)
            .unwrap();
        let grand_b = db
            .create_thread(&ws.id, "孙任务B", HarnessKind::Codex, None, None, None, t0 + 6)
            .unwrap();

        assert!(db.set_thread_lineage(&child_a.id, Some(&root.id), None, t0 + 10).unwrap());
        assert!(db.set_thread_lineage(&grand_a.id, Some(&child_a.id), None, t0 + 11).unwrap());
        assert!(db.set_thread_lineage(&great_a.id, Some(&grand_a.id), None, t0 + 12).unwrap());
        assert!(db.set_thread_lineage(&child_b.id, Some(&root.id), None, t0 + 13).unwrap());
        assert!(db.set_thread_lineage(&grand_b.id, Some(&child_b.id), None, t0 + 14).unwrap());

        // Initially all 5 descendants are active.
        assert_eq!(db.count_active_descendant_threads(&root.id).unwrap(), 5);

        // Archive `child_b` subtree (archives child_b + grand_b) -> 3 active descendants remain.
        let _ = db.archive_thread_cascade(&child_b.id, t0 + 20).unwrap();
        assert_eq!(db.count_active_descendant_threads(&root.id).unwrap(), 3);

        // Archive `grand_a` subtree, then restore ONLY `great_a` -> `grand_a` stays archived while `great_a` is active!
        let _ = db.archive_thread_cascade(&grand_a.id, t0 + 30).unwrap();
        let _ = db.unarchive_thread(&great_a.id, false, t0 + 40).unwrap();

        // Authoritative count must be 2 (`child_a` + `great_a`), never double-counting archived nodes
        // and never losing `great_a` hidden beneath archived `grand_a`.
        assert_eq!(db.count_active_descendant_threads(&root.id).unwrap(), 2);
        assert_eq!(db.count_active_descendant_threads(&child_a.id).unwrap(), 1);
        assert_eq!(db.count_active_descendant_threads(&child_b.id).unwrap(), 0);

        // After cascadingly archiving `root`, active descendant count drops to 0.
        let _ = db.archive_thread_cascade(&root.id, t0 + 50).unwrap();
        assert_eq!(db.count_active_descendant_threads(&root.id).unwrap(), 0);
    }

    #[test]
    fn wo012_harness_defaults_roundtrip_and_new_thread_inheritance() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_766_400_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\repo-wo012-defaults", t0)
            .unwrap();

        // 1. Fresh DB has no harness defaults and falls back to `(None, None)`.
        assert!(db.load_harness_defaults().unwrap().is_empty());
        let plain = db
            .create_thread(&ws.id, "未配置默认", HarnessKind::Codex, None, None, None, t0 + 1)
            .unwrap();
        assert_eq!(plain.model_id, None);
        assert_eq!(plain.thinking_level, None);

        // 2. Persist per-harness defaults into `app_preferences` and verify roundtrip & InitialStoreSnapshot.
        let updated = db
            .set_harness_defaults(
                HarnessKind::Codex,
                Some("  gpt-5.3-codex \n"),
                Some(ThinkingLevel::Medium),
                t0 + 2,
            )
            .unwrap();
        assert_eq!(
            updated.get(&HarnessKind::Codex),
            Some(&HarnessDefaultConfig {
                model_id: Some("gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::Medium),
            })
        );
        let updated = db
            .set_harness_defaults(
                HarnessKind::Agy,
                Some("gemini-4-neon"),
                Some(ThinkingLevel::Max),
                t0 + 3,
            )
            .unwrap();
        assert_eq!(updated.len(), 2);
        assert_eq!(
            db.get_harness_default_config(HarnessKind::Agy).unwrap(),
            HarnessDefaultConfig {
                model_id: Some("gemini-4-neon".into()),
                thinking_level: Some(ThinkingLevel::Max),
            }
        );
        assert_eq!(
            db.get_harness_default_config(HarnessKind::Pi).unwrap(),
            HarnessDefaultConfig::default()
        );

        let snap = db.load_initial_snapshot(20, t0 + 4).unwrap();
        assert_eq!(snap.harness_defaults, updated);

        // 3. New thread & prompt submission inherit defaults when omitted, and respect explicit overrides.
        let (inherited, _, created) = db
            .submit_prompt(
                &ws.id,
                None,
                "使用默认配置",
                HarnessKind::Codex,
                None,
                None,
                &SubmitOrigin::Delegation {
                    request_id: "req-wo012-1".into(),
                    parent_thread_id: plain.id.clone(),
                },
                t0 + 5,
            )
            .unwrap();
        assert!(created);
        assert_eq!(inherited.model_id.as_deref(), Some("gpt-5.3-codex"));
        assert_eq!(inherited.thinking_level, Some(ThinkingLevel::Medium));

        let (explicit, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "显式覆盖配置",
                HarnessKind::Codex,
                Some("o3-pro"),
                Some(ThinkingLevel::Low),
                &SubmitOrigin::Delegation {
                    request_id: "req-wo012-2".into(),
                    parent_thread_id: plain.id.clone(),
                },
                t0 + 6,
            )
            .unwrap();
        assert_eq!(explicit.model_id.as_deref(), Some("o3-pro"));
        assert_eq!(explicit.thinking_level, Some(ThinkingLevel::Low));

        let (partial_override, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "仅覆盖思考档位",
                HarnessKind::Agy,
                None,
                Some(ThinkingLevel::Off),
                &SubmitOrigin::Delegation {
                    request_id: "req-wo012-3".into(),
                    parent_thread_id: plain.id,
                },
                t0 + 7,
            )
            .unwrap();
        assert_eq!(partial_override.model_id.as_deref(), Some("gemini-4-neon"));
        assert_eq!(partial_override.thinking_level, Some(ThinkingLevel::Off));

        // 4. Clearing a harness removes its entry cleanly.
        let after_clear = db
            .set_harness_defaults(HarnessKind::Codex, Some("   "), None, t0 + 8)
            .unwrap();
        assert!(!after_clear.contains_key(&HarnessKind::Codex));
        assert!(after_clear.contains_key(&HarnessKind::Agy));
    }

    #[test]
    fn wo029_sqlite_truncate_thread_transcript_from_seq() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_760_000_000_000_i64;
        let ws = db.open_or_create_project(r"C:\Projects\wo029-trunc", t0).unwrap();
        let thread = db
            .create_thread(&ws.id, "agy 截断测试", HarnessKind::Agy, None, None, Some("agy-s1"), t0 + 1)
            .unwrap();

        let seq1 = db
            .append_transcript_item(
                &thread.id,
                &TranscriptItem::user("u-1", "第一问", "10:00"),
                t0 + 2,
            )
            .unwrap();
        let seq2 = db
            .append_transcript_item(
                &thread.id,
                &TranscriptItem::assistant("a-1", "第一答", "10:01", false),
                t0 + 3,
            )
            .unwrap();
        let seq3 = db
            .append_transcript_item(
                &thread.id,
                &TranscriptItem::user("u-2", "第二问（待编辑回退）", "10:02"),
                t0 + 4,
            )
            .unwrap();
        let _seq4 = db
            .append_transcript_item(
                &thread.id,
                &TranscriptItem::assistant("a-2", "第二答（应被清除）", "10:03", false),
                t0 + 5,
            )
            .unwrap();
        let _seq5 = db
            .append_transcript_item(
                &thread.id,
                &TranscriptItem::user("u-3", "第三问（应被清除）", "10:04"),
                t0 + 6,
            )
            .unwrap();

        let target = db
            .resolve_agy_rollback_target(&thread.id, "u-2")
            .unwrap()
            .expect("target u-2 must resolve");
        assert_eq!(target.target_item_seq, seq3);
        assert_eq!(target.keep_user_turns_before, 1);
        assert!(!target.target_is_watch_wake);

        let deleted = db
            .truncate_thread_transcript_from_seq(&thread.id, seq3, t0 + 100)
            .unwrap();
        assert_eq!(deleted, 3);

        let page = db.load_transcript_tail(&thread.id, 20).unwrap();
        assert_eq!(page.total_items, 2);
        let remaining_ids: Vec<&str> = page.items.iter().map(|s| s.item.id()).collect();
        assert_eq!(remaining_ids, vec!["u-1", "a-1"]);
        assert_eq!(page.items[0].item_seq, seq1);
        assert_eq!(page.items[1].item_seq, seq2);

        let refreshed = db.get_thread_metadata(&thread.id, t0 + 100).unwrap().unwrap();
        assert_eq!(refreshed.updated_at_ms, t0 + 100);
        assert!(refreshed.pending_interactions.is_empty());
    }

    #[test]
    fn wo028_sqlite_list_prompt_anchors_and_load_until_seq() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_767_000_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\Projects\wo028-rail-sqlite", t0)
            .unwrap();
        let thread = db
            .create_thread(
                &ws.id,
                "WO-028 25轮标尺与全量补载测试",
                HarnessKind::Codex,
                Some("gpt-5.3-codex"),
                Some(ThinkingLevel::High),
                None,
                t0 + 1,
            )
            .unwrap();

        let mut user_seqs: Vec<i64> = Vec::new();
        for turn in 1..=25usize {
            let ts = format!("10:{:02}", turn);
            let u_seq = db
                .append_transcript_item(
                    &thread.id,
                    &TranscriptItem::user(
                        format!("u-{turn}"),
                        format!("第 {turn} 轮真实提问：优化 `模块 {turn}`"),
                        ts.clone(),
                    ),
                    t0 + (turn as i64) * 10,
                )
                .unwrap();
            user_seqs.push(u_seq);

            db.append_transcript_item(
                &thread.id,
                &TranscriptItem::assistant(
                    format!("a-{turn}"),
                    format!("**完成第 {turn} 轮**：验证 [报告](https://example.com/{turn})"),
                    ts.clone(),
                    false,
                ),
                t0 + (turn as i64) * 10 + 1,
            )
            .unwrap();

            // Interleave watch wake prefixes on periodic turns (case-insensitive).
            if turn % 4 == 0 {
                let wake_text = if turn % 8 == 0 {
                    format!("[Workbench Thread Watch] 子任务 {turn} 已完成")
                } else {
                    format!("[workbench thread watch] 子任务 {turn} 已完成")
                };
                db.append_transcript_item(
                    &thread.id,
                    &TranscriptItem::user(format!("wake-{turn}"), wake_text, ts),
                    t0 + (turn as i64) * 10 + 2,
                )
                .unwrap();
            }
        }

        // 1. Full prompt anchor query returns all 25 real prompts (including unloaded early turns)
        //    and excludes every watch wake message.
        let anchors = db.list_thread_user_prompt_anchors(&thread.id).unwrap();
        assert_eq!(anchors.len(), 25);
        for (idx, anchor) in anchors.iter().enumerate() {
            let turn = idx + 1;
            assert_eq!(anchor.turn_index, turn);
            assert_eq!(anchor.item_id, format!("u-{turn}"));
            assert_eq!(anchor.item_seq, user_seqs[idx]);
            assert_eq!(anchor.prompt_preview, format!("第 {turn} 轮真实提问：优化 模块 {turn}"));
            assert_eq!(
                anchor.reply_preview.as_deref(),
                Some(format!("完成第 {turn} 轮：验证 报告").as_str())
            );
        }

        // 2. Load only a small tail page (10 items -> last ~5 turns), leaving early turns unloaded.
        let tail = db.load_transcript_tail(&thread.id, 10).unwrap();
        assert!(tail.has_more);
        let before_seq = tail.earliest_seq.expect("tail earliest_seq");
        let turn_3_seq = anchors[2].item_seq;
        assert!(turn_3_seq < before_seq, "turn 3 must be in unloaded history");

        // 3. Load everything in `[turn_3_seq, before_seq)` in a single call.
        let until_turn_3 = db
            .load_transcript_page_until_seq(&thread.id, turn_3_seq, before_seq)
            .unwrap();
        assert_eq!(until_turn_3.earliest_seq, Some(turn_3_seq));
        assert!(
            until_turn_3.has_more,
            "turns 1 and 2 precede turn 3 so has_more must remain true"
        );
        assert!(
            until_turn_3
                .items
                .iter()
                .all(|it| it.item_seq >= turn_3_seq && it.item_seq < before_seq)
        );
        assert_eq!(until_turn_3.items.first().unwrap().item.id(), "u-3");
        assert_eq!(
            until_turn_3.items.last().unwrap().item_seq,
            before_seq - 1
        );

        // 4. Load down to turn 1 -> `earliest_seq == turn_1_seq` and `has_more == false`.
        let turn_1_seq = anchors[0].item_seq;
        let until_turn_1 = db
            .load_transcript_page_until_seq(&thread.id, turn_1_seq, turn_3_seq)
            .unwrap();
        assert_eq!(until_turn_1.earliest_seq, Some(turn_1_seq));
        assert!(!until_turn_1.has_more);
        assert_eq!(until_turn_1.items.first().unwrap().item.id(), "u-1");
    }

    #[test]
    fn wo026_schema_v14_migration_and_permission_mode_persistence() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-wo026-v14-migration-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy-v1-to-v14.db");
        let t0 = 1_767_000_000_000_i64;

        // 1. Seed a legacy Schema v1 DB without `threads.permission_mode`.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1, '001_initial_m1_schema', 1767000000000);
                 CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE COLLATE NOCASE, short_badge TEXT NOT NULL, last_active_at_ms INTEGER NOT NULL);
                 CREATE TABLE threads (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL, harness TEXT NOT NULL, native_session_id TEXT, model_id TEXT, thinking_level TEXT, status_kind TEXT NOT NULL, status_summary TEXT, pending_interactions_json TEXT NOT NULL DEFAULT '[]', pending_count INTEGER NOT NULL DEFAULT 0, elapsed_secs INTEGER, context_used_tokens INTEGER, context_window_tokens INTEGER, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE transcript_items (thread_id TEXT NOT NULL, item_seq INTEGER NOT NULL, item_id TEXT NOT NULL, item_kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_seq), UNIQUE (thread_id, item_id));
                 CREATE TABLE payload_blobs (thread_id TEXT NOT NULL, item_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, byte_len INTEGER NOT NULL, line_count INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_id));
                 CREATE TABLE event_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL);
                 CREATE TABLE drafts (draft_key TEXT PRIMARY KEY, text TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 INSERT INTO projects VALUES ('ws-wo026', 'wo026', 'D:\\wo026', 'WO', 1767000000000);
                 INSERT INTO threads VALUES ('thr-legacy-agy', 'ws-wo026', '老库 agy 会话', 'agy', 'agy-nat-1', NULL, NULL, 'idle', NULL, '[]', 0, NULL, NULL, NULL, 1767000000000, 1767000000000);",
            )
            .unwrap();
        }

        // 2. Opening with WorkbenchDb migrates smoothly to Schema v14 and reads/writes `permission_mode`.
        {
            let db = WorkbenchDb::open(&db_path).expect("migrate legacy DB to v14");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            let legacy = db
                .get_thread_metadata("thr-legacy-agy", t0 + 1)
                .unwrap()
                .expect("legacy thread present");
            assert_eq!(legacy.permission_mode, None);
            assert_eq!(db.get_thread_permission_mode("thr-legacy-agy").unwrap(), None);

            assert!(
                db.update_thread_permission_mode(
                    "thr-legacy-agy",
                    Some("--dangerously-skip-permissions"),
                    t0 + 10
                )
                .unwrap()
            );
            assert_eq!(
                db.get_thread_permission_mode("thr-legacy-agy")
                    .unwrap()
                    .as_deref(),
                Some("dangerously-skip-permissions")
            );
            let meta = db
                .get_thread_metadata("thr-legacy-agy", t0 + 11)
                .unwrap()
                .unwrap();
            assert_eq!(
                meta.permission_mode.as_deref(),
                Some("dangerously-skip-permissions")
            );
            let snap = db.load_initial_snapshot(20, t0 + 12).unwrap();
            let listed = snap
                .threads_page
                .threads
                .iter()
                .find(|t| t.id == "thr-legacy-agy")
                .expect("thread listed in snapshot");
            assert_eq!(
                listed.permission_mode.as_deref(),
                Some("dangerously-skip-permissions")
            );

            // Updating to `auto` and clearing to `None` round-trips cleanly.
            assert!(
                db.update_thread_permission_mode("thr-legacy-agy", Some("auto"), t0 + 20)
                    .unwrap()
            );
            assert_eq!(
                db.get_thread_permission_mode("thr-legacy-agy")
                    .unwrap()
                    .as_deref(),
                Some("auto")
            );
        }

        // 3. Re-running migration 14 when column already exists is idempotent and preserves data.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute("DELETE FROM schema_migrations WHERE version = 14", [])
                .unwrap();
        }
        {
            let db = WorkbenchDb::open(&db_path).expect("idempotent v14 re-migration");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert_eq!(
                db.get_thread_permission_mode("thr-legacy-agy")
                    .unwrap()
                    .as_deref(),
                Some("auto")
            );
            assert!(
                db.update_thread_permission_mode("thr-legacy-agy", None, t0 + 30)
                    .unwrap()
            );
            assert_eq!(db.get_thread_permission_mode("thr-legacy-agy").unwrap(), None);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo012_draft_file_path_attachments_persist_and_restore_without_schema_bump() {
        use crate::model::FilePathAttachment;

        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        let t0 = 1_700_000_000_000_i64;
        let f1 = FilePathAttachment {
            path: "/home/user/文档/design spec.md".into(),
            is_dir: false,
        };
        let f2 = FilePathAttachment {
            path: "/home/user/repo/src".into(),
            is_dir: true,
        };

        // File-only draft (empty text) must persist and round-trip via load_draft & load_all_draft_payloads.
        let v1 = DraftPayload {
            draft_key: "thr-files-1".into(),
            text: String::new(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: Vec::new(),
            files: vec![f1.clone(), f2.clone()],
            version: 1,
        };
        assert!(db.save_draft(&v1, t0).unwrap());

        let loaded = db
            .load_draft(Some("thr-files-1"))
            .unwrap()
            .expect("file-only draft must be persisted");
        assert_eq!(loaded, v1);

        let all = db.load_all_draft_payloads().unwrap();
        assert_eq!(all.get(&Some("thr-files-1".to_string())), Some(&v1));

        // Clearing files + text at higher version deletes the draft row cleanly.
        let cleared = DraftPayload::empty_for(Some("thr-files-1"), 2);
        assert!(db.save_draft(&cleared, t0 + 10).unwrap());
        assert!(db.load_draft(Some("thr-files-1")).unwrap().is_none());
    }

    fn make_wo014_tool_item(id: &str, label: &str) -> TranscriptItem {
        TranscriptItem::tool_call(ToolCallRecord {
            id: id.into(),
            category: ToolCategory::Exec,
            tool_name: "bash".into(),
            summary: label.into(),
            status: ToolStatus::Succeeded,
            line_count: Some(1),
            duration_ms: Some(10),
            payload: ToolPayload::Command {
                command: format!("echo {label}"),
                output: label.into(),
                exit_code: Some(0),
                cwd: None,
            },
            expanded: false,
        })
    }

    #[test]
    fn wo014_tail_load_backfills_to_latest_user_and_preserves_older_pagination() {
        let mut db = WorkbenchDb::open_in_memory().expect("in-memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db
            .open_or_create_project("/tmp/wo014-backfill", t0)
            .unwrap();
        let thr = db
            .create_thread(
                &ws.id,
                "尾部大量工具调用的冷会话",
                HarnessKind::Codex,
                None,
                None,
                None,
                t0,
            )
            .unwrap();

        // seq 1..=10: older turns; seq 11: latest user/parent prompt; seq 12..=70: 59 tools; seq 71: final reply.
        let mut items = Vec::new();
        for i in 1..=5 {
            items.push(TranscriptItem::user(
                format!("old-u-{i}"),
                format!("历史问题 #{i}"),
                "10:00",
            ));
            items.push(TranscriptItem::assistant(
                format!("old-a-{i}"),
                format!("历史回复 #{i}"),
                "10:01",
                false,
            ));
        }
        items.push(TranscriptItem::user(
            "latest-parent-prompt",
            "主会话派工：请完成 GPU 表格渲染排查",
            "10:10",
        ));
        for i in 1..=59 {
            items.push(make_wo014_tool_item(
                &format!("tail-tool-{i:02}"),
                &format!("工具步骤 #{i}"),
            ));
        }
        items.push(TranscriptItem::assistant(
            "latest-final-reply",
            "排查完成，已输出结论。",
            "10:15",
            false,
        ));
        db.append_transcript_items_batch(&thr.id, &items, t0 + 1000)
            .unwrap();

        let page = db
            .load_transcript_tail_to_latest_user(
                &thr.id,
                DEFAULT_TRANSCRIPT_PAGE_SIZE,
                crate::model::MAX_INITIAL_USER_BACKFILL_ITEMS,
            )
            .unwrap();

        assert_eq!(page.total_items, 71);
        assert_eq!(page.items.len(), 61);
        assert_eq!(page.earliest_seq, Some(11));
        assert_eq!(page.latest_seq, Some(71));
        assert!(page.has_more);
        assert_eq!(page.items.first().unwrap().item.id(), "latest-parent-prompt");
        assert_eq!(page.items.last().unwrap().item.id(), "latest-final-reply");

        // Continuing upward pagination from `earliest_seq = 11` yields seq 1..=10 with no overlap/gaps.
        let older = db
            .load_transcript_before(&thr.id, 11, DEFAULT_TRANSCRIPT_PAGE_SIZE)
            .unwrap();
        assert_eq!(older.items.len(), 10);
        assert_eq!(older.earliest_seq, Some(1));
        assert_eq!(older.latest_seq, Some(10));
        assert!(!older.has_more);

        let all_seqs: Vec<i64> = older
            .items
            .iter()
            .chain(page.items.iter())
            .map(|e| e.item_seq)
            .collect();
        let expected_seqs: Vec<i64> = (1..=71).collect();
        assert_eq!(all_seqs, expected_seqs);
    }

    #[test]
    fn wo014_tail_load_skips_watch_wake_to_real_user_prompt() {
        let mut db = WorkbenchDb::open_in_memory().expect("in-memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db.open_or_create_project("/tmp/wo014-watch", t0).unwrap();
        let thr = db
            .create_thread(
                &ws.id,
                "含 watch 唤醒的会话",
                HarnessKind::Codex,
                None,
                None,
                None,
                t0,
            )
            .unwrap();

        let mut items = Vec::new();
        for i in 1..=9 {
            items.push(make_wo014_tool_item(&format!("pre-{i}"), "前置记录"));
        }
        items.push(TranscriptItem::user(
            "real-user-10",
            "请监听子会话并在完成后汇总",
            "10:00",
        ));
        for i in 11..=25 {
            items.push(make_wo014_tool_item(&format!("mid-{i}"), "中段工具"));
        }
        items.push(TranscriptItem::user(
            "watch-wake-26",
            "[workbench thread watch] child completed",
            "10:05",
        ));
        for i in 27..=75 {
            items.push(make_wo014_tool_item(&format!("post-{i}"), "唤醒后工具"));
        }
        db.append_transcript_items_batch(&thr.id, &items, t0 + 1000)
            .unwrap();

        let page = db
            .load_transcript_tail_to_latest_user(
                &thr.id,
                DEFAULT_TRANSCRIPT_PAGE_SIZE,
                crate::model::MAX_INITIAL_USER_BACKFILL_ITEMS,
            )
            .unwrap();

        assert_eq!(page.earliest_seq, Some(10));
        assert_eq!(page.latest_seq, Some(75));
        assert_eq!(page.items.len(), 66);
        assert!(page.has_more);
        assert_eq!(page.items.first().unwrap().item.id(), "real-user-10");
    }

    #[test]
    fn wo014_tail_load_enforces_min_20_items_and_backfill_safety_cap() {
        let mut db = WorkbenchDb::open_in_memory().expect("in-memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db.open_or_create_project("/tmp/wo014-bounds", t0).unwrap();

        // A. Normal thread with small caller tail_limit (< 20) still loads at least 20 items.
        let normal = db
            .create_thread(&ws.id, "正常多轮会话", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let normal_items: Vec<TranscriptItem> = (1..=50)
            .map(|i| {
                if i % 2 == 1 {
                    TranscriptItem::user(format!("u-{i}"), format!("问题 {i}"), "10:00")
                } else {
                    TranscriptItem::assistant(format!("a-{i}"), format!("回答 {i}"), "10:00", false)
                }
            })
            .collect();
        db.append_transcript_items_batch(&normal.id, &normal_items, t0 + 100)
            .unwrap();

        let min_page = db
            .load_transcript_tail_to_latest_user(
                &normal.id,
                5,
                crate::model::MAX_INITIAL_USER_BACKFILL_ITEMS,
            )
            .unwrap();
        assert_eq!(min_page.items.len(), MIN_INITIAL_TRANSCRIPT_ITEMS);
        assert_eq!(min_page.earliest_seq, Some(31));
        assert!(min_page.has_more);

        // With default tail_limit=40 and user messages already present, returns exact 40 without over-fetching.
        let default_page = db
            .load_transcript_tail_to_latest_user(
                &normal.id,
                DEFAULT_TRANSCRIPT_PAGE_SIZE,
                crate::model::MAX_INITIAL_USER_BACKFILL_ITEMS,
            )
            .unwrap();
        assert_eq!(default_page.items.len(), DEFAULT_TRANSCRIPT_PAGE_SIZE);
        assert_eq!(default_page.earliest_seq, Some(11));
        assert!(default_page.has_more);

        // B. Pathological thread with 450 tool items and zero user messages stops at safety cap (400).
        let no_user = db
            .create_thread(
                &ws.id,
                "极端无用户消息超长日志",
                HarnessKind::Codex,
                None,
                None,
                None,
                t0 + 1,
            )
            .unwrap();
        let tool_only: Vec<TranscriptItem> = (1..=450)
            .map(|i| make_wo014_tool_item(&format!("only-tool-{i:03}"), &format!("日志 #{i}")))
            .collect();
        db.append_transcript_items_batch(&no_user.id, &tool_only, t0 + 200)
            .unwrap();

        let capped = db
            .load_transcript_tail_to_latest_user(
                &no_user.id,
                DEFAULT_TRANSCRIPT_PAGE_SIZE,
                crate::model::MAX_INITIAL_USER_BACKFILL_ITEMS,
            )
            .unwrap();
        assert_eq!(capped.total_items, 450);
        assert_eq!(
            capped.items.len(),
            crate::model::MAX_INITIAL_USER_BACKFILL_ITEMS
        );
        assert_eq!(capped.earliest_seq, Some(51));
        assert_eq!(capped.latest_seq, Some(450));
        assert!(capped.has_more);

        // Remaining 50 items can still be paged upward cleanly.
        let older = db
            .load_transcript_before(&no_user.id, 51, DEFAULT_TRANSCRIPT_PAGE_SIZE)
            .unwrap();
        assert_eq!(older.items.len(), 40);
        assert_eq!(older.earliest_seq, Some(11));
        assert!(older.has_more);
    }

    #[test]
    fn transcript_timestamp_formats_real_time_and_hydrates_legacy_ganggang() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let now_ms: i64 = 1_797_760_000_000; // 2026-12-20
        let prev_day_ms = now_ms - 25 * 3_600 * 1_000;
        let prev_year_ms = now_ms - 400 * 86_400 * 1_000;

        let same_day = format_transcript_timestamp_label(now_ms, now_ms);
        assert_eq!(same_day.len(), 5, "same-day label should be HH:MM: {same_day}");
        assert!(same_day.contains(':'));

        let diff_day = format_transcript_timestamp_label(prev_day_ms, now_ms);
        assert!(
            diff_day.contains('-') && diff_day.contains(':'),
            "same-year different-day label should be MM-DD HH:MM: {diff_day}"
        );

        let diff_year = format_transcript_timestamp_label(prev_year_ms, now_ms);
        assert!(
            diff_year.len() == 16 && diff_year.contains('-'),
            "different-year label should be YYYY-MM-DD HH:MM: {diff_year}"
        );

        let ws = db.open_or_create_project("/tmp/ts-test", now_ms).unwrap();
        let thread = db
            .create_thread(
                &ws.id,
                "时间戳测试",
                HarnessKind::Agy,
                None,
                None,
                None,
                now_ms,
            )
            .unwrap();

        // Legacy persisted items carrying hardcoded "刚刚" must hydrate from created_at_ms on read.
        let legacy_user = TranscriptItem::user("u-legacy", "老消息", "刚刚");
        let legacy_asst = TranscriptItem::assistant("a-legacy", "老回复", "刚刚", false);
        let custom_user = TranscriptItem::user("u-custom", "自定义时间", "09:42");
        let s1 = db
            .append_transcript_item(&thread.id, &legacy_user, prev_day_ms)
            .unwrap();
        let s2 = db
            .append_transcript_item(&thread.id, &legacy_asst, prev_day_ms + 60_000)
            .unwrap();
        let _s3 = db
            .append_transcript_item(&thread.id, &custom_user, now_ms)
            .unwrap();

        let tail = db.load_transcript_tail(&thread.id, 10).unwrap();
        assert_eq!(tail.items.len(), 3);
        let ts1 = match &tail.items[0].item {
            TranscriptItem::UserMessage { timestamp, .. } => timestamp.as_str(),
            _ => panic!("expected user message"),
        };
        let ts2 = match &tail.items[1].item {
            TranscriptItem::AssistantMessage { timestamp, .. } => timestamp.as_str(),
            _ => panic!("expected assistant message"),
        };
        let ts3 = match &tail.items[2].item {
            TranscriptItem::UserMessage { timestamp, .. } => timestamp.as_str(),
            _ => panic!("expected user message"),
        };
        assert_ne!(ts1, "刚刚");
        assert!(ts1.contains(':'));
        assert_ne!(ts2, "刚刚");
        assert!(ts2.contains(':'));
        assert_eq!(ts3, "09:42", "explicit custom timestamps must be preserved");

        let pinned = db.read_thread_item_at_seq(&thread.id, s1, 4096).unwrap();
        assert_ne!(pinned.item.as_ref().unwrap().timestamp, "刚刚");
        let res = db.read_thread_result(&thread.id, 4096).unwrap();
        assert_ne!(res.result.as_ref().unwrap().timestamp, "刚刚");
        let msgs = db
            .read_thread_messages(&thread.id, None, None, 10, 4096)
            .unwrap();
        assert_eq!(msgs.messages.len(), 3);
        assert_ne!(msgs.messages[0].timestamp, "刚刚");
        assert_eq!(msgs.messages[1].item_seq, s2);
        assert_ne!(msgs.messages[1].timestamp, "刚刚");
        assert_eq!(msgs.messages[2].timestamp, "09:42");
    }

    #[cfg(windows)]
    #[test]
    fn wo052_windows_calendar_parts_match_local_time() {
        #[repr(C)]
        #[derive(Default)]
        #[allow(dead_code)]
        struct WinSystemTime {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLocalTime(lp_system_time: *mut WinSystemTime);
        }
        let read_local = || -> (i32, u32, u32, u32, u32) {
            let mut st = WinSystemTime::default();
            // SAFETY: `GetLocalTime` writes a valid `SYSTEMTIME` struct in-place.
            unsafe {
                GetLocalTime(&mut st);
            }
            (
                i32::from(st.year),
                u32::from(st.month),
                u32::from(st.day),
                u32::from(st.hour),
                u32::from(st.minute),
            )
        };

        let before = read_local();
        let now_ms = current_epoch_ms();
        let after = read_local();

        let parts = calendar_parts_for_epoch_ms(now_ms).expect("valid local calendar parts");
        assert!(
            parts == before || parts == after,
            "expected local calendar parts {before:?} or {after:?}, got {parts:?}"
        );
        let expected_before = format!("{:02}:{:02}", before.3, before.4);
        let expected_after = format!("{:02}:{:02}", after.3, after.4);
        let label = format_transcript_timestamp_label(now_ms, now_ms);
        assert!(
            label == expected_before || label == expected_after,
            "expected local HH:MM {expected_before} or {expected_after}, got {label}"
        );
        // Pre-1601 epoch_ms must degrade cleanly to None without overflow.
        assert!(calendar_parts_for_epoch_ms(-20_000_000_000_000).is_none());
    }

    #[test]
    fn wo_113_uncategorized_project_is_idempotent_and_creates_threads() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-wo113-uncategorized-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let t1 = 1_797_800_000_000_i64;
        let t2 = t1 + 60_000;

        let first = db
            .open_or_create_uncategorized_project_at(&dir, t1)
            .expect("first open_or_create_uncategorized_project_at");
        assert!(dir.is_dir(), "uncategorized directory must be created on disk");
        assert_eq!(first.id, UNCATEGORIZED_WORKSPACE_ID);
        assert_eq!(first.name, UNCATEGORIZED_WORKSPACE_NAME);
        assert!(is_uncategorized_workspace_id(&first.id));
        assert!(!first.is_unity_project);

        // Calling again must be strictly idempotent without inserting duplicate project rows.
        let second = db
            .open_or_create_uncategorized_project_at(&dir, t2)
            .expect("second open_or_create_uncategorized_project_at");
        assert_eq!(second.id, UNCATEGORIZED_WORKSPACE_ID);
        assert_eq!(second.name, UNCATEGORIZED_WORKSPACE_NAME);
        assert_eq!(second.path, first.path);
        assert!(!second.is_unity_project);

        let projects = db.list_projects(t2).unwrap();
        let uncat_rows: Vec<&WorkspaceProject> = projects
            .iter()
            .filter(|p| is_uncategorized_workspace_id(&p.id))
            .collect();
        assert_eq!(uncat_rows.len(), 1);
        assert_eq!(uncat_rows[0].name, "未分类");

        // Even if the raw SQLite name column were stale, `list_projects` and `get_project`
        // must always surface the canonical display name "未分类".
        db.conn()
            .execute(
                "UPDATE projects SET name = 'stale-name' WHERE id = ?1",
                params![UNCATEGORIZED_WORKSPACE_ID],
            )
            .unwrap();
        let listed_after = db.list_projects(t2).unwrap();
        assert_eq!(
            listed_after
                .iter()
                .find(|p| p.id == UNCATEGORIZED_WORKSPACE_ID)
                .unwrap()
                .name,
            "未分类"
        );
        assert_eq!(
            db.get_project(UNCATEGORIZED_WORKSPACE_ID, t2)
                .unwrap()
                .unwrap()
                .name,
            "未分类"
        );

        // Threads created under `ws-uncategorized` associate and count cleanly.
        let thr1 = db
            .create_thread(
                UNCATEGORIZED_WORKSPACE_ID,
                "未分类测试会话 1",
                HarnessKind::Codex,
                None,
                None,
                None,
                t2 + 1000,
            )
            .unwrap();
        let thr2 = db
            .create_thread(
                UNCATEGORIZED_WORKSPACE_ID,
                "未分类测试会话 2",
                HarnessKind::Agy,
                None,
                None,
                None,
                t2 + 2000,
            )
            .unwrap();
        assert_eq!(thr1.workspace_id, UNCATEGORIZED_WORKSPACE_ID);
        assert_eq!(thr2.workspace_id, UNCATEGORIZED_WORKSPACE_ID);

        let counts = db.count_active_threads_by_workspace().unwrap();
        let ws_counts = counts
            .get(UNCATEGORIZED_WORKSPACE_ID)
            .copied()
            .expect("counts entry for ws-uncategorized");
        assert_eq!(ws_counts.total_threads, 2);
        assert_eq!(ws_counts.root_threads, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo_118_remove_workspace_migrates_threads_to_uncategorized_without_deleting_history() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let uncat_dir = std::env::temp_dir().join(format!(
            "gpui-workbench-wo118-uncat-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&uncat_dir);

        let t0 = 1_798_000_000_000_i64;
        let ws = db
            .open_or_create_project(r"C:\Projects\wo118-removable-repo", t0)
            .expect("create removable workspace");
        let keep_ws = db
            .open_or_create_project(r"C:\Projects\wo118-keep-repo", t0 + 10)
            .expect("create kept workspace");

        let active_thr = db
            .create_thread(
                &ws.id,
                "活跃会话-必须安全迁移",
                HarnessKind::Codex,
                None,
                None,
                None,
                t0 + 100,
            )
            .unwrap();
        let archived_thr = db
            .create_thread(
                &ws.id,
                "已归档会话-也必须安全迁移",
                HarnessKind::Agy,
                None,
                None,
                None,
                t0 + 200,
            )
            .unwrap();
        let keep_thr = db
            .create_thread(
                &keep_ws.id,
                "其他工作区会话",
                HarnessKind::Pi,
                None,
                None,
                None,
                t0 + 300,
            )
            .unwrap();

        db.append_transcript_item(
            &active_thr.id,
            &TranscriptItem::user("u-act-1", "保留这条重要提问", "刚刚"),
            t0 + 110,
        )
        .unwrap();
        db.append_transcript_item(
            &active_thr.id,
            &TranscriptItem::assistant("a-act-1", "保留这条重要回复", "刚刚", false),
            t0 + 120,
        )
        .unwrap();
        db.put_payload_blob(
            "blob-act-1",
            &active_thr.id,
            PayloadBlobKind::CommandOutput,
            "full stdout log preserved across migration",
            t0 + 125,
        )
        .unwrap();
        db.append_transcript_item(
            &archived_thr.id,
            &TranscriptItem::user("u-arc-1", "归档会话正文也完整保留", "刚刚"),
            t0 + 210,
        )
        .unwrap();
        db.archive_thread_cascade(&archived_thr.id, t0 + 250)
            .unwrap();

        // Removing the workspace must migrate both active and archived threads to `ws-uncategorized`
        // and remove the project row without triggering CASCADE deletion of any thread or transcript.
        let (migrated, projects_after) = db
            .remove_workspace_migrate_to_uncategorized_at(&ws.id, &uncat_dir, t0 + 500)
            .expect("remove workspace and migrate threads");
        assert_eq!(migrated, 2);
        assert!(
            projects_after.iter().all(|p| p.id != ws.id),
            "removed workspace must no longer appear in projects"
        );
        assert!(
            projects_after
                .iter()
                .any(|p| p.id == UNCATEGORIZED_WORKSPACE_ID && p.name == UNCATEGORIZED_WORKSPACE_NAME),
            "ws-uncategorized must exist after migration"
        );
        assert!(projects_after.iter().any(|p| p.id == keep_ws.id));

        let active_after = db
            .get_thread_metadata(&active_thr.id, t0 + 600)
            .unwrap()
            .expect("active thread must survive workspace removal");
        assert_eq!(active_after.workspace_id, UNCATEGORIZED_WORKSPACE_ID);
        assert_eq!(active_after.title, "活跃会话-必须安全迁移");

        let tail = db.load_transcript_tail(&active_thr.id, 10).unwrap();
        assert_eq!(tail.items.len(), 2);
        let blob_count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM payload_blobs WHERE thread_id = ?1",
                params![active_thr.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blob_count, 1, "payload_blobs must remain intact after migration");

        let archived_after = db
            .get_thread_metadata(&archived_thr.id, t0 + 600)
            .unwrap()
            .expect("archived thread must survive workspace removal");
        assert_eq!(archived_after.workspace_id, UNCATEGORIZED_WORKSPACE_ID);
        let archived_tail = db.load_transcript_tail(&archived_thr.id, 10).unwrap();
        assert_eq!(archived_tail.items.len(), 1);
        let archived_list = db.list_archived_threads(t0 + 600).unwrap();
        assert_eq!(archived_list.len(), 1);
        assert_eq!(archived_list[0].workspace_name, UNCATEGORIZED_WORKSPACE_NAME);

        // Unrelated workspace's thread must be untouched.
        let keep_after = db
            .get_thread_metadata(&keep_thr.id, t0 + 600)
            .unwrap()
            .unwrap();
        assert_eq!(keep_after.workspace_id, keep_ws.id);

        // Removing `ws-uncategorized` itself MUST be rejected with InvalidInput!
        let err = db
            .remove_workspace_migrate_to_uncategorized_at(
                UNCATEGORIZED_WORKSPACE_ID,
                &uncat_dir,
                t0 + 700,
            )
            .expect_err("must reject deleting built-in uncategorized workspace");
        assert!(
            matches!(err, StoreError::InvalidInput(_)),
            "expected InvalidInput error, got {err:?}"
        );
        assert!(
            db.get_project(UNCATEGORIZED_WORKSPACE_ID, t0 + 700)
                .unwrap()
                .is_some(),
            "ws-uncategorized must remain present after rejected removal"
        );

        let _ = std::fs::remove_dir_all(&uncat_dir);
    }

    #[test]
    fn wo_118_purge_all_archived_threads_only_deletes_archived() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_798_100_000_000_i64;
        let ws = db
            .open_or_create_project(r"C:\Projects\wo118-purge-repo", t0)
            .unwrap();

        let active1 = db
            .create_thread(&ws.id, "活跃会话 A", HarnessKind::Codex, None, None, None, t0 + 10)
            .unwrap();
        let active2 = db
            .create_thread(&ws.id, "活跃会话 B", HarnessKind::Agy, None, None, None, t0 + 20)
            .unwrap();
        let arch1 = db
            .create_thread(&ws.id, "归档会话 1", HarnessKind::Codex, None, None, None, t0 + 30)
            .unwrap();
        let arch2 = db
            .create_thread(&ws.id, "归档会话 2", HarnessKind::Pi, None, None, None, t0 + 40)
            .unwrap();

        db.append_transcript_item(
            &active1.id,
            &TranscriptItem::user("u-keep", "活跃消息完好无损", "刚刚"),
            t0 + 50,
        )
        .unwrap();
        db.put_payload_blob(
            "blob-keep",
            &active1.id,
            PayloadBlobKind::CommandOutput,
            "keep active blob",
            t0 + 55,
        )
        .unwrap();
        db.append_transcript_item(
            &arch1.id,
            &TranscriptItem::user("u-del-1", "将被彻底删除", "刚刚"),
            t0 + 60,
        )
        .unwrap();
        db.put_payload_blob(
            "blob-del-1",
            &arch1.id,
            PayloadBlobKind::CommandOutput,
            "purged archived blob",
            t0 + 65,
        )
        .unwrap();
        db.append_transcript_item(
            &arch2.id,
            &TranscriptItem::user("u-del-2", "也将被彻底删除", "刚刚"),
            t0 + 70,
        )
        .unwrap();

        db.archive_thread_cascade(&arch1.id, t0 + 100).unwrap();
        db.archive_thread_cascade(&arch2.id, t0 + 110).unwrap();
        assert_eq!(db.list_archived_threads(t0 + 120).unwrap().len(), 2);

        let deleted = db
            .purge_all_archived_threads()
            .expect("purge all archived threads");
        assert_eq!(deleted, 2);
        assert!(db.list_archived_threads(t0 + 130).unwrap().is_empty());

        // Archived threads, their transcript items, and their blobs must be completely gone.
        assert!(db.get_thread_metadata(&arch1.id, t0 + 130).unwrap().is_none());
        assert!(db.get_thread_metadata(&arch2.id, t0 + 130).unwrap().is_none());
        let arch_items: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM transcript_items WHERE thread_id IN (?1, ?2)",
                params![arch1.id, arch2.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(arch_items, 0);
        let arch_blobs: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM payload_blobs WHERE thread_id IN (?1, ?2)",
                params![arch1.id, arch2.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(arch_blobs, 0);

        // Active threads and all their transcripts & blobs must be completely untouched.
        assert!(db.get_thread_metadata(&active1.id, t0 + 130).unwrap().is_some());
        assert!(db.get_thread_metadata(&active2.id, t0 + 130).unwrap().is_some());
        let active_tail = db.load_transcript_tail(&active1.id, 10).unwrap();
        assert_eq!(active_tail.items.len(), 1);
        let active_blobs: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM payload_blobs WHERE thread_id = ?1",
                params![active1.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(active_blobs, 1);

        // Second purge when nothing is archived must succeed with 0 deleted.
        assert_eq!(db.purge_all_archived_threads().unwrap(), 0);
    }
}
