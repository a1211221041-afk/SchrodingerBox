//! Strictly read-only discovery and transcript parsing for local external Harness sessions:
//! - Codex: `~/.codex/sessions/` (+ `archived_sessions/`) & `session_index.jsonl`
//! - Antigravity (`agy`): `~/.gemini/antigravity-cli/conversation_summaries.db` &
//!   `brain/<conversation_id>/.system_generated/logs/transcript.jsonl`
//! - Pi: `~/.pi/agent/sessions/<encoded-cwd>/*.jsonl`
//!
//! Safety invariants:
//! - NEVER creates, modifies, or deletes any file in any external Harness directory (including
//!   never creating `-shm` files next to external WAL SQLite databases: external SQLite files are
//!   copied into a disposable temporary directory before opening and cleaned up on drop).
//! - Skips symlinks and non-regular files via `symlink_metadata`, enforces bounded recursion
//!   depth, file byte limits, and line byte limits.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, DirBuilder, File};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::harness::pi::parse_and_validate_pi_session_header;
use crate::harness::thinking_level_from_pi;
use crate::model::{
    DiscoveredLocalSession, HarnessKind, LocalSessionImportItem, LocalSessionScanRoots,
    LocalSessionScanSummary, ThinkingLevel, ToolCallRecord, ToolPayload, ToolStatus,
    TranscriptItem, normalize_local_workspace_path,
};
use crate::store::format_relative_time_label;
use crate::theme::ToolCategory;

const MAX_SKIPPED_SAMPLES: usize = 10;
const MAX_TITLE_CHARS: usize = 72;
/// Maximum directory recursion depth when scanning external session trees.
pub const MAX_SCAN_DEPTH: usize = 8;
/// Maximum file size (64 MiB) accepted for external JSONL session scanning/parsing.
pub const MAX_SESSION_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum bytes buffered for a single JSONL line (4 MiB) before rejecting the file.
pub const MAX_JSONL_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Generates a cryptographically random RFC 4122 UUID v4 string without extra crate dependencies.
fn generate_random_uuid_v4() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "生成随机 UUID 失败".to_string())?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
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
        bytes[15],
    ))
}

/// Creates a private, exclusively owned disposable directory (`0700` on Unix via `create_dir`).
fn create_private_temp_dir(prefix: &str) -> Result<PathBuf, String> {
    let id = generate_random_uuid_v4()?;
    let dir = std::env::temp_dir().join(format!("{prefix}_{id}"));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .map_err(|e| format!("独占创建私有临时目录失败: {e}"))?;
    Ok(dir)
}

/// Existing imported-session metadata returned by `WorkbenchDb::list_imported_native_session_map`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedSessionRecord {
    pub thread_id: String,
    pub archived: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedLocalScanRoots {
    pub codex_home: PathBuf,
    pub agy_cli_root: PathBuf,
    pub pi_sessions_dir: PathBuf,
}

impl ResolvedLocalScanRoots {
    pub fn resolve(overrides: Option<&LocalSessionScanRoots>) -> Self {
        let home = resolve_user_home_dir().unwrap_or_else(|| PathBuf::from("."));
        let codex_home = overrides
            .and_then(|r| r.codex_home.clone())
            .unwrap_or_else(|| home.join(".codex"));
        let agy_cli_root = overrides
            .and_then(|r| r.agy_cli_root.clone())
            .unwrap_or_else(|| home.join(".gemini").join("antigravity-cli"));
        let pi_sessions_dir = overrides
            .and_then(|r| r.pi_sessions_dir.clone())
            .unwrap_or_else(|| home.join(".pi").join("agent").join("sessions"));
        Self {
            codex_home,
            agy_cli_root,
            pi_sessions_dir,
        }
    }
}

#[cfg(windows)]
fn resolve_user_home_dir() -> Option<PathBuf> {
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
fn resolve_user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Disposable temporary-directory snapshot of an external SQLite database (+ optional `-wal`).
///
/// Copying into a private exclusively-created directory inside `std::env::temp_dir()` guarantees
/// zero writes and zero `-shm` creation inside the external Harness directory. `conn` is always
/// closed before `temp_dir` is removed on drop.
struct ReadOnlySqliteSnapshot {
    conn: Option<Connection>,
    temp_dir: PathBuf,
}

impl ReadOnlySqliteSnapshot {
    fn open(source_db: &Path) -> Result<Self, String> {
        let meta =
            fs::symlink_metadata(source_db).map_err(|e| format!("无法读取数据库元信息: {e}"))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err("跳过符号链接或非普通数据库文件".to_string());
        }

        let temp_dir = create_private_temp_dir("workbench_ro_sqlite")?;

        let cleanup_on_err = |dir: &Path, msg: String| -> String {
            let _ = fs::remove_dir_all(dir);
            msg
        };

        let dest_db = temp_dir.join("snapshot.db");
        if let Err(e) = fs::copy(source_db, &dest_db) {
            return Err(cleanup_on_err(
                &temp_dir,
                format!("复制只读快照失败: {e}"),
            ));
        }

        let mut wal_src = source_db.as_os_str().to_os_string();
        wal_src.push("-wal");
        let wal_src_path = PathBuf::from(wal_src);
        let has_wal = match fs::symlink_metadata(&wal_src_path) {
            Ok(wal_meta) => {
                if wal_meta.file_type().is_symlink() || !wal_meta.file_type().is_file() {
                    return Err(cleanup_on_err(
                        &temp_dir,
                        "外部 -wal 为符号链接或非普通文件，拒绝读取".to_string(),
                    ));
                }
                if wal_meta.len() > 0 {
                    let dest_wal = temp_dir.join("snapshot.db-wal");
                    if let Err(e) = fs::copy(&wal_src_path, &dest_wal) {
                        return Err(cleanup_on_err(
                            &temp_dir,
                            format!("复制外部 WAL 快照失败，拒绝降级读取旧主库: {e}"),
                        ));
                    }
                    true
                } else {
                    false
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => {
                return Err(cleanup_on_err(
                    &temp_dir,
                    format!("检查外部 -wal 失败，拒绝降级读取旧主库: {e}"),
                ));
            }
        };

        let conn_res = if has_wal {
            // Replaying WAL on the isolated temp copy may create a temp `-shm` solely inside
            // `temp_dir`; `query_only = ON` ensures no logical writes occur.
            let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            Connection::open_with_flags(&dest_db, flags).and_then(|c| {
                let _ = c.pragma_update(None, "query_only", "ON");
                Ok(c)
            })
        } else {
            let uri = format!(
                "file:{}?mode=ro&immutable=1",
                percent_encode_sqlite_uri_path(&dest_db)
            );
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            Connection::open_with_flags(&uri, flags)
        };

        match conn_res {
            Ok(conn) => Ok(Self {
                conn: Some(conn),
                temp_dir,
            }),
            Err(e) => Err(cleanup_on_err(
                &temp_dir,
                format!("打开只读快照失败: {e}"),
            )),
        }
    }

    fn conn(&self) -> &Connection {
        self.conn
            .as_ref()
            .expect("sqlite snapshot connection open before drop")
    }
}

impl Drop for ReadOnlySqliteSnapshot {
    fn drop(&mut self) {
        // Explicitly close SQLite connection (releasing file/SHM handles on Windows/Unix) BEFORE
        // removing the temporary snapshot directory.
        drop(self.conn.take());
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

fn percent_encode_sqlite_uri_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'?' => out.push_str("%3F"),
            b'#' => out.push_str("%23"),
            b'%' => out.push_str("%25"),
            b' ' => out.push_str("%20"),
            _ => out.push(b as char),
        }
    }
    out
}

/// Validates that `path` is a regular non-symlink file within [`MAX_SESSION_FILE_BYTES`].
fn validate_regular_bounded_file(path: &Path) -> Result<fs::Metadata, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("无法读取文件元信息: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err("跳过符号链接文件".to_string());
    }
    if !meta.file_type().is_file() {
        return Err("跳过非普通文件".to_string());
    }
    if meta.len() > MAX_SESSION_FILE_BYTES {
        return Err(format!(
            "文件体积超过上限 ({} MiB > {} MiB)",
            meta.len() / (1024 * 1024),
            MAX_SESSION_FILE_BYTES / (1024 * 1024)
        ));
    }
    Ok(meta)
}

/// Validates every path component from `root` through `rel_components` using `symlink_metadata`,
/// rejecting any symlink, path traversal component, non-directory intermediate, non-regular leaf,
/// or oversized file.
fn validate_no_symlink_file_under(root: &Path, rel_components: &[&str]) -> Result<PathBuf, String> {
    // Allow top-level scan root itself to be a Windows junction / redirected directory,
    // while strictly validating every path component beneath `root` via `symlink_metadata`.
    let root_meta = fs::metadata(root).map_err(|e| format!("无法访问根目录: {e}"))?;
    if !root_meta.is_dir() {
        return Err("根目录非目录".to_string());
    }
    let mut cur = root.to_path_buf();
    for (idx, &comp) in rel_components.iter().enumerate() {
        if comp.is_empty()
            || comp == "."
            || comp == ".."
            || comp.contains('/')
            || comp.contains('\\')
        {
            return Err(format!("非法路径组件: {comp}"));
        }
        cur.push(comp);
        let meta = fs::symlink_metadata(&cur).map_err(|e| format!("无法访问路径组件: {e}"))?;
        if meta.file_type().is_symlink() {
            return Err(format!("路径包含符号链接组件: {}", cur.display()));
        }
        let is_last = idx + 1 == rel_components.len();
        if is_last {
            if !meta.file_type().is_file() {
                return Err("目标非普通文件".to_string());
            }
            if meta.len() > MAX_SESSION_FILE_BYTES {
                return Err(format!(
                    "文件体积超过上限 ({} MiB > {} MiB)",
                    meta.len() / (1024 * 1024),
                    MAX_SESSION_FILE_BYTES / (1024 * 1024)
                ));
            }
        } else if !meta.file_type().is_dir() {
            return Err(format!("中间路径非目录: {}", cur.display()));
        }
    }
    Ok(cur)
}

#[derive(Debug)]
pub(super) enum BoundedLineError {
    TooLong,
    Io(std::io::Error),
}

impl std::fmt::Display for BoundedLineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLong => write!(
                f,
                "单行长度超过上限 ({} MiB)",
                MAX_JSONL_LINE_BYTES / (1024 * 1024)
            ),
            Self::Io(e) => write!(f, "读取文件 I/O 错误: {e}"),
        }
    }
}

/// Reads a single `\n`-terminated line up to `max_bytes`.
///
/// Returns `Err(BoundedLineError::TooLong)` if the line exceeds `max_bytes` or
/// `Err(BoundedLineError::Io)` on underlying I/O failure so callers never silently accept
/// truncated session histories.
pub(super) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<String>, BoundedLineError> {
    buf.clear();
    let mut exceeded = false;
    loop {
        let available = reader.fill_buf().map_err(BoundedLineError::Io)?;
        if available.is_empty() {
            if buf.is_empty() && !exceeded {
                return Ok(None);
            }
            break;
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let consume = nl_pos + 1;
            if !exceeded {
                if buf.len().saturating_add(consume) <= max_bytes {
                    buf.extend_from_slice(&available[..consume]);
                } else {
                    exceeded = true;
                    buf.clear();
                }
            }
            reader.consume(consume);
            break;
        } else {
            let len = available.len();
            if !exceeded {
                if buf.len().saturating_add(len) <= max_bytes {
                    buf.extend_from_slice(available);
                } else {
                    exceeded = true;
                    buf.clear();
                }
            }
            reader.consume(len);
        }
    }
    if exceeded {
        return Err(BoundedLineError::TooLong);
    }
    Ok(Some(String::from_utf8_lossy(buf).into_owned()))
}

/// Scans Codex, Antigravity (`agy`), and Pi local session directories strictly read-only.
///
/// Marks each discovered session with `already_imported` / `existing_thread_id` /
/// `existing_thread_archived` against `existing_by_native_key`, computes `unimportable_reason`
/// for sessions lacking workspace path or valid conversation messages, skips corrupt or
/// unparseable files safely, and returns sessions sorted by `updated_at_ms DESC`.
pub fn scan_local_sessions(
    roots: Option<&LocalSessionScanRoots>,
    existing_by_native_key: &BTreeMap<(HarnessKind, String), ImportedSessionRecord>,
    now_ms: i64,
) -> LocalSessionScanSummary {
    let resolved = ResolvedLocalScanRoots::resolve(roots);
    let mut sessions = Vec::new();
    let mut skipped_count = 0usize;
    let mut skipped_samples = Vec::new();

    scan_codex_sessions(
        &resolved.codex_home,
        now_ms,
        &mut sessions,
        &mut skipped_count,
        &mut skipped_samples,
    );
    scan_agy_sessions(
        &resolved.agy_cli_root,
        now_ms,
        &mut sessions,
        &mut skipped_count,
        &mut skipped_samples,
    );
    scan_pi_sessions(
        &resolved.pi_sessions_dir,
        now_ms,
        &mut sessions,
        &mut skipped_count,
        &mut skipped_samples,
    );

    for session in &mut sessions {
        let key = (session.harness, session.external_session_id.clone());
        if let Some(existing) = existing_by_native_key.get(&key) {
            session.already_imported = true;
            session.existing_thread_id = Some(existing.thread_id.clone());
            session.existing_thread_archived = existing.archived;
            session.unimportable_reason = None;
        } else {
            session.already_imported = false;
            session.existing_thread_id = None;
            session.existing_thread_archived = false;
            session.unimportable_reason = compute_unimportable_reason(session);
        }
        session.updated_label = format_relative_time_label(session.updated_at_ms, now_ms);
    }

    sessions.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.harness.code().cmp(b.harness.code()))
            .then_with(|| a.external_session_id.cmp(&b.external_session_id))
    });

    LocalSessionScanSummary {
        sessions,
        skipped_count,
        skipped_samples,
    }
}

