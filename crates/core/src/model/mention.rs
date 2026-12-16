//! Pure, GPUI-free domain models for the composer `@` quick-mention autocomplete overlay (`V3-15`).
//!
//! Design invariants:
//! - Project file scanning runs off the UI thread, skips noisy build/VCS directories (`.git`,
//!   `target`, `node_modules`, `.workorders`, etc.), enforces a strict file-count & depth cap,
//!   normalizes relative paths to forward slashes, and NEVER reads or inlines file contents.
//! - Selecting a project file inserts ONLY a lightweight relative-path hint (e.g.
//!   `@crates/core/src/lib.rs `) so the AI reads on demand without burning tokens via
//!   `embeddedContext`.
//! - Selecting a historical thread reuses the existing lightweight [`ThreadReference`] chip bound
//!   to `draft_version`.
//! - Selecting a pinned message inserts a compact anchor (`@msg:<thread_short>#<item_seq>`) and
//!   attaches a [`ThreadReference`] carrying `pinned_item_seq = Some(item_seq)` aligned with the
//!   `V3-05` targeted `thread_read(at_seq=...)` contract.
//! - Microsoft Pinyin IME composition (`is_composing == true`) ALWAYS receives 100% keyboard
//!   pass-through (`MentionKeyAction::PassThrough`).

use std::collections::VecDeque;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use super::{HarnessKind, ThreadReference};

/// Default hard cap on files collected during a background workspace scan.
pub const DEFAULT_MAX_WORKSPACE_SCAN_FILES: usize = 2000;
/// Default maximum directory nesting depth during background workspace scanning.
pub const DEFAULT_MAX_WORKSPACE_SCAN_DEPTH: usize = 12;
/// Maximum number of visible project file rows projected into the `@` popover.
pub const MAX_VISIBLE_MENTION_FILES: usize = 12;
/// Maximum number of visible historical thread rows projected into the `@` popover.
pub const MAX_VISIBLE_MENTION_THREADS: usize = 8;
/// Maximum number of visible pinned message rows projected into the `@` popover.
pub const MAX_VISIBLE_MENTION_PINNED_MESSAGES: usize = 8;
/// Maximum preview character count for a pinned message candidate row.
pub const MAX_PINNED_MESSAGE_PREVIEW_CHARS: usize = 120;

/// Noisy directories skipped unconditionally during workspace path scanning.
pub const IGNORED_WORKSPACE_SCAN_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".workorders",
    ".hg",
    ".svn",
    ".idea",
    ".vscode",
    ".next",
    ".nuxt",
    "dist",
    "build",
    "out",
    "__pycache__",
    ".venv",
    "venv",
    ".cargo",
    "Library",
    "Temp",
    "Obj",
    "Logs",
];

/// Returns `true` when `dir_name` is a noisy build/VCS/cache directory that must be skipped.
pub fn is_ignored_workspace_dir(dir_name: &str) -> bool {
    let trimmed = dir_name.trim();
    if trimmed.is_empty() {
        return true;
    }
    IGNORED_WORKSPACE_SCAN_DIRS
        .iter()
        .any(|ignored| ignored.eq_ignore_ascii_case(trimmed))
}

/// Normalizes a workspace-relative [`Path`] into a clean POSIX-style relative path (`a/b/c.rs`).
///
/// Rejects empty paths, absolute roots, and parent-traversal (`..`) components.
pub fn normalize_workspace_relative_path(rel: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return None;
                }
                parts.push(trimmed.to_string());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Result of a bounded background workspace path scan (strictly paths only, zero file content reads).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkspaceFileScanResult {
    pub workspace_root: String,
    pub files: Vec<String>,
    pub truncated: bool,
}

