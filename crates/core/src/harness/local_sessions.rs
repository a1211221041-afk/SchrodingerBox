//! Strictly read-only discovery and transcript parsing for local external Harness sessions:
//! - Codex: `~/.codex/sessions/` (+ `archived_sessions/`) & `session_index.jsonl`
//! - Antigravity (`agy`): `~/.gemini/antigravity-cli/conversation_summaries.db` &
//!   `brain/<conversation_id>/.system_generated/logs/transcript.jsonl`
//! - Pi: `~/.pi/agent/sessions/<encoded-cwd>/*.jsonl`
//!
//! Safety invariant: this module NEVER creates, modifies, or deletes any file in any external
//! Harness directory. SQLite files are opened strictly with `SQLITE_OPEN_READ_ONLY`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::harness::thinking_level_from_pi;
use crate::model::{
    DiscoveredLocalSession, HarnessKind, LocalSessionImportItem, LocalSessionScanRoots,
    LocalSessionScanSummary, ThinkingLevel, TranscriptItem, normalize_local_workspace_path,
};
use crate::store::format_relative_time_label;

const MAX_SKIPPED_SAMPLES: usize = 10;
const MAX_TITLE_CHARS: usize = 72;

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

fn resolve_user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Scans Codex, Antigravity (`agy`), and Pi local session directories strictly read-only.
///
/// Marks each discovered session with `already_imported` / `existing_thread_id` against
/// `existing_by_native_key` (`(HarnessKind, native_session_id) -> thread_id`), skips corrupt or
/// unparseable files safely, and returns sessions sorted by `updated_at_ms DESC`.
pub fn scan_local_sessions(
    roots: Option<&LocalSessionScanRoots>,
    existing_by_native_key: &BTreeMap<(HarnessKind, String), String>,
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
        if let Some(existing_tid) = existing_by_native_key.get(&key) {
            session.already_imported = true;
            session.existing_thread_id = Some(existing_tid.clone());
        } else {
            session.already_imported = false;
            session.existing_thread_id = None;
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

/// Strictly read-only loader returning the normalized conversation [`TranscriptItem`] list
/// for one discovered external session prior to importing it into Workbench SQLite.
pub fn load_local_session_transcript(
    item: &LocalSessionImportItem,
    roots: Option<&LocalSessionScanRoots>,
) -> Result<Vec<TranscriptItem>, String> {
    let resolved = ResolvedLocalScanRoots::resolve(roots);
    match item.harness {
        HarnessKind::Codex => {
            let path = item
                .source_path
                .as_deref()
                .map(PathBuf::from)
                .ok_or_else(|| {
                    format!(
                        "Codex 会话 {} 缺少源文件路径",
                        item.external_session_id
                    )
                })?;
            let parsed = parse_codex_jsonl_file(&path, true)?;
            Ok(parsed.items)
        }
        HarnessKind::Pi => {
            let path = item
                .source_path
                .as_deref()
                .map(PathBuf::from)
                .ok_or_else(|| format!("Pi 会话 {} 缺少源文件路径", item.external_session_id))?;
            let parsed = parse_pi_jsonl_file(&path, true)?;
            Ok(parsed.items)
        }
        HarnessKind::Agy => {
            let transcript_path = item
                .source_path
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| p.is_file())
                .or_else(|| {
                    let candidate = resolved
                        .agy_cli_root
                        .join("brain")
                        .join(&item.external_session_id)
                        .join(".system_generated")
                        .join("logs")
                        .join("transcript.jsonl");
                    candidate.is_file().then_some(candidate)
                });
            if let Some(path) = transcript_path {
                let parsed = parse_agy_transcript_file(&path, &item.external_session_id, true)?;
                if !parsed.items.is_empty() {
                    return Ok(parsed.items);
                }
            }
            // Fallback: if no brain transcript file exists, extract read-only text from
            // `conversation_summaries.db` `conversations_fts` if available.
            let db_path = resolved.agy_cli_root.join("conversation_summaries.db");
            if db_path.is_file()
                && let Ok(fts_items) =
                    read_agy_fts_fallback_items(&db_path, &item.external_session_id)
                && !fts_items.is_empty()
            {
                return Ok(fts_items);
            }
            Ok(Vec::new())
        }
    }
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

fn collect_jsonl_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if path.is_dir() {
            collect_jsonl_files_recursive(&path, out);
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            out.push(path);
        }
    }
}

