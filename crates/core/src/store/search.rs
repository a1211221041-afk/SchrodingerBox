//! SQLite full-text search (Schema v11 FTS5 `trigram` + `<3`-char safe `LIKE` fallback),
//! strict index-boundary synchronization (`user` + finalized `assistant` bodies only),
//! shared `LIKE` pattern escaping (used by both local & remote shared-workspace search),
//! and match snippet/highlight projection (`V3-16`).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params, types::Value};

use crate::model::search::{
    SearchMatchTier, TermMatchKind, TermMatchOutcome, evaluate_text_terms,
    summarize_thread_term_outcomes,
};
use crate::model::{
    DEFAULT_SEARCH_SNIPPET_MAX_CHARS, SearchMatchRole, SequencedTranscriptItem, ThreadSearchPage,
    ThreadSearchResult, ThreadSummary, TranscriptItem, TranscriptPage, TranscriptSearchHit,
    build_match_snippet, extract_indexable_transcript_content, find_highlight_spans,
    split_search_terms,
};

use super::{StoreError, WorkbenchDb, WorkspaceThreadCounts, parse_thread_summary_row};

/// Maximum tail span loaded continuously when jumping to a historical `item_seq` before falling
/// back to a bounded centered window (protects memory on 2000-item stress threads).
const MAX_CONTINUOUS_JUMP_TAIL_ITEMS: usize = 200;
const JUMP_CONTEXT_BEFORE_ITEMS: usize = 8;

/// Upper bounds for the bounded fuzzy & cross-message fallback scan so large workspaces stay snappy.
const MAX_FUZZY_TITLE_SCAN_THREADS: usize = 2_000;
const MAX_FUZZY_FTS_SCAN_ROWS: usize = 4_000;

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
     LIMIT 1),
    t.permission_mode
";

struct FuzzyBodyCandidate {
    item_seq: i64,
    item_id: String,
    role: SearchMatchRole,
    content: String,
    rank: (usize, TermMatchKind, u32, i64),
}

struct FuzzyThreadAccumulator {
    updated_at_ms: i64,
    term_outcomes: Vec<Option<TermMatchOutcome>>,
    body_match_count: usize,
    best_body: Option<FuzzyBodyCandidate>,
}

struct RankedSearchCandidate {
    thread_id: String,
    tier: SearchMatchTier,
    matched_count: usize,
    quality_score: u32,
    updated_at_ms: i64,
    fuzzy_body: Option<FuzzyBodyCandidate>,
    fuzzy_body_match_count: usize,
}

impl WorkbenchDb {
    /// Performs paginated SQLite thread & FTS5 full-text body search returning lightweight
    /// [`ThreadSummary`] rows together with per-thread title/snippet highlight metadata (`V3-16`),
    /// ranked by exact-first + fuzzy-fallback tiers:
    /// `Exact (FTS5/LIKE) > MultiTermFull > Typo (Damerau-Levenshtein) > Subsequence > Partial`.
    ///
    /// - Empty query: fast index-only pagination on `threads` (zero transcript reads).
    /// - Non-empty query: matches `threads.title` OR indexed `transcript_fts` (`user` and finalized
    ///   `assistant` messages only; `payload_blobs` and tool logs are never indexed).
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

        // 1. Exact SQLite pass (FTS5 trigram + <3-char LIKE on `transcript_fts` + title LIKE).
        let mut fts_params: Vec<Value> = Vec::new();
        let fts_where = build_fts_where_clause(&fts_terms, &short_terms, &mut fts_params);

        let mut exact_params = fts_params.clone();
        let title_where_exact = build_title_where_clause(&terms, &mut exact_params);
        let inbox_pred = if inbox_only {
            "t.archived_at_ms IS NULL AND t.pending_count > 0 AND "
        } else {
            "t.archived_at_ms IS NULL AND "
        };
        let exact_sql = format!(
            "SELECT t.id, t.updated_at_ms
             FROM threads t
             WHERE {inbox_pred}(
                 {title_where_exact}
                 OR t.id IN (SELECT DISTINCT thread_id FROM transcript_fts WHERE {fts_where})
             )"
        );