/// Scans `root` breadth-first for workspace-relative file paths without reading any file contents.
///
/// Guarantees:
/// - Skips `.git/`, `target/`, `node_modules/`, `.workorders/`, and other noisy directories.
/// - Never follows directory symlinks (prevents cycles).
/// - Enforces both `max_files` and `DEFAULT_MAX_WORKSPACE_SCAN_DEPTH`.
/// - Output contains ONLY normalized forward-slash relative paths, sorted deterministically.
pub fn scan_workspace_files(root: &Path, max_files: usize) -> WorkspaceFileScanResult {
    let root_str = root.to_string_lossy().to_string();
    let cap = max_files.max(1);
    if !root.is_dir() {
        return WorkspaceFileScanResult {
            workspace_root: root_str,
            files: Vec::new(),
            truncated: false,
        };
    }

    let mut files = Vec::new();
    let mut truncated = false;
    let mut queue: VecDeque<(std::path::PathBuf, usize)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0));

    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<std::fs::DirEntry> = read_dir.flatten().collect();
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let file_name = entry.file_name();
            let name_str = file_name.to_string_lossy();
            if ft.is_dir() {
                if depth < DEFAULT_MAX_WORKSPACE_SCAN_DEPTH && !is_ignored_workspace_dir(&name_str)
                {
                    queue.push_back((entry.path(), depth + 1));
                }
            } else if ft.is_file() {
                let entry_path = entry.path();
                let Ok(rel) = entry_path.strip_prefix(root) else {
                    continue;
                };
                if let Some(norm) = normalize_workspace_relative_path(rel) {
                    if files.len() >= cap {
                        truncated = true;
                        break;
                    }
                    files.push(norm);
                }
            }
        }
        if truncated {
            break;
        }
    }

    files.sort();
    WorkspaceFileScanResult {
        workspace_root: root_str,
        files,
        truncated,
    }
}

/// Formats the lightweight relative-path mention inserted into the composer (never embeds content).
pub fn format_file_mention_token(relative_path: &str) -> String {
    let cleaned = relative_path
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    if cleaned.chars().any(char::is_whitespace) {
        format!("@\"{cleaned}\" ")
    } else {
        format!("@{cleaned} ")
    }
}

/// Historical thread candidate surfaced in the `@` completion popover (local or paired remote host).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionThreadCandidate {
    pub reference: ThreadReference,
    pub workspace_id: String,
    #[serde(default)]
    pub host_display_name: Option<String>,
    #[serde(default)]
    pub updated_label: String,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default)]
    pub is_current_workspace: bool,
}

/// Lightweight pinned message candidate carrying an exact `item_seq` aligned with `V3-05` `thread_read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedMessageCandidate {
    pub thread_id: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub host_display_name: Option<String>,
    pub thread_title: String,
    pub harness: HarnessKind,
    pub item_seq: i64,
    /// `"user"` or `"assistant"`.
    pub role: String,
    /// Single-line truncated preview (never carries full raw transcript content).
    pub preview: String,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub is_current_thread: bool,
}

impl PinnedMessageCandidate {
    /// Produces a compact, deterministic short thread identifier for `@msg:<thread_short>#<seq>`.
    pub fn short_thread_id(&self) -> String {
        short_thread_token(&self.thread_id)
    }

    /// Formats the compact lightweight anchor inserted into composer text (`@msg:<thread_short>#<seq>`).
    pub fn anchor_token(&self) -> String {
        format!("@msg:{}#{}", self.short_thread_id(), self.item_seq)
    }

    /// Converts this pinned message candidate into a lightweight [`ThreadReference`] carrying
    /// `pinned_item_seq = Some(self.item_seq)`.
    pub fn to_pinned_reference(&self) -> ThreadReference {
        if let Some(host) = self
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
        {
            ThreadReference::remote_pinned(
                host,
                self.thread_id.clone(),
                self.thread_title.clone(),
                self.harness,
                self.item_seq,
            )
        } else {
            ThreadReference::local_pinned(
                self.thread_id.clone(),
                self.thread_title.clone(),
                self.harness,
                self.item_seq,
            )
        }
    }

    pub fn role_label(&self) -> &'static str {
        if self.role.eq_ignore_ascii_case("user") {
            "用户"
        } else {
            "助手"
        }
    }
}

/// Formats a compact thread short ID for `@msg:<thread_short>#<item_seq>` anchors.
pub fn short_thread_token(thread_id: &str) -> String {
    let trimmed = thread_id.trim();
    if trimmed.is_empty() {
        return "thread".to_string();
    }
    const MAX_CHARS: usize = 16;
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= MAX_CHARS {
        trimmed.to_string()
    } else {
        chars.into_iter().take(MAX_CHARS).collect()
    }
}