fn file_mtime_ms(path: &Path) -> Option<i64> {
    let meta = fs::metadata(path).ok()?;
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
    let Ok(file) = File::open(&index_path) else {
        return map;
    };
    let reader = BufReader::new(file);
    for line in reader.lines().map_while(Result::ok) {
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
    if !codex_home.is_dir() {
        return;
    }
    let index = read_codex_session_index(codex_home);
    let mut files = Vec::new();
    let sessions_dir = codex_home.join("sessions");
    if sessions_dir.is_dir() {
        collect_jsonl_files_recursive(&sessions_dir, &mut files);
    }
    let archived_dir = codex_home.join("archived_sessions");
    if archived_dir.is_dir() {
        collect_jsonl_files_recursive(&archived_dir, &mut files);
    }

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
        "xhigh" | "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

fn parse_codex_jsonl_file(
    path: &Path,
    collect_items: bool,
) -> Result<ParsedCodexSession, String> {
    let file = File::open(path).map_err(|e| format!("无法打开文件: {e}"))?;
    let reader = BufReader::new(file);

    let mut session_id: Option<String> = None;
    let mut cwd = String::new();
    let mut latest_ts_ms: i64 = 0;
    let mut model_id: Option<String> = None;
    let mut thinking_level: Option<ThinkingLevel> = None;
    let mut valid_json_lines = 0usize;

    let mut response_msgs: Vec<(bool, String, String)> = Vec::new();
    let mut event_msgs: Vec<(bool, String, String)> = Vec::new();
    let mut last_agent_fallback: Option<(String, String)> = None;

    for line in reader.lines() {
        let Ok(raw_line) = line else {
            continue;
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
                                    response_msgs.push((
                                        true,
                                        trimmed_text.to_string(),
                                        format_short_time_label(ts_str),
                                    ));
                                }
                            }
                            "assistant" => {
                                let text = extract_codex_content_text(p.get("content"));
                                let trimmed_text = text.trim();
                                if !trimmed_text.is_empty() {
                                    response_msgs.push((
                                        false,
                                        trimmed_text.to_string(),
                                        format_short_time_label(ts_str),
                                    ));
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
                                event_msgs.push((
                                    true,
                                    text.to_string(),
                                    format_short_time_label(ts_str),
                                ));
                            }
                        }
                        "agent_message" => {
                            let text = p
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .trim();
                            if !text.is_empty() {
                                event_msgs.push((
                                    false,
                                    text.to_string(),
                                    format_short_time_label(ts_str),
                                ));
                            }
                        }
                        "task_complete" => {
                            if let Some(msg) = p
                                .get("last_agent_message")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                last_agent_fallback =
                                    Some((msg.to_string(), format_short_time_label(ts_str)));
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

    let mut chosen_msgs = if !response_msgs.is_empty() {
        response_msgs
    } else {
        event_msgs
    };
    let has_assistant = chosen_msgs.iter().any(|(is_user, _, _)| !*is_user);
    if !has_assistant && let Some((text, ts_label)) = last_agent_fallback {
        chosen_msgs.push((false, text, ts_label));
    }

    let first_user_text = chosen_msgs
        .iter()
        .find(|(is_user, _, _)| *is_user)
        .map(|(_, text, _)| text.clone());
    let message_count = chosen_msgs.len();
    let updated_at_ms = if latest_ts_ms > 0 {
        latest_ts_ms
    } else {
        file_mtime_ms(path).unwrap_or(0)
    };

    let items = if collect_items {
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
    step_count: usize,
    last_modified_ms: i64,
    workspace_path: String,
}

fn read_agy_db_summaries(
    db_path: &Path,
    skipped_count: &mut usize,
    skipped_samples: &mut Vec<String>,
) -> HashMap<String, AgyDbSummaryRow> {
    let mut map = HashMap::new();
    if !db_path.is_file() {
        return map;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match Connection::open_with_flags(db_path, flags) {
        Ok(c) => c,
        Err(e) => {
            push_skipped(
                skipped_count,
                skipped_samples,
                format!("agy DB {}: {e}", db_path.display()),
            );
            return map;
        }
    };
    let mut stmt = match conn.prepare(
        "SELECT conversation_id, title, preview, step_count, last_modified_time, workspace_uris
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
        let step_count: i64 = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
        let last_modified_raw: String = row.get::<_, Option<String>>(4)?.unwrap_or_default();
        let workspace_uris: String = row.get::<_, Option<String>>(5)?.unwrap_or_default();
        Ok((
            conversation_id,
            title,
            preview,
            step_count,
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
        let Ok((conversation_id, title, preview, step_count, last_modified_raw, workspace_uris)) =
            row_res
        else {
            continue;
        };
        let cid = conversation_id.trim();
        if cid.is_empty() {
            continue;
        }
        let last_modified_ms = parse_timestamp_to_ms(&last_modified_raw).unwrap_or(0);
        let workspace_path = parse_agy_workspace_uris(&workspace_uris);
        map.insert(
            cid.to_string(),
            AgyDbSummaryRow {
                conversation_id: cid.to_string(),
                title: title.trim().to_string(),
                preview: preview.trim().to_string(),
                step_count: step_count.max(0) as usize,
                last_modified_ms,
                workspace_path,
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
        // Strip optional `localhost` authority if present.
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
    // Normalize Windows `/C:/foo` -> `C:/foo`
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

struct ParsedAgyTranscript {
    updated_at_ms: i64,
    model_id: Option<String>,
    first_user_text: Option<String>,
    message_count: usize,
    items: Vec<TranscriptItem>,
}

fn strip_user_request_tags(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<USER_REQUEST>")
        .and_then(|s| s.strip_suffix("</USER_REQUEST>"))
    {
        inner.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_agy_transcript_file(
    path: &Path,
    conversation_id: &str,
    collect_items: bool,
) -> Result<ParsedAgyTranscript, String> {
    let file = File::open(path).map_err(|e| format!("无法打开文件: {e}"))?;
    let reader = BufReader::new(file);

    let mut valid_json_lines = 0usize;
    let mut latest_ts_ms: i64 = 0;
    let mut model_id: Option<String> = None;
    let mut first_user_text: Option<String> = None;
    let mut message_count = 0usize;
    let mut items = Vec::new();

    for line in reader.lines() {
        let Ok(raw_line) = line else {
            continue;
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

        let step_type = val.get("type").and_then(Value::as_str).unwrap_or_default();
        let step_idx = val
            .get("step_index")
            .and_then(Value::as_i64)
            .unwrap_or(message_count as i64);

        match step_type {
            "USER_INPUT" => {
                let content = val
                    .get("content")
                    .and_then(Value::as_str)
                    .map(strip_user_request_tags)
                    .unwrap_or_default();
                if !content.is_empty() {
                    if first_user_text.is_none() {
                        first_user_text = Some(content.clone());
                    }
                    message_count += 1;
                    if collect_items {
                        let item_id =
                            format!("imp-agy-{}-u-{step_idx}", short_key(conversation_id));
                        items.push(TranscriptItem::user(
                            item_id,
                            content,
                            format_short_time_label(ts_str),
                        ));
                    }
                }
            }
            "PLANNER_RESPONSE" => {
                let content = val
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                if !content.is_empty() {
                    message_count += 1;
                    if collect_items {
                        let item_id =
                            format!("imp-agy-{}-a-{step_idx}", short_key(conversation_id));
                        items.push(TranscriptItem::assistant(
                            item_id,
                            content,
                            format_short_time_label(ts_str),
                            false,
                        ));
                    }
                }
            }
            "ERROR_MESSAGE" => {
                let content = val
                    .get("content")
                    .or_else(|| val.get("error"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                if !content.is_empty() {
                    message_count += 1;
                    if collect_items {
                        let item_id =
                            format!("imp-agy-{}-e-{step_idx}", short_key(conversation_id));
                        items.push(TranscriptItem::system_notice(
                            item_id,
                            content,
                            format_short_time_label(ts_str),
                        ));
                    }
                }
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
        first_user_text,
        message_count,
        items,
    })
}

fn read_agy_fts_fallback_items(
    db_path: &Path,
    conversation_id: &str,
) -> Result<Vec<TranscriptItem>, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags).map_err(|e| e.to_string())?;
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
    for row in rows.flatten() {
        let (chunk_ix, user_body, agent_body) = row;
        let u = user_body.trim();
        if !u.is_empty() {
            items.push(TranscriptItem::user(
                format!("imp-agy-{}-ftsu-{chunk_ix}", short_key(conversation_id)),
                u,
                "",
            ));
        }
        let a = agent_body.trim();
        if !a.is_empty() {
            items.push(TranscriptItem::assistant(
                format!("imp-agy-{}-ftsa-{chunk_ix}", short_key(conversation_id)),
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
    if !agy_cli_root.is_dir() {
        return;
    }

    let db_path = agy_cli_root.join("conversation_summaries.db");
    let mut db_rows = read_agy_db_summaries(&db_path, skipped_count, skipped_samples);

    let brain_dir = agy_cli_root.join("brain");
    if brain_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&brain_dir)
    {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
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
            let transcript_path = conv_dir
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if !transcript_path.is_file() {
                continue;
            }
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
                        message_count: parsed.message_count,
                        source_path: Some(transcript_path.to_string_lossy().into_owned()),
                        model_id: parsed.model_id,
                        thinking_level: None,
                        already_imported: false,
                        existing_thread_id: None,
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

    // Include remaining summaries present in `conversation_summaries.db` that don't yet have a
    // `brain/<id>/.system_generated/logs/transcript.jsonl` file on disk.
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
            message_count: row.step_count,
            source_path: None,
            model_id: None,
            thinking_level: None,
            already_imported: false,
            existing_thread_id: None,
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
    if !pi_sessions_dir.is_dir() {
        return;
    }
    let mut files = Vec::new();
    collect_jsonl_files_recursive(pi_sessions_dir, &mut files);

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
    let file = File::open(path).map_err(|e| format!("无法打开文件: {e}"))?;
    let reader = BufReader::new(file);

    let mut session_id: Option<String> = None;
    let mut cwd = String::new();
    let mut latest_ts_ms: i64 = 0;
    let mut model_id: Option<String> = None;
    let mut thinking_level: Option<ThinkingLevel> = None;
    let mut first_user_text: Option<String> = None;
    let mut message_count = 0usize;
    let mut items = Vec::new();
    let mut valid_json_lines = 0usize;

    for line in reader.lines() {
        let Ok(raw_line) = line else {
            continue;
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
        match record_type {
            "session" => {
                if session_id.is_none() {
                    session_id = val
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                if cwd.is_empty()
                    && let Some(c) = val
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    cwd = c.to_string();
                }
            }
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
                                first_user_text = Some(trimmed_text.to_string());
                            }
                            let idx = message_count;
                            message_count += 1;
                            if collect_items {
                                let suffix = if entry_id.is_empty() {
                                    idx.to_string()
                                } else {
                                    entry_id.to_string()
                                };
                                items.push(TranscriptItem::user(
                                    format!(
                                        "imp-pi-{}-u-{suffix}",
                                        short_key(session_id.as_deref().unwrap_or("pi"))
                                    ),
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
                                    entry_id.to_string()
                                };
                                items.push(TranscriptItem::assistant(
                                    format!(
                                        "imp-pi-{}-a-{suffix}",
                                        short_key(session_id.as_deref().unwrap_or("pi"))
                                    ),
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

    if valid_json_lines == 0 {
        return Err("文件为空或非合法 JSONL".to_string());
    }
    let session_id = session_id.ok_or_else(|| "缺少 Pi session header id".to_string())?;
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
        first_user_text,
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
// Dependency-free RFC3339 / SQLite datetime parser
// ============================================================================

/// Extracts a concise `HH:MM` label from an ISO-8601 / SQLite timestamp string.
fn format_short_time_label(ts: &str) -> String {
    let trimmed = ts.trim();
    let time_part = trimmed
        .split_once('T')
        .or_else(|| trimmed.split_once(' '))
        .map(|(_, t)| t)
        .unwrap_or("");
    if time_part.len() >= 5 && &time_part[2..3] == ":" {
        time_part[..5].to_string()
    } else {
        String::new()
    }
}

/// Parses RFC3339 / ISO-8601 / SQLite datetime strings (e.g.
/// `2026-12-19T03:24:28.401Z`, `2026-12-05 13:44:58.59100388+00:00`,
/// `2026-12-19T11:24:28+08:00`) into Unix epoch milliseconds.
pub fn parse_timestamp_to_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut rest = &s[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        let frac = &after_dot[..digits_len];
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
        rest = &after_dot[digits_len..];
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
            let tz = &rest_trimmed[1..];
            let (tz_h, tz_m) = if tz.len() >= 5 && &tz[2..3] == ":" {
                (tz[0..2].parse::<i64>().ok()?, tz[3..5].parse::<i64>().ok()?)
            } else if tz.len() >= 4 {
                (tz[0..2].parse::<i64>().ok()?, tz[2..4].parse::<i64>().ok()?)
            } else {
                (0, 0)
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

    fn build_three_engine_fixtures(root: &Path) -> LocalSessionScanRoots {
        let codex_home = root.join("codex");
        let agy_root = root.join("agy");
        let pi_sessions = root.join("pi_sessions");

        // 1. Codex fixtures: session_index.jsonl + active rollout + archived duplicate + corrupt file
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
        // Duplicate session ID in archived_sessions should be deduped against sessions/
        write_file(
            &codex_home.join("archived_sessions/rollout-codex-001-dup.jsonl"),
            r#"{"timestamp":"2026-12-19T09:50:00.000Z","type":"session_meta","payload":{"id":"codex-sid-001","cwd":"/work/repo-alpha"}}"#,
        );
        // Corrupt & empty codex files must be safely skipped
        write_file(
            &codex_home.join("sessions/2026/12/19/corrupt.jsonl"),
            "{broken json!!!\n",
        );
        write_file(&codex_home.join("sessions/2026/12/19/empty.jsonl"), "");

        // 2. Antigravity (`agy`) fixtures: conversation_summaries.db + brain transcript + summary-only + corrupt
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

        // 1 codex + 2 agy (1 transcript + 1 fts-only) + 1 pi = 4 valid sessions
        assert_eq!(summary.sessions.len(), 4, "sessions: {:#?}", summary.sessions);
        // 2 bad codex + 1 bad agy + 1 bad pi = 4 skipped corrupt/empty files
        assert_eq!(summary.skipped_count, 4, "skipped: {:?}", summary.skipped_samples);

        let codex = summary
            .sessions
            .iter()
            .find(|s| s.harness == HarnessKind::Codex)
            .expect("codex session");
        assert_eq!(codex.external_session_id, "codex-sid-001");
        assert_eq!(codex.title, "Codex 索引标题：修复网络重试");
        assert_eq!(codex.workspace_path, "/work/repo-alpha");
        assert_eq!(codex.message_count, 2);
        assert_eq!(codex.model_id.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(codex.thinking_level, Some(ThinkingLevel::Max));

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
        assert_eq!(agy.workspace_path, "/work/repo beta");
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
        assert_eq!(pi.workspace_path, "/work/repo-gamma");
        assert_eq!(pi.message_count, 2);
        assert_eq!(
            pi.model_id.as_deref(),
            Some("magpie/chaos/cpa/gpt-6.3-astra")
        );
        assert_eq!(pi.thinking_level, Some(ThinkingLevel::High));
        assert!(pi.source_path.as_deref().is_some_and(|p| p.ends_with(".jsonl")));
    }

    #[test]
    fn wo_006_idempotent_import_workspace_mapping_and_core_runtime_e2e() {
        let tmp = TempTestDir::new("import_e2e");
        let roots = build_three_engine_fixtures(&tmp.path);

        // Pre-seed one existing workspace (`/work/repo-alpha`) in a temporary SQLite DB so import
        // reuses it and auto-creates beta/gamma.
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

        // 1. Scan via UiCommand::ScanLocalSessions
        runtime
            .try_send(UiCommand::ScanLocalSessions {
                roots: Some(roots.clone()),
            })
            .unwrap();
        let scanned = match recv_event(&runtime) {
            CoreEvent::LocalSessionsScanned(s) => s,
            other => panic!("expected LocalSessionsScanned, got {other:?}"),
        };
        assert_eq!(scanned.sessions.len(), 4);
        assert!(scanned.sessions.iter().all(|s| !s.already_imported));

        // 2. Import all discovered sessions via UiCommand::ImportLocalSessions
        let items: Vec<LocalSessionImportItem> = scanned
            .sessions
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
        // Existing alpha reused; beta and gamma auto-created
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

        // 4. Re-scanning must mark all 4 sessions as already_imported with existing_thread_id
        runtime
            .try_send(UiCommand::ScanLocalSessions {
                roots: Some(roots.clone()),
            })
            .unwrap();
        let rescanned = match recv_event(&runtime) {
            CoreEvent::LocalSessionsScanned(s) => s,
            other => panic!("expected rescanned LocalSessionsScanned, got {other:?}"),
        };
        assert!(rescanned.sessions.iter().all(|s| s.already_imported));
        assert!(
            rescanned
                .sessions
                .iter()
                .all(|s| s.existing_thread_id.is_some())
        );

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

        // 6. Same external_session_id across DIFFERENT harnesses is allowed (dedupe key is (harness, id))
        let cross_harness_item = LocalSessionImportItem {
            harness: HarnessKind::Agy,
            external_session_id: "codex-sid-001".to_string(),
            title: "跨引擎同 ID 会话".to_string(),
            workspace_path: "/work/repo-alpha".to_string(),
            updated_at_ms: 1_790_000_123_000,
            source_path: None,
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
    fn wo_006_read_only_scan_real_local_directories_smoke() {
        let now_ms = crate::store::unix_epoch_ms();
        let summary = scan_local_sessions(None, &BTreeMap::new(), now_ms);
        // Strictly read-only smoke verification: must never panic and every discovered item
        // must carry a non-empty external_session_id and title.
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
        eprintln!(
            "[WO-006 real read-only scan] total={} (codex={}, agy={}, pi={}), skipped={}",
            summary.sessions.len(),
            codex_cnt,
            agy_cnt,
            pi_cnt,
            summary.skipped_count
        );
    }
}
