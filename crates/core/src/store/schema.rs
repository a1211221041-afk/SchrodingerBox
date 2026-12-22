//! SQLite schema definition, WAL/foreign-key PRAGMA configuration, and versioned migrations
//! for M1-02 local persistence.

use rusqlite::Connection;

/// Current SQLite schema migration version.
pub const CURRENT_SCHEMA_VERSION: i64 = 16;

const MIGRATION_001_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE COLLATE NOCASE,
    short_badge TEXT NOT NULL,
    last_active_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_projects_last_active
    ON projects (last_active_at_ms DESC);

CREATE TABLE IF NOT EXISTS threads (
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
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_threads_project_updated
    ON threads (project_id, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_threads_updated
    ON threads (updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_threads_pending_updated
    ON threads (pending_count, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_threads_title
    ON threads (title COLLATE NOCASE);

CREATE TABLE IF NOT EXISTS transcript_items (
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    item_seq INTEGER NOT NULL,
    item_id TEXT NOT NULL,
    item_kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (thread_id, item_seq),
    UNIQUE (thread_id, item_id)
);
CREATE INDEX IF NOT EXISTS idx_transcript_items_thread_item_id
    ON transcript_items (thread_id, item_id);

CREATE TABLE IF NOT EXISTS payload_blobs (
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    content TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    line_count INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (thread_id, item_id)
);
CREATE INDEX IF NOT EXISTS idx_payload_blobs_thread
    ON payload_blobs (thread_id);

CREATE TABLE IF NOT EXISTS event_journal (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT REFERENCES threads(id) ON DELETE CASCADE,
    event_type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_event_journal_thread_seq
    ON event_journal (thread_id, seq);

CREATE TABLE IF NOT EXISTS drafts (
    draft_key TEXT PRIMARY KEY,
    text TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
"#;

const MIGRATION_002_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN turn_changes_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE threads ADD COLUMN has_unread_changes INTEGER NOT NULL DEFAULT 0;
"#;

const MIGRATION_003_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN native_session_file TEXT;
"#;

const MIGRATION_004_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN parent_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL;
ALTER TABLE threads ADD COLUMN delegation_request_id TEXT;
CREATE INDEX IF NOT EXISTS idx_threads_parent
    ON threads (parent_thread_id, updated_at_ms DESC);

ALTER TABLE drafts ADD COLUMN version INTEGER NOT NULL DEFAULT 0;
ALTER TABLE drafts ADD COLUMN references_json TEXT NOT NULL DEFAULT '[]';

CREATE TABLE IF NOT EXISTS delegation_requests (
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
    UNIQUE (caller_principal, request_id)
);
CREATE INDEX IF NOT EXISTS idx_delegation_requests_phase_updated
    ON delegation_requests (phase, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_delegation_requests_parent
    ON delegation_requests (parent_thread_id, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_delegation_requests_child
    ON delegation_requests (child_thread_id);
"#;

const MIGRATION_005_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS delegation_watches (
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
CREATE INDEX IF NOT EXISTS idx_delegation_watches_target_state
    ON delegation_watches (target_thread_id, state);
CREATE INDEX IF NOT EXISTS idx_delegation_watches_notify_state
    ON delegation_watches (notify_thread_id, state, created_at_ms ASC);
CREATE INDEX IF NOT EXISTS idx_delegation_watches_state_expires
    ON delegation_watches (state, expires_at_ms ASC);
CREATE INDEX IF NOT EXISTS idx_delegation_watches_delegation
    ON delegation_watches (delegation_request_id);
"#;

const MIGRATION_006_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS app_preferences (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
"#;

const MIGRATION_007_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS paired_peers (
    host_id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    cert_sha256 TEXT NOT NULL UNIQUE,
    endpoints_json TEXT NOT NULL,
    relay_url TEXT,
    paired_at_ms INTEGER NOT NULL,
    revoked INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_paired_peers_revoked_updated
    ON paired_peers (revoked, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS shared_workspaces (
    shared_workspace_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL UNIQUE REFERENCES projects(id) ON DELETE CASCADE,
    enabled INTEGER NOT NULL DEFAULT 1,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_shared_workspaces_enabled
    ON shared_workspaces (enabled, updated_at_ms DESC);
"#;

const MIGRATION_008_SQL: &str = r#"
DROP TABLE IF EXISTS payload_blobs_v8;
CREATE TABLE payload_blobs_v8 (
    thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    item_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    content TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    line_count INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (thread_id, item_id)
);
INSERT INTO payload_blobs_v8 (
    thread_id, item_id, kind, content, byte_len, line_count, updated_at_ms
)
SELECT
    thread_id, item_id, kind, content, byte_len, line_count, updated_at_ms
FROM payload_blobs;
DROP TABLE payload_blobs;
ALTER TABLE payload_blobs_v8 RENAME TO payload_blobs;
CREATE INDEX IF NOT EXISTS idx_payload_blobs_thread
    ON payload_blobs (thread_id);
"#;

const MIGRATION_009_SQL: &str = r#"
ALTER TABLE projects ADD COLUMN worktree_policy TEXT NOT NULL DEFAULT 'allow';
ALTER TABLE threads ADD COLUMN worktree_path TEXT;
ALTER TABLE threads ADD COLUMN worktree_branch TEXT;
ALTER TABLE threads ADD COLUMN worktree_base_ref TEXT;
ALTER TABLE delegation_requests ADD COLUMN worktree_branch TEXT;
ALTER TABLE delegation_requests ADD COLUMN worktree_base_ref TEXT;
ALTER TABLE delegation_requests ADD COLUMN worktree_path TEXT;
"#;

const MIGRATION_010_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS draft_attachments (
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
CREATE INDEX IF NOT EXISTS idx_draft_attachments_key
    ON draft_attachments (draft_key, ordinal);

CREATE TABLE IF NOT EXISTS message_attachments (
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
CREATE INDEX IF NOT EXISTS idx_message_attachments_thread_item
    ON message_attachments (thread_id, item_id, ordinal);
"#;

const MIGRATION_011_SQL: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS transcript_fts USING fts5(
    thread_id UNINDEXED,
    item_seq UNINDEXED,
    item_id UNINDEXED,
    role UNINDEXED,
    content,
    tokenize = 'trigram'
);

CREATE TRIGGER IF NOT EXISTS trg_transcript_items_after_delete
AFTER DELETE ON transcript_items
BEGIN
    DELETE FROM transcript_fts WHERE rowid = OLD.rowid;
END;
"#;

const MIGRATION_012_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN forked_from_thread_id TEXT REFERENCES threads(id) ON DELETE SET NULL;
ALTER TABLE threads ADD COLUMN forked_from_item_seq INTEGER;
ALTER TABLE threads ADD COLUMN forked_from_title TEXT;
ALTER TABLE threads ADD COLUMN fork_mode TEXT;
CREATE INDEX IF NOT EXISTS idx_threads_forked_from
    ON threads (forked_from_thread_id, updated_at_ms DESC);

ALTER TABLE transcript_items ADD COLUMN native_message_id TEXT;
CREATE INDEX IF NOT EXISTS idx_transcript_items_native_msg
    ON transcript_items (thread_id, native_message_id);
"#;

const MIGRATION_013_SQL: &str = r#"
ALTER TABLE threads ADD COLUMN title_locked INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN archived_at_ms INTEGER;
CREATE INDEX IF NOT EXISTS idx_threads_archived_updated
    ON threads (archived_at_ms, updated_at_ms DESC);
"#;

const MIGRATION_016_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS peer_invites (
    invite_id TEXT PRIMARY KEY,
    secret_hash TEXT NOT NULL,
    issuer_host_id TEXT NOT NULL,
    issuer_fp TEXT NOT NULL,
    grant_snapshot_json TEXT NOT NULL,
    grant_digest TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    status TEXT NOT NULL,
    redeemed_peer_id TEXT,
    redeemed_fp TEXT,
    redeemed_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_peer_invites_status_expires
    ON peer_invites (status, expires_at_ms DESC);

CREATE TABLE IF NOT EXISTS peer_grants (
    peer_id TEXT PRIMARY KEY REFERENCES paired_peers(host_id) ON DELETE CASCADE,
    grant_id TEXT NOT NULL UNIQUE,
    bound_fp TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    source_invite_id TEXT,
    capabilities_json TEXT NOT NULL,
    allowed_harnesses_json TEXT NOT NULL,
    allowed_models_json TEXT NOT NULL,
    expires_at_ms INTEGER,
    revoked_at_ms INTEGER,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_peer_grants_updated
    ON peer_grants (updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS peer_grant_workspaces (
    grant_id TEXT NOT NULL REFERENCES peer_grants(grant_id) ON DELETE CASCADE,
    shared_workspace_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    root_identity TEXT NOT NULL,
    root_version INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (grant_id, shared_workspace_id)
);
CREATE INDEX IF NOT EXISTS idx_peer_grant_workspaces_sw
    ON peer_grant_workspaces (shared_workspace_id);
CREATE INDEX IF NOT EXISTS idx_peer_grant_workspaces_project
    ON peer_grant_workspaces (project_id);
"#;

/// Applies WAL journal mode, foreign-key enforcement, and safe durability pragmas.
///
/// Returns the active SQLite journal mode reported by the engine (`"wal"` for file-backed DBs,
/// `"memory"` for in-memory DBs).
pub fn apply_pragmas(conn: &Connection) -> rusqlite::Result<String> {
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let journal_mode: String =
        conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", 5000_i64)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(journal_mode.to_ascii_lowercase())
}

/// Ensures `schema_migrations` exists and applies all pending schema versions transactionally.
pub fn migrate(conn: &mut Connection, now_ms: i64) -> rusqlite::Result<i64> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at_ms INTEGER NOT NULL
        );",
    )?;

    let mut current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;

    if current < 1 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_001_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![1_i64, "001_initial_m1_schema", now_ms],
        )?;
        tx.commit()?;
        current = 1;
    }

    if current < 2 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_002_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![2_i64, "002_turn_changes_and_unread_flag", now_ms],
        )?;
        tx.commit()?;
        current = 2;
    }

    if current < 3 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_003_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![3_i64, "003_native_session_file", now_ms],
        )?;
        tx.commit()?;
        current = 3;
    }

    if current < 4 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_004_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![4_i64, "004_delegation_state_machine_and_lineage", now_ms],
        )?;
        tx.commit()?;
        current = 4;
    }

    if current < 5 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_005_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![5_i64, "005_delegation_watches", now_ms],
        )?;
        tx.commit()?;
        current = 5;
    }

    if current < 6 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_006_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![6_i64, "006_app_preferences", now_ms],
        )?;
        tx.commit()?;
        current = 6;
    }

    if current < 7 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_007_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![7_i64, "007_paired_peers_and_shared_workspaces", now_ms],
        )?;
        tx.commit()?;
        current = 7;
    }

    if current < 8 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_008_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![8_i64, "008_payload_blobs_composite_pk", now_ms],
        )?;
        tx.commit()?;
        current = 8;
    }

    if current < 9 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_009_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                9_i64,
                "009_worktree_policy_and_thread_worktree_metadata",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 9;
    }

    if current < 10 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_010_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                10_i64,
                "010_local_image_attachment_indexes",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 10;
    }

    if current < 11 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_011_SQL)?;
        super::search::backfill_transcript_fts_in_tx(&tx)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                11_i64,
                "011_transcript_fts5_full_text_search",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 11;
    }

    if current < 12 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_012_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                12_i64,
                "012_thread_fork_metadata_and_native_message_id",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 12;
    }

    if current < 13 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_013_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                13_i64,
                "013_thread_title_lock_and_archive",
                now_ms
            ],
        )?;
        tx.commit()?;
        current = 13;
    }

    if current < 14 {
        let tx = conn.transaction()?;
        let has_permission_mode: bool = {
            let mut stmt = tx.prepare("PRAGMA table_info(threads)")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            let mut found = false;
            for name in rows {
                if name?.eq_ignore_ascii_case("permission_mode") {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_permission_mode {
            tx.execute_batch("ALTER TABLE threads ADD COLUMN permission_mode TEXT;")?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![14_i64, "014_thread_permission_mode", now_ms],
        )?;
        tx.commit()?;
        current = 14;
    }

    if current < 15 {
        let tx = conn.transaction()?;
        let has_usage_metrics_json: bool = {
            let mut stmt = tx.prepare("PRAGMA table_info(threads)")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            let mut found = false;
            for name in rows {
                if name?.eq_ignore_ascii_case("usage_metrics_json") {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_usage_metrics_json {
            tx.execute_batch("ALTER TABLE threads ADD COLUMN usage_metrics_json TEXT;")?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![15_i64, "015_thread_usage_metrics_json", now_ms],
        )?;
        tx.commit()?;
        current = 15;
    }

    if current < 16 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_016_SQL)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            rusqlite::params![16_i64, "016_peer_invites_and_grants", now_ms],
        )?;
        tx.commit()?;
        current = 16;
    }

    Ok(current)
}