/// Builds a single-line compact preview (<= `MAX_PINNED_MESSAGE_PREVIEW_CHARS`) without retaining
/// full message bodies.
pub fn compact_pinned_message_preview(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let short: String = chars
        .by_ref()
        .take(MAX_PINNED_MESSAGE_PREVIEW_CHARS)
        .collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

/// Active `@` trigger span detected in composer text at the current cursor byte offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionTriggerMatch {
    /// Byte offset of the triggering `@` character in composer text.
    pub start_byte: usize,
    /// Byte offset of the end of the mention token (usually cursor offset).
    pub end_byte: usize,
    /// Query text immediately following `@` (without leading `@`).
    pub query: String,
}

/// Detects a line-start or word-start `@` completion trigger immediately before `cursor_byte`.
///
/// Examples:
/// - `"@src/ma"` (cursor=7) -> `Some(MentionTriggerMatch { start_byte: 0, end_byte: 7, query: "src/ma" })`
/// - `"请检查 @thread"` (cursor=len) -> `Some(..., query: "thread")`
/// - `"user@example.com"` -> `None` (`@` is mid-word, not word-start)
/// - `"@@double"` -> `None` (double `@` ignored)
pub fn detect_mention_trigger(text: &str, cursor_byte: usize) -> Option<MentionTriggerMatch> {
    let end = cursor_byte.min(text.len());
    if !text.is_char_boundary(end) {
        return None;
    }
    let before = &text[..end];
    let token_start = before
        .char_indices()
        .rev()
        .find_map(|(idx, ch)| ch.is_whitespace().then_some(idx + ch.len_utf8()))
        .unwrap_or(0);
    let token = &before[token_start..];
    let query = token.strip_prefix('@')?;
    if query.starts_with('@') {
        return None;
    }
    Some(MentionTriggerMatch {
        start_byte: token_start,
        end_byte: end,
        query: query.to_string(),
    })
}

/// Replaces `trigger` inside `text` with `replacement` and returns `(new_text, new_cursor_byte)`.
pub fn replace_mention_trigger(
    text: &str,
    trigger: &MentionTriggerMatch,
    replacement: &str,
) -> (String, usize) {
    let start = trigger.start_byte.min(text.len());
    let end = trigger.end_byte.min(text.len()).max(start);
    let mut out = String::with_capacity(text.len() - (end - start) + replacement.len());
    out.push_str(&text[..start]);
    out.push_str(replacement);
    let new_cursor = out.len();
    out.push_str(&text[end..]);
    (out, new_cursor)
}

/// Removes `trigger` cleanly when selecting a chip-only mention (e.g. historical thread chip),
/// collapsing duplicate surrounding spaces cleanly.
pub fn remove_mention_trigger(text: &str, trigger: &MentionTriggerMatch) -> (String, usize) {
    let start = trigger.start_byte.min(text.len());
    let end = trigger.end_byte.min(text.len()).max(start);
    let prefix = &text[..start];
    let suffix = &text[end..];
    let mut out = String::with_capacity(prefix.len() + suffix.len());
    out.push_str(prefix);
    let new_cursor = out.len();
    if prefix.ends_with(' ') && suffix.starts_with(' ') {
        out.push_str(&suffix[1..]);
    } else {
        out.push_str(suffix);
    }
    (out, new_cursor)
}

