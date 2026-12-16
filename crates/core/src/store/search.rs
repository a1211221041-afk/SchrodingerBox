//! SQLite full-text search (Schema v11 FTS5 `trigram` + `<3`-char safe `LIKE` fallback),
//! strict index-boundary synchronization (`user` + finalized `assistant` bodies only),
//! shared `LIKE` pattern escaping (used by both local & remote shared-workspace search),
//! and match snippet/highlight projection (`V3-16`).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params, types::Value};

use crate::model::{
    DEFAULT_SEARCH_SNIPPET_MAX_CHARS, SearchMatchRole, SequencedTranscriptItem, ThreadSearchPage,
    ThreadSearchResult, ThreadSummary, TranscriptItem, TranscriptPage, TranscriptSearchHit,
    build_match_snippet, extract_indexable_transcript_content, find_highlight_spans,
    split_search_terms, text_matches_all_terms,
};

use super::{StoreError, WorkbenchDb, parse_thread_summary_row};

/// Maximum tail span loaded continuously when jumping to a historical `item_seq` before falling
/// back to a bounded centered window (protects memory on 2000-item stress threads).
const MAX_CONTINUOUS_JUMP_TAIL_ITEMS: usize = 200;
const JUMP_CONTEXT_BEFORE_ITEMS: usize = 8;

/// Escapes `%`, `_`, and `\` for SQLite `LIKE ... ESCAPE '\'` clauses.
///
/// Shared between local thread search (`store/search.rs`) and remote shared-workspace thread
/// listing (`store/mod.rs::list_shared_workspace_threads`).
pub(crate) fn escape_like_pattern(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            other => escaped.push(other),
        }
    }
    escaped
}

/// Synchronizes a single `transcript_items` row into `transcript_fts` using its SQLite `rowid`
/// for O(log N) updates and zero duplicate/ghost entries.
///
/// Strict index boundary:
/// - Only `UserMessage` (with V3-11 annotation wrapper tags stripped) and finalized
///   `AssistantMessage { is_streaming: false, .. }` enter `transcript_fts`.
/// - Streaming assistant drafts, tool calls, tool logs, `payload_blobs`, interactions, and
///   system notices are strictly excluded (and removed if previously indexed).
pub(super) fn sync_transcript_fts_row(
    conn: &Connection,
    rowid: i64,
    thread_id: &str,
    item_seq: i64,
    item: &TranscriptItem,
) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM transcript_fts WHERE rowid = ?1", params![rowid])?;
    if let Some((role, clean_content)) = extract_indexable_transcript_content(item) {
        conn.execute(
            "INSERT INTO transcript_fts (rowid, thread_id, item_seq, item_id, role, content)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                rowid,
                thread_id,
                item_seq,
                item.id(),
                role.code(),
                clean_content,
            ],
        )?;
    }
    Ok(())
}

/// Inserts an indexable `TranscriptItem` into `transcript_fts` using a caller-owned prepared
/// statement (used by `StressBatchWriter` for fast bulk seeding).
pub(super) fn insert_transcript_fts_with_stmt(
    stmt: &mut rusqlite::Statement<'_>,
    rowid: i64,
    thread_id: &str,
    item_seq: i64,
    item: &TranscriptItem,
) -> rusqlite::Result<()> {
    if let Some((role, clean_content)) = extract_indexable_transcript_content(item) {
        stmt.execute(params![
            rowid,
            thread_id,
            item_seq,
            item.id(),
            role.code(),
            clean_content,
        ])?;
    }
    Ok(())
}

/// Rebuilds `transcript_fts` from existing `transcript_items` inside the Schema v10 → v11
/// migration transaction. Only `user` and finalized `assistant` (`is_streaming = false`) items
/// are backfilled; `payload_blobs` and tool logs are never touched.
pub(super) fn backfill_transcript_fts_in_tx(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute("DELETE FROM transcript_fts", [])?;

    let mut select_stmt = conn.prepare(
        "SELECT rowid, thread_id, item_seq, payload_json
         FROM transcript_items
         WHERE item_kind IN ('user', 'assistant')
         ORDER BY rowid ASC",
    )?;
    let mut insert_stmt = conn.prepare(
        "INSERT INTO transcript_fts (rowid, thread_id, item_seq, item_id, role, content)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;

    let mut rows = select_stmt.query([])?;
    let mut indexed = 0usize;
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let thread_id: String = row.get(1)?;
        let item_seq: i64 = row.get(2)?;
        let payload_json: String = row.get(3)?;
        let Ok(item) = serde_json::from_str::<TranscriptItem>(&payload_json) else {
            continue;
        };
        if let Some((role, clean_content)) = extract_indexable_transcript_content(&item) {
            insert_stmt.execute(params![
                rowid,
                thread_id,
                item_seq,
                item.id(),
                role.code(),
                clean_content,
            ])?;
            indexed += 1;
        }
    }
    Ok(indexed)
}