fn compute_unimportable_reason(session: &DiscoveredLocalSession) -> Option<String> {
    if session.workspace_path.trim().is_empty() {
        return Some("缺少工作区路径，无法自动归属项目".to_string());
    }
    if session.message_count == 0 {
        return Some("无有效对话正文，暂不可导入".to_string());
    }
    None
}

/// Strictly read-only loader returning the normalized conversation [`TranscriptItem`] list
/// for one discovered external session prior to importing it into Workbench SQLite.
///
/// Enforces:
/// - non-empty workspace path
/// - cold-resume session identity & format checks (Codex session_id match; Pi v3 header + id + cwd match)
/// - non-empty valid conversation transcript (rejects 0-message placeholder imports).
pub fn load_local_session_transcript(
    item: &LocalSessionImportItem,
    roots: Option<&LocalSessionScanRoots>,
) -> Result<Vec<TranscriptItem>, String> {
    let expected_id = item.external_session_id.trim();
    if expected_id.is_empty() {
        return Err("外部会话 ID 不能为空".to_string());
    }
    let normalized_ws = normalize_local_workspace_path(&item.workspace_path);
    if normalized_ws.is_empty() {
        return Err("会话缺少有效工作区路径，无法自动归属项目".to_string());
    }

    let resolved = ResolvedLocalScanRoots::resolve(roots);
    let items = match item.harness {
        HarnessKind::Codex => {
            let path = item
                .source_path
                .as_deref()
                .map(PathBuf::from)
                .ok_or_else(|| format!("Codex 会话 {expected_id} 缺少源文件路径"))?;
            let parsed = parse_codex_jsonl_file(&path, true)?;
            if parsed.session_id != expected_id {
                return Err(format!(
                    "Codex 源文件会话 ID 不匹配（期望 {expected_id}，实际 {}）",
                    parsed.session_id
                ));
            }
            parsed.items
        }
        HarnessKind::Pi => {
            let path = item
                .source_path
                .as_deref()
                .map(PathBuf::from)
                .ok_or_else(|| format!("Pi 会话 {expected_id} 缺少源文件路径"))?;
            validate_regular_bounded_file(&path)?;
            // Reuse the exact Pi cold-resume header validator (v3 header + id + cwd match).
            let header = parse_and_validate_pi_session_header(&path, Some(&normalized_ws))
                .map_err(|e| format!("Pi 会话头校验失败：{e}"))?;
            if header.id != expected_id {
                return Err(format!(
                    "Pi 源文件会话 ID 不匹配（期望 {expected_id}，实际 {}）",
                    header.id
                ));
            }
            let parsed = parse_pi_jsonl_file(&path, true)?;
            parsed.items
        }
        HarnessKind::Agy => {
            if let Some(raw_source) = item
                .source_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                // Validate every path component beneath `agy_cli_root` is symlink-free and
                // matches the expected `brain/<id>/.system_generated/logs/transcript.jsonl`.
                let expected_path = validate_no_symlink_file_under(
                    &resolved.agy_cli_root,
                    &["brain", expected_id, ".system_generated", "logs", "transcript.jsonl"],
                )?;
                if Path::new(raw_source) != expected_path.as_path() {
                    return Err(format!(
                        "agy 源文件路径与预期脑区目录不匹配: {raw_source}"
                    ));
                }
                let parsed = parse_agy_transcript_file(&expected_path, expected_id, true)?;
                if !parsed.items.is_empty() {
                    parsed.items
                } else {
                    let db_path = resolved.agy_cli_root.join("conversation_summaries.db");
                    if db_path.is_file() {
                        read_agy_fts_fallback_items(&db_path, expected_id)?
                    } else {
                        Vec::new()
                    }
                }
            } else {
                // DB-only session (source_path == None): read strictly from `conversations_fts`,
                // never synthesize or trust an unverified disk path.
                let db_path = resolved.agy_cli_root.join("conversation_summaries.db");
                if db_path.is_file() {
                    read_agy_fts_fallback_items(&db_path, expected_id)?
                } else {
                    Vec::new()
                }
            }
        }
    };

    if items.is_empty() {
        return Err("会话没有可导入的有效对话正文（0 条消息）".to_string());
    }
    Ok(items)
}

fn push_skipped(
    skipped_count: &mut usize,
    skipped_samples: &mut Vec<String>,
    detail: impl Into<String>,
) {
    *skipped_count = skipped_count.saturating_add(1);
    if skipped_samples.len() < MAX_SKIPPED_SAMPLES {
        skipped_samples.push(detail.into());
    }
}

fn collect_jsonl_files_recursive(
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
    skipped_count: &mut usize,
    skipped_samples: &mut Vec<String>,
) {
    if depth > MAX_SCAN_DEPTH {
        push_skipped(
            skipped_count,
            skipped_samples,
            format!("目录层级超过上限 ({MAX_SCAN_DEPTH}): {}", dir.display()),
        );
        return;
    }
    let is_valid_dir = if depth == 0 {
        fs::metadata(dir).is_ok_and(|m| m.is_dir())
    } else {
        fs::symlink_metadata(dir)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    };
    if !is_valid_dir {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            push_skipped(
                skipped_count,
                skipped_samples,
                format!("跳过符号链接: {}", path.display()),
            );
            continue;
        }
        if ft.is_dir() {
            collect_jsonl_files_recursive(&path, depth + 1, out, skipped_count, skipped_samples);
        } else if ft.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            if meta.len() > MAX_SESSION_FILE_BYTES {
                push_skipped(
                    skipped_count,
                    skipped_samples,
                    format!(
                        "跳过超大文件 ({} MiB): {}",
                        meta.len() / (1024 * 1024),
                        path.display()
                    ),
                );
                continue;
            }
            out.push(path);
        }
    }
}

fn file_mtime_ms(path: &Path) -> Option<i64> {
    let meta = fs::symlink_metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(dur.as_millis() as i64)
}

fn sanitize_title(raw: &str, fallback: &str) -> String {
    let first_non_empty = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let collapsed: String = first_non_empty
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return fallback.to_string();
    }
    let char_count = collapsed.chars().count();
    if char_count <= MAX_TITLE_CHARS {
        collapsed
    } else {
        let truncated: String = collapsed.chars().take(MAX_TITLE_CHARS - 1).collect();
        format!("{truncated}…")
    }
}

fn short_id_title(prefix: &str, id: &str) -> String {
    let short: String = id.chars().take(8).collect();
    format!("{prefix} {short}")
}

// ============================================================================
// Codex scanner & parser
// ============================================================================

#[derive(Debug, Clone)]
struct CodexIndexEntry {
    thread_name: Option<String>,
    updated_at_ms: Option<i64>,
}

fn read_codex_session_index(codex_home: &Path) -> HashMap<String, CodexIndexEntry> {
    let mut map = HashMap::new();
    let index_path = codex_home.join("session_index.jsonl");
    if validate_regular_bounded_file(&index_path).is_err() {
        return map;
    }
    let Ok(file) = File::open(&index_path) else {
        return map;
    };
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    loop {
        let line = match read_bounded_line(&mut reader, &mut buf, MAX_JSONL_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(BoundedLineError::TooLong) => continue,
            Err(BoundedLineError::Io(_)) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(id) = val
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let thread_name = val
            .get("thread_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let updated_at_ms = val
            .get("updated_at")
            .and_then(Value::as_str)
            .and_then(parse_timestamp_to_ms);
        map.insert(
            id.to_string(),
            CodexIndexEntry {
                thread_name,
                updated_at_ms,
            },
        );
    }
    map
}

struct ParsedCodexSession {
    session_id: String,
    cwd: String,
    updated_at_ms: i64,
    model_id: Option<String>,
    thinking_level: Option<ThinkingLevel>,
    first_user_text: Option<String>,
    message_count: usize,
    items: Vec<TranscriptItem>,
}

fn scan_codex_sessions(
    codex_home: &Path,
    now_ms: i64,
    out: &mut Vec<DiscoveredLocalSession>,
    skipped_count: &mut usize,
    skipped_samples: &mut Vec<String>,
) {
    let Ok(root_meta) = fs::metadata(codex_home) else {
        return;
    };
    if !root_meta.is_dir() {
        return;
    }
    let index = read_codex_session_index(codex_home);
    let mut files = Vec::new();
    let sessions_dir = codex_home.join("sessions");
    collect_jsonl_files_recursive(&sessions_dir, 0, &mut files, skipped_count, skipped_samples);
    let archived_dir = codex_home.join("archived_sessions");
    collect_jsonl_files_recursive(&archived_dir, 0, &mut files, skipped_count, skipped_samples);

    let mut seen_ids = HashMap::<String, usize>::new();
    for path in files {
        match parse_codex_jsonl_file(&path, false) {
            Ok(parsed) => {
                if seen_ids.contains_key(&parsed.session_id) {
                    continue;
                }
                let index_entry = index.get(&parsed.session_id);
                let updated_at_ms = parsed
                    .updated_at_ms
                    .max(index_entry.and_then(|e| e.updated_at_ms).unwrap_or(0));
                let fallback_title = short_id_title("Codex 会话", &parsed.session_id);
                let title = index_entry
                    .and_then(|e| e.thread_name.as_deref())
                    .or(parsed.first_user_text.as_deref())
                    .map(|raw| sanitize_title(raw, &fallback_title))
                    .unwrap_or(fallback_title);
                seen_ids.insert(parsed.session_id.clone(), out.len());
                out.push(DiscoveredLocalSession {
                    harness: HarnessKind::Codex,
                    external_session_id: parsed.session_id,
                    title,
                    workspace_path: normalize_local_workspace_path(&parsed.cwd),
                    updated_at_ms: if updated_at_ms > 0 {
                        updated_at_ms
                    } else {
                        now_ms
                    },
                    updated_label: String::new(),
                    message_count: parsed.message_count,
                    source_path: Some(path.to_string_lossy().into_owned()),
                    model_id: parsed.model_id,
                    thinking_level: parsed.thinking_level,
                    already_imported: false,
                    existing_thread_id: None,
                    existing_thread_archived: false,
                    unimportable_reason: None,
                });
            }
            Err(reason) => {
                push_skipped(
                    skipped_count,
                    skipped_samples,
                    format!("Codex {}: {reason}", path.display()),
                );
            }
        }
    }
}

fn is_codex_injected_user_wrapper(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<environment_context>")
        || trimmed.starts_with("<permissions instructions>")
        || trimmed.starts_with("<collaboration_mode>")
        || trimmed.starts_with("# AGENTS.md instructions")
}

fn extract_codex_content_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for block in arr {
        if let Some(text) = block.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            parts.push(text);
        }
    }
    parts.join("\n")
}

fn parse_codex_effort(raw: &str) -> Option<ThinkingLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "minimal" | "off" => Some(ThinkingLevel::Off),
        "low" => Some(ThinkingLevel::Low),
        "medium" | "mid" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" | "extra_high" | "extra-high" => Some(ThinkingLevel::XHigh),
        "max" => Some(ThinkingLevel::Max),
        "ultra" => Some(ThinkingLevel::Ultra),
        _ => None,
    }
}