/// Computes a deterministic fuzzy match score (lower is better; `None` means no match).
///
/// Ranking tiers:
/// - `0`: exact full-string match
/// - `10`: exact basename / last-segment prefix (e.g. `lib` -> `crates/core/src/lib.rs`)
/// - `20`: full-string prefix (e.g. `crates/core` -> `crates/core/src/lib.rs`)
/// - `30`: path/word-boundary substring match (e.g. `src/main` -> `crates/cli/src/main.rs`)
/// - `40`: contiguous substring match anywhere
/// - `50+`: ordered fuzzy subsequence match with gap & length penalty
pub fn fuzzy_match_score(query_lower: &str, candidate: &str) -> Option<u32> {
    if query_lower.is_empty() {
        return Some(0);
    }
    let cand_lower = candidate.to_ascii_lowercase();
    let len_bonus = (cand_lower.len().min(255)) as u32;

    if cand_lower == query_lower {
        return Some(0);
    }
    if let Some(base) = cand_lower.rsplit('/').next() {
        if base == query_lower {
            return Some(5_000 + len_bonus);
        }
        if base.starts_with(query_lower) {
            return Some(10_000 + len_bonus);
        }
    }
    if cand_lower.starts_with(query_lower) {
        return Some(20_000 + len_bonus);
    }
    if let Some(pos) = cand_lower.find(query_lower) {
        let on_boundary = pos == 0
            || cand_lower[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| matches!(c, '/' | '_' | '-' | '.' | ' ' | ':' | '#'));
        if on_boundary {
            return Some(30_000 + (pos.min(9_000) as u32) + len_bonus);
        }
        return Some(40_000 + (pos.min(9_000) as u32) + len_bonus);
    }

    // Ordered fuzzy subsequence match across Unicode scalar values.
    let q_chars: Vec<char> = query_lower.chars().collect();
    let mut qi = 0usize;
    let mut first_match: Option<usize> = None;
    let mut prev_match: Option<usize> = None;
    let mut total_gap = 0usize;
    for (ci, ch) in cand_lower.chars().enumerate() {
        if ch == q_chars[qi] {
            if first_match.is_none() {
                first_match = Some(ci);
            }
            if let Some(prev) = prev_match {
                total_gap += ci.saturating_sub(prev + 1);
            }
            prev_match = Some(ci);
            qi += 1;
            if qi == q_chars.len() {
                break;
            }
        }
    }
    if qi == q_chars.len() {
        let penalty = (total_gap.min(50_000) as u32) * 10
            + (first_match.unwrap_or(0).min(10_000) as u32)
            + len_bonus;
        Some(50_000 + penalty)
    } else {
        None
    }
}

/// One selectable item inside the `@` autocomplete overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionMenuItem {
    /// Workspace file inserted ONLY as a relative path (`@crates/core/src/lib.rs`).
    File { relative_path: String },
    /// Historical local or remote thread attached as a lightweight [`ThreadReference`] chip.
    Thread(MentionThreadCandidate),
    /// Pinned message at an exact `item_seq` (`@msg:<short>#<seq>` + pinned [`ThreadReference`]).
    PinnedMessage(PinnedMessageCandidate),
}

/// Filtered, grouped projection of the `@` autocomplete overlay ready for rendering and keyboard navigation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MentionMenuProjection {
    pub query: String,
    pub is_scanning_files: bool,
    pub files_truncated: bool,
    pub files: Vec<String>,
    pub threads: Vec<MentionThreadCandidate>,
    pub pinned_messages: Vec<PinnedMessageCandidate>,
}