        let mut exact_ids = BTreeSet::new();
        let mut candidates: Vec<RankedSearchCandidate> = Vec::new();
        {
            let mut stmt = self.conn.prepare(&exact_sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(exact_params.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (thread_id, updated_at_ms) = row?;
                exact_ids.insert(thread_id.clone());
                candidates.push(RankedSearchCandidate {
                    thread_id,
                    tier: SearchMatchTier::Exact,
                    matched_count: terms.len(),
                    quality_score: 0,
                    updated_at_ms,
                    fuzzy_body: None,
                    fuzzy_body_match_count: 0,
                });
            }
        }

        // 2. Bounded fuzzy & cross-message multi-term pass over `threads.title` + `transcript_fts`.
        let mut fuzzy_acc: BTreeMap<String, FuzzyThreadAccumulator> = BTreeMap::new();
        let inbox_where = if inbox_only {
            "WHERE t.archived_at_ms IS NULL AND t.pending_count > 0"
        } else {
            "WHERE t.archived_at_ms IS NULL"
        };
        {
            let title_sql = format!(
                "SELECT t.id, t.title, t.updated_at_ms
                 FROM threads t
                 {inbox_where}
                 ORDER BY t.updated_at_ms DESC, t.id ASC
                 LIMIT ?1"
            );
            let mut stmt = self.conn.prepare(&title_sql)?;
            let rows = stmt.query_map(params![MAX_FUZZY_TITLE_SCAN_THREADS as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (thread_id, title, updated_at_ms) = row?;
                if exact_ids.contains(&thread_id) {
                    continue;
                }
                let outcomes = evaluate_text_terms(&title, &terms);
                if outcomes.iter().any(|o| o.is_some()) {
                    fuzzy_acc.insert(
                        thread_id,
                        FuzzyThreadAccumulator {
                            updated_at_ms,
                            term_outcomes: outcomes,
                            body_match_count: 0,
                            best_body: None,
                        },
                    );
                }
            }
        }

        {
            let fts_scan_sql = format!(
                "SELECT f.thread_id, f.item_seq, f.item_id, f.role, f.content, t.updated_at_ms
                 FROM transcript_fts f
                 INNER JOIN threads t ON t.id = f.thread_id
                 {inbox_where}
                 ORDER BY t.updated_at_ms DESC, f.item_seq DESC
                 LIMIT ?1"
            );
            let mut stmt = self.conn.prepare(&fts_scan_sql)?;
            let rows = stmt.query_map(params![MAX_FUZZY_FTS_SCAN_ROWS as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })?;
            for row in rows {
                let (thread_id, item_seq, item_id, role_code, content, updated_at_ms) = row?;
                if exact_ids.contains(&thread_id) {
                    continue;
                }
                let outcomes = evaluate_text_terms(&content, &terms);
                let msg_matched = outcomes.iter().filter(|o| o.is_some()).count();
                if msg_matched == 0 {
                    continue;
                }

                let acc = fuzzy_acc.entry(thread_id).or_insert_with(|| FuzzyThreadAccumulator {
                    updated_at_ms,
                    term_outcomes: vec![None; terms.len()],
                    body_match_count: 0,
                    best_body: None,
                });
                acc.body_match_count += 1;
                for (slot, cand) in acc.term_outcomes.iter_mut().zip(outcomes.iter()) {
                    if let Some(c) = cand {
                        let replace = match slot {
                            None => true,
                            Some(prev) => (c.kind, c.score) > (prev.kind, prev.score),
                        };
                        if replace {
                            *slot = Some(*c);
                        }
                    }
                }

                let mut msg_min_kind = TermMatchKind::Exact;
                let mut msg_score = 0u32;
                for o in outcomes.iter().flatten() {
                    msg_min_kind = msg_min_kind.min(o.kind);
                    msg_score = msg_score.saturating_add(o.score);
                }
                let rank = (msg_matched, msg_min_kind, msg_score, item_seq);
                let replace_best = match acc.best_body {
                    None => true,
                    Some(ref prev) => rank > prev.rank,
                };
                if replace_best {
                    let role = SearchMatchRole::from_code(&role_code)
                        .unwrap_or(SearchMatchRole::Assistant);
                    acc.best_body = Some(FuzzyBodyCandidate {
                        item_seq,
                        item_id,
                        role,
                        content,
                        rank,
                    });
                }
            }
        }

        for (thread_id, acc) in fuzzy_acc {
            if let Some((tier, matched_count, quality_score)) =
                summarize_thread_term_outcomes(&acc.term_outcomes, &terms, false)
            {
                candidates.push(RankedSearchCandidate {
                    thread_id,
                    tier,
                    matched_count,
                    quality_score,
                    updated_at_ms: acc.updated_at_ms,
                    fuzzy_body: acc.best_body,
                    fuzzy_body_match_count: acc.body_match_count,
                });
            }
        }

        // 3. Deterministic relevance sort + pagination slice.
        candidates.sort_by(|a, b| {
            b.tier
                .cmp(&a.tier)
                .then_with(|| b.matched_count.cmp(&a.matched_count))
                .then_with(|| b.quality_score.cmp(&a.quality_score))
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
                .then_with(|| a.thread_id.cmp(&b.thread_id))
        });

        let total_matches = candidates.len();
        let start = page.saturating_mul(page_size).min(total_matches);
        let end = start.saturating_add(page_size).min(total_matches);
        let page_candidates = &candidates[start..end];

        // 4. Hydrate `ThreadSummary` and highlight metadata only for the current page.
        let mut threads = Vec::with_capacity(page_candidates.len());
        let mut results = Vec::with_capacity(page_candidates.len());
        if !page_candidates.is_empty() {
            let summaries_by_id = self.load_thread_summaries_by_ids(
                &page_candidates
                    .iter()
                    .map(|c| c.thread_id.as_str())
                    .collect::<Vec<_>>(),
                now_ms,
            )?;
            let mut exact_page_threads = Vec::new();
            for cand in page_candidates {
                if let Some(summary) = summaries_by_id.get(&cand.thread_id) {
                    if cand.tier == SearchMatchTier::Exact {
                        exact_page_threads.push(summary.clone());
                    }
                    threads.push(summary.clone());
                }
            }

            let exact_page_hits = if exact_page_threads.is_empty() {
                BTreeMap::new()
            } else {
                self.load_page_body_hits(&exact_page_threads, &fts_where, &fts_params, &terms)?
            };

            let cand_by_id: BTreeMap<&str, &RankedSearchCandidate> = page_candidates
                .iter()
                .map(|c| (c.thread_id.as_str(), c))
                .collect();

            for thread in &threads {
                let title_highlights = find_highlight_spans(&thread.title, &terms);
                let title_matched = !title_highlights.is_empty();
                let cand = cand_by_id.get(thread.id.as_str()).copied();

                let (body_hit, body_match_count) = match cand {
                    Some(c) if c.tier == SearchMatchTier::Exact => exact_page_hits
                        .get(&thread.id)
                        .cloned()
                        .unwrap_or((None, 0)),
                    Some(c) => {
                        let hit = c.fuzzy_body.as_ref().map(|fb| {
                            let (snippet, snippet_highlights, source_highlight) = build_match_snippet(
                                &fb.content,
                                &terms,
                                DEFAULT_SEARCH_SNIPPET_MAX_CHARS,
                            );
                            TranscriptSearchHit {
                                item_seq: fb.item_seq,
                                item_id: fb.item_id.clone(),
                                role: fb.role,
                                snippet,
                                snippet_highlights,
                                source_highlight,
                            }
                        });
                        (hit, c.fuzzy_body_match_count)
                    }
                    None => (None, 0),
                };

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

    /// Hydrates lightweight [`ThreadSummary`] rows for explicitly requested active (non-archived)
    /// local thread IDs — e.g. user-pinned threads residing beyond page 0 of sidebar pagination —
    /// along with a bounded set of their active descendants so pinned parent families stay intact
    /// across restarts and search resets (zero transcript rows loaded, `WO-018`).
    pub fn load_active_thread_summaries_by_ids(
        &self,
        thread_ids: &[String],
        now_ms: i64,
    ) -> Result<Vec<ThreadSummary>, StoreError> {
        const MAX_PINNED_ROOT_IDS: usize = 256;
        const MAX_HYDRATED_DESCENDANTS: usize = 64;

        let mut clean_ids: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        for raw in thread_ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                clean_ids.push(trimmed.to_string());
                if clean_ids.len() >= MAX_PINNED_ROOT_IDS {
                    break;
                }
            }
        }
        if clean_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut out: Vec<ThreadSummary> = Vec::new();
        let mut loaded_ids: BTreeSet<String> = BTreeSet::new();
        let mut frontier: Vec<String> = Vec::new();

        {
            let mut params_vec: Vec<Value> = Vec::with_capacity(clean_ids.len());
            let mut placeholders = Vec::with_capacity(clean_ids.len());
            for (i, tid) in clean_ids.iter().enumerate() {
                params_vec.push(Value::Text(tid.clone()));
                placeholders.push(format!("?{}", i + 1));
            }
            let sql = format!(
                "SELECT {THREAD_SUMMARY_SELECT_COLUMNS}
                 FROM threads t
                 WHERE t.archived_at_ms IS NULL AND t.id IN ({})
                 ORDER BY t.updated_at_ms DESC, t.id ASC",
                placeholders.join(", ")
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |row| {
                parse_thread_summary_row(row, now_ms)
            })?;
            for row in rows {
                let summary = row?;
                if loaded_ids.insert(summary.id.clone()) {
                    frontier.push(summary.id.clone());
                    out.push(summary);
                }
            }
        }

        // Bounded BFS for active descendants of hydrated pinned threads so pinned parents keep
        // their children visible even when descendants also fall outside page 0.
        let mut hydrated_descendants = 0usize;
        while !frontier.is_empty() && hydrated_descendants < MAX_HYDRATED_DESCENDANTS {
            let mut params_vec: Vec<Value> = Vec::with_capacity(frontier.len());
            let mut placeholders = Vec::with_capacity(frontier.len());
            for (i, pid) in frontier.iter().enumerate() {
                params_vec.push(Value::Text(pid.clone()));
                placeholders.push(format!("?{}", i + 1));
            }
            let remaining = (MAX_HYDRATED_DESCENDANTS - hydrated_descendants) as i64;
            params_vec.push(Value::Integer(remaining));
            let limit_param = params_vec.len();
            let sql = format!(
                "SELECT {THREAD_SUMMARY_SELECT_COLUMNS}
                 FROM threads t
                 WHERE t.archived_at_ms IS NULL AND t.parent_thread_id IN ({})
                 ORDER BY t.updated_at_ms DESC, t.id ASC
                 LIMIT ?{limit_param}",
                placeholders.join(", ")
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |row| {
                parse_thread_summary_row(row, now_ms)
            })?;
            let mut next_frontier = Vec::new();
            for row in rows {
                let summary = row?;
                if loaded_ids.insert(summary.id.clone()) {
                    next_frontier.push(summary.id.clone());
                    out.push(summary);
                    hydrated_descendants += 1;
                    if hydrated_descendants >= MAX_HYDRATED_DESCENDANTS {
                        break;
                    }
                }
            }
            frontier = next_frontier;
        }

        Ok(out)
    }

    fn load_thread_summaries_by_ids(
        &self,
        thread_ids: &[&str],
        now_ms: i64,
    ) -> Result<BTreeMap<String, ThreadSummary>, StoreError> {
        let mut by_id = BTreeMap::new();
        if thread_ids.is_empty() {
            return Ok(by_id);
        }
        let mut params_vec: Vec<Value> = Vec::with_capacity(thread_ids.len());
        let mut placeholders = Vec::with_capacity(thread_ids.len());
        for (i, tid) in thread_ids.iter().enumerate() {
            params_vec.push(Value::Text((*tid).to_string()));
            placeholders.push(format!("?{}", i + 1));
        }
        let sql = format!(
            "SELECT {THREAD_SUMMARY_SELECT_COLUMNS}
             FROM threads t
             WHERE t.id IN ({})",
            placeholders.join(", ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |row| {
            parse_thread_summary_row(row, now_ms)
        })?;
        for row in rows {
            let summary = row?;
            by_id.insert(summary.id.clone(), summary);
        }
        Ok(by_id)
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
                "SELECT COUNT(*) FROM threads WHERE archived_at_ms IS NULL AND pending_count > 0",
                [],
                |r| Ok(r.get::<_, i64>(0)? as usize),
            )?
        } else {
            self.conn.query_row(
                "SELECT COUNT(*) FROM threads WHERE archived_at_ms IS NULL",
                [],
                |r| Ok(r.get::<_, i64>(0)? as usize),
            )?
        };

        let where_clause = if inbox_only {
            "WHERE t.archived_at_ms IS NULL AND t.pending_count > 0"
        } else {
            "WHERE t.archived_at_ms IS NULL"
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

    /// Counts active (non-archived) total threads and root threads grouped by `project_id`
    /// without reading any transcript rows (`WO-112`).
    ///
    /// A thread counts as a root when it has no `parent_thread_id`, points to itself, or its
    /// parent is archived or belongs to a different workspace (matching sidebar tree grouping).
    pub fn count_active_threads_by_workspace(
        &self,
    ) -> Result<BTreeMap<String, WorkspaceThreadCounts>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT
                 t.project_id,
                 COUNT(*) AS total_threads,
                 COALESCE(SUM(CASE
                     WHEN t.parent_thread_id IS NULL
                       OR TRIM(t.parent_thread_id) = ''
                       OR t.parent_thread_id = t.id
                       OR NOT EXISTS (
                           SELECT 1 FROM threads p
                           WHERE p.id = t.parent_thread_id
                             AND p.archived_at_ms IS NULL
                             AND p.project_id = t.project_id
                       )
                     THEN 1 ELSE 0
                 END), 0) AS root_threads
             FROM threads t
             WHERE t.archived_at_ms IS NULL
             GROUP BY t.project_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                WorkspaceThreadCounts {
                    total_threads: row.get::<_, i64>(1)?.max(0) as usize,
                    root_threads: row.get::<_, i64>(2)?.max(0) as usize,
                },
            ))
        })?;
        let mut counts = BTreeMap::new();
        for row in rows {
            let (project_id, ws_counts) = row?;
            counts.insert(project_id, ws_counts);
        }
        Ok(counts)
    }

    /// Loads all active (non-archived) lightweight [`ThreadSummary`] rows belonging to
    /// `workspace_id` in one query (zero transcript rows loaded, `WO-112`).
    pub fn load_workspace_active_threads(
        &self,
        workspace_id: &str,
        now_ms: i64,
    ) -> Result<Vec<ThreadSummary>, StoreError> {
        let sql = format!(
            "SELECT {THREAD_SUMMARY_SELECT_COLUMNS}
             FROM threads t
             WHERE t.archived_at_ms IS NULL AND t.project_id = ?1
             ORDER BY t.updated_at_ms DESC, t.id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![workspace_id], |row| {
            parse_thread_summary_row(row, now_ms)
        })?;
        let mut threads = Vec::new();
        for row in rows {
            threads.push(row?);
        }
        Ok(threads)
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
            assert!(db.schema_version() >= 11);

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
            assert!(db.schema_version() >= 11);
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

    #[test]
    fn fuzzy_search_ranking_subsequence_typo_multiword_utf8_and_exclusions() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_767_400_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\WorkSpace\fuzzy-demo", t0)
            .unwrap();

        // Older thread has exact match (`t0 + 10`) — must still rank ABOVE newer fuzzy threads!
        let thr_exact = db
            .create_thread(&ws.id, "worktree 策略检查", HarnessKind::Codex, None, None, None, t0 + 10)
            .unwrap();
        db.append_transcript_item(
            &thr_exact.id,
            &TranscriptItem::user("ex-u1", "开启 worktree 禁用模式", "刚刚"),
            t0 + 11,
        )
        .unwrap();

        // Cross-field multi-term full match (`t0 + 20`): `worktree` in title, `禁用` in body.
        let thr_multi = db
            .create_thread(&ws.id, "worktree 配置说明", HarnessKind::Codex, None, None, None, t0 + 20)
            .unwrap();
        db.append_transcript_item(
            &thr_multi.id,
            &TranscriptItem::assistant("mf-a1", "这里讨论是否开启禁用开关", "刚刚", false),
            t0 + 21,
        )
        .unwrap();

        // Newer thread with typo/transposition (`t0 + 30`): `wokrtree` (not exact `worktree`).
        let thr_typo = db
            .create_thread(&ws.id, "拼写误触记录", HarnessKind::Agy, None, None, None, t0 + 30)
            .unwrap();
        db.append_transcript_item(
            &thr_typo.id,
            &TranscriptItem::assistant(
                "ty-a1",
                "🚀 这里记录了 wokrtree 禁用与 annotaton 相关的边界情况",
                "刚刚",
                false,
            ),
            t0 + 31,
        )
        .unwrap();

        // Newest thread with discrete Chinese/mixed/identifier subsequences (`t0 + 40`).
        let thr_subseq = db
            .create_thread(&ws.id, "🎉 公会争霸活动复盘", HarnessKind::Codex, None, None, None, t0 + 40)
            .unwrap();
        db.append_transcript_item(
            &thr_subseq.id,
            &TranscriptItem::user(
                "sub-u1",
                format_prompt_with_annotations(
                    "调用 fts5_jump 验证 w_t 禁用与 annotation 处理",
                    &[DraftAnnotation::new(
                        "ann-fuzzy",
                        "sub-a2",
                        0..4,
                        "BLOB_QUOTE_SECRET_Z",
                        "BLOB_NOTE_SECRET_Z",
                    )],
                ),
                "刚刚",
            ),
            t0 + 41,
        )
        .unwrap();
        db.append_transcript_item(
            &thr_subseq.id,
            &TranscriptItem::assistant("sub-a-stream", "流式草稿 STREAMING_FUZZY_999", "刚刚", true),
            t0 + 42,
        )
        .unwrap();
        let big_tool_out = format!(
            "{}MASSIVE_BLOB_FUZZY_SECRET_999\nTOOL_STDERR_FUZZY_999\n",
            "y".repeat(INLINE_PAYLOAD_PREVIEW_BYTES + 1024)
        );
        db.append_transcript_item(
            &thr_subseq.id,
            &sample_command_tool("sub-tool-1", "cargo test", big_tool_out, ToolStatus::Succeeded),
            t0 + 43,
        )
        .unwrap();

        // 1. Exact vs MultiTermFull vs Typo vs Partial ranking for `"worktree 禁用"`:
        //    - `thr_exact` (single msg has both `worktree` & `禁用`) -> Exact (4)
        //    - `thr_multi` (`worktree` in title + `禁用` in body) -> MultiTermFull (3)
        //    - `thr_typo` (`wokrtree` typo + `禁用` exact) -> Typo (2)
        //    - `thr_subseq` (only `禁用` exact, `w_t` != `worktree`) -> Partial (0)
        let ranked = db
            .search_threads("worktree 禁用", false, 0, 20, t0 + 100)
            .unwrap();
        let ranked_ids: Vec<&str> = ranked.threads.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ranked_ids,
            vec![
                thr_exact.id.as_str(),
                thr_multi.id.as_str(),
                thr_typo.id.as_str(),
                thr_subseq.id.as_str()
            ],
            "exact > multi-term full > typo > partial even when fuzzy threads are newer"
        );

        // Pagination across mixed exact + fuzzy results works cleanly.
        let p0 = db.search_threads("worktree 禁用", false, 0, 2, t0 + 100).unwrap();
        let p1 = db.search_threads("worktree 禁用", false, 1, 2, t0 + 100).unwrap();
        assert_eq!(p0.total_matches, 4);
        assert!(p0.has_more);
        assert_eq!(p0.threads.len(), 2);
        assert_eq!(p1.threads.len(), 2);
        assert!(!p1.has_more);
        assert_eq!(p0.threads[0].id, thr_exact.id);
        assert_eq!(p1.threads[1].id, thr_subseq.id);

        // 2. Chinese discrete subsequence in title (`公争` -> `公会争霸`) with UTF-8 highlights.
        let zh_sub = db.search_threads("公争", false, 0, 20, t0 + 100).unwrap();
        assert_eq!(zh_sub.total_matches, 1);
        assert_eq!(zh_sub.threads[0].id, thr_subseq.id);
        assert!(zh_sub.results[0].title_matched);
        assert_eq!(zh_sub.results[0].title_highlights.len(), 2);
        for span in &zh_sub.results[0].title_highlights {
            assert!(zh_sub.threads[0].title.is_char_boundary(span.start));
            assert!(zh_sub.threads[0].title.is_char_boundary(span.end));
        }

        // 3. Identifier subsequence (`ftsjmp` -> `fts5_jump`) + jump window + UTF-8 source highlight.
        let fts_sub = db.search_threads("ftsjmp", false, 0, 20, t0 + 100).unwrap();
        assert_eq!(fts_sub.total_matches, 1);
        assert_eq!(fts_sub.threads[0].id, thr_subseq.id);
        let fts_hit = fts_sub.results[0].body_hit.as_ref().expect("ftsjmp body hit");
        assert_eq!(fts_hit.item_id, "sub-u1");
        assert!(!fts_hit.snippet_highlights.is_empty());
        for span in &fts_hit.snippet_highlights {
            assert!(fts_hit.snippet.is_char_boundary(span.start));
            assert!(fts_hit.snippet.is_char_boundary(span.end));
        }
        assert!(fts_hit.source_highlight.is_some());

        // 4. Mixed subsequence (`wt禁用` -> `w_t 禁用` & `worktree 禁用`); tighter `w_t 禁用` ranks first.
        let wt_sub = db.search_threads("wt禁用", false, 0, 20, t0 + 100).unwrap();
        assert!(wt_sub.total_matches >= 2);
        assert_eq!(wt_sub.threads[0].id, thr_subseq.id);
        assert!(wt_sub.threads.iter().any(|t| t.id == thr_exact.id));
        let wt_hit = wt_sub.results[0].body_hit.as_ref().expect("wt禁用 body hit");
        assert!(!wt_hit.snippet_highlights.is_empty());

        // 5. Typo queries (`worktre` prefix, `worktere` transposition, `annotaton` deletion):
        //    literal exact `"annotaton"` (`thr_typo`) beats typo `"annotation"` (`thr_subseq`).
        let ann_page = db.search_threads("annotaton", false, 0, 20, t0 + 100).unwrap();
        assert_eq!(ann_page.total_matches, 2);
        assert_eq!(ann_page.threads[0].id, thr_typo.id);
        assert_eq!(ann_page.threads[1].id, thr_subseq.id);
        let wt_typo = db.search_threads("worktere", false, 0, 20, t0 + 100).unwrap();
        assert!(wt_typo.threads.iter().any(|t| t.id == thr_exact.id));
        assert!(wt_typo.threads.iter().any(|t| t.id == thr_multi.id));

        // 6. Reversed word order & partial keyword recall.
        let rev = db
            .search_threads("禁用 worktree", false, 0, 20, t0 + 100)
            .unwrap();
        assert_eq!(rev.threads[0].id, thr_exact.id);
        let partial = db
            .search_threads("公会争霸 ftsjmp 忘记了的词", false, 0, 20, t0 + 100)
            .unwrap();
        assert_eq!(partial.total_matches, 1);
        assert_eq!(partial.threads[0].id, thr_subseq.id);

        // 7. Strict exclusions must hold even for fuzzy/typo queries.
        for forbidden in [
            "MASSIVE_BLOB_FUZZY_SECRET_999",
            "MASSIVE_BLOB_FUZZY_SECRE",
            "TOOL_STDERR_FUZZY_999",
            "TOOL_STDERR_FUZZY",
            "STREAMING_FUZZY_999",
            "STREAMING_FUZZY",
            "BLOB_QUOTE_SECRET_Z",
            "BLOB_QUOTE_SECRET",
            "BLOB_NOTE_SECRET_Z",
            "user_annotations",
            "quoted_excerpt",
        ] {
            let res = db.search_threads(forbidden, false, 0, 20, t0 + 100).unwrap();
            assert_eq!(
                res.total_matches, 0,
                "excluded content '{forbidden}' must not leak via fuzzy search"
            );
        }
    }

    #[test]
    fn wo_112_counts_and_loads_workspace_active_threads_excluding_archived() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_767_500_000_000_i64;
        let ws_a = db
            .open_or_create_project(r"D:\WorkSpace\ws-alpha", t0)
            .unwrap();
        let ws_b = db
            .open_or_create_project(r"D:\WorkSpace\ws-beta", t0 + 1)
            .unwrap();

        let mut root_ids = Vec::new();
        for i in 0..7 {
            let thr = db
                .create_thread(
                    &ws_a.id,
                    &format!("Alpha Root {i}"),
                    HarnessKind::Codex,
                    None,
                    None,
                    None,
                    t0 + 10 + i as i64,
                )
                .unwrap();
            root_ids.push(thr.id);
        }
        // Attach 2 child threads under root 0 in ws_a.
        for j in 0..2 {
            let child = db
                .create_thread(
                    &ws_a.id,
                    &format!("Alpha Child {j}"),
                    HarnessKind::Codex,
                    None,
                    None,
                    None,
                    t0 + 50 + j as i64,
                )
                .unwrap();
            db.conn()
                .execute(
                    "UPDATE threads SET parent_thread_id = ?1 WHERE id = ?2",
                    params![root_ids[0], child.id],
                )
                .unwrap();
        }
        // Archive root 6 in ws_a — must not appear in counts or full workspace load.
        db.conn()
            .execute(
                "UPDATE threads SET archived_at_ms = ?1 WHERE id = ?2",
                params![t0 + 100, root_ids[6]],
            )
            .unwrap();

        // Create 2 roots in ws_b.
        for k in 0..2 {
            db.create_thread(
                &ws_b.id,
                &format!("Beta Root {k}"),
                HarnessKind::Agy,
                None,
                None,
                None,
                t0 + 200 + k as i64,
            )
            .unwrap();
        }

        let counts = db.count_active_threads_by_workspace().unwrap();
        assert_eq!(
            counts.get(&ws_a.id).copied(),
            Some(WorkspaceThreadCounts {
                total_threads: 8, // 6 active roots + 2 children
                root_threads: 6,
            })
        );
        assert_eq!(
            counts.get(&ws_b.id).copied(),
            Some(WorkspaceThreadCounts {
                total_threads: 2,
                root_threads: 2,
            })
        );

        let loaded_a = db.load_workspace_active_threads(&ws_a.id, t0 + 500).unwrap();
        assert_eq!(loaded_a.len(), 8);
        assert!(loaded_a.iter().all(|t| t.workspace_id == ws_a.id));
        assert!(!loaded_a.iter().any(|t| t.id == root_ids[6]));
        // Ordered by updated_at_ms DESC.
        assert!(loaded_a.windows(2).all(|w| w[0].updated_at_ms >= w[1].updated_at_ms));
    }

    #[test]
    fn wo_115_bounded_window_sets_has_newer_and_loads_newer_page() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_767_500_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\WorkSpace\wo-115-scroll-window", t0)
            .unwrap();
        let thr = db
            .create_thread(
                &ws.id,
                "WO-115 长会话截断窗口向后分页",
                HarnessKind::Agy,
                None,
                None,
                None,
                t0 + 1,
            )
            .unwrap();

        // Seed 260 messages (> MAX_CONTINUOUS_JUMP_TAIL_ITEMS = 200) so jumping near the start
        // returns a bounded window with newer messages still on disk.
        let total = 260_i64;
        for i in 1..=total {
            let item = if i % 2 == 1 {
                TranscriptItem::user(format!("m-{i}"), format!("用户消息 #{i}"), "10:00")
            } else {
                TranscriptItem::assistant(format!("m-{i}"), format!("助手回复 #{i}"), "10:00", false)
            };
            db.append_transcript_item(&thr.id, &item, t0 + 10 + i).unwrap();
        }

        let window_page = db
            .load_transcript_window_covering_seq(&thr.id, 15, 20)
            .unwrap();
        assert!(
            window_page.has_newer,
            "bounded search-jump window must report has_newer == true"
        );
        assert!(window_page.has_more);
        let initial_latest = window_page.latest_seq.expect("non-empty window");
        assert!(initial_latest < total);

        let mut store = WorkbenchStore::empty_for_persistence();
        store.workspaces.push(ws);
        let meta = db.get_thread_metadata(&thr.id, t0 + 1000).unwrap().unwrap();
        store.apply_thread_tail_page(meta, window_page, None);

        let initial_len = {
            let active = store.active_thread().expect("active thread");
            assert!(active.has_newer_history);
            assert_eq!(active.latest_loaded_seq, Some(initial_latest));
            active.transcript.len()
        };

        // Regression (`WO-115` R-1): a live upserted item arriving far beyond the bounded window
        // must NOT be pushed into `thread.transcript` or advance `latest_loaded_seq`, preserving
        // window contiguity so downward pagination backfills intermediate items cleanly.
        let live_item = TranscriptItem::assistant("m-261", "实时流式新回复", "10:05", false);
        let live_seq = db
            .append_transcript_item(&thr.id, &live_item, t0 + 10 + total + 1)
            .unwrap();
        assert_eq!(live_seq, total + 1);
        assert!(
            store
                .apply_transcript_item_upserted(
                    &thr.id,
                    SequencedTranscriptItem {
                        item_seq: live_seq,
                        item: live_item,
                    },
                )
                .is_none(),
            "live upsert beyond bounded window must be deferred instead of creating a gap"
        );
        {
            let active = store.active_thread().expect("active thread");
            assert!(active.has_newer_history);
            assert_eq!(active.latest_loaded_seq, Some(initial_latest));
            assert_eq!(active.transcript.len(), initial_len);
            assert!(!active.transcript.iter().any(|it| it.id() == "m-261"));
            assert!(active.total_transcript_items >= live_seq as usize);
        }

        // Repeatedly load newer pages via `load_transcript_after` + `apply_newer_transcript_page`
        // until the true tail is reached and `has_newer_history` flips to `false`.
        let mut pages_loaded = 0usize;
        while store.active_thread().unwrap().has_newer_history {
            let after_seq = store
                .active_thread()
                .unwrap()
                .latest_loaded_seq
                .expect("latest_loaded_seq present");
            let newer_page = db.load_transcript_after(&thr.id, after_seq, 50).unwrap();
            let first_page_seq = newer_page.earliest_seq.expect("non-empty newer page");
            assert_eq!(
                first_page_seq,
                after_seq + 1,
                "downward pagination must continue contiguously from previous latest_loaded_seq"
            );
            let appended = store.apply_newer_transcript_page(newer_page);
            assert!(appended > 0, "each newer page must append new items");
            pages_loaded += 1;
            assert!(pages_loaded <= 10, "pagination must terminate cleanly");
        }

        let active = store.active_thread().expect("active thread");
        assert!(!active.has_newer_history);
        assert_eq!(active.latest_loaded_seq, Some(live_seq));
        assert_eq!(
            active.transcript.last().map(|it| it.id()),
            Some("m-261")
        );
        // Intermediate items between the bounded window and the live item must all be present.
        assert!(
            active
                .transcript
                .iter()
                .any(|it| it.id() == format!("m-{}", initial_latest + 1))
        );
        assert!(active.transcript.iter().any(|it| it.id() == "m-260"));
        // No duplicate IDs across all appended pages.
        let unique_ids: std::collections::BTreeSet<&str> =
            active.transcript.iter().map(|it| it.id()).collect();
        assert_eq!(unique_ids.len(), active.transcript.len());
    }
}

