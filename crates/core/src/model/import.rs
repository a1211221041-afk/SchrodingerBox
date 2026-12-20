//! Pure domain types for read-only discovery and idempotent import of local external
//! Harness sessions (Codex, Antigravity `agy`, and Pi).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{HarnessKind, ThinkingLevel, ThreadSummary, WorkspaceProject};

/// Optional custom root directories for local session scanning (used in isolated unit tests).
///
/// Any `None` field falls back to the native user-home directory for that Harness:
/// - Codex: `~/.codex` (`sessions/`, `archived_sessions/`, `session_index.jsonl`)
/// - Antigravity (`agy`): `~/.gemini/antigravity-cli` (`conversation_summaries.db`, `brain/<id>/.system_generated/logs/transcript.jsonl`)
/// - Pi: `~/.pi/agent/sessions` (`<encoded-cwd>/*.jsonl`)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSessionScanRoots {
    pub codex_home: Option<PathBuf>,
    pub agy_cli_root: Option<PathBuf>,
    pub pi_sessions_dir: Option<PathBuf>,
}

/// One discovered external local Harness session returned by read-only scanning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredLocalSession {
    pub harness: HarnessKind,
    /// Native session identifier (`native_session_id` in Workbench SQLite).
    pub external_session_id: String,
    /// Display title resolved from native index/summary or first user message.
    pub title: String,
    /// Normalized workspace path on disk (empty if native metadata did not record a cwd).
    pub workspace_path: String,
    /// Last updated Unix epoch timestamp in milliseconds.
    pub updated_at_ms: i64,
    /// Human-readable relative timestamp label (e.g. `"5 分钟前"`).
    pub updated_label: String,
    /// Number of importable transcript messages discovered in this session.
    pub message_count: usize,
    /// Absolute source file path on disk (Codex/Pi JSONL file or Agy `transcript.jsonl`).
    pub source_path: Option<String>,
    /// Native model identifier if recorded in session metadata.
    pub model_id: Option<String>,
    /// Native thinking level if recorded in session metadata.
    pub thinking_level: Option<ThinkingLevel>,
    /// Whether `(harness, external_session_id)` already exists in Workbench SQLite.
    pub already_imported: bool,
    /// Existing Workbench `thread_id` when `already_imported` is `true`.
    pub existing_thread_id: Option<String>,
    /// Whether the existing Workbench thread is currently archived.
    #[serde(default)]
    pub existing_thread_archived: bool,
    /// Non-empty reason when this session cannot currently be imported (e.g. missing workspace cwd
    /// or 0 importable messages).
    #[serde(default)]
    pub unimportable_reason: Option<String>,
}

impl DiscoveredLocalSession {
    pub fn dedupe_key(&self) -> (HarnessKind, String) {
        (self.harness, self.external_session_id.clone())
    }

    pub fn is_importable(&self) -> bool {
        !self.already_imported && self.unimportable_reason.is_none()
    }

    pub fn to_import_item(&self) -> LocalSessionImportItem {
        LocalSessionImportItem {
            harness: self.harness,
            external_session_id: self.external_session_id.clone(),
            title: self.title.clone(),
            workspace_path: self.workspace_path.clone(),
            updated_at_ms: self.updated_at_ms,
            source_path: self.source_path.clone(),
            model_id: self.model_id.clone(),
            thinking_level: self.thinking_level,
        }
    }
}

/// Summary returned by `UiCommand::ScanLocalSessions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSessionScanSummary {
    pub sessions: Vec<DiscoveredLocalSession>,
    /// Number of corrupt, empty, or unparseable files/records safely skipped.
    pub skipped_count: usize,
    /// Bounded diagnostic samples describing skipped files/records (up to 10).
    pub skipped_samples: Vec<String>,
}

/// Selected session descriptor submitted to `UiCommand::ImportLocalSessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSessionImportItem {
    pub harness: HarnessKind,
    pub external_session_id: String,
    pub title: String,
    pub workspace_path: String,
    pub updated_at_ms: i64,
    pub source_path: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
}

/// Outcome returned by `UiCommand::ImportLocalSessions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSessionImportOutcome {
    pub imported_count: usize,
    pub skipped_duplicate_count: usize,
    pub failed_count: usize,
    pub created_workspaces: Vec<WorkspaceProject>,
    /// Updated full workspace list sorted by recency so UI can refresh sidebar directly.
    pub workspaces: Vec<WorkspaceProject>,
    /// Newly created Workbench threads (ready to merge into sidebar store).
    pub imported_threads: Vec<ThreadSummary>,
    /// Non-fatal per-item error messages for any items that failed to import.
    pub errors: Vec<String>,
}