impl MentionMenuProjection {
    /// Builds a grouped `@` completion projection across project files, historical threads, and
    /// pinned messages (`item_seq`).
    pub fn build(
        query: &str,
        workspace_files: &[String],
        is_scanning_files: bool,
        files_truncated: bool,
        thread_candidates: &[MentionThreadCandidate],
        pinned_candidates: &[PinnedMessageCandidate],
    ) -> Self {
        let q = query.trim().to_ascii_lowercase();
        let stripped_msg_query = q
            .strip_prefix("msg:")
            .or_else(|| q.strip_prefix('#'))
            .unwrap_or(q.as_str());

        // 1. Project files (relative paths ONLY, fuzzy-sorted).
        let mut file_hits: Vec<(u32, &String)> = workspace_files
            .iter()
            .filter_map(|path| fuzzy_match_score(&q, path).map(|score| (score, path)))
            .collect();
        file_hits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        let files: Vec<String> = file_hits
            .into_iter()
            .take(MAX_VISIBLE_MENTION_FILES)
            .map(|(_, path)| path.clone())
            .collect();

        // 2. Historical threads (local workspace first, then other local + paired remote hosts).
        let mut thread_hits: Vec<(u32, bool, i64, &MentionThreadCandidate)> = thread_candidates
            .iter()
            .filter_map(|cand| {
                let score = if q.is_empty() {
                    Some(0)
                } else {
                    let host_name = cand.host_display_name.as_deref().unwrap_or("");
                    let host_id = cand.reference.host_id.as_deref().unwrap_or("");
                    let haystack = format!(
                        "{} {} {} {} {}",
                        cand.reference.title,
                        cand.reference.thread_id,
                        cand.reference.harness.code(),
                        host_name,
                        host_id
                    );
                    fuzzy_match_score(&q, &cand.reference.title)
                        .or_else(|| fuzzy_match_score(&q, &cand.reference.thread_id))
                        .or_else(|| fuzzy_match_score(&q, &haystack).map(|s| s + 5_000))
                }?;
                Some((score, !cand.is_current_workspace, -cand.updated_at_ms, cand))
            })
            .collect();
        thread_hits.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.reference.thread_id.cmp(&b.3.reference.thread_id))
        });
        let threads: Vec<MentionThreadCandidate> = thread_hits
            .into_iter()
            .take(MAX_VISIBLE_MENTION_THREADS)
            .map(|(_, _, _, cand)| cand.clone())
            .collect();

        // 3. Pinned messages (`item_seq` anchors aligned with V3-05 `thread_read`).
        let mut pinned_hits: Vec<(u32, bool, i64, &PinnedMessageCandidate)> = pinned_candidates
            .iter()
            .filter_map(|cand| {
                let score = if q.is_empty() || stripped_msg_query.is_empty() {
                    Some(0)
                } else {
                    let seq_str = cand.item_seq.to_string();
                    let seq_tag = format!("#{}", cand.item_seq);
                    let anchor = cand.anchor_token();
                    let haystack = format!(
                        "{anchor} {seq_tag} {} {} {}",
                        cand.thread_title, cand.preview, cand.role
                    );
                    fuzzy_match_score(stripped_msg_query, &seq_str)
                        .or_else(|| fuzzy_match_score(&q, &seq_tag))
                        .or_else(|| fuzzy_match_score(&q, &anchor))
                        .or_else(|| {
                            fuzzy_match_score(stripped_msg_query, &cand.preview).map(|s| s + 2_000)
                        })
                        .or_else(|| {
                            fuzzy_match_score(stripped_msg_query, &cand.thread_title)
                                .map(|s| s + 4_000)
                        })
                        .or_else(|| fuzzy_match_score(&q, &haystack).map(|s| s + 8_000))
                }?;
                Some((score, !cand.is_current_thread, -cand.item_seq, cand))
            })
            .collect();
        pinned_hits.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.thread_id.cmp(&b.3.thread_id))
        });
        let pinned_messages: Vec<PinnedMessageCandidate> = pinned_hits
            .into_iter()
            .take(MAX_VISIBLE_MENTION_PINNED_MESSAGES)
            .map(|(_, _, _, cand)| cand.clone())
            .collect();

        Self {
            query: q,
            is_scanning_files,
            files_truncated,
            files,
            threads,
            pinned_messages,
        }
    }

    /// Flat ordered list of selectable items matching the visual render order.
    pub fn selectable_items(&self) -> Vec<MentionMenuItem> {
        let mut out = Vec::with_capacity(
            self.files.len() + self.threads.len() + self.pinned_messages.len(),
        );
        for path in &self.files {
            out.push(MentionMenuItem::File {
                relative_path: path.clone(),
            });
        }
        for thread in &self.threads {
            out.push(MentionMenuItem::Thread(thread.clone()));
        }
        for msg in &self.pinned_messages {
            out.push(MentionMenuItem::PinnedMessage(msg.clone()));
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.threads.is_empty() && self.pinned_messages.is_empty()
    }
}

/// Pure keyboard decision function for the `@` completion overlay protecting Microsoft Pinyin IME.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionKeyAction {
    /// IME is composing or `@` overlay is closed: 100% pass-through (never intercept).
    PassThrough,
    MovePrev,
    MoveNext,
    AcceptSelected,
    Dismiss,
}