fn parse_codex_jsonl_file(path: &Path, collect_items: bool) -> Result<ParsedCodexSession, String> {
    validate_regular_bounded_file(path)?;
    let file = File::open(path).map_err(|e| format!("无法打开文件: {e}"))?;
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();

    let mut session_id: Option<String> = None;
    let mut cwd = String::new();
    let mut latest_ts_ms: i64 = 0;
    let mut model_id: Option<String> = None;
    let mut thinking_level: Option<ThinkingLevel> = None;
    let mut valid_json_lines = 0usize;

    // Lightweight metadata counters (avoid storing full transcripts when `collect_items == false`).
    let mut response_count = 0usize;
    let mut response_has_assistant = false;
    let mut response_first_user: Option<String> = None;
    let mut event_count = 0usize;
    let mut event_has_assistant = false;
    let mut event_first_user: Option<String> = None;
    let mut has_last_agent_fallback = false;

    // Populated only when `collect_items == true`.
    let mut response_msgs: Vec<(bool, String, String)> = Vec::new();
    let mut event_msgs: Vec<(bool, String, String)> = Vec::new();
    let mut last_agent_fallback: Option<(String, String)> = None;

    loop {
        let raw_line = match read_bounded_line(&mut reader, &mut line_buf, MAX_JSONL_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(err) => return Err(err.to_string()),
        };
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        valid_json_lines += 1;

        let ts_str = val
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(ts_ms) = parse_timestamp_to_ms(ts_str) {
            latest_ts_ms = latest_ts_ms.max(ts_ms);
        }

        let record_type = val.get("type").and_then(Value::as_str).unwrap_or_default();
        let payload = val.get("payload").and_then(Value::as_object);

        match record_type {
            "session_meta" => {
                if let Some(p) = payload {
                    if session_id.is_none() {
                        session_id = p
                            .get("id")
                            .or_else(|| p.get("session_id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                    }
                    if cwd.is_empty()
                        && let Some(c) = p
                            .get("cwd")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    {
                        cwd = c.to_string();
                    }
                    if let Some(ts_ms) = p
                        .get("timestamp")
                        .and_then(Value::as_str)
                        .and_then(parse_timestamp_to_ms)
                    {
                        latest_ts_ms = latest_ts_ms.max(ts_ms);
                    }
                }
            }
            "turn_context" => {
                if let Some(p) = payload {
                    if cwd.is_empty()
                        && let Some(c) = p
                            .get("cwd")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    {
                        cwd = c.to_string();
                    }
                    if let Some(m) = p
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        model_id = Some(m.to_string());
                    }
                    if let Some(effort) = p
                        .get("effort")
                        .and_then(Value::as_str)
                        .and_then(parse_codex_effort)
                    {
                        thinking_level = Some(effort);
                    }
                }
            }
            "response_item" => {
                if let Some(p) = payload {
                    let ptype = p.get("type").and_then(Value::as_str).unwrap_or_default();
                    if ptype == "message" {
                        let role = p.get("role").and_then(Value::as_str).unwrap_or_default();
                        match role {
                            "user" => {
                                let text = extract_codex_content_text(p.get("content"));
                                let trimmed_text = text.trim();
                                if !trimmed_text.is_empty()
                                    && !is_codex_injected_user_wrapper(trimmed_text)
                                {
                                    response_count += 1;
                                    if response_first_user.is_none() {
                                        response_first_user =
                                            Some(sanitize_title(trimmed_text, ""));
                                    }
                                    if collect_items {
                                        response_msgs.push((
                                            true,
                                            trimmed_text.to_string(),
                                            format_short_time_label(ts_str),
                                        ));
                                    }
                                }
                            }
                            "assistant" => {
                                let text = extract_codex_content_text(p.get("content"));
                                let trimmed_text = text.trim();
                                if !trimmed_text.is_empty() {
                                    response_count += 1;
                                    response_has_assistant = true;
                                    if collect_items {
                                        response_msgs.push((
                                            false,
                                            trimmed_text.to_string(),
                                            format_short_time_label(ts_str),
                                        ));
                                    }
                                }
                            }
                            _ => {}
                        }
                    } else if ptype == "configuration_update"
                        && let Some(effort) = p
                            .get("reasoning")
                            .and_then(|r| r.get("effort"))
                            .and_then(Value::as_str)
                            .and_then(parse_codex_effort)
                    {
                        thinking_level = Some(effort);
                    }
                }
            }
            "event_msg" => {
                if let Some(p) = payload {
                    let ptype = p.get("type").and_then(Value::as_str).unwrap_or_default();
                    match ptype {
                        "thread_settings_applied" => {
                            if let Some(m) = p
                                .get("thread_settings")
                                .and_then(|ts| ts.get("model"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                model_id = Some(m.to_string());
                            }
                            if session_id.is_none() {
                                session_id = p
                                    .get("thread_id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string);
                            }
                        }
                        "user_message" => {
                            let text = p
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .trim();
                            if !text.is_empty() && !is_codex_injected_user_wrapper(text) {
                                event_count += 1;
                                if event_first_user.is_none() {
                                    event_first_user = Some(sanitize_title(text, ""));
                                }
                                if collect_items && response_count == 0 {
                                    event_msgs.push((
                                        true,
                                        text.to_string(),
                                        format_short_time_label(ts_str),
                                    ));
                                }
                            }
                        }
                        "agent_message" => {
                            let text = p
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .trim();
                            if !text.is_empty() {
                                event_count += 1;
                                event_has_assistant = true;
                                if collect_items && response_count == 0 {
                                    event_msgs.push((
                                        false,
                                        text.to_string(),
                                        format_short_time_label(ts_str),
                                    ));
                                }
                            }
                        }
                        "task_complete" => {
                            if let Some(msg) = p
                                .get("last_agent_message")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                has_last_agent_fallback = true;
                                if collect_items {
                                    last_agent_fallback =
                                        Some((msg.to_string(), format_short_time_label(ts_str)));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if valid_json_lines == 0 {
        return Err("文件为空或非合法 JSONL".to_string());
    }
    let session_id = session_id.ok_or_else(|| "缺少 session_meta.id".to_string())?;

    let use_response = response_count > 0;
    let mut message_count = if use_response {
        response_count
    } else {
        event_count
    };
    let has_assistant = if use_response {
        response_has_assistant
    } else {
        event_has_assistant
    };
    if !has_assistant && has_last_agent_fallback {
        message_count += 1;
    }

    let first_user_text = if use_response {
        response_first_user
    } else {
        event_first_user
    }
    .filter(|s| !s.is_empty());

    let updated_at_ms = if latest_ts_ms > 0 {
        latest_ts_ms
    } else {
        file_mtime_ms(path).unwrap_or(0)
    };

    let items = if collect_items {
        let mut chosen_msgs = if use_response {
            response_msgs
        } else {
            event_msgs
        };
        if !has_assistant && let Some((text, ts_label)) = last_agent_fallback {
            chosen_msgs.push((false, text, ts_label));
        }
        chosen_msgs
            .into_iter()
            .enumerate()
            .map(|(idx, (is_user, content, ts))| {
                let item_id = format!("imp-codex-{}-{idx}", short_key(&session_id));
                if is_user {
                    TranscriptItem::user(item_id, content, ts)
                } else {
                    TranscriptItem::assistant(item_id, content, ts, false)
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(ParsedCodexSession {
        session_id,
        cwd,
        updated_at_ms,
        model_id,
        thinking_level,
        first_user_text,
        message_count,
        items,
    })
}

// ============================================================================
// Antigravity (`agy`) scanner & parser
// ============================================================================

#[derive(Debug, Clone)]
struct AgyDbSummaryRow {
    conversation_id: String,
    title: String,
    preview: String,
    last_modified_ms: i64,
    workspace_path: String,
    fts_message_count: usize,
}

fn read_agy_db_summaries(
    db_path: &Path,
    skipped_count: &mut usize,
    skipped_samples: &mut Vec<String>,
) -> HashMap<String, AgyDbSummaryRow> {
    let mut map = HashMap::new();
    let Ok(meta) = fs::symlink_metadata(db_path) else {
        return map;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return map;
    }

    let snapshot = match ReadOnlySqliteSnapshot::open(db_path) {
        Ok(s) => s,
        Err(e) => {
            push_skipped(
                skipped_count,
                skipped_samples,
                format!("agy DB {}: {e}", db_path.display()),
            );
            return map;
        }
    };
    let conn = snapshot.conn();

    // Count real non-empty text chunks in `conversations_fts` (if present) so DB-only entries
    // report true importable message counts rather than raw `step_count`.
    let mut fts_counts = HashMap::<String, usize>::new();
    if let Ok(mut fts_stmt) = conn.prepare(
        "SELECT conversation_id,
                SUM(CASE WHEN TRIM(COALESCE(user_body, '')) != '' THEN 1 ELSE 0 END) +
                SUM(CASE WHEN TRIM(COALESCE(agent_body, '')) != '' THEN 1 ELSE 0 END)
         FROM conversations_fts
         WHERE chunk_index >= 0
         GROUP BY conversation_id",
    ) && let Ok(fts_rows) = fts_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as usize,
        ))
    }) {
        for (cid, cnt) in fts_rows.flatten() {
            fts_counts.insert(cid, cnt);
        }
    }

    let mut stmt = match conn.prepare(
        "SELECT conversation_id, title, preview, last_modified_time, workspace_uris
         FROM conversation_summaries",
    ) {
        Ok(s) => s,
        Err(e) => {
            push_skipped(
                skipped_count,
                skipped_samples,
                format!("agy DB 查询失败: {e}"),
            );
            return map;
        }
    };
    let rows = match stmt.query_map([], |row| {
        let conversation_id: String = row.get(0)?;
        let title: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
        let preview: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
        let last_modified_raw: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
        let workspace_uris: String = row.get::<_, Option<String>>(4)?.unwrap_or_default();
        Ok((
            conversation_id,
            title,
            preview,
            last_modified_raw,
            workspace_uris,
        ))
    }) {
        Ok(r) => r,
        Err(e) => {
            push_skipped(
                skipped_count,
                skipped_samples,
                format!("agy DB 读取失败: {e}"),
            );
            return map;
        }
    };

    for row_res in rows {
        let Ok((conversation_id, title, preview, last_modified_raw, workspace_uris)) = row_res
        else {
            continue;
        };
        let cid = conversation_id.trim();
        if cid.is_empty() {
            continue;
        }
        let last_modified_ms = parse_timestamp_to_ms(&last_modified_raw).unwrap_or(0);
        let workspace_path = parse_agy_workspace_uris(&workspace_uris);
        let fts_message_count = fts_counts.get(cid).copied().unwrap_or(0);
        map.insert(
            cid.to_string(),
            AgyDbSummaryRow {
                conversation_id: cid.to_string(),
                title: title.trim().to_string(),
                preview: preview.trim().to_string(),
                last_modified_ms,
                workspace_path,
                fts_message_count,
            },
        );
    }
    map
}

fn parse_agy_workspace_uris(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(trimmed) {
        for entry in arr {
            if let Some(uri) = entry.as_str() {
                let path = decode_file_uri_to_local_path(uri);
                if !path.is_empty() {
                    return normalize_local_workspace_path(&path);
                }
            }
        }
    }
    let direct = decode_file_uri_to_local_path(trimmed);
    normalize_local_workspace_path(&direct)
}

fn decode_file_uri_to_local_path(uri: &str) -> String {
    let trimmed = uri.trim();
    let without_scheme = if let Some(rest) = trimmed.strip_prefix("file://") {
        if let Some(after_local) = rest.strip_prefix("localhost/") {
            format!("/{after_local}")
        } else {
            rest.to_string()
        }
    } else if trimmed.starts_with('/') || trimmed.chars().nth(1) == Some(':') {
        trimmed.to_string()
    } else {
        return String::new();
    };

    let decoded = percent_decode_utf8(&without_scheme);
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        decoded[1..].to_string()
    } else {
        decoded
    }
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// Allow a full 8 MiB reply plus JSON framing. The full log itself can be much
// larger than the compact session, so stream it and retain only requested fields.
const MAX_AGY_FULL_LINE_BYTES: usize = 12 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    static AGY_FULL_OPEN_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(serde::Deserialize)]
struct AgyFullStep {
    step_index: u64,
    content: Option<String>,
    thinking: Option<String>,
    error: Option<String>,
}

fn agy_field_truncated(entry: &Value, field: &str) -> bool {
    entry
        .get("truncated_fields")
        .and_then(Value::as_array)
        .is_some_and(|fields| fields.iter().any(|f| f.as_str() == Some(field)))
}

/// Only the compact log determines step order, type and status. Never replace
/// an intact field, or use a synthetic message sequence as a step index.
pub(super) fn hydrate_agy_steps<'a>(path: &Path, entries: impl Iterator<Item = &'a mut Value>) {
    let mut pending = HashMap::new();
    for entry in entries {
        if let Some(step) = entry.get("step_index").and_then(Value::as_u64)
            && (agy_field_truncated(entry, "content")
                || (entry["type"] == "PLANNER_RESPONSE" && agy_field_truncated(entry, "thinking"))
                || (entry["type"] == "ERROR_MESSAGE" && agy_field_truncated(entry, "error")))
        {
            pending.insert(step, entry);
        }
    }
    if pending.is_empty() {
        return;
    }

    let full_path = path.with_file_name("transcript_full.jsonl");
    if !fs::symlink_metadata(&full_path).is_ok_and(|meta| meta.is_file()) {
        return;
    }
    #[cfg(test)]
    AGY_FULL_OPEN_ATTEMPTS.with(|n| n.set(n.get() + 1));
    let Ok(file) = File::open(full_path) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    while !pending.is_empty() {
        let line = match read_bounded_line(&mut reader, &mut buf, MAX_AGY_FULL_LINE_BYTES) {
            Ok(Some(line)) => line,
            Err(BoundedLineError::TooLong) => continue,
            Ok(None) | Err(BoundedLineError::Io(_)) => break,
        };
        let Ok(full) = serde_json::from_str::<AgyFullStep>(&line) else {
            continue;
        };
        let Some(entry) = pending.remove(&full.step_index) else {
            continue;
        };
        for (key, value) in [
            ("content", full.content),
            ("thinking", full.thinking),
            ("error", full.error),
        ] {
            if let Some(text) = value
                && !text.trim().is_empty()
                && agy_field_truncated(entry, key)
            {
                entry[key] = Value::String(text);
            }
        }
    }
}

struct ParsedAgyTranscript {
    updated_at_ms: i64,
    model_id: Option<String>,
    first_user_text: Option<String>,
    message_count: usize,
    items: Vec<TranscriptItem>,
}

fn strip_user_request_tags(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<USER_REQUEST>")
        .and_then(|s| s.strip_suffix("</USER_REQUEST>"))
    {
        inner.trim()
    } else {
        trimmed
    }
}

pub(super) fn agy_transcript_text<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    let raw = entry.get(key)?.as_str()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Keep the original whitespace of restored text, including code indentation.
    Some(if agy_field_truncated(entry, key) {
        raw
    } else {
        trimmed
    })
}

fn agy_message_text(entry: &Value) -> &str {
    let key = if entry["type"] == "ERROR_MESSAGE" && entry.get("content").is_none() {
        "error"
    } else {
        "content"
    };
    agy_transcript_text(entry, key).unwrap_or_default()
}

fn parse_agy_transcript_file(
    path: &Path,
    conversation_id: &str,
    collect_items: bool,
) -> Result<ParsedAgyTranscript, String> {
    validate_regular_bounded_file(path)?;
    let file = File::open(path).map_err(|e| format!("无法打开文件: {e}"))?;
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();

    let mut valid_json_lines = 0usize;
    let mut latest_ts_ms: i64 = 0;
    let mut model_id: Option<String> = None;
    let mut messages = Vec::new();
    let mut message_count = 0usize;

    loop {
        let raw_line = match read_bounded_line(&mut reader, &mut line_buf, MAX_JSONL_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(err) => return Err(err.to_string()),
        };
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        valid_json_lines += 1;

        let ts_str = val
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(ts_ms) = parse_timestamp_to_ms(ts_str) {
            latest_ts_ms = latest_ts_ms.max(ts_ms);
        }
        if let Some(m) = val
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            model_id = Some(m.to_string());
        }

        let is_user = match val["type"].as_str() {
            Some("USER_INPUT") => true,
            Some("PLANNER_RESPONSE" | "ERROR_MESSAGE") => false,
            _ => continue,
        };
        let text = agy_message_text(&val);
        if text.is_empty() || (is_user && strip_user_request_tags(text).is_empty()) {
            // A tool step can have thinking without an assistant message.
            if collect_items
                && val["type"] == "PLANNER_RESPONSE"
                && agy_transcript_text(&val, "thinking").is_some()
            {
                messages.push(val);
            }
            continue;
        }
        message_count += 1;
        // Discovery only consumes the first user message for its fallback title.
        if collect_items || (is_user && messages.is_empty()) {
            messages.push(val);
        }
    }

    // Thinking cards alone must not suppress the conversation's FTS fallback.
    if message_count == 0 {
        messages.clear();
    }
    hydrate_agy_steps(path, messages.iter_mut());
    let mut first_user_text = None;
    let mut items = Vec::new();
    for (seq, val) in messages.into_iter().enumerate() {
        let step_idx = val["step_index"].as_i64().unwrap_or(seq as i64);
        let ts = format_short_time_label(val["created_at"].as_str().unwrap_or_default());
        let text = agy_message_text(&val);
        let item_id = |kind| {
            format!(
                "imp-agy-{}-{kind}-{step_idx}-{seq}",
                short_key(conversation_id)
            )
        };
        match val["type"].as_str() {
            Some("USER_INPUT") => {
                let content = strip_user_request_tags(text);
                if first_user_text.is_none() {
                    first_user_text = Some(sanitize_title(content, ""));
                }
                if collect_items {
                    items.push(TranscriptItem::user(item_id("u"), content, ts));
                }
            }
            Some("PLANNER_RESPONSE") => {
                if let Some(thought) = agy_transcript_text(&val, "thinking") {
                    items.push(TranscriptItem::tool_call(ToolCallRecord {
                        id: item_id("thinking"),
                        category: ToolCategory::Agent,
                        tool_name: "reasoning".to_string(),
                        summary: "agy 思考".to_string(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(thought.lines().count()),
                        duration_ms: None,
                        payload: ToolPayload::Text {
                            detail: thought.to_string(),
                        },
                        expanded: false,
                    }));
                }
                if !text.is_empty() {
                    items.push(TranscriptItem::assistant(item_id("a"), text, ts, false));
                }
            }
            Some("ERROR_MESSAGE") => {
                items.push(TranscriptItem::system_notice(item_id("e"), text, ts));
            }
            _ => {}
        }
    }

    if valid_json_lines == 0 {
        return Err("transcript.jsonl 为空或非合法 JSONL".to_string());
    }

    let updated_at_ms = if latest_ts_ms > 0 {
        latest_ts_ms
    } else {
        file_mtime_ms(path).unwrap_or(0)
    };

    Ok(ParsedAgyTranscript {
        updated_at_ms,
        model_id,
        first_user_text: first_user_text.filter(|s| !s.is_empty()),
        message_count,
        items,
    })
}

fn read_agy_fts_fallback_items(
    db_path: &Path,
    conversation_id: &str,
) -> Result<Vec<TranscriptItem>, String> {
    let snapshot = ReadOnlySqliteSnapshot::open(db_path)?;
    let conn = snapshot.conn();
    let mut stmt = conn
        .prepare(
            "SELECT chunk_index, user_body, agent_body
             FROM conversations_fts
             WHERE conversation_id = ?1 AND chunk_index >= 0
             ORDER BY chunk_index ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([conversation_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut items = Vec::new();
    for (seq, row) in rows.flatten().enumerate() {
        let (chunk_ix, user_body, agent_body) = row;
        let u = user_body.trim();
        if !u.is_empty() {
            items.push(TranscriptItem::user(
                format!("imp-agy-{}-ftsu-{chunk_ix}-{seq}", short_key(conversation_id)),
                u,
                "",
            ));
        }
        let a = agent_body.trim();
        if !a.is_empty() {
            items.push(TranscriptItem::assistant(
                format!("imp-agy-{}-ftsa-{chunk_ix}-{seq}", short_key(conversation_id)),
                a,
                "",
                false,
            ));
        }
    }
    Ok(items)
}

fn scan_agy_sessions(
    agy_cli_root: &Path,
    now_ms: i64,
    out: &mut Vec<DiscoveredLocalSession>,
    skipped_count: &mut usize,
    skipped_samples: &mut Vec<String>,
) {
    let Ok(root_meta) = fs::metadata(agy_cli_root) else {
        return;
    };
    if !root_meta.is_dir() {
        return;
    }

    let db_path = agy_cli_root.join("conversation_summaries.db");
    let mut db_rows = read_agy_db_summaries(&db_path, skipped_count, skipped_samples);

    let brain_dir = agy_cli_root.join("brain");
    if let Ok(bmeta) = fs::symlink_metadata(&brain_dir)
        && !bmeta.file_type().is_symlink()
        && bmeta.file_type().is_dir()
        && let Ok(entries) = fs::read_dir(&brain_dir)
    {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                fs::symlink_metadata(p)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
            })
            .collect();
        dirs.sort();

        for conv_dir in dirs {
            let Some(conv_id) = conv_dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let rel = [
                "brain",
                conv_id,
                ".system_generated",
                "logs",
                "transcript.jsonl",
            ];
            let candidate_path = conv_dir
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            // Check every intermediate component against symlink traversal; only silently ignore
            // when the transcript path genuinely does not exist.
            let transcript_path = match validate_no_symlink_file_under(agy_cli_root, &rel) {
                Ok(p) => p,
                Err(reason) => {
                    // Distinguish missing transcript (valid DB-only conversation) from symlink/oversize hazard.
                    let sys_gen = conv_dir.join(".system_generated");
                    let logs_dir = sys_gen.join("logs");
                    let has_symlink_hazard = fs::symlink_metadata(&sys_gen)
                        .is_ok_and(|m| m.file_type().is_symlink())
                        || fs::symlink_metadata(&logs_dir)
                            .is_ok_and(|m| m.file_type().is_symlink())
                        || fs::symlink_metadata(&candidate_path).is_ok();
                    if has_symlink_hazard {
                        let _ = db_rows.remove(conv_id);
                        push_skipped(
                            skipped_count,
                            skipped_samples,
                            format!("agy {}: {reason}", candidate_path.display()),
                        );
                    }
                    continue;
                }
            };
            let db_summary = db_rows.remove(conv_id);
            match parse_agy_transcript_file(&transcript_path, conv_id, false) {
                Ok(parsed) => {
                    let fallback_title = short_id_title("agy 会话", conv_id);
                    let raw_title = db_summary
                        .as_ref()
                        .map(|d| d.title.as_str())
                        .filter(|t| !t.is_empty())
                        .or(parsed.first_user_text.as_deref())
                        .or_else(|| {
                            db_summary
                                .as_ref()
                                .map(|d| d.preview.as_str())
                                .filter(|p| !p.is_empty())
                        });
                    let title = raw_title
                        .map(|r| sanitize_title(r, &fallback_title))
                        .unwrap_or(fallback_title);
                    let workspace_path = db_summary
                        .as_ref()
                        .map(|d| d.workspace_path.clone())
                        .unwrap_or_default();
                    let updated_at_ms = parsed
                        .updated_at_ms
                        .max(db_summary.as_ref().map(|d| d.last_modified_ms).unwrap_or(0));
                    let effective_msg_count = if parsed.message_count > 0 {
                        parsed.message_count
                    } else {
                        db_summary.as_ref().map(|d| d.fts_message_count).unwrap_or(0)
                    };
                    out.push(DiscoveredLocalSession {
                        harness: HarnessKind::Agy,
                        external_session_id: conv_id.to_string(),
                        title,
                        workspace_path,
                        updated_at_ms: if updated_at_ms > 0 {
                            updated_at_ms
                        } else {
                            now_ms
                        },
                        updated_label: String::new(),
                        message_count: effective_msg_count,
                        source_path: Some(transcript_path.to_string_lossy().into_owned()),
                        model_id: parsed.model_id,
                        thinking_level: None,
                        already_imported: false,
                        existing_thread_id: None,
                        existing_thread_archived: false,
                        unimportable_reason: None,
                    });
                }
                Err(reason) => {
                    push_skipped(
                        skipped_count,
                        skipped_samples,
                        format!("agy {}: {reason}", transcript_path.display()),
                    );
                }
            }
        }
    }

    // Remaining summaries in `conversation_summaries.db` without a `brain/<id>/.../transcript.jsonl`:
    // report only verified non-empty FTS text count (`fts_message_count`) rather than raw `step_count`.
    for (_, row) in db_rows {
        let fallback_title = short_id_title("agy 会话", &row.conversation_id);
        let raw_title = if !row.title.is_empty() {
            row.title.as_str()
        } else {
            row.preview.as_str()
        };
        let title = sanitize_title(raw_title, &fallback_title);
        out.push(DiscoveredLocalSession {
            harness: HarnessKind::Agy,
            external_session_id: row.conversation_id,
            title,
            workspace_path: row.workspace_path,
            updated_at_ms: if row.last_modified_ms > 0 {
                row.last_modified_ms
            } else {
                now_ms
            },
            updated_label: String::new(),
            message_count: row.fts_message_count,
            source_path: None,
            model_id: None,
            thinking_level: None,
            already_imported: false,
            existing_thread_id: None,
            existing_thread_archived: false,
            unimportable_reason: None,
        });
    }
}

// ============================================================================
// Pi scanner & parser
// ============================================================================

struct ParsedPiSession {
    session_id: String,
    cwd: String,
    updated_at_ms: i64,
    model_id: Option<String>,
    thinking_level: Option<ThinkingLevel>,
    first_user_text: Option<String>,
    message_count: usize,
    items: Vec<TranscriptItem>,
}

fn scan_pi_sessions(
    pi_sessions_dir: &Path,
    now_ms: i64,
    out: &mut Vec<DiscoveredLocalSession>,
    skipped_count: &mut usize,
    skipped_samples: &mut Vec<String>,
) {
    let mut files = Vec::new();
    collect_jsonl_files_recursive(pi_sessions_dir, 0, &mut files, skipped_count, skipped_samples);

    let mut seen_ids = HashMap::<String, usize>::new();
    for path in files {
        match parse_pi_jsonl_file(&path, false) {
            Ok(parsed) => {
                if seen_ids.contains_key(&parsed.session_id) {
                    continue;
                }
                let fallback_title = short_id_title("Pi 会话", &parsed.session_id);
                let title = parsed
                    .first_user_text
                    .as_deref()
                    .map(|raw| sanitize_title(raw, &fallback_title))
                    .unwrap_or(fallback_title);
                seen_ids.insert(parsed.session_id.clone(), out.len());
                out.push(DiscoveredLocalSession {
                    harness: HarnessKind::Pi,
                    external_session_id: parsed.session_id,
                    title,
                    workspace_path: normalize_local_workspace_path(&parsed.cwd),
                    updated_at_ms: if parsed.updated_at_ms > 0 {
                        parsed.updated_at_ms
                    } else {
                        now_ms
                    },
                    updated_label: String::new(),
                    message_count: parsed.message_count,
                    source_path: Some(path.to_string_lossy().into_owned()),
                    model_id: parsed.model_id,
                    thinking_level: parsed.thinking_level,
                    already_imported: false,
                    existing_thread_id: None,
                    existing_thread_archived: false,
                    unimportable_reason: None,
                });
            }
            Err(reason) => {
                push_skipped(
                    skipped_count,
                    skipped_samples,
                    format!("Pi {}: {reason}", path.display()),
                );
            }
        }
    }
}

fn extract_pi_message_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for block in arr {
        if block.get("type").and_then(Value::as_str) == Some("text")
            && let Some(text) = block.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            parts.push(text);
        }
    }
    parts.join("\n")
}

fn parse_pi_jsonl_file(path: &Path, collect_items: bool) -> Result<ParsedPiSession, String> {
    validate_regular_bounded_file(path)?;
    // Enforce the exact same first-line JSONL v3 header rules as `harness/pi.rs` cold resume.
    let header = parse_and_validate_pi_session_header(path, None)
        .map_err(|e| format!("Pi JSONL v3 头校验失败: {e}"))?;

    let file = File::open(path).map_err(|e| format!("无法打开文件: {e}"))?;
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();

    let session_id = header.id;
    let cwd = header.cwd;
    let mut latest_ts_ms: i64 = header
        .timestamp
        .as_deref()
        .and_then(parse_timestamp_to_ms)
        .unwrap_or(0);
    let mut model_id: Option<String> = None;
    let mut thinking_level: Option<ThinkingLevel> = None;
    let mut first_user_text: Option<String> = None;
    let mut message_count = 0usize;
    let mut items = Vec::new();

    loop {
        let raw_line = match read_bounded_line(&mut reader, &mut line_buf, MAX_JSONL_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(err) => return Err(err.to_string()),
        };
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let ts_str = val
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(ts_ms) = parse_timestamp_to_ms(ts_str) {
            latest_ts_ms = latest_ts_ms.max(ts_ms);
        }

        let record_type = val.get("type").and_then(Value::as_str).unwrap_or_default();
        match record_type {
            "model_change" => {
                let provider = val
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                let mid = val
                    .get("modelId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                if !mid.is_empty() {
                    model_id = Some(if !provider.is_empty() {
                        format!("{provider}/{mid}")
                    } else {
                        mid.to_string()
                    });
                }
            }
            "thinking_level_change" => {
                if let Some(level) = val
                    .get("thinkingLevel")
                    .and_then(Value::as_str)
                    .and_then(thinking_level_from_pi)
                {
                    thinking_level = Some(level);
                }
            }
            "message" => {
                let Some(msg) = val.get("message").and_then(Value::as_object) else {
                    continue;
                };
                let role = msg.get("role").and_then(Value::as_str).unwrap_or_default();
                let entry_id = val.get("id").and_then(Value::as_str).unwrap_or_default();
                match role {
                    "user" => {
                        let text = extract_pi_message_text(msg.get("content"));
                        let trimmed_text = text.trim();
                        if !trimmed_text.is_empty() {
                            if first_user_text.is_none() {
                                first_user_text = Some(sanitize_title(trimmed_text, ""));
                            }
                            let idx = message_count;
                            message_count += 1;
                            if collect_items {
                                let suffix = if entry_id.is_empty() {
                                    idx.to_string()
                                } else {
                                    format!("{entry_id}-{idx}")
                                };
                                items.push(TranscriptItem::user(
                                    format!("imp-pi-{}-u-{suffix}", short_key(&session_id)),
                                    trimmed_text,
                                    format_short_time_label(ts_str),
                                ));
                            }
                        }
                    }
                    "assistant" => {
                        let text = extract_pi_message_text(msg.get("content"));
                        let trimmed_text = text.trim();
                        if !trimmed_text.is_empty() {
                            let idx = message_count;
                            message_count += 1;
                            if collect_items {
                                let suffix = if entry_id.is_empty() {
                                    idx.to_string()
                                } else {
                                    format!("{entry_id}-{idx}")
                                };
                                items.push(TranscriptItem::assistant(
                                    format!("imp-pi-{}-a-{suffix}", short_key(&session_id)),
                                    trimmed_text,
                                    format_short_time_label(ts_str),
                                    false,
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    let updated_at_ms = if latest_ts_ms > 0 {
        latest_ts_ms
    } else {
        file_mtime_ms(path).unwrap_or(0)
    };

    Ok(ParsedPiSession {
        session_id,
        cwd,
        updated_at_ms,
        model_id,
        thinking_level,
        first_user_text: first_user_text.filter(|s| !s.is_empty()),
        message_count,
        items,
    })
}

fn short_key(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect()
}

// ============================================================================
// Dependency-free UTF-8-safe RFC3339 / SQLite datetime parser
// ============================================================================

/// Extracts a concise `HH:MM` label from an ISO-8601 / SQLite timestamp string safely.
fn format_short_time_label(ts: &str) -> String {
    let trimmed = ts.trim();
    let time_part = trimmed
        .split_once('T')
        .or_else(|| trimmed.split_once(' '))
        .map(|(_, t)| t)
        .unwrap_or("");
    if let Some(prefix) = time_part.get(0..5)
        && prefix.is_ascii()
        && prefix.as_bytes()[2] == b':'
        && prefix.as_bytes()[0].is_ascii_digit()
        && prefix.as_bytes()[1].is_ascii_digit()
        && prefix.as_bytes()[3].is_ascii_digit()
        && prefix.as_bytes()[4].is_ascii_digit()
    {
        prefix.to_string()
    } else {
        String::new()
    }
}

/// Parses RFC3339 / ISO-8601 / SQLite datetime strings (e.g.
/// `2026-12-19T03:24:28.401Z`, `2026-12-05 13:44:58.59100388+00:00`,
/// `2026-12-19T11:24:28+08:00`) into Unix epoch milliseconds.
///
/// Strictly UTF-8 safe: never indexes multi-byte boundaries.
pub fn parse_timestamp_to_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let head = s.get(0..19)?;
    if !head.is_ascii() {
        return None;
    }
    let bytes = head.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = head.get(0..4)?.parse().ok()?;
    let month: u32 = head.get(5..7)?.parse().ok()?;
    let day: u32 = head.get(8..10)?.parse().ok()?;
    let hour: i64 = head.get(11..13)?.parse().ok()?;
    let minute: i64 = head.get(14..16)?.parse().ok()?;
    let second: i64 = head.get(17..19)?.parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut rest = s.get(19..)?;
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        let frac = after_dot.get(..digits_len)?;
        if !frac.is_empty() {
            let mut m = 0i64;
            for (idx, b) in frac.bytes().take(3).enumerate() {
                let d = (b - b'0') as i64;
                let weight = match idx {
                    0 => 100,
                    1 => 10,
                    _ => 1,
                };
                m += d * weight;
            }
            millis = m;
        }
        rest = after_dot.get(digits_len..)?;
    }

    let mut tz_offset_secs: i64 = 0;
    let rest_trimmed = rest.trim();
    if !rest_trimmed.is_empty() && rest_trimmed != "Z" && rest_trimmed != "z" {
        let sign = match rest_trimmed.as_bytes().first().copied() {
            Some(b'+') => 1i64,
            Some(b'-') => -1i64,
            _ => 0i64,
        };
        if sign != 0 {
            let tz = rest_trimmed.get(1..)?;
            let (tz_h, tz_m) = if let Some(five) = tz.get(0..5)
                && five.is_ascii()
                && five.as_bytes()[2] == b':'
            {
                (
                    five.get(0..2)?.parse::<i64>().ok()?,
                    five.get(3..5)?.parse::<i64>().ok()?,
                )
            } else if let Some(four) = tz.get(0..4)
                && four.is_ascii()
            {
                (
                    four.get(0..2)?.parse::<i64>().ok()?,
                    four.get(2..4)?.parse::<i64>().ok()?,
                )
            } else {
                return None;
            };
            tz_offset_secs = sign * (tz_h * 3600 + tz_m * 60);
        }
    }

    let days = days_from_civil(year, month as i64, day as i64);
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second - tz_offset_secs;
    Some(secs * 1000 + millis)
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CoreEvent, CoreRuntime, CoreRuntimeConfig, UiCommand};
    use crate::store::WorkbenchDb;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(tag: &str) -> Self {
            let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "workbench_wo006_{tag}_{}_{}_{}",
                std::process::id(),
                ts,
                n
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, content).expect("write fixture file");
    }

    #[test]
    fn agy_import_restores_marked_fields_by_step_and_keeps_compact_order() {
        let dir = TempTestDir::new("agy-full");
        let path = dir.path.join("transcript.jsonl");
        write_file(
            &path,
            concat!(
                r#"{"step_index":0,"type":"USER_INPUT","content":"cut","truncated_fields":["content"]}"#,
                "\n",
                r#"{"step_index":2,"type":"PLANNER_RESPONSE","content":"cut","thinking":"cut","truncated_fields":["content","thinking"]}"#,
                "\n",
                r#"{"step_index":4,"type":"PLANNER_RESPONSE","content":"unchanged","truncated_fields":["tool_calls"]}"#,
                "\n",
                r#"{"step_index":5,"type":"PLANNER_RESPONSE","content":"fallback","truncated_fields":["content"]}"#,
                "\n",
                r#"{"step_index":6,"type":"PLANNER_RESPONSE","content":"last","thinking":"cut","truncated_fields":["thinking"]}"#,
                "\n",
                r#"{"step_index":7,"type":"PLANNER_RESPONSE","thinking":"cut","truncated_fields":["thinking"]}"#,
            ),
        );
        let answer = "完整回复".repeat(1024);
        let thought = "完整思考".repeat(1024);
        let full = serde_json::json!({"step_index":2,"content":answer,"thinking":thought});
        write_file(
            &path.with_file_name("transcript_full.jsonl"),
            &[
                r#"{"step_index":7,"thinking":"独立思考"}"#,
                r#"{"step_index":6,"content":"ignore","thinking":"第二段思考"}"#,
                r#"{"step_index":4,"content":"ignore"}"#,
                &full.to_string(),
                r#"{"step_index":0,"content":"<USER_REQUEST>提问</USER_REQUEST>"}"#,
            ]
            .join("\n"),
        );
        let scan = parse_agy_transcript_file(&path, "conv", false).unwrap();
        assert_eq!(scan.first_user_text.as_deref(), Some("提问"));
        assert_eq!(scan.message_count, 5);
        assert!(scan.items.is_empty());
        AGY_FULL_OPEN_ATTEMPTS.set(0);
        let items = parse_agy_transcript_file(&path, "conv", true)
            .unwrap()
            .items;
        assert_eq!(AGY_FULL_OPEN_ATTEMPTS.get(), 1);
        assert_eq!(items.len(), 8);
        assert_eq!(items[0].copyable_message_text(), Some("提问"));
        for (index, expected) in [(1, thought.as_str()), (5, "第二段思考"), (7, "独立思考")]
        {
            let TranscriptItem::ToolCall(ToolCallRecord {
                payload: ToolPayload::Text { detail },
                ..
            }) = &items[index]
            else {
                panic!("expected a reasoning card at {index}");
            };
            assert_eq!(detail, expected);
        }
        assert_eq!(items[2].copyable_message_text(), Some(answer.as_str()));
        assert_eq!(items[3].copyable_message_text(), Some("unchanged"));
        assert_eq!(items[4].copyable_message_text(), Some("fallback"));
        assert_eq!(items[6].copyable_message_text(), Some("last"));
    }

    #[test]
    fn agy_import_skips_full_log_without_truncated_message_fields() {
        let dir = TempTestDir::new("agy-compact");
        let path = dir.path.join("transcript.jsonl");
        write_file(
            &path,
            concat!(
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"plain"}"#,
                "\n",
                r#"{"step_index":2,"type":"PLANNER_RESPONSE","content":"kept","truncated_fields":["tool_calls"]}"#,
            ),
        );
        write_file(
            &path.with_file_name("transcript_full.jsonl"),
            r#"{"step_index":1,"content":"wrong"}"#,
        );
        AGY_FULL_OPEN_ATTEMPTS.set(0);
        let parsed = parse_agy_transcript_file(&path, "conv", true).unwrap();
        assert_eq!(AGY_FULL_OPEN_ATTEMPTS.get(), 0);
        assert_eq!(parsed.items[0].copyable_message_text(), Some("plain"));
        assert_eq!(parsed.items[1].copyable_message_text(), Some("kept"));
    }

    #[test]
    fn agy_full_log_skips_oversized_lines_and_resumes_at_next_step() {
        let dir = TempTestDir::new("agy-oversize");
        let path = dir.path.join("transcript.jsonl");
        write_file(
            &path,
            concat!(
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"fallback","truncated_fields":["content"]}"#,
                "\n",
                r#"{"step_index":2,"type":"PLANNER_RESPONSE","content":"cut","truncated_fields":["content"]}"#,
            ),
        );
        let full = format!(
            "{{\"step_index\":1,\"content\":\"{}\"}}\n{{\"step_index\":2,\"content\":\"restored\"}}",
            "x".repeat(MAX_AGY_FULL_LINE_BYTES)
        );
        write_file(&path.with_file_name("transcript_full.jsonl"), &full);
        let parsed = parse_agy_transcript_file(&path, "conv", true).unwrap();
        assert_eq!(parsed.items[0].copyable_message_text(), Some("fallback"));
        assert_eq!(parsed.items[1].copyable_message_text(), Some("restored"));
    }

    fn build_three_engine_fixtures(root: &Path) -> LocalSessionScanRoots {
        let codex_home = root.join("codex");
        let agy_root = root.join("agy");
        let pi_sessions = root.join("pi_sessions");

        // 1. Codex fixtures: session_index.jsonl + active rollout + archived duplicate + corrupt files
        write_file(
            &codex_home.join("session_index.jsonl"),
            r#"{"id":"codex-sid-001","thread_name":"Codex 索引标题：修复网络重试","updated_at":"2026-12-19T10:00:00.500Z"}
not-json-line
"#,
        );
        write_file(
            &codex_home.join("sessions/2026/12/19/rollout-codex-001.jsonl"),
            concat!(
                r#"{"timestamp":"2026-12-19T09:50:00.000Z","type":"session_meta","payload":{"id":"codex-sid-001","cwd":"/work/repo-alpha","timestamp":"2026-12-19T09:50:00.000Z"}}"#, "\n",
                r#"{"timestamp":"2026-12-19T09:50:01.000Z","type":"turn_context","payload":{"cwd":"/work/repo-alpha","model":"gpt-6.2-sol","effort":"xhigh"}}"#, "\n",
                r#"{"timestamp":"2026-12-19T09:50:02.000Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"system prompt should be ignored"}]}}"#, "\n",
                r#"{"timestamp":"2026-12-19T09:50:03.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>/work/repo-alpha</cwd>\n</environment_context>"}]}}"#, "\n",
                r#"{"timestamp":"2026-12-19T09:50:04.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"请排查 HTTP 超时重试逻辑"}]}}"#, "\n",
                r#"{"timestamp":"2026-12-19T09:51:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"已定位到连接池复用导致超时计数未重置。"}]}}"#, "\n",
            ),
        );
        write_file(
            &codex_home.join("archived_sessions/rollout-codex-001-dup.jsonl"),
            r#"{"timestamp":"2026-12-19T09:50:00.000Z","type":"session_meta","payload":{"id":"codex-sid-001","cwd":"/work/repo-alpha"}}"#,
        );
        write_file(
            &codex_home.join("sessions/2026/12/19/corrupt.jsonl"),
            "{broken json!!!\n",
        );
        write_file(&codex_home.join("sessions/2026/12/19/empty.jsonl"), "");

        // 2. Antigravity (`agy`) fixtures: conversation_summaries.db + brain transcript + fts-only + corrupt
        fs::create_dir_all(&agy_root).expect("create agy root");
        let db_path = agy_root.join("conversation_summaries.db");
        {
            let conn = Connection::open(&db_path).expect("create agy db");
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time DATETIME NOT NULL,
                    workspace_uris TEXT NOT NULL
                );
                CREATE TABLE conversations_fts (
                    conversation_id TEXT,
                    chunk_index INTEGER,
                    user_body TEXT,
                    agent_body TEXT
                );",
            )
            .expect("init agy schema");
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    "agy-conv-001",
                    "Agy 标题：性能剖析",
                    "preview text",
                    4_i64,
                    "2026-12-19 08:30:00.250000+00:00",
                    r#"["file:///work/repo%20beta"]"#,
                ],
            )
            .expect("insert agy row 1");
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    "agy-conv-fts-only",
                    "仅索引摘要会话",
                    "summary preview",
                    2_i64,
                    "2026-12-18 12:00:00+00:00",
                    r#"["file:///work/repo-alpha"]"#,
                ],
            )
            .expect("insert agy row 2");
            conn.execute(
                "INSERT INTO conversations_fts VALUES ('agy-conv-fts-only', 0, 'FTS 用户提问', 'FTS 助手回复')",
                [],
            )
            .expect("insert agy fts");
        }
        write_file(
            &agy_root.join("brain/agy-conv-001/.system_generated/logs/transcript.jsonl"),
            concat!(
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-19T08:25:00Z","content":"<USER_REQUEST>\n分析帧率抖动原因\n</USER_REQUEST>"}"#, "\n",
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-19T08:26:00Z","model":"gemini-4-neon-high","content":"帧率抖动源于主线程同步读盘。"}"#, "\n",
            ),
        );
        write_file(
            &agy_root.join("brain/agy-corrupt/.system_generated/logs/transcript.jsonl"),
            "not valid json at all",
        );

        // 3. Pi fixtures: JSONL v3 session + corrupt missing header
        write_file(
            &pi_sessions.join("--work-repo-gamma--/2026-12-19T07-00-00Z_pi-sid-001.jsonl"),
            concat!(
                r#"{"type":"session","version":3,"id":"pi-sid-001","timestamp":"2026-12-19T07:00:00.000Z","cwd":"/work/repo-gamma"}"#, "\n",
                r#"{"type":"model_change","id":"m1","timestamp":"2026-12-19T07:00:01.000Z","provider":"magpie","modelId":"chaos/cpa/gpt-6.3-astra"}"#, "\n",
                r#"{"type":"thinking_level_change","id":"t1","timestamp":"2026-12-19T07:00:02.000Z","thinkingLevel":"high"}"#, "\n",
                r#"{"type":"message","id":"sys1","timestamp":"2026-12-19T07:00:03.000Z","message":{"role":"system","content":"ignore system"}}"#, "\n",
                r#"{"type":"message","id":"u1","timestamp":"2026-12-19T07:00:04.000Z","message":{"role":"user","content":[{"type":"text","text":"帮我重构配置加载器"}]}}"#, "\n",
                r#"{"type":"message","id":"a1","timestamp":"2026-12-19T07:00:10.000Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"plan..."},{"type":"text","text":"好的，我将拆分配置解析与校验两层。"}]}}"#, "\n",
                r#"{"type":"message","id":"tr1","timestamp":"2026-12-19T07:00:11.000Z","message":{"role":"toolResult","content":[{"type":"text","text":"tool output"}]}}"#, "\n",
            ),
        );
        write_file(
            &pi_sessions.join("--work-repo-gamma--/broken_no_header.jsonl"),
            r#"{"type":"message","id":"u1","message":{"role":"user","content":"orphan"}}"#,
        );

        LocalSessionScanRoots {
            codex_home: Some(codex_home),
            agy_cli_root: Some(agy_root),
            pi_sessions_dir: Some(pi_sessions),
        }
    }

    #[test]
    fn wo_006_scan_and_parse_codex_agy_pi_and_skip_corrupt() {
        let tmp = TempTestDir::new("scan_parse");
        let roots = build_three_engine_fixtures(&tmp.path);
        let now_ms = parse_timestamp_to_ms("2026-12-19T10:05:00Z").unwrap();

        let summary = scan_local_sessions(Some(&roots), &BTreeMap::new(), now_ms);

        assert_eq!(summary.sessions.len(), 4, "sessions: {:#?}", summary.sessions);
        assert_eq!(summary.skipped_count, 4, "skipped: {:?}", summary.skipped_samples);
        assert!(summary.sessions.iter().all(DiscoveredLocalSession::is_importable));

        let codex = summary
            .sessions
            .iter()
            .find(|s| s.harness == HarnessKind::Codex)
            .expect("codex session");
        assert_eq!(codex.external_session_id, "codex-sid-001");
        assert_eq!(codex.title, "Codex 索引标题：修复网络重试");
        assert_eq!(
            codex.workspace_path,
            normalize_local_workspace_path("/work/repo-alpha")
        );
        assert_eq!(codex.message_count, 2);
        assert_eq!(codex.model_id.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(codex.thinking_level, Some(ThinkingLevel::XHigh));

        let codex_items =
            load_local_session_transcript(&codex.to_import_item(), Some(&roots)).unwrap();
        assert_eq!(codex_items.len(), 2);
        assert!(matches!(
            &codex_items[0],
            TranscriptItem::UserMessage { content, .. } if content == "请排查 HTTP 超时重试逻辑"
        ));
        assert!(matches!(
            &codex_items[1],
            TranscriptItem::AssistantMessage { content, .. } if content.contains("连接池复用")
        ));

        let agy = summary
            .sessions
            .iter()
            .find(|s| s.harness == HarnessKind::Agy && s.external_session_id == "agy-conv-001")
            .expect("agy transcript session");
        assert_eq!(agy.title, "Agy 标题：性能剖析");
        assert_eq!(
            agy.workspace_path,
            normalize_local_workspace_path("/work/repo beta")
        );
        assert_eq!(agy.message_count, 2);
        assert_eq!(agy.model_id.as_deref(), Some("gemini-4-neon-high"));

        let agy_items =
            load_local_session_transcript(&agy.to_import_item(), Some(&roots)).unwrap();
        assert_eq!(agy_items.len(), 2);
        assert!(matches!(
            &agy_items[0],
            TranscriptItem::UserMessage { content, .. } if content == "分析帧率抖动原因"
        ));

        let agy_fts = summary
            .sessions
            .iter()
            .find(|s| s.external_session_id == "agy-conv-fts-only")
            .expect("agy fts-only session");
        assert_eq!(agy_fts.message_count, 2);
        let fts_items =
            load_local_session_transcript(&agy_fts.to_import_item(), Some(&roots)).unwrap();
        assert_eq!(fts_items.len(), 2);
        assert!(matches!(
            &fts_items[0],
            TranscriptItem::UserMessage { content, .. } if content == "FTS 用户提问"
        ));

        let pi = summary
            .sessions
            .iter()
            .find(|s| s.harness == HarnessKind::Pi)
            .expect("pi session");
        assert_eq!(pi.external_session_id, "pi-sid-001");
        assert_eq!(pi.title, "帮我重构配置加载器");
        assert_eq!(
            pi.workspace_path,
            normalize_local_workspace_path("/work/repo-gamma")
        );
        assert_eq!(pi.message_count, 2);
        assert_eq!(
            pi.model_id.as_deref(),
            Some("magpie/chaos/cpa/gpt-6.3-astra")
        );
        assert_eq!(pi.thinking_level, Some(ThinkingLevel::High));
        assert!(pi.source_path.as_deref().is_some_and(|p| p.ends_with(".jsonl")));
    }

    #[test]
    fn wo_006_r006_agy_wal_sqlite_strictly_zero_writes_in_external_dir() {
        let tmp = TempTestDir::new("agy_wal_zero_write");
        let live_dir = tmp.path.join("live_writer");
        let agy_root = tmp.path.join("agy");
        fs::create_dir_all(&live_dir).unwrap();
        fs::create_dir_all(&agy_root).unwrap();
        let live_db = live_dir.join("conversation_summaries.db");

        // Keep the writer connection OPEN so the inserted row lives strictly in the uncheckpointed `-wal`.
        let writer_conn = Connection::open(&live_db).unwrap();
        let _: String = writer_conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .unwrap();
        writer_conn
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time DATETIME NOT NULL,
                    workspace_uris TEXT NOT NULL
                );
                CREATE TABLE conversations_fts (
                    conversation_id TEXT,
                    chunk_index INTEGER,
                    user_body TEXT,
                    agent_body TEXT
                );",
            )
            .unwrap();
        // Checkpoint schema creation into the main DB, then disable auto-checkpoint before writing row.
        writer_conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        writer_conn
            .execute(
                "INSERT INTO conversation_summaries VALUES ('agy-wal-1', 'WAL 未刷盘标题', '', 2, '2026-12-19 09:00:00+00:00', '[\"file:///work/wal-repo\"]')",
                [],
            )
            .unwrap();
        writer_conn
            .execute(
                "INSERT INTO conversations_fts VALUES ('agy-wal-1', 0, 'WAL 用户消息', 'WAL 助手回复')",
                [],
            )
            .unwrap();

        let live_wal = live_dir.join("conversation_summaries.db-wal");
        assert!(
            live_wal.is_file() && fs::metadata(&live_wal).unwrap().len() > 0,
            "live -wal must exist and be non-empty while writer stays open"
        );

        // Copy only `.db` + uncheckpointed `-wal` (no `-shm`) into isolated `agy_root` while writer stays open.
        let db_path = agy_root.join("conversation_summaries.db");
        let wal_path = agy_root.join("conversation_summaries.db-wal");
        let shm_path = agy_root.join("conversation_summaries.db-shm");
        fs::copy(&live_db, &db_path).unwrap();
        fs::copy(&live_wal, &wal_path).unwrap();
        assert!(!shm_path.exists());

        // Prove the target row does NOT exist in the main `.db` file alone (immutable=1 sees 0 rows).
        {
            let uri = format!(
                "file:{}?mode=ro&immutable=1",
                percent_encode_sqlite_uri_path(&db_path)
            );
            let imm_conn = Connection::open_with_flags(
                &uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            let count_in_main: i64 = imm_conn
                .query_row("SELECT COUNT(*) FROM conversation_summaries", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                count_in_main, 0,
                "row must exist exclusively in uncheckpointed -wal, not main .db"
            );
        }

        let snapshot_dir_state = || -> BTreeMap<String, (u64, Option<SystemTime>)> {
            let mut m = BTreeMap::new();
            for entry in fs::read_dir(&agy_root).unwrap().flatten() {
                let meta = fs::symlink_metadata(entry.path()).unwrap();
                m.insert(
                    entry.file_name().to_string_lossy().into_owned(),
                    (meta.len(), meta.modified().ok()),
                );
            }
            m
        };
        let before = snapshot_dir_state();

        let roots = LocalSessionScanRoots {
            codex_home: Some(tmp.path.join("no_codex")),
            agy_cli_root: Some(agy_root.clone()),
            pi_sessions_dir: Some(tmp.path.join("no_pi")),
        };
        let summary = scan_local_sessions(Some(&roots), &BTreeMap::new(), 1_790_000_000_000);
        assert_eq!(summary.sessions.len(), 1);
        assert_eq!(summary.sessions[0].title, "WAL 未刷盘标题");
        assert_eq!(summary.sessions[0].message_count, 2);

        let items = load_local_session_transcript(&summary.sessions[0].to_import_item(), Some(&roots))
            .expect("load wal fts items");
        assert_eq!(items.len(), 2);

        let after = snapshot_dir_state();
        assert_eq!(
            before, after,
            "external agy directory must have zero new/modified files (including no -shm)"
        );
        assert!(!shm_path.exists());

        // Verify unreadable/symlinked `-wal` returns Err instead of silently downgrading to stale main `.db`.
        #[cfg(unix)]
        {
            let bad_wal_dir = tmp.path.join("bad_wal");
            fs::create_dir_all(&bad_wal_dir).unwrap();
            let bad_db = bad_wal_dir.join("conversation_summaries.db");
            fs::copy(&live_db, &bad_db).unwrap();
            std::os::unix::fs::symlink(
                &live_wal,
                bad_wal_dir.join("conversation_summaries.db-wal"),
            )
            .unwrap();
            assert!(
                ReadOnlySqliteSnapshot::open(&bad_db).is_err(),
                "symlinked -wal must fail explicitly instead of silently downgrading to immutable=1"
            );
        }

        drop(writer_conn);
    }

    #[test]
    fn wo_006_r006_round2_oversize_line_agy_intermediate_symlink_and_db_only_isolation() {
        let tmp = TempTestDir::new("round2_guards");
        let codex_home = tmp.path.join("codex");
        let agy_root = tmp.path.join("agy");
        let pi_sessions = tmp.path.join("pi_sessions");

        // 1. Oversize single JSONL line (> 4 MiB) must reject the entire session, never truncate & import.
        let oversize_codex = codex_home.join("sessions/oversize_line.jsonl");
        let huge_text = "x".repeat(MAX_JSONL_LINE_BYTES + 128);
        write_file(
            &oversize_codex,
            &format!(
                "{}\n{}\n{}\n",
                r#"{"timestamp":"2026-12-19T09:50:00.000Z","type":"session_meta","payload":{"id":"codex-oversize","cwd":"/work/repo"}}"#,
                r#"{"timestamp":"2026-12-19T09:50:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"valid line 1"}]}}"#,
                format!(
                    r#"{{"timestamp":"2026-12-19T09:50:02.000Z","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"{huge_text}"}}]}}}}"#
                ),
            ),
        );
        let oversize_item = LocalSessionImportItem {
            harness: HarnessKind::Codex,
            external_session_id: "codex-oversize".to_string(),
            title: "oversize".to_string(),
            workspace_path: "/work/repo".to_string(),
            updated_at_ms: 1_790_000_000_000,
            source_path: Some(oversize_codex.to_string_lossy().into_owned()),
            model_id: None,
            thinking_level: None,
        };
        assert!(
            load_local_session_transcript(&oversize_item, None).is_err(),
            "oversize line must reject import instead of accepting truncated history"
        );

        // 2. Agy intermediate symlink (`brain/<id>/.system_generated` -> outside dir) must be rejected.
        fs::create_dir_all(&agy_root).unwrap();
        #[cfg(unix)]
        {
            let outside_logs = tmp.path.join("outside_agy_sys/logs");
            write_file(
                &outside_logs.join("transcript.jsonl"),
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-19T08:25:00Z","content":"secret outside"}"#,
            );
            let conv_dir = agy_root.join("brain/agy-mid-symlink");
            fs::create_dir_all(&conv_dir).unwrap();
            std::os::unix::fs::symlink(
                tmp.path.join("outside_agy_sys"),
                conv_dir.join(".system_generated"),
            )
            .unwrap();
        }

        // 3. DB-only Agy session (`source_path: None`) must read ONLY from FTS and never trust a disk path.
        {
            let conn = Connection::open(agy_root.join("conversation_summaries.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time DATETIME NOT NULL,
                    workspace_uris TEXT NOT NULL
                );
                CREATE TABLE conversations_fts (
                    conversation_id TEXT,
                    chunk_index INTEGER,
                    user_body TEXT,
                    agent_body TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO conversation_summaries VALUES ('agy-db-only', 'DB Only', '', 2, '2026-12-19 09:00:00+00:00', '[\"file:///work/repo\"]')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO conversations_fts VALUES ('agy-db-only', 0, '来自 FTS 的正文', 'FTS 回答')",
                [],
            )
            .unwrap();
        }
        // Plant an unrelated file on disk at `brain/agy-db-only/.../transcript.jsonl` AFTER DB-only item creation.
        write_file(
            &agy_root.join("brain/agy-db-only/.system_generated/logs/transcript.jsonl"),
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-19T08:25:00Z","content":"不应读取磁盘文件"}"#,
        );

        let roots = LocalSessionScanRoots {
            codex_home: Some(codex_home),
            agy_cli_root: Some(agy_root.clone()),
            pi_sessions_dir: Some(pi_sessions),
        };
        let summary = scan_local_sessions(Some(&roots), &BTreeMap::new(), 1_790_000_000_000);
        assert!(
            summary
                .sessions
                .iter()
                .all(|s| s.external_session_id != "codex-oversize"),
            "oversize codex session must be skipped during scan"
        );
        assert!(
            summary
                .sessions
                .iter()
                .all(|s| s.external_session_id != "agy-mid-symlink"),
            "agy session with symlinked intermediate dir must be skipped during scan"
        );
        assert!(summary.skipped_count >= 1);

        let db_only_item = LocalSessionImportItem {
            harness: HarnessKind::Agy,
            external_session_id: "agy-db-only".to_string(),
            title: "DB Only".to_string(),
            workspace_path: "/work/repo".to_string(),
            updated_at_ms: 1_790_000_000_000,
            source_path: None,
            model_id: None,
            thinking_level: None,
        };
        let loaded = load_local_session_transcript(&db_only_item, Some(&roots)).unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(matches!(
            &loaded[0],
            TranscriptItem::UserMessage { content, .. } if content == "来自 FTS 的正文"
        ));
    }

    #[test]
    fn wo_006_r006_malformed_multibyte_timestamps_never_panic() {
        let inputs = [
            "",
            "2026年12月19日 测试",
            "2026-12-19T中文:34:56Z",
            "2026-12-19T12:34:56+中文",
            "2026-12-19T12:34:56.🎉+08:00",
            "2026-12-19 12:34:56-🎉🎉",
            "🚀T🔥:🔥",
        ];
        for raw in inputs {
            let _ = parse_timestamp_to_ms(raw);
            let _ = format_short_time_label(raw);
        }
        assert!(parse_timestamp_to_ms("2026-12-19T12:34:56+中文").is_none());
        assert_eq!(format_short_time_label("2026-12-19T中文:34:56Z"), "");
        assert_eq!(format_short_time_label("2026-12-19T08:15:00Z"), "08:15");
    }

    #[test]
    fn wo_006_r006_symlink_depth_zero_body_and_cold_resume_identity_guards() {
        let tmp = TempTestDir::new("guards");
        let codex_home = tmp.path.join("codex");
        let agy_root = tmp.path.join("agy");
        let pi_sessions = tmp.path.join("pi_sessions");

        // 1. Codex file whose real content has a DIFFERENT session_id than requested
        let codex_file = codex_home.join("sessions/real.jsonl");
        write_file(
            &codex_file,
            concat!(
                r#"{"timestamp":"2026-12-19T09:50:00.000Z","type":"session_meta","payload":{"id":"codex-real-id","cwd":"/work/repo"}}"#, "\n",
                r#"{"timestamp":"2026-12-19T09:50:04.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#, "\n",
            ),
        );
        let mismatch_codex = LocalSessionImportItem {
            harness: HarnessKind::Codex,
            external_session_id: "codex-other-id".to_string(),
            title: "mismatch".to_string(),
            workspace_path: "/work/repo".to_string(),
            updated_at_ms: 1_790_000_000_000,
            source_path: Some(codex_file.to_string_lossy().into_owned()),
            model_id: None,
            thinking_level: None,
        };
        assert!(load_local_session_transcript(&mismatch_codex, None).is_err());

        // 2. Depth > MAX_SCAN_DEPTH file must be skipped safely
        let mut deep_dir = codex_home.join("sessions");
        for lvl in 0..=(MAX_SCAN_DEPTH + 1) {
            deep_dir = deep_dir.join(format!("d{lvl}"));
        }
        write_file(
            &deep_dir.join("too_deep.jsonl"),
            r#"{"timestamp":"2026-12-19T09:50:00.000Z","type":"session_meta","payload":{"id":"deep-id","cwd":"/work/repo"}}"#,
        );

        // 3. Symlinked JSONL file (Unix) must be skipped safely
        #[cfg(unix)]
        {
            let target = tmp.path.join("outside_secret.jsonl");
            write_file(
                &target,
                r#"{"timestamp":"2026-12-19T09:50:00.000Z","type":"session_meta","payload":{"id":"symlink-id","cwd":"/work/repo"}}"#,
            );
            let link_path = codex_home.join("sessions/link.jsonl");
            std::os::unix::fs::symlink(&target, &link_path).unwrap();
        }

        // 4. Agy summary with 0 transcript & 0 FTS body must be marked unimportable & rejected on import
        fs::create_dir_all(&agy_root).unwrap();
        {
            let conn = Connection::open(agy_root.join("conversation_summaries.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time DATETIME NOT NULL,
                    workspace_uris TEXT NOT NULL
                );
                CREATE TABLE conversations_fts (
                    conversation_id TEXT,
                    chunk_index INTEGER,
                    user_body TEXT,
                    agent_body TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO conversation_summaries VALUES ('agy-empty-body', '空正文会话', '', 9, '2026-12-19 09:00:00+00:00', '[\"file:///work/repo\"]')",
                [],
            )
            .unwrap();
        }

        // 5. Pi non-v3 header & Pi cwd mismatch rejected
        let pi_v2 = pi_sessions.join("--repo--/v2.jsonl");
        write_file(
            &pi_v2,
            r#"{"type":"session","version":2,"id":"pi-v2","timestamp":"2026-12-19T07:00:00Z","cwd":"/work/repo"}"#,
        );
        let pi_v3 = pi_sessions.join("--repo--/v3.jsonl");
        write_file(
            &pi_v3,
            concat!(
                r#"{"type":"session","version":3,"id":"pi-v3","timestamp":"2026-12-19T07:00:00Z","cwd":"/work/repo-a"}"#, "\n",
                r#"{"type":"message","id":"u1","timestamp":"2026-12-19T07:00:01Z","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#, "\n",
            ),
        );

        let roots = LocalSessionScanRoots {
            codex_home: Some(codex_home),
            agy_cli_root: Some(agy_root),
            pi_sessions_dir: Some(pi_sessions),
        };
        let summary = scan_local_sessions(Some(&roots), &BTreeMap::new(), 1_790_000_000_000);
        // Symlink & deep file must NOT appear; pi v2 must be skipped
        assert!(summary.sessions.iter().all(|s| s.external_session_id != "deep-id"));
        assert!(summary.sessions.iter().all(|s| s.external_session_id != "symlink-id"));
        assert!(summary.sessions.iter().all(|s| s.external_session_id != "pi-v2"));
        assert!(summary.skipped_count >= 2);

        let empty_agy = summary
            .sessions
            .iter()
            .find(|s| s.external_session_id == "agy-empty-body")
            .expect("empty agy summary present");
        assert_eq!(empty_agy.message_count, 0);
        assert!(!empty_agy.is_importable());
        assert!(load_local_session_transcript(&empty_agy.to_import_item(), Some(&roots)).is_err());

        // Pi cwd mismatch must be rejected on import
        let mut wrong_cwd_pi = summary
            .sessions
            .iter()
            .find(|s| s.external_session_id == "pi-v3")
            .unwrap()
            .to_import_item();
        wrong_cwd_pi.workspace_path = "/work/other-repo".to_string();
        assert!(load_local_session_transcript(&wrong_cwd_pi, Some(&roots)).is_err());
    }

    #[test]
    fn wo_006_r006_atomic_transaction_duplicate_item_ids_and_missing_cwd_rejected() {
        let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
        let existing = db
            .open_or_create_project("/work/existing-unrelated", 1_790_000_000_000)
            .expect("seed existing project");

        // 1. Missing workspace_path MUST be rejected and NEVER silently bound to unrelated project.
        let missing_cwd_item = LocalSessionImportItem {
            harness: HarnessKind::Codex,
            external_session_id: "codex-no-cwd".to_string(),
            title: "无工作区会话".to_string(),
            workspace_path: String::new(),
            updated_at_ms: 1_790_000_000_000,
            source_path: None,
            model_id: None,
            thinking_level: None,
        };
        let msg = vec![TranscriptItem::user("u1", "hello", "10:00")];
        assert!(db.import_local_session(&missing_cwd_item, &msg, 1_790_000_001_000).is_err());
        assert!(
            db.find_thread_id_by_harness_and_native_session(HarnessKind::Codex, "codex-no-cwd")
                .unwrap()
                .is_none()
        );
        assert_eq!(db.list_projects(1_790_000_001_000).unwrap().len(), 1);
        assert_eq!(db.list_projects(1_790_000_001_000).unwrap()[0].id, existing.id);

        // 2. Empty transcript MUST be rejected without leaving an orphan new workspace or dedupe key.
        let empty_msg_item = LocalSessionImportItem {
            harness: HarnessKind::Agy,
            external_session_id: "agy-zero-msg".to_string(),
            title: "零消息会话".to_string(),
            workspace_path: "/work/never-created-ws".to_string(),
            updated_at_ms: 1_790_000_000_000,
            source_path: None,
            model_id: None,
            thinking_level: None,
        };
        assert!(db.import_local_session(&empty_msg_item, &[], 1_790_000_001_000).is_err());
        assert_eq!(db.list_projects(1_790_000_001_000).unwrap().len(), 1);

        // 3. Duplicate `item_id` entries within one session are automatically deduplicated atomically.
        let dup_item = LocalSessionImportItem {
            harness: HarnessKind::Codex,
            external_session_id: "codex-dup-ids".to_string(),
            title: "重复 item_id 会话".to_string(),
            workspace_path: "/work/new-atomic-ws".to_string(),
            updated_at_ms: 1_790_000_000_000,
            source_path: None,
            model_id: None,
            thinking_level: None,
        };
        let dup_msgs = vec![
            TranscriptItem::user("same-id", "第一条消息", "10:00"),
            TranscriptItem::assistant("same-id", "第二条回复", "10:01", false),
            TranscriptItem::user("same-id", "第三条追问", "10:02"),
        ];
        let (thread, created_ws) = db
            .import_local_session(&dup_item, &dup_msgs, 1_790_000_002_000)
            .expect("atomic import with duplicate item_ids")
            .expect("inserted");
        assert!(created_ws.is_some());
        let tail = db.load_transcript_tail(&thread.id, 20).unwrap();
        assert_eq!(tail.items.len(), 3);
    }

    #[test]
    fn wo_006_idempotent_import_workspace_mapping_and_core_runtime_e2e() {
        let tmp = TempTestDir::new("import_e2e");
        let roots = build_three_engine_fixtures(&tmp.path);

        // Add a real Agy transcript with the same ID as Codex (`codex-sid-001`) to test
        // cross-harness `(harness, external_session_id)` isolation with real message content.
        let cross_agy_path = roots
            .agy_cli_root
            .as_ref()
            .unwrap()
            .join("brain/codex-sid-001/.system_generated/logs/transcript.jsonl");
        write_file(
            &cross_agy_path,
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-19T08:25:00Z","content":"跨引擎同 ID 真实正文"}"#,
        );

        let db_path = tmp.path.join("workbench.db");
        let existing_ws = {
            let mut db = WorkbenchDb::open(&db_path).expect("open temp db");
            db.open_or_create_project("/work/repo-alpha", 1_790_000_000_000)
                .expect("seed alpha workspace")
        };

        let runtime = CoreRuntime::spawn_file(
            db_path,
            CoreRuntimeConfig {
                enable_control_pipe: false,
                ..CoreRuntimeConfig::default()
            },
        );

        let recv_event = |rt: &crate::command::CoreHandle| -> CoreEvent {
            rt.recv_event_timeout(Duration::from_secs(5))
                .expect("receive core event")
                .event
        };

        // 1. Background async scan via UiCommand::ScanLocalSessions
        runtime
            .try_send(UiCommand::ScanLocalSessions {
                roots: Some(roots.clone()),
            })
            .unwrap();
        let scanned = match recv_event(&runtime) {
            CoreEvent::LocalSessionsScanned(s) => s,
            other => panic!("expected LocalSessionsScanned, got {other:?}"),
        };
        // 4 base sessions (all importable) + 1 agy brain-only without DB workspace (unimportable)
        let importable: Vec<DiscoveredLocalSession> = scanned
            .sessions
            .iter()
            .filter(|s| s.is_importable())
            .cloned()
            .collect();
        assert_eq!(importable.len(), 4);

        // 2. Background parse + atomic SQLite import via UiCommand::ImportLocalSessions
        let items: Vec<LocalSessionImportItem> = importable
            .iter()
            .map(DiscoveredLocalSession::to_import_item)
            .collect();
        runtime
            .try_send(UiCommand::ImportLocalSessions {
                items: items.clone(),
                roots: Some(roots.clone()),
            })
            .unwrap();
        let first_import = match recv_event(&runtime) {
            CoreEvent::LocalSessionsImported(o) => o,
            other => panic!("expected LocalSessionsImported, got {other:?}"),
        };
        assert_eq!(first_import.imported_count, 4);
        assert_eq!(first_import.skipped_duplicate_count, 0);
        assert_eq!(first_import.failed_count, 0);
        assert_eq!(first_import.created_workspaces.len(), 2);
        assert_eq!(first_import.workspaces.len(), 3);

        let alpha_codex = first_import
            .imported_threads
            .iter()
            .find(|t| t.harness == HarnessKind::Codex)
            .expect("imported codex thread");
        assert_eq!(alpha_codex.workspace_id, existing_ws.id);
        assert_eq!(
            alpha_codex.native_session_id.as_deref(),
            Some("codex-sid-001")
        );

        let pi_thread = first_import
            .imported_threads
            .iter()
            .find(|t| t.harness == HarnessKind::Pi)
            .expect("imported pi thread");
        assert_eq!(pi_thread.native_session_id.as_deref(), Some("pi-sid-001"));

        // 3. Re-importing the exact same items must be strictly idempotent (0 imported, 4 skipped)
        runtime
            .try_send(UiCommand::ImportLocalSessions {
                items,
                roots: Some(roots.clone()),
            })
            .unwrap();
        let second_import = match recv_event(&runtime) {
            CoreEvent::LocalSessionsImported(o) => o,
            other => panic!("expected second LocalSessionsImported, got {other:?}"),
        };
        assert_eq!(second_import.imported_count, 0);
        assert_eq!(second_import.skipped_duplicate_count, 4);
        assert_eq!(second_import.failed_count, 0);

        // 4. Re-scanning marks all 4 imported sessions with already_imported + existing_thread_id
        runtime
            .try_send(UiCommand::ScanLocalSessions {
                roots: Some(roots.clone()),
            })
            .unwrap();
        let rescanned = match recv_event(&runtime) {
            CoreEvent::LocalSessionsScanned(s) => s,
            other => panic!("expected rescanned LocalSessionsScanned, got {other:?}"),
        };
        let imported_after_rescan = rescanned
            .sessions
            .iter()
            .filter(|s| s.already_imported)
            .count();
        assert_eq!(imported_after_rescan, 4);

        // 5. Selecting the imported Pi thread loads both its native_session_file and transcript history
        runtime
            .try_send(UiCommand::SelectThread {
                thread_id: pi_thread.id.clone(),
                tail_limit: 40,
            })
            .unwrap();
        let mut got_native_file = None;
        let mut got_selected = None;
        for _ in 0..4 {
            match recv_event(&runtime) {
                CoreEvent::NativeSessionFileUpdated {
                    thread_id,
                    native_session_file,
                } if thread_id == pi_thread.id => {
                    got_native_file = native_session_file;
                }
                CoreEvent::ThreadSelected {
                    thread, tail_page, ..
                } if thread.id == pi_thread.id => {
                    got_selected = Some((thread, tail_page));
                    break;
                }
                _ => {}
            }
        }
        assert!(
            got_native_file
                .as_deref()
                .is_some_and(|p| p.ends_with("pi-sid-001.jsonl")),
            "Pi native_session_file must be preserved for cold resume: {got_native_file:?}"
        );
        let (_, tail_page) = got_selected.expect("ThreadSelected event");
        assert_eq!(tail_page.items.len(), 2);

        // 6. Same external_session_id across DIFFERENT harnesses succeeds when real transcript exists
        let cross_harness_item = LocalSessionImportItem {
            harness: HarnessKind::Agy,
            external_session_id: "codex-sid-001".to_string(),
            title: "跨引擎同 ID 会话".to_string(),
            workspace_path: "/work/repo-alpha".to_string(),
            updated_at_ms: 1_790_000_123_000,
            source_path: Some(cross_agy_path.to_string_lossy().into_owned()),
            model_id: None,
            thinking_level: None,
        };
        runtime
            .try_send(UiCommand::ImportLocalSessions {
                items: vec![cross_harness_item],
                roots: Some(roots),
            })
            .unwrap();
        let cross_outcome = match recv_event(&runtime) {
            CoreEvent::LocalSessionsImported(o) => o,
            other => panic!("expected cross-harness LocalSessionsImported, got {other:?}"),
        };
        assert_eq!(cross_outcome.imported_count, 1);
        assert_eq!(cross_outcome.skipped_duplicate_count, 0);

        runtime.shutdown();
    }

    #[test]
    fn wo_006_r006_shutdown_during_large_batch_import_never_deadlocks() {
        let tmp = TempTestDir::new("shutdown_no_deadlock");
        let db_path = tmp.path.join("workbench.db");
        let runtime = CoreRuntime::spawn_file(
            db_path,
            CoreRuntimeConfig {
                enable_control_pipe: false,
                ..CoreRuntimeConfig::default()
            },
        );

        // Submit 200 items (> 128 bounded async_result_tx capacity) and immediately request shutdown
        // so the background parser hits a full channel after CoreWorker stops draining it.
        let items: Vec<LocalSessionImportItem> = (0..200)
            .map(|i| LocalSessionImportItem {
                harness: HarnessKind::Codex,
                external_session_id: format!("batch-sid-{i}"),
                title: format!("Batch {i}"),
                workspace_path: "/work/batch".to_string(),
                updated_at_ms: 1_790_000_000_000 + i as i64,
                source_path: None,
                model_id: None,
                thinking_level: None,
            })
            .collect();

        runtime
            .try_send(UiCommand::ImportLocalSessions { items, roots: None })
            .unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            runtime.shutdown();
            let _ = done_tx.send(());
        });

        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("CoreRuntime::shutdown must complete promptly without deadlocking when >128 import items are in flight");
    }

    #[test]
    fn wo_006_read_only_scan_real_local_directories_smoke() {
        let now_ms = crate::store::unix_epoch_ms();
        let summary = scan_local_sessions(None, &BTreeMap::new(), now_ms);
        for s in &summary.sessions {
            assert!(!s.external_session_id.trim().is_empty());
            assert!(!s.title.trim().is_empty());
        }
        let codex_cnt = summary
            .sessions
            .iter()
            .filter(|s| s.harness == HarnessKind::Codex)
            .count();
        let agy_cnt = summary
            .sessions
            .iter()
            .filter(|s| s.harness == HarnessKind::Agy)
            .count();
        let pi_cnt = summary
            .sessions
            .iter()
            .filter(|s| s.harness == HarnessKind::Pi)
            .count();
        let importable_cnt = summary
            .sessions
            .iter()
            .filter(|s| s.is_importable())
            .count();
        eprintln!(
            "[WO-006 real read-only scan] total={} (codex={}, agy={}, pi={}), importable={}, skipped={}",
            summary.sessions.len(),
            codex_cnt,
            agy_cnt,
            pi_cnt,
            importable_cnt,
            summary.skipped_count
        );
    }
}