/// Escapes `>= 3`-character terms as double-quoted FTS5 trigram phrases separated by implicit AND.
fn format_fts5_match_query(fts_terms: &[&str]) -> String {
    fts_terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Appends the `WHERE` predicate for `transcript_fts` (combining FTS5 `trigram` `MATCH` for
/// terms with `>= 3` chars and escaped `LIKE` fallback for `< 3`-char short terms such as 1–2
/// character Chinese words or short code tokens).
fn build_fts_where_clause(
    fts_terms: &[&str],
    short_terms: &[&str],
    sql_params: &mut Vec<Value>,
) -> String {
    let mut clauses = Vec::new();
    if !fts_terms.is_empty() {
        let idx = sql_params.len() + 1;
        sql_params.push(Value::Text(format_fts5_match_query(fts_terms)));
        clauses.push(format!("transcript_fts MATCH ?{idx}"));
    }
    for short in short_terms {
        let idx = sql_params.len() + 1;
        sql_params.push(Value::Text(format!("%{}%", escape_like_pattern(short))));
        clauses.push(format!("content LIKE ?{idx} ESCAPE '\\'"));
    }
    if clauses.is_empty() {
        "1 = 0".to_string()
    } else {
        clauses.join(" AND ")
    }
}

/// Appends the `WHERE` predicate matching `t.title` against all query terms (case-insensitive).
fn build_title_where_clause(terms: &[&str], sql_params: &mut Vec<Value>) -> String {
    let mut clauses = Vec::with_capacity(terms.len());
    for term in terms {
        let idx = sql_params.len() + 1;
        sql_params.push(Value::Text(format!("%{}%", escape_like_pattern(term))));
        clauses.push(format!("t.title LIKE ?{idx} ESCAPE '\\' COLLATE NOCASE"));
    }
    if clauses.is_empty() {
        "1 = 0".to_string()
    } else {
        format!("({})", clauses.join(" AND "))
    }
}

const THREAD_SUMMARY_SELECT_COLUMNS: &str = "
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
     LIMIT 1)
";

impl WorkbenchDb {
    /// Performs paginated SQLite thread & FTS5 full-text body search returning lightweight
    /// [`ThreadSummary`] rows together with per-thread title/snippet highlight metadata (`V3-16`).
    ///
    /// - Empty query: fast index-only pagination on `threads` (zero transcript reads).
    /// - Non-empty query: matches `threads.title` OR indexed `transcript_fts` (`user` and finalized
    ///   `assistant` messages only; `payload_blobs` and tool logs are never indexed).
    /// - Automatically uses FTS5 `trigram` `MATCH` for `>= 3`-char terms (Chinese substrings & code
    ///   identifiers like `ERR_AUTH_403` / `snake_case_fn`) and safe `LIKE ... ESCAPE '\'` fallback
    ///   for `< 3`-char short terms (such as 1–2 char Chinese words).
    pub fn search_threads(
        &self,
        query: &str,
        inbox_only: bool,
        page: usize,
        page_size: usize,
        now_ms: i64,
    ) -> Result<ThreadSearchPage, StoreError> {
        let page_size = page_size.max(1);
        let terms = split_search_terms(query);
        let has_query = !terms.is_empty();
        let offset = (page.saturating_mul(page_size)) as i64;
        let limit = page_size as i64;

        if !has_query {
            return self.list_threads_without_query(query, inbox_only, page, page_size, limit, offset, now_ms);
        }

        let mut fts_terms: Vec<&str> = Vec::new();
        let mut short_terms: Vec<&str> = Vec::new();
        for &term in &terms {
            if term.chars().count() >= 3 {
                fts_terms.push(term);
            } else {
                short_terms.push(term);
            }
        }

        // 1. Query matching thread IDs from `transcript_fts` once and keep the SQL clean & fast.
        let mut fts_params: Vec<Value> = Vec::new();
        let fts_where = build_fts_where_clause(&fts_terms, &short_terms, &mut fts_params);

        let mut count_params = fts_params.clone();
        let title_where_count = build_title_where_clause(&terms, &mut count_params);
        let inbox_pred = if inbox_only {
            "t.pending_count > 0 AND "
        } else {
            ""
        };
        let count_sql = format!(
            "SELECT COUNT(*)
             FROM threads t
             WHERE {inbox_pred}(
                 {title_where_count}
                 OR t.id IN (SELECT DISTINCT thread_id FROM transcript_fts WHERE {fts_where})
             )"
        );
        let total_matches: usize = self.conn.query_row(
            &count_sql,
            rusqlite::params_from_iter(count_params.iter()),
            |r| Ok(r.get::<_, i64>(0)? as usize),
        )?;

        let mut list_params = fts_params.clone();
        let title_where_list = build_title_where_clause(&terms, &mut list_params);
        let limit_idx = list_params.len() + 1;
        list_params.push(Value::Integer(limit));
        let offset_idx = list_params.len() + 1;
        list_params.push(Value::Integer(offset));

        let list_sql = format!(
            "SELECT {THREAD_SUMMARY_SELECT_COLUMNS}
             FROM threads t
             WHERE {inbox_pred}(
                 {title_where_list}
                 OR t.id IN (SELECT DISTINCT thread_id FROM transcript_fts WHERE {fts_where})
             )
             ORDER BY t.updated_at_ms DESC, t.id ASC
             LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
        );

        let mut threads: Vec<ThreadSummary> = Vec::new();
        {
            let mut stmt = self.conn.prepare(&list_sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(list_params.iter()), |row| {
                parse_thread_summary_row(row, now_ms)
            })?;
            for row in rows {
                threads.push(row?);
            }
        }

        // 2. For only the threads on this page, fetch best body match snippet & per-thread hit count.
        let mut results = Vec::with_capacity(threads.len());
        if !threads.is_empty() {
            let page_hits = self.load_page_body_hits(&threads, &fts_where, &fts_params, &terms)?;
            for thread in &threads {
                let title_matched = text_matches_all_terms(&thread.title, &terms);
                let title_highlights = if title_matched {
                    find_highlight_spans(&thread.title, &terms)
                } else {
                    Vec::new()
                };
                let (body_hit, body_match_count) = page_hits
                    .get(&thread.id)
                    .cloned()
                    .unwrap_or((None, 0));
                results.push(ThreadSearchResult {
                    thread_id: thread.id.clone(),
                    title_matched,
                    title_highlights,
                    body_hit,
                    body_match_count,
                });
            }
        }

        let has_more = page
            .saturating_add(1)
            .saturating_mul(page_size)
            < total_matches;

        Ok(ThreadSearchPage {
            query: query.to_string(),
            inbox_only,
            page,
            page_size,
            total_matches,
            has_more,
            threads,
            results,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn list_threads_without_query(
        &self,
        query: &str,
        inbox_only: bool,
        page: usize,
        page_size: usize,
        limit: i64,
        offset: i64,
        now_ms: i64,
    ) -> Result<ThreadSearchPage, StoreError> {
        let total_matches: usize = if inbox_only {
            self.conn.query_row(
                "SELECT COUNT(*) FROM threads WHERE pending_count > 0",
                [],
                |r| Ok(r.get::<_, i64>(0)? as usize),
            )?
        } else {
            self.conn
                .query_row("SELECT COUNT(*) FROM threads", [], |r| {
                    Ok(r.get::<_, i64>(0)? as usize)
                })?
        };

        let where_clause = if inbox_only {
            "WHERE t.pending_count > 0"
        } else {
            ""
        };
        let sql = format!(
            "SELECT {THREAD_SUMMARY_SELECT_COLUMNS}
             FROM threads t
             {where_clause}
             ORDER BY t.updated_at_ms DESC, t.id ASC
             LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows =
            stmt.query_map(params![limit, offset], |row| parse_thread_summary_row(row, now_ms))?;
        let mut threads = Vec::new();
        for r in rows {
            threads.push(r?);
        }

        let has_more = page
            .saturating_add(1)
            .saturating_mul(page_size)
            < total_matches;

        Ok(ThreadSearchPage {
            query: query.to_string(),
            inbox_only,
            page,
            page_size,
            total_matches,
            has_more,
            threads,
            results: Vec::new(),
        })
    }

    fn load_page_body_hits(
        &self,
        threads: &[ThreadSummary],
        fts_where: &str,
        fts_params: &[Value],
        terms: &[&str],
    ) -> Result<BTreeMap<String, (Option<TranscriptSearchHit>, usize)>, StoreError> {
        let page_ids: BTreeSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
        let mut hits_by_thread: BTreeMap<String, (Option<TranscriptSearchHit>, usize)> =
            BTreeMap::new();

        let mut query_params = fts_params.to_vec();
        let mut placeholders = Vec::with_capacity(page_ids.len());
        for tid in &page_ids {
            let idx = query_params.len() + 1;
            query_params.push(Value::Text((*tid).to_string()));
            placeholders.push(format!("?{idx}"));
        }
        let in_list = placeholders.join(", ");

        // Order descending by `item_seq` so the first row seen per thread is the most recent
        // matching message while counting all matching rows for that thread.
        let sql = format!(
            "SELECT thread_id, item_seq, item_id, role, content
             FROM transcript_fts
             WHERE {fts_where} AND thread_id IN ({in_list})
             ORDER BY item_seq DESC"
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(query_params.iter()))?;
        while let Some(row) = rows.next()? {
            let thread_id: String = row.get(0)?;
            let item_seq: i64 = row.get(1)?;
            let item_id: String = row.get(2)?;
            let role_code: String = row.get(3)?;
            let content: String = row.get(4)?;

            let entry = hits_by_thread.entry(thread_id).or_insert((None, 0));
            entry.1 += 1;
            if entry.0.is_none() {
                let role = SearchMatchRole::from_code(&role_code).unwrap_or(SearchMatchRole::Assistant);
                let (snippet, snippet_highlights, source_highlight) =
                    build_match_snippet(&content, terms, DEFAULT_SEARCH_SNIPPET_MAX_CHARS);
                entry.0 = Some(TranscriptSearchHit {
                    item_seq,
                    item_id,
                    role,
                    snippet,
                    snippet_highlights,
                    source_highlight,
                });
            }
        }

        Ok(hits_by_thread)
    }

    /// Loads a transcript page guaranteed to include `target_seq` when jumping from a full-text
    /// search result (`V3-16`).
    ///
    /// - If `target_seq` is already within the most recent `tail_limit` items, delegates directly
    ///   to [`Self::load_transcript_tail`].
    /// - If `target_seq` is within `MAX_CONTINUOUS_JUMP_TAIL_ITEMS` of the tail, loads continuously
    ///   from a small lead-in before `target_seq` through the latest message.
    /// - On very long threads (> 200 items after `target_seq`), loads a memory-bounded window
    ///   anchored around `target_seq` so jumping never loads thousands of rows at once.
    pub fn load_transcript_window_covering_seq(
        &self,
        thread_id: &str,
        target_seq: i64,
        tail_limit: usize,
    ) -> Result<TranscriptPage, StoreError> {
        let tail_limit = tail_limit.max(1);
        let total_items: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM transcript_items WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok(r.get::<_, i64>(0)? as usize),
        )?;
        if total_items == 0 {
            return self.build_transcript_page(thread_id, Vec::new(), 0);
        }

        let items_from_target: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM transcript_items
             WHERE thread_id = ?1 AND item_seq >= ?2",
            params![thread_id, target_seq],
            |r| Ok(r.get::<_, i64>(0)? as usize),
        )?;

        if items_from_target == 0 || items_from_target <= tail_limit {
            return self.load_transcript_tail(thread_id, tail_limit);
        }

        if items_from_target <= MAX_CONTINUOUS_JUMP_TAIL_ITEMS {
            return self.load_transcript_tail(
                thread_id,
                items_from_target.saturating_add(JUMP_CONTEXT_BEFORE_ITEMS),
            );
        }

        // Bounded window around `target_seq`: up to `JUMP_CONTEXT_BEFORE_ITEMS` preceding items +
        // up to `tail_limit` items starting at `target_seq`.
        let mut before_items = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, payload_json
                 FROM transcript_items
                 WHERE thread_id = ?1 AND item_seq < ?2
                 ORDER BY item_seq DESC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                params![thread_id, target_seq, JUMP_CONTEXT_BEFORE_ITEMS as i64],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )?;
            for row in rows {
                let (item_seq, json) = row?;
                let item: TranscriptItem = serde_json::from_str(&json)?;
                before_items.push(SequencedTranscriptItem { item_seq, item });
            }
            before_items.reverse();
        }

        let mut from_items = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT item_seq, payload_json
                 FROM transcript_items
                 WHERE thread_id = ?1 AND item_seq >= ?2
                 ORDER BY item_seq ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                params![thread_id, target_seq, tail_limit as i64],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )?;
            for row in rows {
                let (item_seq, json) = row?;
                let item: TranscriptItem = serde_json::from_str(&json)?;
                from_items.push(SequencedTranscriptItem { item_seq, item });
            }
        }

        before_items.extend(from_items);
        self.build_transcript_page(thread_id, before_items, total_items)
    }

    /// Deletes a local thread and cascades its transcript items, attachments, blobs, and FTS5 rows
    /// via SQLite foreign-key cascade + `trg_transcript_items_after_delete` (`V3-16`).
    pub fn delete_thread(&mut self, thread_id: &str) -> Result<bool, StoreError> {
        let deleted = self
            .conn
            .execute("DELETE FROM threads WHERE id = ?1", params![thread_id])?;
        Ok(deleted > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        DraftAnnotation, HarnessKind, SearchJumpTarget, ThreadRunState, ToolCallRecord,
        ToolPayload, ToolStatus, TurnMetrics, WorkbenchStore, format_prompt_with_annotations,
    };
    use crate::store::{INLINE_PAYLOAD_PREVIEW_BYTES, schema, unix_epoch_ms};
    use crate::theme::ToolCategory;

    fn sample_command_tool(id: &str, command: &str, output: String, status: ToolStatus) -> TranscriptItem {
        TranscriptItem::tool_call(ToolCallRecord {
            id: id.into(),
            category: ToolCategory::Exec,
            tool_name: "shell".into(),
            summary: command.into(),
            status,
            line_count: Some(output.lines().count().max(1)),
            duration_ms: Some(25),
            payload: ToolPayload::Command {
                command: command.into(),
                output,
                exit_code: Some(if status == ToolStatus::Failed { 1 } else { 0 }),
                cwd: None,
            },
            expanded: false,
        })
    }

    #[test]
    fn v3_16_schema_v10_to_v11_migration_backfills_history_and_verifies_fts5() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-wb-migrate-v10-to-v11-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy-v10.sqlite");
        let t0 = 1_767_000_000_000_i64;

        // 1. Seed a genuine Schema v10 database with historical user/assistant/streaming/tool/blob rows.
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
                 CREATE TABLE draft_attachments (draft_key TEXT NOT NULL REFERENCES drafts(draft_key) ON DELETE CASCADE, ordinal INTEGER NOT NULL, attachment_id TEXT NOT NULL, rel_path TEXT NOT NULL, mime_type TEXT NOT NULL, byte_len INTEGER NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL, sha256 TEXT NOT NULL, file_name TEXT, created_at_ms INTEGER NOT NULL, PRIMARY KEY (draft_key, ordinal), UNIQUE (draft_key, attachment_id));
                 CREATE TABLE message_attachments (thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE, item_id TEXT NOT NULL, ordinal INTEGER NOT NULL, attachment_id TEXT NOT NULL, rel_path TEXT NOT NULL, mime_type TEXT NOT NULL, byte_len INTEGER NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL, sha256 TEXT NOT NULL, file_name TEXT, created_at_ms INTEGER NOT NULL, PRIMARY KEY (thread_id, item_id, ordinal), UNIQUE (thread_id, item_id, attachment_id), FOREIGN KEY (thread_id, item_id) REFERENCES transcript_items(thread_id, item_id) ON DELETE CASCADE);
                 CREATE TABLE delegation_requests (id TEXT PRIMARY KEY, caller_principal TEXT NOT NULL, request_id TEXT NOT NULL, payload_hash TEXT NOT NULL, parent_thread_id TEXT, child_thread_id TEXT, target_host_id TEXT, workspace_id TEXT NOT NULL, harness TEXT NOT NULL, phase TEXT NOT NULL, native_acceptance_json TEXT, result_cursor_seq INTEGER, error_message TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, worktree_branch TEXT, worktree_base_ref TEXT, worktree_path TEXT, UNIQUE (caller_principal, request_id));
                 CREATE TABLE delegation_watches (id TEXT PRIMARY KEY, delegation_request_id TEXT, target_thread_id TEXT NOT NULL, target_host_id TEXT, notify_thread_id TEXT NOT NULL, state TEXT NOT NULL, terminal_outcome TEXT, result_cursor_seq INTEGER, failure_reason TEXT, delivery_acceptance_json TEXT, created_at_ms INTEGER NOT NULL, expires_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, delivered_at_ms INTEGER);
                 CREATE TABLE app_preferences (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE paired_peers (host_id TEXT PRIMARY KEY, display_name TEXT NOT NULL, cert_sha256 TEXT NOT NULL UNIQUE, endpoints_json TEXT NOT NULL, relay_url TEXT, paired_at_ms INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE shared_workspaces (shared_workspace_id TEXT PRIMARY KEY, project_id TEXT NOT NULL UNIQUE REFERENCES projects(id) ON DELETE CASCADE, enabled INTEGER NOT NULL DEFAULT 1, updated_at_ms INTEGER NOT NULL);
                 INSERT INTO schema_migrations VALUES (1,'001',1),(2,'002',1),(3,'003',1),(4,'004',1),(5,'005',1),(6,'006',1),(7,'007',1),(8,'008',1),(9,'009',1),(10,'010',1);
                 INSERT INTO projects VALUES ('ws-v10', 'v10-repo', 'D:\\v10-repo', 'V10', 1767000000000, 'allow');
                 INSERT INTO threads (id, project_id, title, harness, status_kind, created_at_ms, updated_at_ms) VALUES ('thr-v10-1', 'ws-v10', '普通历史标题', 'codex', 'idle', 1767000000000, 1767000000000);",
            )
            .unwrap();

            let user_item = TranscriptItem::user(
                "u-hist-1",
                "线上网关抛出 ERR_CONNECTION_REFUSED 并且连接池耗尽",
                "昨天",
            );
            let assistant_final = TranscriptItem::assistant(
                "a-hist-2",
                "建议检查 snake_case_fn 中的重试退避逻辑并调大超时。",
                "昨天",
                false,
            );
            let assistant_streaming = TranscriptItem::assistant(
                "a-stream-3",
                "流式中间草稿 STREAMING_INTERIM_TOKEN_999 尚未完成",
                "昨天",
                true,
            );
            let tool_item = sample_command_tool(
                "tool-hist-4",
                "cargo test",
                "TOOL_LOG_EXCLUDED_TOKEN_777".into(),
                ToolStatus::Succeeded,
            );
            let wrapped_user = TranscriptItem::user(
                "u-wrapped-5",
                format_prompt_with_annotations(
                    "保留这条干净正文",
                    &[DraftAnnotation::new(
                        "ann-legacy",
                        "a-hist-2",
                        0..6,
                        "WRAPPED_QUOTE_EXCLUDED_888",
                        "WRAPPED_NOTE_EXCLUDED_888",
                    )],
                ),
                "昨天",
            );

            for (seq, kind, item) in [
                (1_i64, "user", &user_item),
                (2_i64, "assistant", &assistant_final),
                (3_i64, "assistant", &assistant_streaming),
                (4_i64, "tool_call", &tool_item),
                (5_i64, "user", &wrapped_user),
            ] {
                conn.execute(
                    "INSERT INTO transcript_items (thread_id, item_seq, item_id, item_kind, payload_json, created_at_ms)
                     VALUES ('thr-v10-1', ?1, ?2, ?3, ?4, ?5)",
                    params![seq, item.id(), kind, serde_json::to_string(item).unwrap(), t0 + seq],
                )
                .unwrap();
            }

            conn.execute(
                "INSERT INTO payload_blobs (thread_id, item_id, kind, content, byte_len, line_count, updated_at_ms)
                 VALUES ('thr-v10-1', 'tool-hist-4', 'command_output', 'BLOB_EXCLUDED_TOKEN_666', 23, 1, ?1)",
                params![t0 + 10],
            )
            .unwrap();
        }

        // 2. Open with v11 WorkbenchDb -> migrates v10 -> v11 and backfills only clean user + finalized assistant items.
        {
            let db = WorkbenchDb::open(&db_path).expect("migrate v10 -> v11");
            assert_eq!(db.schema_version(), schema::CURRENT_SCHEMA_VERSION);
            assert_eq!(db.schema_version(), 11);

            let fts_count: i64 = db
                .conn()
                .query_row("SELECT COUNT(*) FROM transcript_fts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                fts_count, 3,
                "only 2 user messages + 1 finalized assistant message should be backfilled into transcript_fts"
            );

            // Code identifier backfilled via FTS5 trigram.
            let err_page = db
                .search_threads("ERR_CONNECTION_REFUSED", false, 0, 20, t0 + 100)
                .unwrap();
            assert_eq!(err_page.total_matches, 1);
            assert_eq!(err_page.results.len(), 1);
            let hit = err_page.results[0].body_hit.as_ref().expect("body hit");
            assert_eq!(hit.item_seq, 1);
            assert_eq!(hit.item_id, "u-hist-1");
            assert_eq!(hit.role, SearchMatchRole::User);
            assert!(!hit.snippet_highlights.is_empty());
            assert!(hit.source_highlight.is_some());

            // Finalized assistant message backfilled.
            let fn_page = db
                .search_threads("snake_case_fn", false, 0, 20, t0 + 100)
                .unwrap();
            assert_eq!(fn_page.total_matches, 1);
            let fn_hit = fn_page.results[0].body_hit.as_ref().expect("assistant hit");
            assert_eq!(fn_hit.item_seq, 2);
            assert_eq!(fn_hit.item_id, "a-hist-2");
            assert_eq!(fn_hit.role, SearchMatchRole::Assistant);

            // Clean body kept while annotation wrapper tags excluded.
            let clean_page = db
                .search_threads("干净正文", false, 0, 20, t0 + 100)
                .unwrap();
            assert_eq!(clean_page.total_matches, 1);
            assert_eq!(clean_page.results[0].body_hit.as_ref().unwrap().item_seq, 5);

            for forbidden in [
                "STREAMING_INTERIM_TOKEN_999",
                "TOOL_LOG_EXCLUDED_TOKEN_777",
                "BLOB_EXCLUDED_TOKEN_666",
                "user_annotations",
                "quoted_excerpt",
                "WRAPPED_QUOTE_EXCLUDED_888",
                "WRAPPED_NOTE_EXCLUDED_888",
            ] {
                let res = db.search_threads(forbidden, false, 0, 20, t0 + 100).unwrap();
                assert_eq!(
                    res.total_matches, 0,
                    "forbidden token '{forbidden}' must NOT enter transcript_fts"
                );
            }
        }

        // 3. Reopen is idempotent.
        {
            let db = WorkbenchDb::open(&db_path).expect("reopen v11");
            assert_eq!(db.schema_version(), 11);
            let res = db
                .search_threads("连接池耗尽", false, 0, 20, t0 + 200)
                .unwrap();
            assert_eq!(res.total_matches, 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v3_16_fts5_search_chinese_short_and_long_terms_code_identifiers_and_excludes_blobs() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_767_100_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\WorkSpace\fts-demo", t0)
            .unwrap();
        db.upsert_shared_workspace(&ws.id, Some("fts_shared_ws"), true, t0 + 1)
            .unwrap();

        let thr_zh = db
            .create_thread(
                &ws.id,
                "前端渲染优化 100%_check",
                HarnessKind::Codex,
                None,
                None,
                None,
                t0 + 10,
            )
            .unwrap();
        let thr_code = db
            .create_thread(
                &ws.id,
                "后端鉴权排查",
                HarnessKind::Agy,
                None,
                None,
                None,
                t0 + 20,
            )
            .unwrap();

        db.append_transcript_item(
            &thr_zh.id,
            &TranscriptItem::user("zh-u1", "启动时数据库连接池超时导致界面卡顿", "刚刚"),
            t0 + 11,
        )
        .unwrap();
        db.append_transcript_item(
            &thr_zh.id,
            &TranscriptItem::assistant(
                "zh-a2",
                "已定位权限校验开销过高，调用 foo_bar_baz 缓存结果后恢复流畅。",
                "刚刚",
                false,
            ),
            t0 + 12,
        )
        .unwrap();

        db.append_transcript_item(
            &thr_code.id,
            &TranscriptItem::user(
                "code-u1",
                "请求返回 ERR_AUTH_403，疑似 snake_case_fn 未刷新 token",
                "刚刚",
            ),
            t0 + 21,
        )
        .unwrap();

        // Oversized > 8KiB tool output -> automatically offloaded to `payload_blobs`.
        let huge_output = format!(
            "{}MASSIVE_BLOB_UNIQUE_TOKEN_42\nTOOL_ONLY_STDERR_LINE\n",
            "x".repeat(INLINE_PAYLOAD_PREVIEW_BYTES + 2048)
        );
        db.append_transcript_item(
            &thr_code.id,
            &sample_command_tool(
                "tool-huge-1",
                "cargo test --all",
                huge_output,
                ToolStatus::Failed,
            ),
            t0 + 22,
        )
        .unwrap();

        // Verify the payload blob really exists out-of-line.
        let blob_count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM payload_blobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(blob_count, 1);

        // 2-character Chinese short query -> safe LIKE fallback hits cleanly.
        let short_zh = db.search_threads("权限", false, 0, 20, t0 + 100).unwrap();
        assert_eq!(short_zh.total_matches, 1);
        assert_eq!(short_zh.threads[0].id, thr_zh.id);
        let hit_short = short_zh.results[0].body_hit.as_ref().unwrap();
        assert_eq!(hit_short.item_id, "zh-a2");
        assert!(hit_short.snippet.contains("权限"));
        assert!(!hit_short.snippet_highlights.is_empty());

        // 3+ character Chinese query -> FTS5 trigram hits cleanly.
        let long_zh = db.search_threads("数据库连接", false, 0, 20, t0 + 100).unwrap();
        assert_eq!(long_zh.total_matches, 1);
        assert_eq!(long_zh.threads[0].id, thr_zh.id);
        assert_eq!(long_zh.results[0].body_hit.as_ref().unwrap().item_id, "zh-u1");

        // Error codes & snake_case identifiers (case-insensitive) -> FTS5 trigram hits cleanly.
        for code_query in ["ERR_AUTH_403", "err_auth_403", "snake_case_fn", "foo_bar_baz"] {
            let page = db.search_threads(code_query, false, 0, 20, t0 + 100).unwrap();
            assert_eq!(
                page.total_matches, 1,
                "expected exact hit for code identifier '{code_query}'"
            );
            assert!(page.results[0].body_hit.is_some());
        }

        // Mixed multi-term query: <3-char Chinese + >=3-char error code.
        let mixed = db
            .search_threads("返回 ERR_AUTH_403", false, 0, 20, t0 + 100)
            .unwrap();
        assert_eq!(mixed.total_matches, 1);
        assert_eq!(mixed.threads[0].id, thr_code.id);

        // FTS5 syntax-breaking punctuation must never error.
        let weird = db
            .search_threads("foo:bar*\"(baz) OR NOT", false, 0, 20, t0 + 100)
            .unwrap();
        assert_eq!(weird.total_matches, 0);

        // Tool logs & offloaded `payload_blobs` MUST return 0 matches.
        for excluded in ["MASSIVE_BLOB_UNIQUE_TOKEN_42", "TOOL_ONLY_STDERR_LINE"] {
            let res = db.search_threads(excluded, false, 0, 20, t0 + 100).unwrap();
            assert_eq!(
                res.total_matches, 0,
                "tool/blob token '{excluded}' must not be searchable"
            );
        }

        // Shared `escape_like_pattern` keeps literal `%` and `_` working for both local & remote search.
        let escaped_local = db.search_threads("100%_check", false, 0, 20, t0 + 100).unwrap();
        assert_eq!(escaped_local.total_matches, 1);
        assert!(escaped_local.results[0].title_matched);
        assert!(!escaped_local.results[0].title_highlights.is_empty());

        let remote_page = db
            .list_shared_workspace_threads(Some("fts_shared_ws"), Some("100%_check"), None, 10, t0 + 100)
            .unwrap();
        assert_eq!(remote_page.threads.len(), 1);
        assert_eq!(remote_page.threads[0].1.id, thr_zh.id);
    }

    #[test]
    fn v3_16_fts5_realtime_sync_on_finalize_update_delete_and_jump_window() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_767_200_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\WorkSpace\sync-demo", t0)
            .unwrap();
        let thr = db
            .create_thread(&ws.id, "同步与跳转测试", HarnessKind::Codex, None, None, None, t0 + 1)
            .unwrap();

        // 1. Streaming assistant message must NOT be indexed yet.
        let streaming = TranscriptItem::assistant("a-live", "正在生成 LIVE_DRAFT_TOKEN", "刚刚", true);
        db.upsert_transcript_item(&thr.id, &streaming, t0 + 2).unwrap();
        assert_eq!(
            db.search_threads("LIVE_DRAFT_TOKEN", false, 0, 20, t0 + 10)
                .unwrap()
                .total_matches,
            0
        );

        // 2. Finalizing the assistant message indexes it immediately.
        let finalized = TranscriptItem::assistant("a-live", "已定稿 FINAL_RESULT_TOKEN", "刚刚", false);
        db.upsert_transcript_item(&thr.id, &finalized, t0 + 3).unwrap();
        assert_eq!(
            db.search_threads("LIVE_DRAFT_TOKEN", false, 0, 20, t0 + 10)
                .unwrap()
                .total_matches,
            0
        );
        let hit_page = db
            .search_threads("FINAL_RESULT_TOKEN", false, 0, 20, t0 + 10)
            .unwrap();
        assert_eq!(hit_page.total_matches, 1);

        // 3. Updating finalized message replaces the old FTS5 entry (zero stale ghosts).
        let updated = TranscriptItem::assistant("a-live", "修订终稿 REVISED_TOKEN_OK", "刚刚", false);
        assert!(db.update_transcript_item(&thr.id, &updated).unwrap());
        assert_eq!(
            db.search_threads("FINAL_RESULT_TOKEN", false, 0, 20, t0 + 10)
                .unwrap()
                .total_matches,
            0
        );
        assert_eq!(
            db.search_threads("REVISED_TOKEN_OK", false, 0, 20, t0 + 10)
                .unwrap()
                .total_matches,
            1
        );

        // 4. `stop_turn_with_force` finalizes an interrupted streaming message -> becomes searchable.
        let interrupted =
            TranscriptItem::assistant("a-stop", "半途停止但保留 STOPPED_KEPT_TOKEN", "刚刚", true);
        db.append_transcript_item(&thr.id, &interrupted, t0 + 4).unwrap();
        assert_eq!(
            db.search_threads("STOPPED_KEPT_TOKEN", false, 0, 20, t0 + 10)
                .unwrap()
                .total_matches,
            0
        );
        db.update_thread_state_and_metrics(
            &thr.id,
            &ThreadRunState::Running {
                action_summary: "运行中".into(),
            },
            &TurnMetrics::default(),
            t0 + 5,
        )
        .unwrap();
        let _ = db.stop_turn_with_force(&thr.id, true, t0 + 6).unwrap();
        assert_eq!(
            db.search_threads("STOPPED_KEPT_TOKEN", false, 0, 20, t0 + 10)
                .unwrap()
                .total_matches,
            1
        );

        // 5. Populate a 65-item thread where the target message sits early at item_seq = 5,
        //    verify `load_transcript_window_covering_seq` + `WorkbenchStore::resolve_active_search_jump_index`.
        let thr_long = db
            .create_thread(&ws.id, "长历史定位测试", HarnessKind::Codex, None, None, None, t0 + 20)
            .unwrap();
        let mut batch = Vec::new();
        for seq in 1..=65 {
            let content = if seq == 5 {
                "早期关键报错 TARGET_DEEP_HISTORY_404 需要精准跳转".to_string()
            } else {
                format!("常规历史消息编号 {seq}")
            };
            batch.push(TranscriptItem::user(format!("long-msg-{seq}"), content, "刚刚"));
        }
        db.append_transcript_items_batch(&thr_long.id, &batch, t0 + 21)
            .unwrap();

        let deep_search = db
            .search_threads("TARGET_DEEP_HISTORY_404", false, 0, 20, t0 + 30)
            .unwrap();
        assert_eq!(deep_search.total_matches, 1);
        let deep_hit = deep_search.results[0].body_hit.clone().expect("deep hit");
        assert_eq!(deep_hit.item_seq, 5);
        assert_eq!(deep_hit.item_id, "long-msg-5");

        let window_page = db
            .load_transcript_window_covering_seq(&thr_long.id, deep_hit.item_seq, 20)
            .unwrap();
        assert!(
            window_page.items.iter().any(|it| it.item_seq == 5 && it.item.id() == "long-msg-5"),
            "window covering seq=5 must include the early target message"
        );

        let mut store = WorkbenchStore::empty_for_persistence();
        store.workspaces.push(ws.clone());
        store.apply_search_page(deep_search, false);
        store.set_active_search_jump(Some(SearchJumpTarget {
            thread_id: thr_long.id.clone(),
            item_seq: deep_hit.item_seq,
            item_id: deep_hit.item_id.clone(),
            query: "TARGET_DEEP_HISTORY_404".into(),
            source_highlight: deep_hit.source_highlight.clone(),
        }));
        let meta = db.get_thread_metadata(&thr_long.id, t0 + 35).unwrap().unwrap();
        store.apply_thread_tail_page(meta, window_page, None);
        let jump_idx = store
            .resolve_active_search_jump_index()
            .expect("must resolve exact row index of item_seq=5");
        assert_eq!(
            store.active_thread().unwrap().transcript[jump_idx].id(),
            "long-msg-5"
        );

        // 6. Deleting threads cleans FTS5 via `trg_transcript_items_after_delete` with zero ghosts.
        assert!(db.delete_thread(&thr.id).unwrap());
        assert_eq!(
            db.search_threads("REVISED_TOKEN_OK", false, 0, 20, t0 + 40)
                .unwrap()
                .total_matches,
            0
        );
        assert_eq!(
            db.search_threads("STOPPED_KEPT_TOKEN", false, 0, 20, t0 + 40)
                .unwrap()
                .total_matches,
            0
        );

        // Also test raw SQL `DELETE FROM threads` cascade trigger.
        db.conn()
            .execute("DELETE FROM threads WHERE id = ?1", params![thr_long.id])
            .unwrap();
        let remaining_fts: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM transcript_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            remaining_fts, 0,
            "all FTS5 rows must be cleared after thread deletion"
        );
        assert_eq!(
            db.search_threads("TARGET_DEEP_HISTORY_404", false, 0, 20, t0 + 50)
                .unwrap()
                .total_matches,
            0
        );
    }
}