/// Determines how a keydown event should be handled when the `@` overlay may be active.
///
/// Precedence invariant: `is_composing == true` ALWAYS returns [`MentionKeyAction::PassThrough`].
pub fn decide_mention_key_action(
    mention_menu_open: bool,
    is_composing: bool,
    has_selectable_items: bool,
    key: &str,
    shift_held: bool,
    ctrl_or_alt_held: bool,
) -> MentionKeyAction {
    if !mention_menu_open || is_composing || ctrl_or_alt_held {
        return MentionKeyAction::PassThrough;
    }
    if key.eq_ignore_ascii_case("escape") {
        return MentionKeyAction::Dismiss;
    }
    if !has_selectable_items {
        return MentionKeyAction::PassThrough;
    }
    if key.eq_ignore_ascii_case("up") {
        MentionKeyAction::MovePrev
    } else if key.eq_ignore_ascii_case("down") {
        MentionKeyAction::MoveNext
    } else if key.eq_ignore_ascii_case("tab") || (key.eq_ignore_ascii_case("enter") && !shift_held)
    {
        MentionKeyAction::AcceptSelected
    } else {
        MentionKeyAction::PassThrough
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v3_15_workspace_scanner_skips_noisy_dirs_normalizes_paths_and_never_embeds_contents() {
        let root_buf = std::env::temp_dir().join(format!(
            "gpui-wb-v3-15-core-scan-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root_buf);
        std::fs::create_dir_all(&root_buf).expect("create temp scan dir");
        let root = root_buf.as_path();

        // Create noisy directories that MUST be skipped.
        for noisy in [
            ".git/objects",
            "target/debug",
            "node_modules/pkg",
            ".workorders/055",
        ] {
            let dir = root.join(noisy);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("ignored.txt"), "SHOULD_NEVER_APPEAR").unwrap();
        }

        // Create real project files with large sentinel body that must never appear in output.
        let core_src = root.join("crates").join("core").join("src");
        let app_src = root.join("crates").join("app").join("src");
        std::fs::create_dir_all(&core_src).unwrap();
        std::fs::create_dir_all(&app_src).unwrap();
        let sentinel_body = "SECRET_FULL_FILE_CONTENT_DO_NOT_EMBED_IN_PROMPT_12345";
        std::fs::write(core_src.join("lib.rs"), sentinel_body).unwrap();
        std::fs::write(app_src.join("main.rs"), sentinel_body).unwrap();
        std::fs::write(root.join("README.md"), sentinel_body).unwrap();

        let scan = scan_workspace_files(root, 100);
        assert!(!scan.truncated);
        assert_eq!(
            scan.files,
            vec![
                "README.md".to_string(),
                "crates/app/src/main.rs".to_string(),
                "crates/core/src/lib.rs".to_string(),
            ]
        );
        // Strictly forward-slash relative paths, zero noisy dirs, zero file contents.
        for path in &scan.files {
            assert!(!path.contains('\\'));
            assert!(!path.contains(".git"));
            assert!(!path.contains("target"));
            assert!(!path.contains("node_modules"));
            assert!(!path.contains(".workorders"));
            assert!(!path.contains(sentinel_body));
        }

        // Verify max_files cap & truncated flag.
        let capped = scan_workspace_files(root, 2);
        assert!(capped.truncated);
        assert_eq!(capped.files.len(), 2);

        // Fuzzy ranking: exact/basename prefix outranks looser subsequence matches.
        let proj = MentionMenuProjection::build(
            "src/main",
            &scan.files,
            false,
            false,
            &[],
            &[],
        );
        assert_eq!(proj.files, vec!["crates/app/src/main.rs".to_string()]);

        let inserted = format_file_mention_token(&proj.files[0]);
        assert_eq!(inserted, "@crates/app/src/main.rs ");
        assert!(!inserted.contains(sentinel_body));
        assert!(!inserted.contains("embeddedContext"));

        let _ = std::fs::remove_dir_all(&root_buf);
    }

    #[test]
    fn v3_15_mention_trigger_detection_thread_chip_and_pinned_message_seq() {
        // Word-start / line-start `@` triggers cleanly; mid-word email `@` does NOT trigger.
        assert_eq!(
            detect_mention_trigger("@src/main", 9),
            Some(MentionTriggerMatch {
                start_byte: 0,
                end_byte: 9,
                query: "src/main".into(),
            })
        );
        assert_eq!(
            detect_mention_trigger("请参考 @thread", "请参考 @thread".len()),
            Some(MentionTriggerMatch {
                start_byte: "请参考 ".len(),
                end_byte: "请参考 @thread".len(),
                query: "thread".into(),
            })
        );
        assert_eq!(detect_mention_trigger("alice@example.com", 17), None);
        assert_eq!(detect_mention_trigger("@@skip", 6), None);

        // Historical thread candidate -> ThreadReference chip + clean trigger removal.
        let thread_cand = MentionThreadCandidate {
            reference: ThreadReference::remote(
                "wb-office-01",
                "rthr-42",
                "远端压测日志",
                HarnessKind::Codex,
            ),
            workspace_id: "sws-1".into(),
            host_display_name: Some("Office PC".into()),
            updated_label: "刚刚".into(),
            updated_at_ms: 5000,
            is_current_workspace: false,
        };
        let pinned_cand = PinnedMessageCandidate {
            thread_id: "thr-review-01".into(),
            host_id: None,
            host_display_name: None,
            thread_title: "架构评审".into(),
            harness: HarnessKind::Agy,
            item_seq: 17,
            role: "assistant".into(),
            preview: "确认 V3-05 的 at_seq 定点读取不漂移".into(),
            timestamp: "14:20".into(),
            is_current_thread: true,
        };

        let proj = MentionMenuProjection::build(
            "17",
            &["crates/core/src/lib.rs".into()],
            false,
            false,
            std::slice::from_ref(&thread_cand),
            std::slice::from_ref(&pinned_cand),
        );
        assert_eq!(proj.pinned_messages.len(), 1);
        assert_eq!(proj.pinned_messages[0].item_seq, 17);
        assert_eq!(
            proj.pinned_messages[0].anchor_token(),
            "@msg:thr-review-01#17"
        );

        let pinned_ref = pinned_cand.to_pinned_reference();
        assert_eq!(pinned_ref.pinned_item_seq, Some(17));
        assert_eq!(pinned_ref.canonical_uri(), "thread://thr-review-01");
        assert!(pinned_ref.uri.ends_with("#seq=17"));

        let tr = detect_mention_trigger("对比 @17", "对比 @17".len()).unwrap();
        let (after_remove, _) = remove_mention_trigger("对比 @17", &tr);
        assert_eq!(after_remove, "对比 ");
        let (after_pin, _) =
            replace_mention_trigger("对比 @17", &tr, &format!("{} ", pinned_cand.anchor_token()));
        assert_eq!(after_pin, "对比 @msg:thr-review-01#17 ");
    }

    #[test]
    fn v3_15_ime_composing_passes_through_100_percent_for_all_mention_keys() {
        for key in ["enter", "tab", "up", "down", "escape", "space"] {
            for shift in [false, true] {
                assert_eq!(
                    decide_mention_key_action(true, true, true, key, shift, false),
                    MentionKeyAction::PassThrough,
                    "is_composing == true must 100% pass through key `{key}` (shift={shift})"
                );
            }
        }

        // Non-composing keyboard navigation & acceptance.
        assert_eq!(
            decide_mention_key_action(true, false, true, "up", false, false),
            MentionKeyAction::MovePrev
        );
        assert_eq!(
            decide_mention_key_action(true, false, true, "down", false, false),
            MentionKeyAction::MoveNext
        );
        assert_eq!(
            decide_mention_key_action(true, false, true, "enter", false, false),
            MentionKeyAction::AcceptSelected
        );
        assert_eq!(
            decide_mention_key_action(true, false, true, "enter", true, false),
            MentionKeyAction::PassThrough
        );
        assert_eq!(
            decide_mention_key_action(true, false, true, "tab", false, false),
            MentionKeyAction::AcceptSelected
        );
        assert_eq!(
            decide_mention_key_action(true, false, true, "escape", false, false),
            MentionKeyAction::Dismiss
        );
    }
}
