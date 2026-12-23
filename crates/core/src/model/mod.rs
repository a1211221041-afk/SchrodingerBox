//! Pure, GPUI-free domain model for left-sidebar navigation, filtering,
//! inbox pending-interaction focus, workspace switching, empty-state thread creation,
//! and virtualized conversation transcripts.

pub mod annotations;
pub mod attachments;
pub mod cards;
pub mod composer;
pub mod files;
pub mod fork;
pub mod import;
pub mod mention;
pub mod search;
pub mod slash;
pub mod transcript;
pub mod usage;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::delegation::DelegationPhase;
use crate::lifecycle::{DisconnectBannerState, ProcessReclaimReport};
use crate::peer::{
    HostIdentitySummary, PairedPeerRecord, RemoteCapabilitiesResponse, RemoteChangeSummary,
    RemoteHostThreadsPage, RemotePendingInteraction, RemoteResyncReason,
    RemoteSharedWorkspaceInfo, RemoteThreadSummary, RemoteThreadViewUpdate, SharedWorkspaceRecord,
    is_tailnet_ip,
};
use crate::process::LifecycleMode;
use crate::store::truncate_utf8_bytes;
use crate::theme::ToolCategory;

/// Default tail / upward page size when loading thread transcripts from SQLite.
pub const DEFAULT_TRANSCRIPT_PAGE_SIZE: usize = 40;
/// Minimum initial transcript window when opening an unloaded thread (`WO-014`).
pub const MIN_INITIAL_TRANSCRIPT_ITEMS: usize = 20;
/// Safety upper bound on items loaded when auto-expanding an unloaded thread back to the most
/// recent user / parent-session prompt (`WO-014`).
pub const MAX_INITIAL_USER_BACKFILL_ITEMS: usize = 400;
/// Default page size for paginated SQLite thread title searches.
pub const DEFAULT_THREAD_SEARCH_PAGE_SIZE: usize = 50;

pub use annotations::{
    AnchorLinkifiedMarkdown, AnnotationSourceSpan, DraftAnnotation, WORKBENCH_ANCHOR_URL_PREFIX,
    decode_draft_attachments_json, decode_draft_attachments_with_files_json,
    encode_draft_attachments_json, encode_draft_attachments_with_files_json,
    escape_annotation_field, extract_annotation_anchor_indices, format_prompt_with_annotations,
    is_draft_attachments_json_empty, linkify_annotation_anchors_markdown,
    parse_workbench_anchor_url, resolve_assistant_annotation_context,
};
pub use attachments::{
    FilePathAttachment, ImageAttachment, MAX_IMAGE_ATTACHMENT_BYTES,
    MAX_IMAGE_ATTACHMENT_DIMENSION, MAX_IMAGE_ATTACHMENT_PIXELS, MAX_IMAGES_PER_MESSAGE,
    MAX_TOTAL_IMAGE_ATTACHMENT_BYTES, THUMBNAIL_MAX_EDGE, attachments_dir_for_db_path,
    compose_prompt_with_file_paths, encode_bounded_thumbnail_png, format_byte_size,
    ingest_image_bytes, is_supported_image_file_extension, load_thumbnail_png_bytes,
    normalize_supported_mime_type, resolve_attachment_path, sha256_hex, sha256_hex_file,
    split_trailing_file_paths, validate_draft_image_addition, validate_image_attachments_batch,
    validate_image_dimensions, validate_relative_attachment_path,
};
pub use cards::{
    ApprovalDetail, ApprovalTargetKind, DiffHunk, DiffLine, DiffLineKind, InteractionCard,
    InteractionPayload, InteractionResolution, MemoryReadings, PayloadBlobKind, PayloadBlobMeta,
    PayloadSlice, PayloadSliceRange, QuestionDetail, QuestionOption, QuestionPromptAnswer,
    QuestionPromptItem, SESSION_APPROVAL_NOTE_MARKER, ToolCallRecord, ToolPayload, ToolStatus,
    UnifiedDiffFile, aggregate_confirmed_file_changes, merge_confirmed_diff_files,
    sanitize_single_line_summary,
};
pub use composer::{
    ComposerEnterAction, DEFAULT_MANUAL_EXCERPT_MAX_BYTES, DraftPayload, MAX_MANUAL_EXCERPT_BYTES,
    ModelOption, PromptSubmittedOutcome, StopTurnOutcome, SubmitOrigin, ThinkingLevel,
    ThreadReference, ThreadReferenceExcerpt, TurnMetrics, append_excerpt_to_draft_text,
    decide_composer_enter_action, format_compact_tokens, format_manual_thread_excerpt_block,
    sanitize_reference_short_label,
};
pub use files::{
    DEFAULT_MAX_DIR_CHILDREN, DEFAULT_MAX_FILE_PREVIEW_BYTES,
    FILE_PREVIEW_ANNOTATION_TARGET_PREFIX, FileBrowseError, FilePreviewContent,
    FilePreviewDocument, FileTreeEntry, FileTreeNodeKind, REMOTE_FILE_BROWSE_BLOCKED_MESSAGE,
    WorkspaceDirListing, extract_markdown_artifact_path, format_file_size_label,
    infer_syntect_language_for_path, is_markdown_path, list_workspace_dir_children,
    parse_file_preview_annotation_target, read_artifact_markdown_preview,
    read_workspace_file_preview, resolve_workspace_path, wrap_code_as_markdown_fence,
};
pub use fork::{
    DEFAULT_FORK_EXCERPT_MAX_BYTES, DEFAULT_FORK_EXCERPT_MAX_MESSAGES, FORK_DISK_DISCLAIMER,
    ForkMode, REMOTE_FORK_UNSUPPORTED_MESSAGE, ThreadForkInfo, build_fork_excerpt_context_prefix,
    format_fork_origin_summary, format_fork_thread_title,
};
pub use import::{
    DiscoveredLocalSession, LocalSessionImportItem, LocalSessionImportOutcome,
    LocalSessionScanRoots, LocalSessionScanSummary,
};
pub use mention::{
    DEFAULT_MAX_WORKSPACE_SCAN_DEPTH, DEFAULT_MAX_WORKSPACE_SCAN_FILES,
    IGNORED_WORKSPACE_SCAN_DIRS, MAX_PINNED_MESSAGE_PREVIEW_CHARS, MAX_VISIBLE_MENTION_FILES,
    MAX_VISIBLE_MENTION_PINNED_MESSAGES, MAX_VISIBLE_MENTION_THREADS, MentionKeyAction,
    MentionMenuItem, MentionMenuProjection, MentionThreadCandidate, MentionTriggerMatch,
    PinnedMessageCandidate, WorkspaceFileScanResult, compact_pinned_message_preview,
    decide_mention_key_action, detect_mention_trigger, format_file_mention_token,
    fuzzy_match_score, is_ignored_workspace_dir, normalize_workspace_relative_path,
    remove_mention_trigger, replace_mention_trigger, scan_workspace_files, short_thread_token,
};
pub use search::{
    DEFAULT_SEARCH_SNIPPET_MAX_CHARS, SearchHighlightSpan, SearchJumpTarget, SearchMatchRole,
    ThreadSearchResult, TranscriptSearchHit, build_match_snippet,
    extract_indexable_transcript_content, find_highlight_spans, match_in_memory_thread,
    split_search_terms, strip_annotation_wrapper_tags, text_matches_all_terms,
};
pub use slash::{
    AgyCommandsSource, AgySlashCommand, ApplySlashTemplateOutcome, DEFAULT_FOLDED_AGY_COMMANDS,
    DEFAULT_MAX_DISCOVERED_SKILLS, HarnessSlashCommand, SlashKeyAction, SlashMenuItem,
    SlashMenuProjection, SlashPromptTemplate, SlashSkillEntry, SlashSkillSource,
    SlashTriggerMatch, builtin_slash_commands_for_harness, decide_slash_key_action,
    default_skill_scan_roots, detect_slash_trigger, format_skill_invocation_text,
    format_slash_template_markdown, is_folded_agy_command, normalize_agy_slash_commands,
    normalize_slash_command_name, normalize_slash_skills, parse_skill_markdown,
    parse_slash_template_json, parse_slash_template_markdown, replace_slash_trigger,
    resolve_user_home_dir, scan_installed_skills, scan_skills_in_roots,
    validate_slash_template_name,
};
pub use transcript::{
    DEFAULT_STREAM_FLUSH_INTERVAL_MS, DEFAULT_STREAM_MAX_BUFFERED_BYTES, HighlightSpan,
    InlineStyleKind, MarkdownBlock, MarkdownListItem, ScrollAnchorState, ScrollCommand,
    SelectionBlockKey, StreamBatchFlush, StreamDeltaBatcher, StyledRange, TranscriptItem,
    TranscriptSelection, WORKBENCH_CHILD_STALL_CHECK_PREFIX, WORKBENCH_WATCH_WAKE_PREFIX,
    find_interaction_item_index, is_child_stall_check_user_message, is_system_watch_wake_message,
    is_watch_wake_user_message, merge_highlight_spans, parse_inline_spans, parse_markdown_blocks,
    snap_to_char_boundary, word_range_at,
};
pub use usage::{
    AgyQuotaSnapshot, CostSource, QuotaBucket, QuotaPeriodKind, SessionUsageSnapshot,
    format_cost_micros, format_duration_ms, format_permille_percent, format_speed_x10,
};

/// Supported local agent harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum HarnessKind {
    #[default]
    Codex,
    Pi,
    Agy,
}

impl HarnessKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Pi => "Pi",
            Self::Agy => "agy",
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Agy => "agy",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            "agy" => Some(Self::Agy),
            _ => None,
        }
    }
}

/// Active bottom capsule navigation tab in the left sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarNavTab {
    #[default]
    Threads,
    Projects,
}

impl SidebarNavTab {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Threads => "线程",
            Self::Projects => "项目",
        }
    }
}

/// Project-level policy governing managed Git worktree creation for delegated sub-sessions (`V3-07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreePolicy {
    /// Allow `--worktree` on demand (default for ordinary repositories).
    #[default]
    Allow,
    /// Prefer worktree isolation for parallel sub-sessions.
    Prefer,
    /// Hard-forbid `--worktree` across local, CLI, Codex dynamicTools, and remote Peer RPC.
    Forbid,
}

impl WorktreePolicy {
    pub const fn all() -> [Self; 3] {
        [Self::Allow, Self::Prefer, Self::Forbid]
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Prefer => "prefer",
            Self::Forbid => "forbid",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "allow" => Some(Self::Allow),
            "prefer" => Some(Self::Prefer),
            "forbid" => Some(Self::Forbid),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Allow => "允许按需",
            Self::Prefer => "默认启用",
            Self::Forbid => "禁止",
        }
    }
}

/// Detects whether `path` is a Unity project root (contains both `Assets/` directory and
/// `ProjectSettings/ProjectVersion.txt` file) (`V3-07`).
pub fn detect_unity_project(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let root = std::path::Path::new(trimmed);
    root.join("Assets").is_dir() && root.join("ProjectSettings").join("ProjectVersion.txt").is_file()
}

/// Managed Git worktree metadata bound to a thread (`Schema v9`, `V3-07`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadWorktreeInfo {
    pub path: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
}

/// Built-in default workspace ID used when creating sessions without picking a local folder (`WO-113`).
pub const UNCATEGORIZED_WORKSPACE_ID: &str = "ws-uncategorized";
/// Display name for the built-in「未分类」default workspace (`WO-113`).
pub const UNCATEGORIZED_WORKSPACE_NAME: &str = "未分类";

/// Returns `true` when `id` identifies the built-in「未分类」default workspace (`WO-113`).
pub fn is_uncategorized_workspace_id(id: &str) -> bool {
    id == UNCATEGORIZED_WORKSPACE_ID
}

/// Returns the isolated fallback working directory for the built-in「未分类」workspace (`WO-113`).
///
/// Prefers `<home>/.sb/uncategorized` and falls back to `<temp_dir>/sb-uncategorized` so Codex,
/// Pi, and agy processes always receive a valid `cwd` without touching any user repository.
pub fn default_uncategorized_workspace_dir() -> std::path::PathBuf {
    resolve_user_home_dir()
        .map(|home| home.join(".sb").join("uncategorized"))
        .unwrap_or_else(|| std::env::temp_dir().join("sb-uncategorized"))
}

/// A local directory workspace grouping related threads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceProject {
    pub id: String,
    pub name: String,
    pub path: String,
    pub short_badge: String,
    pub last_active_label: String,
    #[serde(default)]
    pub worktree_policy: WorktreePolicy,
    #[serde(default)]
    pub is_unity_project: bool,
}

/// Normalizes a local workspace directory path while preserving drive roots such as `C:\`.
pub fn normalize_local_workspace_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let unified: std::borrow::Cow<'_, str> = if cfg!(windows) {
        std::borrow::Cow::Owned(trimmed.replace('/', "\\"))
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    let without_trailing = unified.trim_end_matches(['\\', '/']);
    if without_trailing.is_empty() {
        return unified.chars().take(1).collect();
    }
    if without_trailing.len() == 2 && without_trailing.ends_with(':') {
        format!("{without_trailing}\\")
    } else {
        without_trailing.to_string()
    }
}

impl WorkspaceProject {
    pub fn from_local_path(id: impl Into<String>, path: &str) -> Self {
        let normalized = normalize_local_workspace_path(path);
        let name = normalized
            .rsplit(['\\', '/'])
            .find(|seg| !seg.is_empty())
            .unwrap_or("workspace")
            .to_string();
        let short_badge = name
            .chars()
            .find(|c| c.is_alphanumeric())
            .map(|c| c.to_ascii_uppercase().to_string())
            .unwrap_or_else(|| "W".to_string());

        let is_unity_project = detect_unity_project(&normalized);

        Self {
            id: id.into(),
            name,
            path: normalized,
            short_badge,
            last_active_label: "刚刚".to_string(),
            worktree_policy: WorktreePolicy::Allow,
            is_unity_project,
        }
    }

    /// Constructs the built-in「未分类」default workspace backed by `path` (`WO-113`).
    pub fn uncategorized_at(path: &str) -> Self {
        let normalized = normalize_local_workspace_path(path);
        Self {
            id: UNCATEGORIZED_WORKSPACE_ID.to_string(),
            name: UNCATEGORIZED_WORKSPACE_NAME.to_string(),
            path: normalized,
            short_badge: "未".to_string(),
            last_active_label: "刚刚".to_string(),
            worktree_policy: WorktreePolicy::Allow,
            is_unity_project: false,
        }
    }
}

/// Kind of blocking server-initiated interaction requiring user attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingInteractionKind {
    Approval,
    Question,
}

impl PendingInteractionKind {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Approval => "待审批",
            Self::Question => "待提问",
        }
    }
}

/// Reference to a pending approval or structured question card inside a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInteractionRef {
    pub id: String,
    pub kind: PendingInteractionKind,
    pub summary: String,
}

/// High-level execution state shown on a thread row and header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThreadRunState {
    Idle,
    Running { action_summary: String },
    NeedsAttention,
    Completed,
}

impl ThreadRunState {
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Idle => "空闲",
            Self::Running { .. } => "运行中",
            Self::NeedsAttention => "待审批",
            Self::Completed => "已完成",
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    pub fn running_summary(&self) -> Option<&str> {
        match self {
            Self::Running { action_summary } => Some(action_summary.as_str()),
            _ => None,
        }
    }
}

/// Outcome of committing a coalesced [`StreamBatchFlush`] into a thread's transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamApplyResult {
    /// Updated an existing assistant message in place (remeasure `index..index + 1`).
    UpdatedExisting { index: usize },
    /// Appended a brand-new assistant message at the end of the transcript (splice at `index`).
    AppendedNew { index: usize },
}

/// One transcript item paired with its monotonic per-thread SQLite sequence number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequencedTranscriptItem {
    pub item_seq: i64,
    pub item: TranscriptItem,
}

/// One paginated transcript slice loaded from SQLite (either tail page or upward `before_seq` page).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptPage {
    pub thread_id: String,
    /// Items ordered chronologically ascending (`item_seq` increasing).
    pub items: Vec<SequencedTranscriptItem>,
    pub earliest_seq: Option<i64>,
    pub latest_seq: Option<i64>,
    pub total_items: usize,
    pub has_more: bool,
    /// True when SQLite holds newer items strictly following `latest_seq` (`WO-115`).
    #[serde(default)]
    pub has_newer: bool,
    /// Out-of-line large payload blob metadata associated with items in this page.
    pub payload_blobs: Vec<PayloadBlobMeta>,
}

/// Default character cap for `ThreadPromptAnchor::prompt_preview` (`WO-028`).
pub const DEFAULT_PROMPT_PREVIEW_MAX_CHARS: usize = 120;
/// Default character cap for `ThreadPromptAnchor::reply_preview` (`WO-028`).
pub const DEFAULT_REPLY_PREVIEW_MAX_CHARS: usize = 160;

/// Lightweight user-prompt navigation anchor displayed on the left Prompt Anchor Rail (`WO-028`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadPromptAnchor {
    pub item_seq: i64,
    pub item_id: String,
    /// 1-based real user prompt index (strictly excluding `thread watch` wake messages).
    pub turn_index: usize,
    pub prompt_preview: String,
    pub reply_preview: Option<String>,
    pub timestamp: String,
}

/// Returns `true` when `content` is a system-injected `thread watch` wake or child stall check
/// message rather than a real user prompt (`WO-028`).
pub fn is_watch_wake_prompt_text(content: &str) -> bool {
    let trimmed = content.trim_start();
    const WORKBENCH_PREFIX: &str = "[workbench thread watch]";
    trimmed
        .get(..WORKBENCH_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(WORKBENCH_PREFIX))
        || is_child_stall_check_user_message(trimmed)
}

/// Returns `true` when `item` is a real user / parent-session prompt message (covering ordinary
/// user turns, delegated child task prompts, and follow-up `thread send` prompts, while excluding
/// system-injected `[workbench thread watch]` wake notices) (`WO-014`).
pub fn is_user_or_parent_prompt_item(item: &TranscriptItem) -> bool {
    matches!(
        item,
        TranscriptItem::UserMessage { content, .. } if !is_watch_wake_prompt_text(content)
    )
}

fn strip_line_markdown_prefix(line: &str) -> &str {
    let mut s = line.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix('>') {
            s = rest.trim_start();
            continue;
        }
        let hash_count = s.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hash_count)
            && s.as_bytes()
                .get(hash_count)
                .is_some_and(|&b| b == b' ' || b == b'\t')
        {
            s = s[hash_count..].trim_start();
            continue;
        }
        if let Some(rest) = s
            .strip_prefix("- ")
            .or_else(|| s.strip_prefix("* "))
            .or_else(|| s.strip_prefix("+ "))
            .or_else(|| s.strip_prefix("-\t"))
            .or_else(|| s.strip_prefix("*\t"))
            .or_else(|| s.strip_prefix("+\t"))
        {
            s = rest.trim_start();
            continue;
        }
        let digit_count = s.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_count > 0
            && s.as_bytes()
                .get(digit_count)
                .is_some_and(|&b| b == b'.' || b == b')')
            && s.as_bytes()
                .get(digit_count + 1)
                .is_some_and(|&b| b == b' ' || b == b'\t')
        {
            s = s[digit_count + 2..].trim_start();
            continue;
        }
        break;
    }
    s
}

fn strip_markdown_links_and_images(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();
    while idx < bytes.len() {
        let is_img = bytes[idx] == b'!' && bytes.get(idx + 1) == Some(&b'[');
        if is_img || bytes[idx] == b'[' {
            let label_start = if is_img { idx + 2 } else { idx + 1 };
            if let Some(rel_close_bracket) = input[label_start..].find(']') {
                let close_bracket = label_start + rel_close_bracket;
                if bytes.get(close_bracket + 1) == Some(&b'(') {
                    let url_start = close_bracket + 2;
                    if let Some(rel_close_paren) = input[url_start..].find(')') {
                        out.push_str(&input[label_start..close_bracket]);
                        idx = url_start + rel_close_paren + 1;
                        continue;
                    }
                }
            }
        }
        let Some(ch) = input[idx..].chars().next() else {
            break;
        };
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

fn strip_inline_emphasis_stars(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' && i + 2 < chars.len() && !chars[i + 1].is_whitespace() {
            let mut j = i + 1;
            let mut found = None;
            while j < chars.len() {
                if chars[j] == '*' && !chars[j - 1].is_whitespace() {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(close) = found {
                for &c in &chars[i + 1..close] {
                    out.push(c);
                }
                i = close + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Strips raw Markdown formatting markers (`**`, `__`, `` ` ``, `# `, `- `, `[label](url)`, etc.),
/// collapses whitespace/newlines to single spaces, and truncates safely on UTF-8 char boundaries
/// (`WO-028`).
pub fn clean_markdown_preview(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 || raw.trim().is_empty() {
        return String::new();
    }
    let mut joined = String::with_capacity(raw.len());
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            continue;
        }
        let stripped = strip_line_markdown_prefix(trimmed);
        if stripped.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(stripped);
    }

    let without_links = strip_markdown_links_and_images(&joined);
    let without_markers = without_links
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "")
        .replace('`', "");
    let without_emphasis = strip_inline_emphasis_stars(&without_markers);

    let mut collapsed = String::with_capacity(without_emphasis.len());
    let mut prev_space = true;
    for ch in without_emphasis.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    let collapsed = collapsed.trim_end();
    if collapsed.is_empty() {
        return String::new();
    }
    if collapsed.chars().count() <= max_chars {
        return collapsed.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut truncated: String = collapsed.chars().take(max_chars - 1).collect();
    while truncated.chars().last().is_some_and(char::is_whitespace) {
        truncated.pop();
    }
    truncated.push('…');
    truncated
}

/// Projects chronologically ordered `(item_seq, &TranscriptItem)` rows into real user-prompt
/// navigation anchors, filtering out `thread watch` wake messages and attaching the last non-empty
/// assistant reply preview before the next real user turn (`WO-028`).
pub fn build_prompt_anchors_from_items<'a, I>(items: I) -> Vec<ThreadPromptAnchor>
where
    I: IntoIterator<Item = (i64, &'a TranscriptItem)>,
{
    let mut anchors: Vec<ThreadPromptAnchor> = Vec::new();
    for (item_seq, item) in items {
        match item {
            TranscriptItem::UserMessage {
                id,
                content,
                timestamp,
                images,
                ..
            } => {
                if is_watch_wake_prompt_text(content) {
                    continue;
                }
                let mut prompt_preview =
                    clean_markdown_preview(content, DEFAULT_PROMPT_PREVIEW_MAX_CHARS);
                if prompt_preview.is_empty() && !images.is_empty() {
                    prompt_preview = format!("[图片消息 ×{}]", images.len());
                }
                let turn_index = anchors.len() + 1;
                anchors.push(ThreadPromptAnchor {
                    item_seq,
                    item_id: id.clone(),
                    turn_index,
                    prompt_preview,
                    reply_preview: None,
                    timestamp: timestamp.clone(),
                });
            }
            TranscriptItem::AssistantMessage { content, .. } => {
                if let Some(last) = anchors.last_mut() {
                    let preview = clean_markdown_preview(content, DEFAULT_REPLY_PREVIEW_MAX_CHARS);
                    if !preview.is_empty() {
                        last.reply_preview = Some(preview);
                    }
                }
            }
            _ => {}
        }
    }
    anchors
}

/// One page of lightweight thread summaries & optional body match highlights returned by SQLite
/// full-text / title / inbox search (`V3-16`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSearchPage {
    pub query: String,
    pub inbox_only: bool,
    pub page: usize,
    pub page_size: usize,
    pub total_matches: usize,
    pub has_more: bool,
    pub threads: Vec<ThreadSummary>,
    /// Per-thread title & FTS5 body match metadata aligned with `threads` (empty when `query` is blank).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<ThreadSearchResult>,
}

/// Default context usage threshold (`75.0%`) for triggering safe-point compaction (`WO-125`).
pub const DEFAULT_COMPACT_THRESHOLD_PERMILLE: u16 = 750;
/// Default hard context usage threshold (`85.0%`) that forces safe-point compaction on idle even
/// when child sessions are still active (`WO-125`).
pub const DEFAULT_HARD_THRESHOLD_PERMILLE: u16 = 850;
/// Default cumulative compaction count after which seamless relay becomes ready (`WO-125`/`WO-126`).
pub const DEFAULT_SEAMLESS_RELAY_AFTER_COMPACTIONS: u32 = 3;

const fn default_compact_threshold_permille() -> u16 {
    DEFAULT_COMPACT_THRESHOLD_PERMILLE
}

const fn default_hard_threshold_permille() -> u16 {
    DEFAULT_HARD_THRESHOLD_PERMILLE
}

const fn default_seamless_relay_after_compactions() -> u32 {
    DEFAULT_SEAMLESS_RELAY_AFTER_COMPACTIONS
}

const fn default_inject_fact_files() -> bool {
    true
}

/// Persisted long-session auto-maintenance parameters (`WO-125`/`WO-127`).
///
/// Runtime activation is controlled strictly per thread via `long_session_enabled_threads`
/// (every thread defaults to off). `enabled` is retained solely for backward-compatible
/// deserialization of legacy preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LongSessionPolicyConfig {
    /// Legacy opt-in flag retained for backward-compatible deserialization (defaults to `false`).
    #[serde(default)]
    pub enabled: bool,
    /// Soft threshold in permille (`500..=900`, default `750` = `75%`).
    #[serde(default = "default_compact_threshold_permille")]
    pub compact_threshold_permille: u16,
    /// Hard threshold in permille (`(compact + 50).min(950)..=950`, default `850` = `85%`).
    #[serde(default = "default_hard_threshold_permille")]
    pub hard_threshold_permille: u16,
    /// Number of safe-point compactions before signaling seamless relay readiness (`1..=10`, default `3`).
    #[serde(default = "default_seamless_relay_after_compactions")]
    pub seamless_relay_after_compactions: u32,
    /// Whether to prepare a one-shot bounded workspace fact snapshot after compaction completes.
    #[serde(default = "default_inject_fact_files")]
    pub inject_fact_files: bool,
}

impl Default for LongSessionPolicyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            compact_threshold_permille: DEFAULT_COMPACT_THRESHOLD_PERMILLE,
            hard_threshold_permille: DEFAULT_HARD_THRESHOLD_PERMILLE,
            seamless_relay_after_compactions: DEFAULT_SEAMLESS_RELAY_AFTER_COMPACTIONS,
            inject_fact_files: true,
        }
    }
}

impl LongSessionPolicyConfig {
    /// Clamps every numeric threshold into its legal invariant range.
    pub fn normalized(self) -> Self {
        let compact = self.compact_threshold_permille.clamp(500, 900);
        let min_hard = compact.saturating_add(50).min(950);
        let hard = self.hard_threshold_permille.clamp(min_hard, 950);
        let relay_after = self.seamless_relay_after_compactions.clamp(1, 10);
        Self {
            enabled: self.enabled,
            compact_threshold_permille: compact,
            hard_threshold_permille: hard,
            seamless_relay_after_compactions: relay_after,
            inject_fact_files: self.inject_fact_files,
        }
    }
}

/// Live maintenance phase tracked per thread by the long-session safe-point state machine (`WO-125`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LongSessionPhase {
    #[default]
    Normal,
    Draining {
        usage_permille: u16,
        active_children: usize,
    },
    Compacting {
        usage_permille: u16,
    },
    ReadyForSeamlessRelay {
        compaction_count: u32,
    },
}

/// Cold-start snapshot loaded asynchronously from SQLite without loading any thread transcripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialStoreSnapshot {
    pub projects: Vec<WorkspaceProject>,
    pub threads_page: ThreadSearchPage,
    pub drafts: BTreeMap<Option<String>, String>,
    #[serde(default)]
    pub draft_payloads: BTreeMap<Option<String>, DraftPayload>,
    #[serde(default)]
    pub native_session_files: BTreeMap<String, String>,
    /// Managed Git worktree bindings persisted on `threads` (`Schema v9`, `V3-07`).
    #[serde(default)]
    pub thread_worktrees: BTreeMap<String, ThreadWorktreeInfo>,
    /// Native / excerpt fork origin references persisted on `threads` (`Schema v12`, `V3-19`).
    #[serde(default)]
    pub thread_forks: BTreeMap<String, ThreadForkInfo>,
    /// Persisted user preference for optional close-to-tray background host mode (`M5-04`).
    #[serde(default)]
    pub background_host_mode: bool,
    /// Local host Ed25519 identity summary (`host_id`, `cert_sha256`, `dns_name`) (`M6-01`).
    #[serde(default)]
    pub local_host_identity: Option<HostIdentitySummary>,
    /// Persisted paired remote hosts (`M6-01`).
    #[serde(default)]
    pub paired_peers: Vec<PairedPeerRecord>,
    /// Persisted shared workspace whitelist entries (`M6-03`).
    #[serde(default)]
    pub shared_workspaces: Vec<SharedWorkspaceRecord>,
    /// Persisted default cloud Relay WSS URL (`M7-03`).
    #[serde(default)]
    pub peer_relay_url: Option<String>,
    /// Workspace-scoped cached `agy` native slash commands hydrated from `app_preferences` (`V3-10`).
    #[serde(default)]
    pub agy_workspace_commands: BTreeMap<String, Vec<AgySlashCommand>>,
    /// Persisted lightweight local `/` prompt templates (strictly 3 optional header fields, `V3-10`).
    #[serde(default)]
    pub slash_templates: Vec<SlashPromptTemplate>,
    /// Per-harness default model & thinking level persisted in `app_preferences` (`WO-012`).
    #[serde(default)]
    pub harness_defaults: BTreeMap<HarnessKind, HarnessDefaultConfig>,
    /// Persisted long-session auto-maintenance parameters (`WO-125`).
    #[serde(default)]
    pub long_session_policy: LongSessionPolicyConfig,
    /// Persisted local thread IDs with long-session auto-maintenance enabled (`WO-127`).
    #[serde(default)]
    pub long_session_enabled_threads: Vec<String>,
}

/// Per-harness default model ID and default thinking level persisted in SQLite `app_preferences`
/// and synchronized with desktop UI preferences (`WO-012`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HarnessDefaultConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
}

impl HarnessDefaultConfig {
    pub fn normalized(self) -> Self {
        let model_id = self
            .model_id
            .map(|m| m.replace(['\r', '\n'], "").trim().to_string())
            .filter(|m| !m.is_empty());
        Self {
            model_id,
            thinking_level: self.thinking_level,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.model_id.is_none() && self.thinking_level.is_none()
    }
}

/// Accounting returned by [`WorkbenchStore::evict_inactive_thread_caches`] for verification and telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheEvictionStats {
    pub evicted_threads: usize,
    pub evicted_items: usize,
    pub evicted_diff_files: usize,
    pub evicted_payload_slices: usize,
}

/// Compact delegation status badge rendered on child / delegated thread rows (`M4-07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegationBadge {
    Running,
    NeedsApproval,
    Completed,
    Failed,
    Cancelled,
    UnknownDispatch,
}

impl DelegationBadge {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Running => "运行中",
            Self::NeedsApproval => "待审批",
            Self::Completed => "已完成",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
            Self::UnknownDispatch => "UnknownDispatch",
        }
    }
}

/// Persisted summary of an archived local thread shown in the Settings "已归档" page (`WO-007`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedThreadRecord {
    pub thread: ThreadSummary,
    pub workspace_name: String,
    pub workspace_path: String,
    pub archived_at_ms: i64,
    pub archived_label: String,
    /// Parent thread title when this archived thread is a delegated child/descendant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_title: Option<String>,
    /// Total count of archived descendants (children, grandchildren, great-grandchildren, ...).
    #[serde(default)]
    pub archived_descendant_count: usize,
    /// Depth in the archived lineage tree (`0` for root or orphan whose parent is active/deleted).
    #[serde(default)]
    pub hierarchy_depth: usize,
}

/// Summary and virtualized transcript state for one conversation thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub harness: HarnessKind,
    /// Native harness session identifier (e.g. Codex thread ID / Pi session ID / agy conversation ID).
    pub native_session_id: Option<String>,
    /// Per-thread selected model ID persisted across restarts.
    pub model_id: Option<String>,
    /// Per-thread selected thinking level persisted across restarts.
    pub thinking_level: Option<ThinkingLevel>,
    pub state: ThreadRunState,
    pub updated_label: String,
    /// Unix epoch milliseconds used for deterministic SQLite ordering.
    pub updated_at_ms: i64,
    pub turn_metrics: TurnMetrics,
    pub pending_interactions: Vec<PendingInteractionRef>,
    pub transcript: Vec<TranscriptItem>,
    /// Older transcript pages stored oldest-first; `.pop()` yields the page immediately preceding
    /// `transcript[0]` for upward history pagination without jumping scroll position.
    pub archived_history_pages: Vec<Vec<TranscriptItem>>,
    /// Total persisted transcript items in SQLite (kept even after inactive view cache eviction).
    pub total_transcript_items: usize,
    /// Smallest SQLite `item_seq` currently loaded in `transcript` (cursor for upward pagination).
    pub earliest_loaded_seq: Option<i64>,
    /// Largest SQLite `item_seq` currently loaded in `transcript` (cursor for downward pagination, `WO-115`).
    #[serde(default)]
    pub latest_loaded_seq: Option<i64>,
    /// True when SQLite holds older items preceding `earliest_loaded_seq`.
    pub has_older_history: bool,
    /// True when SQLite holds newer items following `latest_loaded_seq` (`WO-115`).
    #[serde(default)]
    pub has_newer_history: bool,
    /// True when this thread's tail transcript is currently resident in memory.
    pub transcript_loaded: bool,
    /// Confirmed turn-level unified file changes projected from Harness (`turn/diff/updated` /
    /// completed `item/fileChange`) and persisted in SQLite for the right-panel "改动" tab.
    #[serde(default)]
    pub turn_changes: Vec<UnifiedDiffFile>,
    /// True when new confirmed changes arrived while the user was not viewing the expanded
    /// right-panel "改动" tab for this thread.
    #[serde(default)]
    pub has_unread_changes: bool,
    /// Parent thread ID for delegated child threads (`Schema v4`, `M4-07`).
    #[serde(default)]
    pub parent_thread_id: Option<String>,
    /// Associated delegation request identifier (`Schema v4`, `M4-07`).
    #[serde(default)]
    pub delegation_request_id: Option<String>,
    /// Latest persisted delegation lifecycle phase resolved from `delegation_requests` (`M4-07`).
    #[serde(default)]
    pub delegation_phase: Option<DelegationPhase>,
    /// Persisted per-thread execution/permission mode (e.g. `agy` `dangerously-skip-permissions` /
    /// `auto` / `accept-edits` / `plan` / `default`, or inherited skip-permissions for delegated
    /// Codex sub-threads, `Schema v14`, `WO-026`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

impl ThreadSummary {
    pub fn to_reference(&self) -> ThreadReference {
        ThreadReference::local(self.id.clone(), self.title.clone(), self.harness)
    }

    pub fn is_child_thread(&self) -> bool {
        self.parent_thread_id
            .as_deref()
            .is_some_and(|pid| !pid.trim().is_empty())
    }

    /// Resolves the compact delegation status badge for child / delegated threads (`M4-07`).
    pub fn delegation_badge(&self) -> Option<DelegationBadge> {
        if self.delegation_phase.is_none()
            && !self.is_child_thread()
            && self.delegation_request_id.is_none()
        {
            return None;
        }
        if self.delegation_phase == Some(DelegationPhase::UnknownDispatch) {
            return Some(DelegationBadge::UnknownDispatch);
        }
        if self.has_pending_interactions() || self.state == ThreadRunState::NeedsAttention {
            return Some(DelegationBadge::NeedsApproval);
        }
        match self.delegation_phase {
            Some(
                DelegationPhase::Registered
                | DelegationPhase::Dispatching
                | DelegationPhase::Accepted,
            ) => Some(DelegationBadge::Running),
            Some(DelegationPhase::Succeeded) => Some(DelegationBadge::Completed),
            Some(DelegationPhase::Failed) => Some(DelegationBadge::Failed),
            Some(DelegationPhase::Cancelled) => Some(DelegationBadge::Cancelled),
            Some(DelegationPhase::UnknownDispatch) => Some(DelegationBadge::UnknownDispatch),
            None => match self.state {
                ThreadRunState::Running { .. } => Some(DelegationBadge::Running),
                ThreadRunState::NeedsAttention => Some(DelegationBadge::NeedsApproval),
                ThreadRunState::Completed => Some(DelegationBadge::Completed),
                ThreadRunState::Idle => None,
            },
        }
    }
    pub fn has_pending_interactions(&self) -> bool {
        !self.pending_interactions.is_empty()
    }

    pub fn first_pending_interaction(&self) -> Option<&PendingInteractionRef> {
        self.pending_interactions.first()
    }

    pub fn has_more_history(&self) -> bool {
        !self.archived_history_pages.is_empty() || self.has_older_history
    }

    pub fn archived_history_page_count(&self) -> usize {
        if !self.archived_history_pages.is_empty() {
            return self.archived_history_pages.len();
        }
        if self.has_older_history {
            let remaining = self
                .total_transcript_items
                .saturating_sub(self.transcript.len());
            return remaining.div_ceil(DEFAULT_TRANSCRIPT_PAGE_SIZE).max(1);
        }
        0
    }

    /// Counts how many [`UnifiedDiffFile`] payloads are currently resident in this thread's view cache.
    pub fn cached_diff_file_count(&self) -> usize {
        let count_items = |items: &[TranscriptItem]| -> usize {
            items
                .iter()
                .map(|item| match item {
                    TranscriptItem::ToolCall(rec) => match &rec.payload {
                        ToolPayload::Diff { files } => files.len(),
                        _ => 0,
                    },
                    TranscriptItem::Interaction { card, .. } => match &card.payload {
                        InteractionPayload::Approval(detail) => detail.diff_files.len(),
                        InteractionPayload::Question(_) => 0,
                    },
                    _ => 0,
                })
                .sum()
        };
        count_items(&self.transcript)
            + self
                .archived_history_pages
                .iter()
                .map(|page| count_items(page))
                .sum::<usize>()
            + self.turn_changes.len()
    }

    /// Releases resident transcript rows, archived pages, and embedded Diff/output buffers,
    /// leaving lightweight sidebar/index metadata intact for on-demand SQLite reload.
    pub fn evict_cached_view_data(&mut self) -> (usize, usize) {
        let archived_items: usize = self.archived_history_pages.iter().map(Vec::len).sum();
        let evicted_items = self.transcript.len() + archived_items;
        let evicted_diffs = self.cached_diff_file_count();

        if self.total_transcript_items < evicted_items {
            self.total_transcript_items = evicted_items;
        }
        self.transcript.clear();
        self.transcript.shrink_to_fit();
        self.archived_history_pages.clear();
        self.archived_history_pages.shrink_to_fit();
        self.turn_changes.clear();
        self.turn_changes.shrink_to_fit();
        self.earliest_loaded_seq = None;
        self.latest_loaded_seq = None;
        self.transcript_loaded = false;
        self.has_older_history = self.total_transcript_items > 0;
        self.has_newer_history = false;
        (evicted_items, evicted_diffs)
    }

    pub fn find_interaction_index(&self, interaction_id: &str) -> Option<usize> {
        find_interaction_item_index(&self.transcript, interaction_id)
    }

    /// Finds the visible transcript row index matching `item_id` (e.g. a tool card `tool_item_id`).
    pub fn find_transcript_item_index(&self, item_id: &str) -> Option<usize> {
        self.transcript.iter().position(|item| item.id() == item_id)
    }

    /// Aggregates confirmed file diffs produced by confirmed turn snapshots (`turn_changes`)
    /// or succeeded tool calls in this thread.
    ///
    /// Never includes unconfirmed previews (pending approvals) or running/failed edits.
    pub fn confirmed_file_changes(&self) -> Vec<UnifiedDiffFile> {
        if !self.turn_changes.is_empty() {
            return self
                .turn_changes
                .iter()
                .filter(|file| file.confirmed)
                .cloned()
                .collect();
        }
        let tools = self.transcript.iter().filter_map(|item| match item {
            TranscriptItem::ToolCall(record) => Some(record),
            _ => None,
        });
        aggregate_confirmed_file_changes(tools)
    }

    /// Returns `(file_count, total_additions, total_deletions)` across confirmed file changes.
    pub fn confirmed_diff_totals(&self) -> (usize, usize, usize) {
        let files = self.confirmed_file_changes();
        let additions = files.iter().map(|f| f.additions).sum();
        let deletions = files.iter().map(|f| f.deletions).sum();
        (files.len(), additions, deletions)
    }

    /// Concise secondary line rendered under the thread title in the sidebar tree.
    pub fn sidebar_subtitle(&self) -> &str {
        if let Some(pending) = self.first_pending_interaction() {
            return pending.summary.as_str();
        }
        if let Some(action) = self.state.running_summary() {
            return action;
        }
        if self.state == ThreadRunState::NeedsAttention {
            return "等待审批或提问确认";
        }
        self.updated_label.as_str()
    }
}

/// Sidebar filter state combining real-time title search and inbox-only toggle.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SidebarFilter {
    pub search_query: String,
    pub inbox_only: bool,
}

impl SidebarFilter {
    pub fn is_active(&self) -> bool {
        self.inbox_only || !self.search_query.trim().is_empty()
    }

    pub fn matches_thread(&self, thread: &ThreadSummary) -> bool {
        if self.inbox_only && !thread.has_pending_interactions() {
            return false;
        }
        let query = self.search_query.trim();
        if query.is_empty() {
            return true;
        }
        match_in_memory_thread(thread, query).is_some()
    }
}

/// Filtered threads grouped under their local workspace directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceThreadGroup<'a> {
    pub workspace: &'a WorkspaceProject,
    pub threads: Vec<&'a ThreadSummary>,
}

/// Canonical ACP operational mode IDs for `agy` (`V3-09`, verified against live `agy.EXE acp --stdio`).
pub const AGY_MODE_DEFAULT: &str = "default";
pub const AGY_MODE_ACCEPT_EDITS: &str = "accept-edits";
pub const AGY_MODE_AUTO: &str = "auto";
pub const AGY_MODE_PLAN: &str = "plan";
/// Local launch-flag execution mode corresponding to `agy acp --stdio --dangerously-skip-permissions` (`WO-002`).
pub const AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS: &str = "dangerously-skip-permissions";

/// Canonical Codex permission mode IDs aligned with Orca (`WO-088`, `C-01`).
pub const CODEX_MODE_ASK: &str = "codex-ask";
pub const CODEX_MODE_AUTO: &str = "codex-auto";
pub const CODEX_MODE_FULL_ACCESS: &str = "codex-full-access";

/// Explicit Codex JSON-RPC permission parameters mapped from a normalized Codex permission mode (`WO-088`, `C-01`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CodexPermissionPolicy {
    /// `approvalPolicy` sent on `thread/start`, `thread/resume`, `thread/fork`, and `turn/start`.
    pub approval_policy: Option<&'static str>,
    /// `approvalsReviewer` sent on `thread/start`, `thread/resume`, `thread/fork`, and `turn/start`.
    /// Deliberately `None` for `codex-full-access` because `approvalPolicy: "never"` cannot pair with a managed reviewer.
    pub approvals_reviewer: Option<&'static str>,
    /// `sandbox` string sent on `thread/start`, `thread/resume`, and `thread/fork`.
    pub sandbox_start: Option<&'static str>,
    /// `sandboxPolicy` object sent on `turn/start` (`{ "type": "readOnly" }` / `{ "type": "workspaceWrite" }` / `{ "type": "dangerFullAccess" }`).
    pub turn_sandbox_policy: Option<serde_json::Value>,
}

impl CodexPermissionPolicy {
    pub fn approval_policy_owned(&self) -> Option<String> {
        self.approval_policy.map(str::to_string)
    }

    pub fn approvals_reviewer_owned(&self) -> Option<String> {
        self.approvals_reviewer.map(str::to_string)
    }

    pub fn sandbox_start_owned(&self) -> Option<String> {
        self.sandbox_start.map(str::to_string)
    }

    pub fn is_empty(&self) -> bool {
        self.approval_policy.is_none()
            && self.approvals_reviewer.is_none()
            && self.sandbox_start.is_none()
            && self.turn_sandbox_policy.is_none()
    }
}

/// Canonical 3-tier Codex permission mode catalog aligned with Orca (`WO-088`, `C-01`).
pub fn codex_permission_catalog() -> Vec<AgyModeOption> {
    vec![
        AgyModeOption {
            id: CODEX_MODE_ASK.to_string(),
            name: "Ask".to_string(),
            description: Some("只读沙箱，每次编辑与命令均需确认".to_string()),
        },
        AgyModeOption {
            id: CODEX_MODE_AUTO.to_string(),
            name: "Auto".to_string(),
            description: Some("工作区可写，安全操作自动审查批准".to_string()),
        },
        AgyModeOption {
            id: CODEX_MODE_FULL_ACCESS.to_string(),
            name: "完全访问".to_string(),
            description: Some("跳过所有审批与沙箱限制，直接执行".to_string()),
        },
    ]
}

/// Normalizes a Codex permission mode ID (`WO-088`, `C-01`).
///
/// Accepts canonical `codex-ask` / `codex-auto` / `codex-full-access` and compatibility alias
/// `dangerously-skip-permissions` -> `codex-full-access`.
///
/// Security invariant: bare `"auto"` is NEVER mapped to full-access (returns `None`).
pub fn normalize_codex_permission_mode(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if AgyModeOption::is_dangerously_skip_permissions_mode_id(trimmed) {
        return Some(CODEX_MODE_FULL_ACCESS.to_string());
    }
    let compact: String = trimmed
        .bytes()
        .filter(|b| *b != b'-' && *b != b'_' && !b.is_ascii_whitespace())
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    match compact.as_str() {
        "codexask" | "ask" => Some(CODEX_MODE_ASK.to_string()),
        "codexauto" => Some(CODEX_MODE_AUTO.to_string()),
        "codexfullaccess" | "fullaccess" => Some(CODEX_MODE_FULL_ACCESS.to_string()),
        _ => None,
    }
}

/// Returns `true` iff `mode` resolves to Codex full-access (`codex-full-access` or `dangerously-skip-permissions`).
pub fn is_codex_full_access_mode(mode: &str) -> bool {
    normalize_codex_permission_mode(mode).as_deref() == Some(CODEX_MODE_FULL_ACCESS)
}

/// Resolves the explicit Codex JSON-RPC permission policy for `mode` (`WO-088`, `C-01`).
///
/// Unknown values (including bare `"auto"`) return an empty policy (inherit Codex config) and
/// NEVER escalate to full-access.
pub fn codex_permission_policy(mode: Option<&str>) -> CodexPermissionPolicy {
    let Some(normalized) = mode.and_then(normalize_codex_permission_mode) else {
        return CodexPermissionPolicy::default();
    };
    match normalized.as_str() {
        CODEX_MODE_ASK => CodexPermissionPolicy {
            approval_policy: Some("on-request"),
            approvals_reviewer: Some("user"),
            sandbox_start: Some("read-only"),
            turn_sandbox_policy: Some(serde_json::json!({ "type": "readOnly" })),
        },
        CODEX_MODE_AUTO => CodexPermissionPolicy {
            approval_policy: Some("on-request"),
            approvals_reviewer: Some("auto_review"),
            sandbox_start: Some("workspace-write"),
            turn_sandbox_policy: Some(serde_json::json!({ "type": "workspaceWrite" })),
        },
        CODEX_MODE_FULL_ACCESS => CodexPermissionPolicy {
            approval_policy: Some("never"),
            approvals_reviewer: None,
            sandbox_start: Some("danger-full-access"),
            turn_sandbox_policy: Some(serde_json::json!({ "type": "dangerFullAccess" })),
        },
        _ => CodexPermissionPolicy::default(),
    }
}

/// One sliding quota window reported by Codex `account/rateLimits/updated` (`WO-088`, `C-05`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CodexRateLimitWindow {
    /// Percentage of window quota consumed (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<u8>,
    /// Unix epoch timestamp reported by Codex `resetsAt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    /// Sliding window duration in minutes (`windowDurationMins`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<u64>,
}

/// Authoritative Codex account rate-limit snapshot (`WO-088`, `C-05`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CodexRateLimitsSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_reached_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<CodexRateLimitWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary: Option<CodexRateLimitWindow>,
}

impl CodexRateLimitsSnapshot {
    pub fn is_empty(&self) -> bool {
        self.limit_id.is_none()
            && self.plan_type.is_none()
            && self.rate_limit_reached_type.is_none()
            && self.primary.is_none()
            && self.secondary.is_none()
    }
}

/// One selectable `agy` ACP session execution mode (`V3-09`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyModeOption {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl AgyModeOption {
    /// Returns `true` when `mode_id` denotes the privileged `auto` execution mode (or variants).
    pub fn is_auto_mode_id(mode_id: &str) -> bool {
        let compact: String = mode_id
            .trim()
            .bytes()
            .filter(|b| *b != b'-' && *b != b'_' && !b.is_ascii_whitespace())
            .map(|b| b.to_ascii_lowercase() as char)
            .collect();
        matches!(compact.as_str(), "auto" | "fullauto")
    }

    /// Returns `true` when `mode_id` denotes the local `--dangerously-skip-permissions` execution mode (`WO-002`).
    pub fn is_dangerously_skip_permissions_mode_id(mode_id: &str) -> bool {
        let compact: String = mode_id
            .trim()
            .bytes()
            .filter(|b| *b != b'-' && *b != b'_' && !b.is_ascii_whitespace())
            .map(|b| b.to_ascii_lowercase() as char)
            .collect();
        compact == "dangerouslyskippermissions"
    }

    /// Returns `true` when `mode_id` denotes a skip-permissions or auto-approval mode
    /// (`dangerously-skip-permissions` or `auto`) that propagates skip-permissions to locally
    /// delegated child sessions (`WO-026`).
    pub fn is_skip_permissions_delegation_mode(mode_id: &str) -> bool {
        Self::is_dangerously_skip_permissions_mode_id(mode_id) || Self::is_auto_mode_id(mode_id)
    }

    /// Normalizes known `agy` mode ID aliases (such as `--dangerously-skip-permissions`) to their canonical ID.
    pub fn normalize_mode_id(mode_id: &str) -> String {
        let trimmed = mode_id.trim();
        if Self::is_dangerously_skip_permissions_mode_id(trimmed) {
            AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string()
        } else {
            trimmed.to_string()
        }
    }

    /// Returns `true` when `mode_id` is non-empty and allowed as an initial/unconfirmed new-session mode.
    ///
    /// Blocks `auto` before ACP confirmation (`V3-09`), while explicitly allowing
    /// `--dangerously-skip-permissions` so users can opt into skip-permissions on new sessions (`WO-002`).
    pub fn is_safe_initial_mode_id(mode_id: &str) -> bool {
        let trimmed = mode_id.trim();
        !trimmed.is_empty() && !Self::is_auto_mode_id(trimmed)
    }

    /// Local option representing `agy acp --stdio --dangerously-skip-permissions` (`WO-002`).
    pub fn dangerously_skip_permissions_option() -> Self {
        Self {
            id: AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string(),
            name: "跳过权限确认".to_string(),
            description: Some(
                "以 --dangerously-skip-permissions 启动，跳过所有权限确认直接执行".to_string(),
            ),
        }
    }

    /// Ensures the local `--dangerously-skip-permissions` option is always present alongside ACP `availableModes`.
    pub fn ensure_dangerously_skip_permissions(mut modes: Vec<Self>) -> Vec<Self> {
        if !modes
            .iter()
            .any(|m| Self::is_dangerously_skip_permissions_mode_id(&m.id))
        {
            modes.push(Self::dangerously_skip_permissions_option());
        }
        modes
    }

    /// Canonical `agy` execution mode catalog (4 ACP native modes + local `--dangerously-skip-permissions`).
    pub fn default_catalog() -> Vec<Self> {
        vec![
            Self {
                id: AGY_MODE_DEFAULT.to_string(),
                name: "Default".to_string(),
                description: Some("按权限设置询问编辑与命令".to_string()),
            },
            Self {
                id: AGY_MODE_ACCEPT_EDITS.to_string(),
                name: "Accept edits".to_string(),
                description: Some("自动批准工作区内文件编辑，命令仍需确认".to_string()),
            },
            Self {
                id: AGY_MODE_AUTO.to_string(),
                name: "Auto".to_string(),
                description: Some("自动批准编辑与安全命令，高危操作前询问".to_string()),
            },
            Self {
                id: AGY_MODE_PLAN.to_string(),
                name: "Plan".to_string(),
                description: Some("先制定计划再执行任务".to_string()),
            },
            Self::dangerously_skip_permissions_option(),
        ]
    }

    pub fn display_label(&self) -> &str {
        let name = self.name.trim();
        if !name.is_empty() {
            name
        } else {
            agy_mode_label(&self.id)
        }
    }

    /// Monospace code tag displayed beside the mode title in the composer picker.
    pub fn code_tag(&self) -> &str {
        agy_mode_code_tag(&self.id)
    }
}

/// Human-readable label for known `agy` ACP and Codex permission mode IDs.
pub fn agy_mode_label(mode_id: &str) -> &str {
    if AgyModeOption::is_dangerously_skip_permissions_mode_id(mode_id) {
        return "跳过权限确认";
    }
    match mode_id.trim().to_ascii_lowercase().as_str() {
        "default" => "Default",
        "accept-edits" | "accept_edits" | "acceptedits" => "Accept edits",
        "auto" => "Auto",
        "plan" => "Plan",
        "codex-ask" | "codex_ask" | "ask" => "Ask",
        "codex-auto" | "codex_auto" => "Auto",
        "codex-full-access" | "codex_full_access" | "full-access" | "full_access" => "完全访问",
        _ => {
            let trimmed = mode_id.trim();
            if trimmed.is_empty() {
                "Default"
            } else {
                trimmed
            }
        }
    }
}

/// Monospace code tag for known `agy` mode IDs (shows the real CLI flag for `--dangerously-skip-permissions`).
pub fn agy_mode_code_tag(mode_id: &str) -> &str {
    if AgyModeOption::is_dangerously_skip_permissions_mode_id(mode_id) {
        "--dangerously-skip-permissions"
    } else {
        mode_id.trim()
    }
}

/// Matches `requested_id` against `models` for `harness`.
///
/// Priority:
/// 1. Exact (case-insensitive) match within `harness`.
/// 2. For `HarnessKind::Pi` only, bidirectional compatibility between `provider/id` and bare `id`
///    (e.g. `"magpie/group/deepseek-flash"` <-> `"group/deepseek-flash"`).
pub fn find_model_option_for_harness<'a>(
    models: &'a [ModelOption],
    harness: HarnessKind,
    requested_id: &str,
) -> Option<&'a ModelOption> {
    let trimmed = requested_id.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(exact) = models
        .iter()
        .find(|m| m.harness == harness && m.id.trim() == trimmed)
        .or_else(|| {
            models
                .iter()
                .find(|m| m.harness == harness && m.id.trim().eq_ignore_ascii_case(trimmed))
        })
    {
        return Some(exact);
    }

    if harness != HarnessKind::Pi {
        return None;
    }

    if let Some((provider, rest)) = trimmed.split_once('/') {
        let provider = provider.trim();
        let rest = rest.trim();
        if !provider.is_empty()
            && !rest.is_empty()
            && let Some(found) = models
                .iter()
                .find(|m| m.harness == HarnessKind::Pi && m.id.trim().eq_ignore_ascii_case(rest))
        {
            return Some(found);
        }
    }

    models.iter().find(|m| {
        if m.harness != HarnessKind::Pi {
            return false;
        }
        let Some((provider, rest)) = m.id.trim().split_once('/') else {
            return false;
        };
        let provider = provider.trim();
        let rest = rest.trim();
        !provider.is_empty() && !rest.is_empty() && rest.eq_ignore_ascii_case(trimmed)
    })
}

/// Resolved composer view model for the active local `agy` execution mode (`V3-09`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyActiveModeView {
    /// Active thread ID when bound to an existing local non-optimistic `agy` thread.
    pub thread_id: Option<String>,
    /// Current display mode ID (`default` / `accept-edits` / `auto` / `plan`).
    pub mode_id: String,
    /// `true` when `mode_id` has been explicitly confirmed by ACP (`session/new`, `session/load`,
    /// `session/set_mode`, or `current_mode_update`).
    pub is_confirmed: bool,
    /// `true` ONLY for an existing local `agy` thread where explicit user switch can be confirmed
    /// by ACP; `false` for unconfirmed new-thread drafts to block automatic/premature `auto` escalation.
    pub allow_auto: bool,
    /// Available mode options reported by ACP (or the canonical 4-mode `agy` catalog).
    pub available_modes: Vec<AgyModeOption>,
}

/// Execution status of one step in an agy plan snapshot (`V3-12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyPlanStepStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Skipped,
    Failed,
}

impl AgyPlanStepStatus {
    /// Normalizes both standard ACP `plan` (`completed`/`in_progress`/`pending`) and real
    /// `agy.EXE` `update_steps` (`done`/`in_progress`/`pending`/`skipped`/`failed`) status strings.
    pub fn parse_wire(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "completed" | "done" => Self::Completed,
            "in_progress" | "inprogress" | "running" | "active" => Self::InProgress,
            "skipped" => Self::Skipped,
            "failed" | "error" => Self::Failed,
            _ => Self::Pending,
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Pending => "待开始",
            Self::InProgress => "进行中",
            Self::Completed => "已完成",
            Self::Skipped => "已跳过",
            Self::Failed => "失败",
        }
    }

    pub const fn is_completed(self) -> bool {
        matches!(self, Self::Completed)
    }
}

/// One step entry in an agy execution plan (`V3-12`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyPlanEntry {
    pub content: String,
    pub status: AgyPlanStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
}

/// Latest read-only execution plan snapshot for an agy thread (`V3-12`).
///
/// Always overwritten in place (never generates transcript spam) and strictly decoupled
/// from Gate-4 idle process reclaim.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgyPlanSnapshot {
    pub entries: Vec<AgyPlanEntry>,
}

impl AgyPlanSnapshot {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_count(&self) -> usize {
        self.entries.len()
    }

    pub fn completed_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.status.is_completed())
            .count()
    }

    /// Returns the primary focus entry for the single-line header bar:
    /// prefers the first `InProgress` entry, then the first `Pending` entry.
    pub fn focus_entry(&self) -> Option<&AgyPlanEntry> {
        self.entries
            .iter()
            .find(|entry| entry.status == AgyPlanStepStatus::InProgress)
            .or_else(|| {
                self.entries
                    .iter()
                    .find(|entry| entry.status == AgyPlanStepStatus::Pending)
            })
    }

    /// Formats the compact single-line header progress summary, e.g. `"计划 2/5 · 正在核对冷续逻辑"`.
    pub fn header_summary(&self) -> String {
        let completed = self.completed_count();
        let total = self.total_count();
        if let Some(focus) = self.focus_entry() {
            let text = sanitize_single_line_summary(&focus.content);
            if !text.is_empty() {
                return format!("计划 {completed}/{total} · {text}");
            }
        }
        if total > 0 && completed == total {
            format!("计划 {completed}/{total} · 已全部完成")
        } else {
            format!("计划 {completed}/{total}")
        }
    }
}

/// One currently running detached agy background task projected to the right panel (`V3-13`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyBackgroundTaskItem {
    pub task_id: String,
    pub tool_item_id: String,
    pub tool_name: String,
    pub summary: String,
    pub status: String,
}

/// One currently running native agy subagent projected to the right panel (`V3-13`).
///
/// Strictly read-only observation of agy-owned subagents — never disguised as a Workbench delegation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyBackgroundSubagentItem {
    pub subagent_id: String,
    pub tool_item_id: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub status: String,
}

/// Live detached-background, subagent, wake-observer, and native-status telemetry for an agy
/// thread (`M3-03` & `M3-04` & `V3-13`), surfaced in the thread header and right-panel Info tab.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgyBackgroundStatus {
    pub detached_task_count: usize,
    pub running_subagent_count: usize,
    pub wake_observing: bool,
    /// Native `conversation_summaries` status code: `"idle"`, `"running"`, or `"unknown"`.
    pub native_status: String,
    /// True whenever detached tasks, subagents, wake observation, or non-idle/unknown native status
    /// enforce mandatory keepalive and block idle process reclaim.
    pub keepalive_active: bool,
    /// Human-readable status summary (e.g. `"后台监听中：1 个后台任务"`).
    pub summary: String,
    /// Active detached background task details with target `tool_item_id` for right-panel jump (`V3-13`).
    #[serde(default)]
    pub tasks: Vec<AgyBackgroundTaskItem>,
    /// Active native agy subagent details with role & target `tool_item_id` for right-panel jump (`V3-13`).
    #[serde(default)]
    pub subagents: Vec<AgyBackgroundSubagentItem>,
}

impl AgyBackgroundStatus {
    pub fn is_listening(&self) -> bool {
        self.detached_task_count > 0
            || self.running_subagent_count > 0
            || self.wake_observing
            || self.native_status == "running"
    }

    pub fn detail_item_count(&self) -> usize {
        self.tasks.len() + self.subagents.len()
    }
}

/// Transport path classification displayed beside a paired remote Windows host (`M6-06`, M7-ready).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerTransportKind {
    /// Direct mTLS connection over a Tailscale Tailnet address (`100.64.0.0/10` or `fd7a:115c:a1e0::/48`).
    TailscaleDirect,
    /// Direct mTLS connection over a non-tailnet TCP endpoint (e.g. LAN/loopback).
    Direct,
    /// Tunneled mTLS over a cloud Relay WSS endpoint (reserved for M7).
    Relay,
}

impl PeerTransportKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::TailscaleDirect => "Tailscale",
            Self::Direct => "直连",
            Self::Relay => "Relay 穿透",
        }
    }
}

/// Infers the display transport badge for a paired remote host from its configured endpoints / relay URL.
pub fn infer_peer_transport_kind(peer: &PairedPeerRecord) -> PeerTransportKind {
    let has_tailnet = peer.endpoints.iter().any(|ep| {
        let trimmed = ep.trim();
        if let Ok(sock) = trimmed.parse::<std::net::SocketAddr>() {
            return is_tailnet_ip(sock.ip());
        }
        let host = trimmed
            .trim_start_matches('[')
            .split(']')
            .next()
            .unwrap_or(trimmed)
            .split(':')
            .next()
            .unwrap_or(trimmed);
        host.parse::<std::net::IpAddr>().is_ok_and(is_tailnet_ip)
    });
    if has_tailnet {
        PeerTransportKind::TailscaleDirect
    } else if !peer.endpoints.is_empty() {
        PeerTransportKind::Direct
    } else if peer.relay_url.as_deref().is_some_and(|u| !u.trim().is_empty()) {
        PeerTransportKind::Relay
    } else {
        PeerTransportKind::Direct
    }
}

/// Live UI connectivity badge for a paired remote host (`M6-06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PeerConnectionStatus {
    #[default]
    Idle,
    Online,
    Reconnecting,
    Offline,
    Revoked,
}

impl PeerConnectionStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "未展开",
            Self::Online => "在线",
            Self::Reconnecting => "重连中",
            Self::Offline => "离线",
            Self::Revoked => "已吊销",
        }
    }
}

/// Per-host on-demand sidebar pagination state (strictly empty until the user expands that host).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteHostSidebarState {
    pub status: PeerConnectionStatus,
    pub active_transport: Option<PeerTransportKind>,
    pub loading: bool,
    pub last_error: Option<String>,
    pub threads: Vec<RemoteThreadSummary>,
    /// Authoritative authorized shared workspaces synced from `list_shared_workspaces` (`WO-018`).
    pub shared_workspaces: Vec<RemoteSharedWorkspaceInfo>,
    /// Synced pending approvals/questions on this remote host (`V3-06`).
    pub pending_interactions: Vec<RemotePendingInteraction>,
    pub search: String,
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub has_appended_pages: bool,
}

/// Currently opened remote thread view rendered in the center conversation sheet (`M6-06`).
///
/// Only ONE remote thread may be active at a time; switching away immediately closes & evicts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRemoteThreadState {
    pub host_id: String,
    pub host_display_name: String,
    pub shared_workspace_id: String,
    pub subscription_id: u64,
    pub summary: RemoteThreadSummary,
    pub items_by_seq: BTreeMap<i64, SequencedTranscriptItem>,
    pub thread: ThreadSummary,
    pub resync_notice: Option<String>,
}

impl ActiveRemoteThreadState {
    pub fn from_opened(
        host_id: String,
        host_display_name: String,
        summary: RemoteThreadSummary,
        snapshot: TranscriptPage,
        subscription_id: u64,
    ) -> Self {
        Self::from_opened_with_pending(
            host_id,
            host_display_name,
            summary,
            snapshot,
            Vec::new(),
            subscription_id,
        )
    }

    pub fn from_opened_with_pending(
        host_id: String,
        host_display_name: String,
        summary: RemoteThreadSummary,
        snapshot: TranscriptPage,
        server_pending_interactions: Vec<PendingInteractionRef>,
        subscription_id: u64,
    ) -> Self {
        let mut items_by_seq = BTreeMap::new();
        for entry in snapshot.items {
            items_by_seq.insert(entry.item_seq, entry);
        }
        let transcript: Vec<TranscriptItem> =
            items_by_seq.values().map(|e| e.item.clone()).collect();
        let pending_interactions: Vec<PendingInteractionRef> =
            if !server_pending_interactions.is_empty() {
                server_pending_interactions
            } else {
                transcript
                    .iter()
                    .filter_map(|item| match item {
                        TranscriptItem::Interaction { card, .. } if card.is_pending() => {
                            Some(PendingInteractionRef {
                                id: card.id.clone(),
                                kind: card.kind(),
                                summary: card.title.clone(),
                            })
                        }
                        _ => None,
                    })
                    .collect()
            };
        let mut summary = summary;
        summary.pending_interaction_count = summary
            .pending_interaction_count
            .max(pending_interactions.len());
        let total_items = snapshot.total_items.max(transcript.len());
        let earliest_loaded_seq = items_by_seq.keys().next().copied();
        let thread = ThreadSummary {
            id: summary.thread_id.clone(),
            workspace_id: summary.shared_workspace_id.clone(),
            title: summary.title.clone(),
            harness: summary.harness,
            native_session_id: None,
            model_id: summary.model_id.clone(),
            thinking_level: summary.thinking_level,
            state: summary.state.clone(),
            updated_label: summary.updated_label.clone(),
            updated_at_ms: summary.updated_at_ms,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions,
            transcript,
            archived_history_pages: Vec::new(),
            total_transcript_items: total_items,
            earliest_loaded_seq,
            latest_loaded_seq: items_by_seq.keys().next_back().copied(),
            has_older_history: snapshot.has_more,
            has_newer_history: snapshot.has_newer,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: summary.parent_thread_id.clone(),
            delegation_request_id: summary.delegation_request_id.clone(),
            delegation_phase: summary.delegation_phase,
            permission_mode: None,
        };
        Self {
            host_id,
            host_display_name,
            shared_workspace_id: summary.shared_workspace_id.clone(),
            subscription_id,
            summary,
            items_by_seq,
            thread,
            resync_notice: None,
        }
    }

    pub fn draft_key(&self) -> String {
        WorkbenchStore::remote_draft_key(&self.host_id, &self.summary.thread_id)
    }

    fn rebuild_transcript_vec(&mut self) {
        self.thread.transcript = self
            .items_by_seq
            .values()
            .map(|e| e.item.clone())
            .collect();
        self.thread.earliest_loaded_seq = self.items_by_seq.keys().next().copied();
        self.thread.latest_loaded_seq = self.items_by_seq.keys().next_back().copied();
        self.thread.total_transcript_items = self
            .thread
            .total_transcript_items
            .max(self.thread.transcript.len());
        self.summary.total_transcript_items = self.thread.total_transcript_items;
    }

    pub fn apply_update(&mut self, update: &RemoteThreadViewUpdate) -> Option<StreamApplyResult> {
        match update {
            RemoteThreadViewUpdate::TranscriptItemAppended { item }
            | RemoteThreadViewUpdate::TranscriptItemUpserted { item } => {
                let existed = self.items_by_seq.contains_key(&item.item_seq);
                self.items_by_seq.insert(item.item_seq, (**item).clone());
                self.rebuild_transcript_vec();
                let idx = self
                    .items_by_seq
                    .keys()
                    .position(|seq| *seq == item.item_seq)?;
                if existed {
                    Some(StreamApplyResult::UpdatedExisting { index: idx })
                } else {
                    Some(StreamApplyResult::AppendedNew { index: idx })
                }
            }
            RemoteThreadViewUpdate::StreamTextDelta { item_id, delta } => {
                for entry in self.items_by_seq.values_mut().rev() {
                    if let TranscriptItem::AssistantMessage {
                        id,
                        content,
                        is_streaming,
                        ..
                    } = &mut entry.item
                        && id == item_id
                    {
                        content.push_str(delta);
                        *is_streaming = true;
                        break;
                    }
                }
                for (idx, item) in self.thread.transcript.iter_mut().enumerate().rev() {
                    if let TranscriptItem::AssistantMessage {
                        id,
                        content,
                        is_streaming,
                        ..
                    } = item
                        && id == item_id
                    {
                        content.push_str(delta);
                        *is_streaming = true;
                        return Some(StreamApplyResult::UpdatedExisting { index: idx });
                    }
                }
                None
            }
            RemoteThreadViewUpdate::ReasoningDelta {
                item_id,
                delta,
                is_summary,
            } => {
                for entry in self.items_by_seq.values_mut().rev() {
                    if let TranscriptItem::ToolCall(record) = &mut entry.item
                        && record.id == *item_id
                    {
                        if *is_summary {
                            record.summary.push_str(delta);
                        } else if let ToolPayload::Text { detail } = &mut record.payload {
                            detail.push_str(delta);
                        }
                        break;
                    }
                }
                for (idx, item) in self.thread.transcript.iter_mut().enumerate().rev() {
                    if let TranscriptItem::ToolCall(record) = item
                        && record.id == *item_id
                    {
                        if *is_summary {
                            record.summary.push_str(delta);
                        } else if let ToolPayload::Text { detail } = &mut record.payload {
                            detail.push_str(delta);
                        }
                        return Some(StreamApplyResult::UpdatedExisting { index: idx });
                    }
                }
                None
            }
            RemoteThreadViewUpdate::ToolOutputDelta { item_id, delta } => {
                for entry in self.items_by_seq.values_mut().rev() {
                    if let TranscriptItem::ToolCall(record) = &mut entry.item
                        && record.id == *item_id
                    {
                        match &mut record.payload {
                            ToolPayload::Command { output, .. } => output.push_str(delta),
                            ToolPayload::Text { detail } => detail.push_str(delta),
                            ToolPayload::ReadResult { preview, .. } => preview.push_str(delta),
                            ToolPayload::Diff { .. } => {}
                        }
                        break;
                    }
                }
                for (idx, item) in self.thread.transcript.iter_mut().enumerate().rev() {
                    if let TranscriptItem::ToolCall(record) = item
                        && record.id == *item_id
                    {
                        match &mut record.payload {
                            ToolPayload::Command { output, .. } => output.push_str(delta),
                            ToolPayload::Text { detail } => detail.push_str(delta),
                            ToolPayload::ReadResult { preview, .. } => preview.push_str(delta),
                            ToolPayload::Diff { .. } => {}
                        }
                        return Some(StreamApplyResult::UpdatedExisting { index: idx });
                    }
                }
                None
            }
            RemoteThreadViewUpdate::ThreadStateUpdated {
                state,
                turn_metrics,
            } => {
                self.summary.state = state.clone();
                self.thread.state = state.clone();
                self.thread.turn_metrics = turn_metrics.clone();
                None
            }
            RemoteThreadViewUpdate::ThreadTitleUpdated { title } => {
                self.summary.title = title.clone();
                self.thread.title = title.clone();
                None
            }
            RemoteThreadViewUpdate::TurnMetricsUpdated { turn_metrics } => {
                self.thread.turn_metrics = turn_metrics.clone();
                None
            }
            RemoteThreadViewUpdate::InteractionRequested {
                item,
                state,
                pending_interactions,
            } => {
                let existed = self.items_by_seq.contains_key(&item.item_seq);
                self.items_by_seq.insert(item.item_seq, (**item).clone());
                self.rebuild_transcript_vec();
                self.summary.state = state.clone();
                self.thread.state = state.clone();
                self.thread.pending_interactions = pending_interactions.clone();
                self.summary.pending_interaction_count = pending_interactions.len();
                let idx = self
                    .items_by_seq
                    .keys()
                    .position(|seq| *seq == item.item_seq)?;
                if existed {
                    Some(StreamApplyResult::UpdatedExisting { index: idx })
                } else {
                    Some(StreamApplyResult::AppendedNew { index: idx })
                }
            }
            RemoteThreadViewUpdate::InteractionResolved {
                interaction_id,
                resolution,
                state,
                pending_interactions,
            } => {
                for entry in self.items_by_seq.values_mut().rev() {
                    if let TranscriptItem::Interaction { card, .. } = &mut entry.item
                        && card.id == *interaction_id
                    {
                        card.resolution = Some(resolution.clone());
                        break;
                    }
                }
                let mut found_idx = None;
                for (idx, item) in self.thread.transcript.iter_mut().enumerate().rev() {
                    if let TranscriptItem::Interaction { card, .. } = item
                        && card.id == *interaction_id
                    {
                        card.resolution = Some(resolution.clone());
                        found_idx = Some(idx);
                        break;
                    }
                }
                self.summary.state = state.clone();
                self.thread.state = state.clone();
                self.thread.pending_interactions = pending_interactions.clone();
                self.summary.pending_interaction_count = pending_interactions.len();
                found_idx.map(|index| StreamApplyResult::UpdatedExisting { index })
            }
        }
    }

    pub fn apply_resync(&mut self, items: Vec<SequencedTranscriptItem>, reason: RemoteResyncReason) {
        self.apply_resync_with_meta(items, None, None, reason);
    }

    pub fn apply_resync_with_meta(
        &mut self,
        items: Vec<SequencedTranscriptItem>,
        thread: Option<RemoteThreadSummary>,
        server_pending_interactions: Option<Vec<PendingInteractionRef>>,
        reason: RemoteResyncReason,
    ) {
        for entry in items {
            self.items_by_seq.insert(entry.item_seq, entry);
        }
        self.rebuild_transcript_vec();
        if let Some(summary) = thread {
            let total = summary
                .total_transcript_items
                .max(self.thread.total_transcript_items);
            self.summary = summary;
            self.summary.total_transcript_items = total;
            self.thread.title = self.summary.title.clone();
            self.thread.model_id = self.summary.model_id.clone();
            self.thread.thinking_level = self.summary.thinking_level;
            self.thread.state = self.summary.state.clone();
            self.thread.updated_label = self.summary.updated_label.clone();
            self.thread.updated_at_ms = self.summary.updated_at_ms;
            self.thread.total_transcript_items = total;
            self.thread.parent_thread_id = self.summary.parent_thread_id.clone();
            self.thread.delegation_request_id = self.summary.delegation_request_id.clone();
            self.thread.delegation_phase = self.summary.delegation_phase;
        }
        self.thread.pending_interactions = match server_pending_interactions {
            Some(pending) => pending,
            None => self
                .thread
                .transcript
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::Interaction { card, .. } if card.is_pending() => {
                        Some(PendingInteractionRef {
                            id: card.id.clone(),
                            kind: card.kind(),
                            summary: card.title.clone(),
                        })
                    }
                    _ => None,
                })
                .collect(),
        };
        self.summary.pending_interaction_count = self.thread.pending_interactions.len();
        match reason {
            RemoteResyncReason::Reconnected => {
                self.resync_notice = Some("已重连并按序号同步最新消息".into());
            }
            RemoteResyncReason::Lagged { .. } => {
                self.resync_notice = Some("已从远端快照补齐遗漏消息".into());
            }
            RemoteResyncReason::OlderHistoryPage { has_more } => {
                self.thread.has_older_history = has_more;
                self.resync_notice = None;
            }
            RemoteResyncReason::NewerHistoryPage { has_more } => {
                self.thread.has_newer_history = has_more;
                self.resync_notice = None;
            }
        }
    }

    pub fn extract_cached_excerpt(&self, max_bytes: usize) -> Option<(String, Option<i64>, bool)> {
        let candidate = self
            .items_by_seq
            .values()
            .rev()
            .find_map(|entry| match &entry.item {
                TranscriptItem::AssistantMessage {
                    content,
                    is_streaming: false,
                    ..
                } if !content.trim().is_empty() => Some((content.as_str(), entry.item_seq)),
                _ => None,
            })
            .or_else(|| {
                self.items_by_seq.values().rev().find_map(|entry| match &entry.item {
                    TranscriptItem::UserMessage { content, .. } if !content.trim().is_empty() => {
                        Some((content.as_str(), entry.item_seq))
                    }
                    _ => None,
                })
            })?;
        let (snippet, truncated) = truncate_utf8_bytes(candidate.0, max_bytes.max(1));
        Some((snippet.to_string(), Some(candidate.1), truncated))
    }
}

/// Pending remote new-thread draft targeting a specific `(host_id, shared_workspace_id)` (`WO-119C-1`).
///
/// Strictly isolated from local `active_workspace_id`, `selected_new_thread_harness`,
/// `selected_model_id`, and `thinking_level` so drafting or creating a remote thread never
/// mutates local defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNewThreadDraft {
    pub host_id: String,
    pub host_display_name: String,
    pub shared_workspace_id: String,
    pub workspace_name: String,
    pub harness: HarnessKind,
    pub model_id: Option<String>,
    pub thinking_level: ThinkingLevel,
}

impl RemoteNewThreadDraft {
    pub fn draft_key(&self) -> String {
        WorkbenchStore::remote_new_thread_draft_key(&self.host_id, &self.shared_workspace_id)
    }

    pub fn header_label(&self) -> String {
        format!("@{} · {}", self.host_display_name, self.workspace_name)
    }
}

/// Pure UI-agnostic workbench navigation and thread store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkbenchStore {
    pub workspaces: Vec<WorkspaceProject>,
    pub threads: Vec<ThreadSummary>,
    pub active_workspace_id: String,
    /// `None` represents the centered empty state; `Some(id)` opens that thread page.
    pub active_thread_id: Option<String>,
    /// Recorded when jumping from the sidebar inbox so the virtual list reveals & highlights the card.
    pub focused_interaction_id: Option<String>,
    pub nav_tab: SidebarNavTab,
    pub filter: SidebarFilter,
    pub memory_readings: MemoryReadings,
    pub process_reclaim: ProcessReclaimReport,
    /// Per-harness idle-reclaim & cold-resume reports so Codex, Pi, and agy coexist cleanly (`M2-04` / `M3-04`).
    pub harness_reclaim_reports: BTreeMap<HarnessKind, ProcessReclaimReport>,
    /// Per-thread agy detached background task / subagent / wake-observer keepalive telemetry (`M3-03` / `M3-04`).
    pub agy_background_statuses: BTreeMap<String, AgyBackgroundStatus>,
    /// Per-thread latest read-only agy execution plan snapshot (`V3-12`).
    pub agy_plans: BTreeMap<String, AgyPlanSnapshot>,
    /// Per-thread ACP-confirmed `agy` execution mode ID (`V3-09`).
    /// Only updated by authoritative `CoreEvent::SessionModeUpdated`; never inherited across threads.
    pub agy_session_modes: BTreeMap<String, String>,
    /// Live `agy` ACP `availableModes` list reported by `session/new` or `session/load` (`V3-09`).
    pub agy_available_modes: Vec<AgyModeOption>,
    /// Safe (strictly non-`auto`) preferred initial mode for an unconfirmed new `agy` thread draft (`V3-09`).
    pub agy_new_thread_mode_pref: Option<String>,
    /// Preferred initial Codex permission mode for a brand-new Codex thread draft (`WO-088`, `C-01`).
    pub codex_new_thread_permission_pref: Option<String>,
    /// Workspace-scoped cached `agy` native slash commands (`app_preferences`, zero-process browse, `V3-10`).
    pub agy_workspace_commands: BTreeMap<String, Vec<AgySlashCommand>>,
    /// Live `agy` native slash commands emitted per active `agy` thread (`V3-10`).
    pub agy_thread_commands: BTreeMap<String, Vec<AgySlashCommand>>,
    /// User-authored local `/` prompt templates with strict 3-field optional headers (`V3-10`).
    pub slash_templates: Vec<SlashPromptTemplate>,
    /// Per-harness default model & thinking level synced from SQLite `app_preferences` (`WO-012`).
    pub harness_defaults: BTreeMap<HarnessKind, HarnessDefaultConfig>,
    /// Loaded `item.id() -> item_seq` map for the active local thread (cleared on thread switch, `V3-15`).
    pub active_thread_item_seqs: BTreeMap<String, i64>,
    /// Lightweight recent pinnable messages loaded on demand from SQLite for `@` completion (`V3-15`).
    pub mention_pinned_messages: Vec<PinnedMessageCandidate>,
    /// Per-thread disconnect recovery / explicit retry banners shown above the composer dock (`M1-09`).
    pub disconnect_banners: BTreeMap<String, DisconnectBannerState>,
    pub available_models: Vec<ModelOption>,
    pub selected_model_id: String,
    pub thinking_level: ThinkingLevel,
    /// Target Harness chosen when creating a brand-new thread from the centered empty state (`M2-02`).
    pub selected_new_thread_harness: HarnessKind,
    /// Dynamic thinking levels reported per Harness (`get_available_thinking_levels` for Pi).
    pub harness_thinking_levels: BTreeMap<HarnessKind, Vec<ThinkingLevel>>,
    /// Persisted native session file paths keyed by local thread ID (Pi JSONL v3 `sessionFile`).
    pub native_session_files: BTreeMap<String, String>,
    /// Persisted managed Git worktree metadata keyed by local thread ID (`Schema v9`, `V3-07`).
    pub thread_worktrees: BTreeMap<String, ThreadWorktreeInfo>,
    /// Persisted fork origin metadata keyed by local thread ID (`Schema v12`, `V3-19`).
    pub thread_forks: BTreeMap<String, ThreadForkInfo>,
    /// When `true`, switching threads automatically evicts non-active transcript/Diff view caches
    /// and relies on `CoreRuntime` + SQLite to load tail pages on demand.
    pub persistence_backed: bool,
    /// Authoritative paginated thread IDs returned by SQLite full-text / title / inbox search when backed by DB.
    pub sqlite_search_result_ids: Option<Vec<String>>,
    /// Recently imported local thread IDs pinned into unfiltered page-0 sidebar views so importing
    /// older historical sessions is never swept away by the immediate page-0 SQLite refresh (`WO-006`).
    pub pinned_imported_thread_ids: BTreeSet<String>,
    /// Local thread IDs pinned in sidebar preferences (`WO-018`) so SQLite pagination/search resets
    /// never evict older pinned sessions from memory or the unfiltered sidebar list.
    pub pinned_sidebar_thread_ids: BTreeSet<String>,
    /// Local thread IDs hydrated via `HydratePinnedThreads` (pinned roots + active descendants) (`WO-018`).
    pub hydrated_pinned_thread_ids: BTreeSet<String>,
    /// Local thread IDs currently open in persisted top session tabs (`WO-026` / `R-031`), kept
    /// resident in `threads` across page-0 search refreshes without polluting sidebar search rows.
    pub session_tab_thread_ids: BTreeSet<String>,
    /// Local delegated child thread IDs reawakened in this live session after their original
    /// delegation reached a settled phase (`Succeeded` / `Failed` / `Cancelled` / `UnknownDispatch`),
    /// preventing SQLite refreshes from re-applying the immutable settled `delegation_phase` and
    /// masking the follow-up turn's running state (`WO-094`).
    pub reawakened_delegation_thread_ids: BTreeSet<String>,
    /// Remote `(host_id, thread_id)` keys pinned in sidebar preferences so already-loaded pinned
    /// remote threads are preserved across unfiltered head refreshes (`WO-018`).
    pub pinned_remote_thread_keys: BTreeSet<(String, String)>,
    /// Independent cache of already-loaded pinned remote thread summaries keyed by
    /// `(host_id, thread_id)` so a remote search query that temporarily replaces
    /// `remote_host_states[host_id].threads` never loses pinned page-2+ items once cleared (`WO-018`).
    pub pinned_remote_thread_cache: BTreeMap<(String, String), RemoteThreadSummary>,
    /// Per-thread title & FTS5 body match snippets/highlights returned by the latest SQLite search (`V3-16`).
    pub search_results_by_thread: BTreeMap<String, ThreadSearchResult>,
    /// Active in-transcript search jump target recorded when clicking a search result (`V3-16`).
    pub active_search_jump: Option<SearchJumpTarget>,
    pub search_page: usize,
    pub search_total_matches: usize,
    pub search_has_more: bool,
    /// Metadata for out-of-line large payloads belonging to currently loaded transcript items.
    pub payload_blob_metas: BTreeMap<String, PayloadBlobMeta>,
    /// On-demand payload slices cached for the active thread only (evicted on thread switch).
    pub payload_slices: BTreeMap<String, PayloadSlice>,
    /// Explicit user toggle for optional close-to-tray background host mode (`M5-04`).
    /// Defaults to `false` (`LifecycleMode::DesktopCoupled`).
    pub background_host_mode: bool,
    /// Persisted long-session auto-maintenance parameters (`WO-125`).
    pub long_session_policy: LongSessionPolicyConfig,
    /// Local thread IDs with long-session auto-maintenance enabled (`WO-127`, default empty).
    pub long_session_enabled_threads: HashSet<String>,
    /// Live per-thread long-session maintenance phase (`WO-125`/`WO-127`).
    pub long_session_phases: HashMap<String, LongSessionPhase>,
    /// Local host cryptographic identity summary loaded from `CoreRuntime` (`M6-01`).
    pub local_host_identity: Option<HostIdentitySummary>,
    /// Persisted paired remote peers hydrated from SQLite `paired_peers` (`M6-01`).
    pub paired_peers: Vec<PairedPeerRecord>,
    /// Persisted shared workspace whitelist entries hydrated from SQLite `shared_workspaces` (`M6-03`).
    pub shared_workspaces: Vec<SharedWorkspaceRecord>,
    /// Local mTLS Peer RPC server listen address when started (`M6-04`/`M6-06`).
    pub peer_server_listen_addr: Option<String>,
    /// Configured default cloud Relay WSS URL persisted in SQLite `app_preferences` (`M7-03`).
    pub peer_relay_url: Option<String>,
    /// Whether the local host is currently registered online on `peer_relay_url` (`M7-03`).
    pub peer_relay_connected: bool,
    /// Human-readable status text for the local host's Relay registration daemon (`M7-03`).
    pub peer_relay_status_message: Option<String>,
    /// On-demand remote sidebar state keyed by `host_id` (always empty at boot; populated only on expand).
    pub remote_host_states: BTreeMap<String, RemoteHostSidebarState>,
    /// Currently open single remote thread view (evicted immediately on switch/close, `M6-05`/`M6-06`).
    pub active_remote_thread: Option<ActiveRemoteThreadState>,
    /// Active remote new-thread draft state when creating a session inside a remote shared workspace (`WO-119C-1`).
    pub remote_new_thread_draft: Option<RemoteNewThreadDraft>,
    /// Cached caller-scoped capabilities from paired remote hosts keyed by `(host_id, shared_workspace_id_or_empty)` (`WO-119C-1`).
    pub remote_capabilities_cache: BTreeMap<(String, String), RemoteCapabilitiesResponse>,
    /// Persisted archived local threads displayed in the Settings "已归档" page (`WO-007`).
    pub archived_threads: Vec<ArchivedThreadRecord>,
    /// Currently previewed archived thread opened from Settings without returning it to the sidebar (`WO-007`).
    pub viewing_archived_thread: Option<ThreadSummary>,
    /// Cached full real-user prompt anchors keyed by `thread_id` (populated from SQLite via
    /// `CoreEvent::ThreadPromptAnchorsLoaded`; pure in-memory mode derives live from `thread`, `WO-028`).
    pub prompt_anchors: HashMap<String, Vec<ThreadPromptAnchor>>,
    /// Per-thread truthful usage, performance, cache, and cost telemetry snapshot (`WO-007`).
    pub thread_usage: HashMap<String, SessionUsageSnapshot>,
    /// Cached `agy` account quota snapshot queried from `agy --print=/usage` (`WO-007`).
    pub agy_quota: Option<AgyQuotaSnapshot>,
    /// Whether an `agy` quota refresh is currently in flight (`WO-007`).
    pub agy_quota_refreshing: bool,
    /// Last `agy` quota fetch error message when unavailable or stale (`WO-007`).
    pub agy_quota_error: Option<String>,
    drafts: BTreeMap<Option<String>, DraftPayload>,
    next_thread_seq: u64,
    next_workspace_seq: u64,
}

impl WorkbenchStore {
    /// Constructs a clean blank workbench store (empty state, zero loaded threads, zero Harness
    /// processes) for measuring cold/blank-state idle memory and starting fresh sessions.
    pub fn empty_state() -> Self {
        let available_models = ModelOption::default_catalog();
        let selected_model_id = available_models
            .first()
            .map(|m| m.id.clone())
            .unwrap_or_default();
        let workspaces = vec![WorkspaceProject {
            id: "ws-workbench".into(),
            name: "gpui-harness-workbench".into(),
            path: r"D:\WorkSpace\Everything\gpui-harness-workbench".into(),
            short_badge: "G".into(),
            last_active_label: "刚刚".into(),
            worktree_policy: WorktreePolicy::Allow,
            is_unity_project: false,
        }];
        Self {
            active_workspace_id: "ws-workbench".into(),
            active_thread_id: None,
            focused_interaction_id: None,
            nav_tab: SidebarNavTab::Threads,
            filter: SidebarFilter::default(),
            memory_readings: MemoryReadings::unmeasured(),
            process_reclaim: ProcessReclaimReport::default(),
            harness_reclaim_reports: BTreeMap::new(),
            agy_background_statuses: BTreeMap::new(),
            agy_plans: BTreeMap::new(),
            agy_session_modes: BTreeMap::new(),
            agy_available_modes: Vec::new(),
            agy_new_thread_mode_pref: None,
            codex_new_thread_permission_pref: None,
            agy_workspace_commands: BTreeMap::new(),
            agy_thread_commands: BTreeMap::new(),
            slash_templates: Vec::new(),
            harness_defaults: BTreeMap::new(),
            active_thread_item_seqs: BTreeMap::new(),
            mention_pinned_messages: Vec::new(),
            disconnect_banners: BTreeMap::new(),
            available_models,
            selected_model_id,
            thinking_level: ThinkingLevel::High,
            selected_new_thread_harness: HarnessKind::Codex,
            harness_thinking_levels: BTreeMap::new(),
            native_session_files: BTreeMap::new(),
            thread_worktrees: BTreeMap::new(),
            thread_forks: BTreeMap::new(),
            persistence_backed: false,
            sqlite_search_result_ids: None,
            pinned_imported_thread_ids: BTreeSet::new(),
            pinned_sidebar_thread_ids: BTreeSet::new(),
            hydrated_pinned_thread_ids: BTreeSet::new(),
            session_tab_thread_ids: BTreeSet::new(),
            reawakened_delegation_thread_ids: BTreeSet::new(),
            pinned_remote_thread_keys: BTreeSet::new(),
            pinned_remote_thread_cache: BTreeMap::new(),
            search_results_by_thread: BTreeMap::new(),
            active_search_jump: None,
            search_page: 0,
            search_total_matches: 0,
            search_has_more: false,
            payload_blob_metas: BTreeMap::new(),
            payload_slices: BTreeMap::new(),
            background_host_mode: false,
            long_session_policy: LongSessionPolicyConfig::default(),
            long_session_enabled_threads: HashSet::new(),
            long_session_phases: HashMap::new(),
            local_host_identity: None,
            paired_peers: Vec::new(),
            shared_workspaces: Vec::new(),
            peer_server_listen_addr: None,
            peer_relay_url: None,
            peer_relay_connected: false,
            peer_relay_status_message: None,
            remote_host_states: BTreeMap::new(),
            active_remote_thread: None,
            remote_new_thread_draft: None,
            remote_capabilities_cache: BTreeMap::new(),
            archived_threads: Vec::new(),
            viewing_archived_thread: None,
            prompt_anchors: HashMap::new(),
            thread_usage: HashMap::new(),
            agy_quota: None,
            agy_quota_refreshing: false,
            agy_quota_error: None,
            workspaces,
            threads: Vec::new(),
            drafts: BTreeMap::new(),
            next_thread_seq: 1,
            next_workspace_seq: 1,
        }
    }

    /// Constructs a blank persistence-backed workbench store awaiting `InitialStateLoaded`
    /// from `CoreRuntime` (zero loaded transcripts, zero Harness processes).
    pub fn empty_for_persistence() -> Self {
        let available_models = ModelOption::default_catalog();
        let selected_model_id = available_models
            .first()
            .map(|m| m.id.clone())
            .unwrap_or_default();
        Self {
            active_workspace_id: String::new(),
            active_thread_id: None,
            focused_interaction_id: None,
            nav_tab: SidebarNavTab::Threads,
            filter: SidebarFilter::default(),
            memory_readings: MemoryReadings::unmeasured(),
            process_reclaim: ProcessReclaimReport::default(),
            harness_reclaim_reports: BTreeMap::new(),
            agy_background_statuses: BTreeMap::new(),
            agy_plans: BTreeMap::new(),
            agy_session_modes: BTreeMap::new(),
            agy_available_modes: Vec::new(),
            agy_new_thread_mode_pref: None,
            codex_new_thread_permission_pref: None,
            agy_workspace_commands: BTreeMap::new(),
            agy_thread_commands: BTreeMap::new(),
            slash_templates: Vec::new(),
            harness_defaults: BTreeMap::new(),
            active_thread_item_seqs: BTreeMap::new(),
            mention_pinned_messages: Vec::new(),
            disconnect_banners: BTreeMap::new(),
            available_models,
            selected_model_id,
            thinking_level: ThinkingLevel::High,
            selected_new_thread_harness: HarnessKind::Codex,
            harness_thinking_levels: BTreeMap::new(),
            native_session_files: BTreeMap::new(),
            thread_worktrees: BTreeMap::new(),
            thread_forks: BTreeMap::new(),
            persistence_backed: true,
            sqlite_search_result_ids: Some(Vec::new()),
            pinned_imported_thread_ids: BTreeSet::new(),
            pinned_sidebar_thread_ids: BTreeSet::new(),
            hydrated_pinned_thread_ids: BTreeSet::new(),
            session_tab_thread_ids: BTreeSet::new(),
            reawakened_delegation_thread_ids: BTreeSet::new(),
            pinned_remote_thread_keys: BTreeSet::new(),
            pinned_remote_thread_cache: BTreeMap::new(),
            search_results_by_thread: BTreeMap::new(),
            active_search_jump: None,
            search_page: 0,
            search_total_matches: 0,
            search_has_more: false,
            payload_blob_metas: BTreeMap::new(),
            payload_slices: BTreeMap::new(),
            background_host_mode: false,
            long_session_policy: LongSessionPolicyConfig::default(),
            long_session_enabled_threads: HashSet::new(),
            long_session_phases: HashMap::new(),
            local_host_identity: None,
            paired_peers: Vec::new(),
            shared_workspaces: Vec::new(),
            peer_server_listen_addr: None,
            peer_relay_url: None,
            peer_relay_connected: false,
            peer_relay_status_message: None,
            remote_host_states: BTreeMap::new(),
            active_remote_thread: None,
            remote_new_thread_draft: None,
            remote_capabilities_cache: BTreeMap::new(),
            archived_threads: Vec::new(),
            viewing_archived_thread: None,
            prompt_anchors: HashMap::new(),
            thread_usage: HashMap::new(),
            agy_quota: None,
            agy_quota_refreshing: false,
            agy_quota_error: None,
            workspaces: Vec::new(),
            threads: Vec::new(),
            drafts: BTreeMap::new(),
            next_thread_seq: 1,
            next_workspace_seq: 1,
        }
    }

    /// Constructs built-in M0 replay data covering multiple local directories,
    /// multi-turn Markdown transcripts with fenced code blocks & history pages,
    /// running threads with live action summaries, pending approval/question inbox items,
    /// and completed threads.
    pub fn with_demo_data() -> Self {
        let workspaces = vec![
            WorkspaceProject {
                id: "ws-workbench".into(),
                name: "gpui-harness-workbench".into(),
                path: r"D:\WorkSpace\Everything\gpui-harness-workbench".into(),
                short_badge: "G".into(),
                last_active_label: "刚刚".into(),
                worktree_policy: WorktreePolicy::Allow,
                is_unity_project: false,
            },
            WorkspaceProject {
                id: "ws-codex-lab".into(),
                name: "codex-protocol-lab".into(),
                path: r"D:\WorkSpace\Everything\codex-protocol-lab".into(),
                short_badge: "C".into(),
                last_active_label: "14 分钟前".into(),
                worktree_policy: WorktreePolicy::Allow,
                is_unity_project: false,
            },
            WorkspaceProject {
                id: "ws-ime-sandbox".into(),
                name: "windows-ime-sandbox".into(),
                path: r"D:\WorkSpace\Everything\windows-ime-sandbox".into(),
                short_badge: "W".into(),
                last_active_label: "2 小时前".into(),
                worktree_policy: WorktreePolicy::Allow,
                is_unity_project: false,
            },
        ];

        let approval_cmd_ref = PendingInteractionRef {
            id: "req-approve-cargo-test".into(),
            kind: PendingInteractionKind::Approval,
            summary: "批准执行 cargo test --workspace --nocapture".into(),
        };
        let approval_file_ref = PendingInteractionRef {
            id: "req-approve-patch-window".into(),
            kind: PendingInteractionKind::Approval,
            summary: "批准修改 crates/app/src/window/mod.rs 标题栏贴靠回退".into(),
        };
        let question_ref = PendingInteractionRef {
            id: "req-ask-chrome-fallback".into(),
            kind: PendingInteractionKind::Question,
            summary: "确认 125% DPI 下是否保留无边框自绘标题栏".into(),
        };

        let transcript_edit_diff = UnifiedDiffFile::from_unified_diff(
            "crates/core/src/model/transcript.rs",
            "\
@@ -740,8 +740,16 @@ impl StreamDeltaBatcher {
     pub fn poll_flush(&mut self, now_ms: u64) -> Option<StreamBatchFlush> {
         let first = self.first_delta_at_ms?;
         if self.has_pending() && now_ms.saturating_sub(first) >= self.flush_interval_ms {
             self.flush_now()
         } else {
             None
         }
     }
+
+    pub fn remaining_flush_ms(&self, now_ms: u64) -> Option<u64> {
+        if !self.has_pending() {
+            return None;
+        }
+        let first = self.first_delta_at_ms?;
+        Some(self.flush_interval_ms.saturating_sub(now_ms.saturating_sub(first)))
+    }
 }",
            true,
        );
        let thread_anchor_diff = UnifiedDiffFile::from_unified_diff(
            "crates/app/src/thread/mod.rs",
            "\
@@ -150,7 +150,8 @@ impl TranscriptController {
     pub fn sync_scroll_anchor(&mut self, thread: Option<&ThreadSummary>) {
         let max_scroll_y = self.list_state.max_offset_for_scrollbar().y;
         let at_bottom = max_scroll_y <= px(0.)
             || self.list_state.is_following_tail()
-            || self.list_state.is_scrolled_to_end().unwrap_or(false);
+            || self.list_state.is_scrolled_to_end().unwrap_or(false)
+            || (-self.list_state.scroll_px_offset_for_scrollbar().y) >= max_scroll_y - px(1.0);
         let top = self.list_state.logical_scroll_top();",
            true,
        );
        let layout_drag_diff = UnifiedDiffFile::from_unified_diff(
            "crates/core/src/layout.rs",
            "\
@@ -142,8 +142,10 @@ impl LayoutState {
     pub fn drag_right_panel_width(&mut self, candidate: f32, viewport_width: f32) {
-        let max_w = (viewport_width * 0.70).round();
-        self.right_panel_desired_width = candidate.clamp(RIGHT_PANEL_MIN_WIDTH, max_w);
+        let max_avail = max_right_panel_width(viewport_width, self.sidebar_open);
+        let min_avail = RIGHT_PANEL_MIN_WIDTH.min(max_avail);
+        self.right_panel_desired_width = candidate.clamp(min_avail, max_avail).round();
     }
 }",
            true,
        );
        let pending_window_patch_diff = UnifiedDiffFile::from_unified_diff(
            "crates/app/src/window/mod.rs",
            "\
@@ -65,6 +65,9 @@ pub fn build_window_options(config: &LaunchConfig, cx: &App) -> WindowOptions {
     let titlebar = match config.chrome_mode {
         WindowChromeMode::Custom => Some(TitlebarOptions {
             appears_transparent: true,
+            // Reserve 48 DIP header height for Windows snap & drag regions
+            traffic_light_position: None,
             ..Default::default()
         }),
         WindowChromeMode::Native => None,
     };",
            false,
        );
        let failed_unconfirmed_diff = UnifiedDiffFile::from_unified_diff(
            "crates/app/src/theme/mod.rs",
            "\
@@ -12,2 +12,2 @@
-pub const RADIUS_FALLBACK_SCALE: f32 = 0.70;
+pub const RADIUS_FALLBACK_SCALE: f32 = 0.65;",
            false,
        );

        let threads = vec![
            ThreadSummary {
                id: "thr-m0-layout".into(),
                workspace_id: "ws-workbench".into(),
                title: "M0 工具卡、内联交互与虚拟化转录".into(),
                harness: HarnessKind::Codex,
                native_session_id: None,
                model_id: None,
                thinking_level: None,
                state: ThreadRunState::Running {
                    action_summary: "运行 cargo test -p workbench-core 校验工具卡与统一 Diff".into(),
                },
                updated_label: "刚刚".into(),
                updated_at_ms: 1_700_000_060_000,
                turn_metrics: TurnMetrics {
                    elapsed_secs: Some(14),
                    context_used_tokens: Some(38_400),
                    context_window_tokens: Some(200_000),
                },
                pending_interactions: Vec::new(),
                archived_history_pages: vec![
                    vec![
                        TranscriptItem::user(
                            "msg-hist-0a",
                            "先把 SB 深浅青碧令牌与 0.70 圆角回退表固化到 core crate。",
                            "13:20",
                        ),
                        TranscriptItem::assistant(
                            "msg-hist-0b",
                            "已完成 `workbench_core::theme` 全量令牌表与 WCAG AA 对比度单测：\n\n- `--tint-h = 235°`，`--accent-h = 205°` 青碧主题深浅双极性对齐\n- `r-xl = 22 DIP` 纸面、`r-lg = 13 DIP` 工具卡与代码块、`r-md = 8 DIP` 控件圆角",
                            "13:22",
                            false,
                        ),
                    ],
                    vec![
                        TranscriptItem::user(
                            "msg-hist-1a",
                            "核对左栏搜索、收件箱过滤和中栏空态首次发送落位，避免切换线程丢草稿。",
                            "13:45",
                        ),
                        TranscriptItem::tool_call(ToolCallRecord {
                            id: "tool-hist-1".into(),
                            category: ToolCategory::Read,
                            tool_name: "read".into(),
                            summary: "读取 crates/core/src/model/mod.rs 核对草稿映射".into(),
                            status: ToolStatus::Succeeded,
                            line_count: Some(815),
                            duration_ms: Some(120),
                            payload: ToolPayload::ReadResult {
                                path: "crates/core/src/model/mod.rs".into(),
                                line_range: Some("L706-L725".into()),
                                preview: "pub fn draft_for(&self, thread_id: Option<&str>) -> &str {\n    self.drafts.get(&thread_id.map(str::to_string)).map(String::as_str).unwrap_or(\"\")\n}".into(),
                            },
                            expanded: false,
                        }),
                        TranscriptItem::assistant(
                            "msg-hist-1b",
                            "已按 `Option<ThreadId>` 分桶保存空态与各线程草稿，发送首条任务后自动切换至激活线程并同步清空空态草稿。",
                            "13:48",
                            false,
                        ),
                    ],
                ],
                transcript: vec![
                    TranscriptItem::user(
                        "msg-1",
                        "落地 M0-08/09/11：升级圆角工具调用卡（5 类图标与展开输出/统一 Diff）、内联审批与提问卡留痕联动，以及右栏「信息」「改动」真实数据视图。",
                        "14:06",
                    ),
                    TranscriptItem::tool_call(ToolCallRecord {
                        id: "tool-1".into(),
                        category: ToolCategory::Read,
                        tool_name: "read".into(),
                        summary: "读快照与 ListState 滚动偏移接口".into(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(42),
                        duration_ms: Some(95),
                        payload: ToolPayload::ReadResult {
                            path: "crates/app/src/thread/mod.rs".into(),
                            line_range: Some("L150-L164".into()),
                            preview: "let max_scroll_y = self.list_state.max_offset_for_scrollbar().y;\nlet offset_y = -self.list_state.scroll_px_offset_for_scrollbar().y;\nlet at_bottom = max_scroll_y <= px(0.) || offset_y >= max_scroll_y - px(1.0);".into(),
                        },
                        expanded: false,
                    }),
                    TranscriptItem::tool_call(ToolCallRecord {
                        id: "tool-web-1".into(),
                        category: ToolCategory::Web,
                        tool_name: "web".into(),
                        summary: "对照 SB 视觉规范工具卡圆角与 Diff 着色令牌".into(),
                        status: ToolStatus::Succeeded,
                        line_count: None,
                        duration_ms: Some(640),
                        payload: ToolPayload::Text {
                            detail: "source: docs/assets/tool-cards-light.png\n- 工具卡圆角: r-lg = 13 DIP (18 * 0.70)\n- 展开井: --inset 背景 + 等宽行号列 + 柔绿新增 / 柔红删除底色".into(),
                        },
                        expanded: false,
                    }),
                    TranscriptItem::assistant(
                        "msg-2",
                        "## 圆角工具卡与统一 Diff 方案\n\n已确认 `gpui::list` + `ListState` 原生支持按可见区按需测量变高行，点击工具卡头部展开或折叠后会精确调用 `remeasure_items` 更新行高。\n\n> 右栏「改动」仅聚合已成功工具卡中 `confirmed == true` 的统一 Diff，绝不混入待审批预览或失败改动。\n\n- 5 类低彩度图标方块：`read` / `edit` / `bash` / `web` / `agent`\n- 3 种状态：`执行中` / `已完成` / `失败`，展开后在 `--inset` 下沉井展示命令输出或着色统一 Diff\n- 已顺手清零 `R-004` 的贴底偏移判定与早醒定时器重挂",
                        "14:07",
                        false,
                    ),
                    TranscriptItem::tool_call(ToolCallRecord {
                        id: "tool-2".into(),
                        category: ToolCategory::Edit,
                        tool_name: "edit".into(),
                        summary: "补齐 StreamDeltaBatcher 早醒剩余时间与 sync_scroll_anchor 贴底判定".into(),
                        status: ToolStatus::Succeeded,
                        line_count: None,
                        duration_ms: Some(310),
                        payload: ToolPayload::Diff {
                            files: vec![transcript_edit_diff, thread_anchor_diff],
                        },
                        expanded: true,
                    }),
                    TranscriptItem::tool_call(ToolCallRecord {
                        id: "tool-agent-1".into(),
                        category: ToolCategory::Agent,
                        tool_name: "agent".into(),
                        summary: "子代理核对 WCAG AA 对比度与右栏零抖宽不变量".into(),
                        status: ToolStatus::Succeeded,
                        line_count: None,
                        duration_ms: Some(1400),
                        payload: ToolPayload::Text {
                            detail: "subagent: layout-auditor\n- 校验右栏标签切换宽度锁定在 right_panel_width (默认 420 DIP)\n- 校验浅/深两套 Diff 增删着色对比度满足可读性要求".into(),
                        },
                        expanded: false,
                    }),
                    TranscriptItem::tool_call(ToolCallRecord {
                        id: "tool-failed-1".into(),
                        category: ToolCategory::Exec,
                        tool_name: "bash".into(),
                        summary: "cargo clippy --workspace --all-targets -- -D warnings（首次检查发现未用字段）".into(),
                        status: ToolStatus::Failed,
                        line_count: None,
                        duration_ms: Some(2300),
                        payload: ToolPayload::Command {
                            command: "cargo clippy --workspace --all-targets -- -D warnings".into(),
                            output: "error: field `draft_note` is never read\n  --> crates/core/src/model/cards.rs:198:9\n   |\n   = note: `-D dead-code` implied by `-D warnings`\nerror: could not compile `workbench-core` due to 1 previous error".into(),
                            exit_code: Some(101),
                            cwd: Some(r"D:\WorkSpace\Everything\gpui-harness-workbench".into()),
                        },
                        expanded: false,
                    }),
                    TranscriptItem::tool_call(ToolCallRecord {
                        id: "tool-failed-edit-preview".into(),
                        category: ToolCategory::Edit,
                        tool_name: "edit".into(),
                        summary: "尝试调整圆角系数 0.65（已中止，未确认不计入右栏改动）".into(),
                        status: ToolStatus::Failed,
                        line_count: None,
                        duration_ms: Some(180),
                        payload: ToolPayload::Diff {
                            files: vec![failed_unconfirmed_diff],
                        },
                        expanded: false,
                    }),
                    TranscriptItem::assistant(
                        "msg-3",
                        "下面是 `StreamDeltaBatcher` 与 `ScrollAnchorState` 的核心协作片段，可直接划选代码块内任意行或点击右上角一键复制：\n\n```rust\npub fn commit_batched_delta(\n    store: &mut WorkbenchStore,\n    batcher: &mut StreamDeltaBatcher,\n    anchor: &ScrollAnchorState,\n    now_ms: u64,\n) -> Option<ScrollCommand> {\n    let batch = batcher.poll_flush(now_ms)?;\n    store.apply_stream_batch(&batch)?;\n    // 仅处于 AtBottom 时自动贴底；用户上滚阅读时保持锁定\n    Some(anchor.on_tail_appended())\n}\n```\n\n1. 点击任意工具卡行即可在折叠摘要与 `--inset` 展开井间切换\n2. 切换到右侧「改动」标签可按文件查看已确认的只读行内统一 Diff",
                        "14:09",
                        false,
                    ),
                    TranscriptItem::user(
                        "msg-4",
                        "跑一遍全量单测和 clippy，顺便确认运行中工具卡的实时输出排版。",
                        "14:11",
                    ),
                    TranscriptItem::tool_call(ToolCallRecord {
                        id: "tool-3".into(),
                        category: ToolCategory::Exec,
                        tool_name: "bash".into(),
                        summary: "cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings".into(),
                        status: ToolStatus::Running,
                        line_count: None,
                        duration_ms: Some(2000),
                        payload: ToolPayload::Command {
                            command: "cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings".into(),
                            output: "=== RUN   workbench_core::model::tests\n--- PASS: tool_card_categories_statuses_and_unified_diff_stats (0.01s)\n--- PASS: approval_and_question_single_resolution_and_inbox_sync (0.01s)\n=== RUN   workbench_app::tests\n    running 3 tests...".into(),
                            exit_code: None,
                            cwd: Some(r"D:\WorkSpace\Everything\gpui-harness-workbench".into()),
                        },
                        expanded: true,
                    }),
                    TranscriptItem::assistant(
                        "msg-5",
                        "单测与静态检查正在持续执行，流式正文与展开工具卡并排渲染时滚动锚点保持稳定：\n\n```powershell\ncargo test --workspace\ncargo clippy --workspace --all-targets -- -D warnings\ncargo build --release --bin workbench\n```",
                        "14:12",
                        false,
                    ),
                ],
                total_transcript_items: 17,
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
            },
            ThreadSummary {
                id: "thr-approval-exec".into(),
                workspace_id: "ws-workbench".into(),
                title: "验收三栏布局与右栏拖拽上限修复".into(),
                harness: HarnessKind::Codex,
                native_session_id: None,
                model_id: None,
                thinking_level: None,
                state: ThreadRunState::NeedsAttention,
                updated_label: "3 分钟前".into(),
                updated_at_ms: 1_700_000_050_000,
                turn_metrics: TurnMetrics {
                    elapsed_secs: Some(32),
                    context_used_tokens: Some(24_600),
                    context_window_tokens: Some(200_000),
                },
                pending_interactions: vec![approval_cmd_ref, approval_file_ref],
                archived_history_pages: Vec::new(),
                transcript: vec![
                    TranscriptItem::user(
                        "msg-app-1",
                        "修掉右栏左拖过界后的回撤死区，并跑一遍全工作区测试确认无回归。",
                        "14:01",
                    ),
                    TranscriptItem::tool_call(ToolCallRecord {
                        id: "tool-app-1".into(),
                        category: ToolCategory::Edit,
                        tool_name: "edit".into(),
                        summary: "更新 crates/core/src/layout.rs 中的 drag_right_panel_width 钳制逻辑".into(),
                        status: ToolStatus::Succeeded,
                        line_count: None,
                        duration_ms: Some(240),
                        payload: ToolPayload::Diff {
                            files: vec![layout_drag_diff],
                        },
                        expanded: false,
                    }),
                    TranscriptItem::assistant(
                        "msg-app-2",
                        "已将拖拽时的 `right_panel_desired_width` 钳制到 `compute_layout` 的实际可用最大右栏宽度，避免继续向左拖出死区。执行全量测试与窗框补丁前需要你的内联审批：",
                        "14:03",
                        false,
                    ),
                    TranscriptItem::interaction(
                        "int-approve-cargo-test",
                        InteractionCard {
                            id: "req-approve-cargo-test".into(),
                            related_tool_id: Some("tool-app-1".into()),
                            title: "执行工作区全量测试".into(),
                            summary: "批准执行 cargo test --workspace --nocapture".into(),
                            payload: InteractionPayload::Approval(ApprovalDetail {
                                target: ApprovalTargetKind::Command,
                                command: Some("cargo test --workspace --nocapture".into()),
                                cwd: Some(r"D:\WorkSpace\Everything\gpui-harness-workbench".into()),
                                diff_files: Vec::new(),
                                reason: Some("验证右栏拖拽钳制修复不会影响窄窗与宽屏布局单测".into()),
                            }),
                            resolution: None,
                        },
                    ),
                    TranscriptItem::interaction(
                        "int-approve-patch-window",
                        InteractionCard {
                            id: "req-approve-patch-window".into(),
                            related_tool_id: None,
                            title: "写入标题栏贴靠配置补丁".into(),
                            summary: "批准修改 crates/app/src/window/mod.rs 标题栏贴靠回退".into(),
                            payload: InteractionPayload::Approval(ApprovalDetail {
                                target: ApprovalTargetKind::FileChange,
                                command: None,
                                cwd: Some(r"D:\WorkSpace\Everything\gpui-harness-workbench".into()),
                                diff_files: vec![pending_window_patch_diff],
                                reason: Some("显式注明 48 DIP 页头拖动区域与系统贴靠约定".into()),
                            }),
                            resolution: None,
                        },
                    ),
                ],
                total_transcript_items: 5,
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
            },
            ThreadSummary {
                id: "thr-completed-tokens".into(),
                workspace_id: "ws-workbench".into(),
                title: "M0 骨架：三栏纸面与深浅青碧令牌".into(),
                harness: HarnessKind::Codex,
                native_session_id: None,
                model_id: None,
                thinking_level: None,
                state: ThreadRunState::Completed,
                updated_label: "28 分钟前".into(),
                updated_at_ms: 1_700_000_040_000,
                turn_metrics: TurnMetrics {
                    elapsed_secs: Some(47),
                    context_used_tokens: Some(18_200),
                    context_window_tokens: Some(200_000),
                },
                pending_interactions: Vec::new(),
                archived_history_pages: Vec::new(),
                transcript: vec![
                    TranscriptItem::user(
                        "msg-tok-1",
                        "核对深浅青碧令牌（tint 235° / accent 205°）与 0.70 圆角回退表。",
                        "13:35",
                    ),
                    TranscriptItem::assistant(
                        "msg-tok-2",
                        "已完成全部 28 项 sRGB 令牌与 WCAG AA 对比度单测，三栏 `8 DIP` 缝距及窄窗右栏自动收起已通过验证。",
                        "13:38",
                        false,
                    ),
                ],
                total_transcript_items: 2,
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
            },
            ThreadSummary {
                id: "thr-codex-rpc".into(),
                workspace_id: "ws-codex-lab".into(),
                title: "对齐 app-server 双向审批协议 Schema".into(),
                harness: HarnessKind::Codex,
                native_session_id: None,
                model_id: None,
                thinking_level: None,
                state: ThreadRunState::Running {
                    action_summary: "读取 codex app-server generate-json-schema 导出定义".into(),
                },
                updated_label: "14 分钟前".into(),
                updated_at_ms: 1_700_000_030_000,
                turn_metrics: TurnMetrics {
                    elapsed_secs: Some(9),
                    context_used_tokens: Some(11_800),
                    context_window_tokens: Some(200_000),
                },
                pending_interactions: Vec::new(),
                archived_history_pages: Vec::new(),
                transcript: vec![
                    TranscriptItem::user(
                        "msg-rpc-1",
                        "对照本机 codex-cli 0.177 核对全部 10 项 ServerRequest 双向请求字段。",
                        "13:50",
                    ),
                    TranscriptItem::assistant(
                        "msg-rpc-2",
                        "正在对比 `item/commandExecution/requestApproval` 与 `item/tool/requestUserInput` 的请求与响应载荷格式。",
                        "13:52",
                        false,
                    ),
                ],
                total_transcript_items: 2,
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
            },
            ThreadSummary {
                id: "thr-codex-job".into(),
                workspace_id: "ws-codex-lab".into(),
                title: "Windows Job Object 进程树回收校验".into(),
                harness: HarnessKind::Pi,
                native_session_id: None,
                model_id: None,
                thinking_level: None,
                state: ThreadRunState::Completed,
                updated_label: "1 小时前".into(),
                updated_at_ms: 1_700_000_020_000,
                turn_metrics: TurnMetrics::empty(),
                pending_interactions: Vec::new(),
                archived_history_pages: Vec::new(),
                transcript: vec![TranscriptItem::assistant(
                    "msg-job-1",
                    "已验证关闭 Job 句柄后子进程树与本地 MCP 进程在 `200ms` 内干净离场。",
                    "12:55",
                    false,
                )],
                total_transcript_items: 1,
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
            },
            ThreadSummary {
                id: "thr-ime-dpi".into(),
                workspace_id: "ws-ime-sandbox".into(),
                title: "微软拼音候选框定位与 125% DPI 标题栏检查".into(),
                harness: HarnessKind::Agy,
                native_session_id: None,
                model_id: None,
                thinking_level: None,
                state: ThreadRunState::NeedsAttention,
                updated_label: "2 小时前".into(),
                updated_at_ms: 1_700_000_010_000,
                turn_metrics: TurnMetrics {
                    elapsed_secs: Some(23),
                    context_used_tokens: None,
                    context_window_tokens: None,
                },
                pending_interactions: vec![question_ref],
                archived_history_pages: Vec::new(),
                transcript: vec![
                    TranscriptItem::user(
                        "msg-ime-1",
                        "检查 125% 缩放下窗口贴靠和微软拼音回车选字行为。",
                        "11:45",
                    ),
                    TranscriptItem::assistant(
                        "msg-ime-2",
                        "检测到部分第三方窗口管理工具会拦截无边框贴靠，需要你确认默认策略：",
                        "11:48",
                        false,
                    ),
                    TranscriptItem::interaction(
                        "int-ask-chrome-fallback",
                        InteractionCard {
                            id: "req-ask-chrome-fallback".into(),
                            related_tool_id: None,
                            title: "125% DPI 标题栏策略确认".into(),
                            summary: "确认 125% DPI 下是否保留无边框自绘标题栏".into(),
                            payload: InteractionPayload::Question(QuestionDetail {
                                prompt: "请选择 Windows 125% DPI 环境下的默认窗框策略（可附带说明）：".into(),
                                multi_select: false,
                                options: vec![
                                    QuestionOption {
                                        id: "opt-custom-default".into(),
                                        label: "默认无边框自绘（保留 --native-titlebar 回退）".into(),
                                        description: Some("贴合自定义页头与右栏窗口控件位置，异常时支持命令行切换".into()),
                                    },
                                    QuestionOption {
                                        id: "opt-native-fallback".into(),
                                        label: "高 DPI 默认切换原生系统标题栏".into(),
                                        description: Some("优先保证所有第三方贴靠工具与系统标题栏一致".into()),
                                    },
                                ],
                                allow_free_text: true,
                                multiline: false,
                                free_text_placeholder: Some("补充说明（可选），例如特定多屏缩放场景…".into()),
                                draft_selected: vec!["opt-custom-default".into()],
                                draft_free_text: String::new(),
                                ..Default::default()
                            }),
                            resolution: None,
                        },
                    ),
                ],
                total_transcript_items: 3,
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
            },
        ];

        let available_models = ModelOption::default_catalog();
        let selected_model_id = available_models
            .first()
            .map(|m| m.id.clone())
            .unwrap_or_default();

        Self {
            active_workspace_id: "ws-workbench".into(),
            active_thread_id: Some("thr-m0-layout".into()),
            focused_interaction_id: None,
            nav_tab: SidebarNavTab::Threads,
            filter: SidebarFilter::default(),
            memory_readings: MemoryReadings::unmeasured(),
            process_reclaim: ProcessReclaimReport::default(),
            harness_reclaim_reports: BTreeMap::new(),
            agy_background_statuses: BTreeMap::new(),
            agy_plans: BTreeMap::new(),
            agy_session_modes: BTreeMap::new(),
            agy_available_modes: Vec::new(),
            agy_new_thread_mode_pref: None,
            codex_new_thread_permission_pref: None,
            agy_workspace_commands: BTreeMap::new(),
            agy_thread_commands: BTreeMap::new(),
            slash_templates: Vec::new(),
            harness_defaults: BTreeMap::new(),
            active_thread_item_seqs: BTreeMap::new(),
            mention_pinned_messages: Vec::new(),
            disconnect_banners: BTreeMap::new(),
            available_models,
            selected_model_id,
            thinking_level: ThinkingLevel::High,
            selected_new_thread_harness: HarnessKind::Codex,
            harness_thinking_levels: BTreeMap::new(),
            native_session_files: BTreeMap::new(),
            thread_worktrees: BTreeMap::new(),
            thread_forks: BTreeMap::new(),
            persistence_backed: false,
            sqlite_search_result_ids: None,
            pinned_imported_thread_ids: BTreeSet::new(),
            pinned_sidebar_thread_ids: BTreeSet::new(),
            hydrated_pinned_thread_ids: BTreeSet::new(),
            session_tab_thread_ids: BTreeSet::new(),
            reawakened_delegation_thread_ids: BTreeSet::new(),
            pinned_remote_thread_keys: BTreeSet::new(),
            pinned_remote_thread_cache: BTreeMap::new(),
            search_results_by_thread: BTreeMap::new(),
            active_search_jump: None,
            search_page: 0,
            search_total_matches: 0,
            search_has_more: false,
            payload_blob_metas: BTreeMap::new(),
            payload_slices: BTreeMap::new(),
            background_host_mode: false,
            long_session_policy: LongSessionPolicyConfig::default(),
            long_session_enabled_threads: HashSet::new(),
            long_session_phases: HashMap::new(),
            local_host_identity: None,
            paired_peers: Vec::new(),
            shared_workspaces: Vec::new(),
            peer_server_listen_addr: None,
            peer_relay_url: None,
            peer_relay_connected: false,
            peer_relay_status_message: None,
            remote_host_states: BTreeMap::new(),
            active_remote_thread: None,
            remote_new_thread_draft: None,
            remote_capabilities_cache: BTreeMap::new(),
            archived_threads: Vec::new(),
            viewing_archived_thread: None,
            prompt_anchors: HashMap::new(),
            thread_usage: HashMap::new(),
            agy_quota: None,
            agy_quota_refreshing: false,
            agy_quota_error: None,
            workspaces,
            threads,
            drafts: BTreeMap::new(),
            next_thread_seq: 1,
            next_workspace_seq: 1,
        }
    }

    pub fn active_workspace(&self) -> Option<&WorkspaceProject> {
        self.workspaces
            .iter()
            .find(|w| w.id == self.active_workspace_id)
            .or_else(|| self.workspaces.first())
    }

    pub fn workspace_by_id(&self, id: &str) -> Option<&WorkspaceProject> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    pub fn active_thread(&self) -> Option<&ThreadSummary> {
        let id = self.active_thread_id.as_deref()?;
        self.threads.iter().find(|t| t.id == id).or_else(|| {
            self.viewing_archived_thread
                .as_ref()
                .filter(|t| t.id == id)
        })
    }

    pub fn active_thread_mut(&mut self) -> Option<&mut ThreadSummary> {
        let id = self.active_thread_id.clone()?;
        if let Some(pos) = self.threads.iter().position(|t| t.id == id) {
            return self.threads.get_mut(pos);
        }
        self.viewing_archived_thread
            .as_mut()
            .filter(|t| t.id == id)
    }

    pub fn active_thread_workspace(&self) -> Option<&WorkspaceProject> {
        match self.active_thread() {
            Some(thread) => self.workspace_by_id(&thread.workspace_id),
            None => self.active_workspace(),
        }
    }

    /// Returns the currently displayed thread in the center sheet (either active remote thread or local).
    pub fn active_display_thread(&self) -> Option<&ThreadSummary> {
        self.active_remote_thread
            .as_ref()
            .map(|r| &r.thread)
            .or_else(|| self.active_thread())
    }

    pub fn active_remote_thread(&self) -> Option<&ActiveRemoteThreadState> {
        self.active_remote_thread.as_ref()
    }

    /// Canonical draft key scoped to a remote thread (`remote::<host_id>::<thread_id>`).
    pub fn remote_draft_key(host_id: &str, thread_id: &str) -> String {
        format!("remote::{}::{}", host_id.trim(), thread_id.trim())
    }

    /// Canonical draft key scoped to a remote new-thread draft (`remote_new::<host_id>::<shared_workspace_id>`).
    pub fn remote_new_thread_draft_key(host_id: &str, shared_workspace_id: &str) -> String {
        format!(
            "remote_new::{}::{}",
            host_id.trim(),
            shared_workspace_id.trim()
        )
    }

    /// Returns `true` when the active composer targets either an existing remote thread or a
    /// remote new-thread draft (`WO-119C-1`).
    pub fn is_remote_composer_target(&self) -> bool {
        self.active_remote_thread.is_some() || self.remote_new_thread_draft.is_some()
    }

    /// Active composer draft key: remote thread key, remote new-thread key, local thread ID,
    /// or `None` in local centered empty state.
    pub fn active_composer_draft_key(&self) -> Option<String> {
        if let Some(ref remote) = self.active_remote_thread {
            Some(remote.draft_key())
        } else if let Some(ref draft) = self.remote_new_thread_draft {
            Some(draft.draft_key())
        } else {
            self.active_thread_id.clone()
        }
    }

    pub fn is_empty_state(&self) -> bool {
        self.active_display_thread().is_none()
    }

    pub fn is_active_thread_running(&self) -> bool {
        self.active_display_thread()
            .is_some_and(|t| t.state.is_running())
    }

    /// Returns the Harness governing the active thread (remote or local), remote new-thread draft,
    /// or the selected local new-thread Harness.
    pub fn active_harness(&self) -> HarnessKind {
        if let Some(ref draft) = self.remote_new_thread_draft {
            draft.harness
        } else {
            self.active_display_thread()
                .map(|t| t.harness)
                .unwrap_or(self.selected_new_thread_harness)
        }
    }

    /// Returns the persisted native session file path (e.g. Pi JSONL v3 `.jsonl`) for `thread_id`.
    pub fn native_session_file_for(&self, thread_id: &str) -> Option<&str> {
        self.native_session_files.get(thread_id).map(String::as_str)
    }

    /// Returns the persisted managed Git worktree metadata bound to `thread_id`, if any (`V3-07`).
    pub fn thread_worktree_for(&self, thread_id: &str) -> Option<&ThreadWorktreeInfo> {
        self.thread_worktrees.get(thread_id)
    }

    /// Records or updates the managed Git worktree binding for `thread_id` (`V3-07`).
    pub fn set_thread_worktree(&mut self, thread_id: impl Into<String>, info: ThreadWorktreeInfo) {
        self.thread_worktrees.insert(thread_id.into(), info);
    }

    /// Returns the persisted fork origin metadata bound to `thread_id`, if any (`V3-19`).
    pub fn thread_fork_for(&self, thread_id: &str) -> Option<&ThreadForkInfo> {
        self.thread_forks.get(thread_id)
    }

    /// Records or updates the fork origin metadata for `thread_id` (`V3-19`).
    pub fn set_thread_fork(&mut self, thread_id: impl Into<String>, info: ThreadForkInfo) {
        self.thread_forks.insert(thread_id.into(), info);
    }

    /// Applies a newly forked local thread received from `CoreRuntime` (`V3-19`):
    /// - Inserts/updates the forked thread at the top of the list (never mutating source thread);
    /// - Records `thread_forks` and optional inherited worktree binding;
    /// - Explicitly clears `active_remote_thread` and switches focus to the new forked thread;
    /// - Prefills `excerpt_draft_text` into the forked thread's composer draft when degraded.
    pub fn apply_thread_forked(
        &mut self,
        mut thread: ThreadSummary,
        fork_info: ThreadForkInfo,
        excerpt_draft_text: Option<String>,
        worktree: Option<ThreadWorktreeInfo>,
    ) {
        // Hard invariant: a forked thread must never impersonate a delegated child or inherit pending cards.
        thread.parent_thread_id = None;
        thread.delegation_request_id = None;
        thread.delegation_phase = None;
        thread.pending_interactions.clear();
        thread.transcript.clear();
        thread.archived_history_pages.clear();
        thread.total_transcript_items = 0;
        thread.earliest_loaded_seq = None;
        thread.latest_loaded_seq = None;
        thread.has_older_history = false;
        thread.has_newer_history = false;
        thread.transcript_loaded = true;

        let new_tid = thread.id.clone();
        let ws_id = thread.workspace_id.clone();

        self.active_remote_thread = None;
        self.remote_new_thread_draft = None;
        self.focused_interaction_id = None;
        self.active_search_jump = None;
        self.thread_forks.insert(new_tid.clone(), fork_info);
        if let Some(wt) = worktree {
            self.thread_worktrees.insert(new_tid.clone(), wt);
        }

        self.hydrate_agy_mode_from_summary(&thread);
        if let Some(existing) = self.threads.iter_mut().find(|t| t.id == new_tid) {
            *existing = thread;
        } else {
            self.threads.insert(0, thread);
        }
        if let Some(ref mut ids) = self.sqlite_search_result_ids
            && !ids.iter().any(|id| id == &new_tid)
        {
            ids.insert(0, new_tid.clone());
        }
        if !ws_id.is_empty() && self.workspaces.iter().any(|w| w.id == ws_id) {
            self.active_workspace_id = ws_id;
        }
        self.active_thread_id = Some(new_tid.clone());
        self.active_thread_item_seqs.clear();
        if self.persistence_backed {
            self.evict_inactive_thread_caches(Some(&new_tid));
        }

        if let Some(text) = excerpt_draft_text.filter(|s| !s.trim().is_empty()) {
            let entry = self
                .drafts
                .entry(Some(new_tid.clone()))
                .or_insert_with(|| DraftPayload::empty_for(Some(&new_tid), 0));
            entry.text = text;
            entry.version = entry.version.saturating_add(1);
        }
    }

    /// In-memory fork fallback for standalone UI/store tests without a `CoreRuntime` (`V3-19`).
    ///
    /// Preserves all V3-19 invariants: independent `thread_forks` entry, `parent_thread_id == None`,
    /// empty post-fork transcript, zero inherited `pending_interactions`, and explicit
    /// `ForkMode::ExcerptFallback` draft prefix.
    pub fn fork_thread_in_memory(
        &mut self,
        source_thread_id: &str,
        fork_from_item_id: Option<&str>,
    ) -> Result<(String, ThreadForkInfo), String> {
        let Some(source) = self.threads.iter().find(|t| t.id == source_thread_id).cloned() else {
            return Err(format!("未找到原会话：{source_thread_id}"));
        };
        let fork_seq = fork_from_item_id
            .and_then(|id| {
                self.active_thread_item_seqs
                    .get(id)
                    .copied()
                    .or_else(|| {
                        source
                            .transcript
                            .iter()
                            .position(|it| it.id() == id)
                            .map(|idx| (idx + 1) as i64)
                    })
            })
            .or_else(|| {
                let len = source.transcript.len();
                (len > 0).then_some(len as i64)
            });

        let mut excerpt_msgs = Vec::new();
        for (idx, item) in source.transcript.iter().enumerate() {
            let seq = (idx + 1) as i64;
            if let Some(limit_seq) = fork_seq
                && seq > limit_seq
            {
                break;
            }
            match item {
                TranscriptItem::UserMessage { content, .. } => {
                    excerpt_msgs.push(("user".to_string(), content.clone()));
                }
                TranscriptItem::AssistantMessage {
                    content,
                    is_streaming: false,
                    ..
                } => {
                    excerpt_msgs.push(("assistant".to_string(), content.clone()));
                }
                _ => {}
            }
        }
        if excerpt_msgs.len() > DEFAULT_FORK_EXCERPT_MAX_MESSAGES {
            let keep_from = excerpt_msgs.len() - DEFAULT_FORK_EXCERPT_MAX_MESSAGES;
            excerpt_msgs = excerpt_msgs.split_off(keep_from);
        }

        let reason = "离线演示模式无底层 Harness 进程，已降级为摘录新建".to_string();
        let fork_info = ThreadForkInfo {
            forked_from_thread_id: Some(source.id.clone()),
            forked_from_item_seq: fork_seq,
            forked_from_title: source.title.clone(),
            fork_mode: ForkMode::ExcerptFallback,
            fallback_reason: Some(reason.clone()),
        };
        let excerpt_draft = build_fork_excerpt_context_prefix(
            &source.title,
            fork_seq,
            Some(&reason),
            &excerpt_msgs,
            DEFAULT_FORK_EXCERPT_MAX_BYTES,
        );

        let new_id = format!("thr-fork-{}", self.next_thread_seq);
        self.next_thread_seq = self.next_thread_seq.saturating_add(1);
        let new_thread = ThreadSummary {
            id: new_id.clone(),
            workspace_id: source.workspace_id.clone(),
            title: format_fork_thread_title(&source.title),
            harness: source.harness,
            native_session_id: None,
            model_id: source.model_id.clone(),
            thinking_level: source.thinking_level,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".to_string(),
            updated_at_ms: source.updated_at_ms.saturating_add(1),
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
        };
        let inherited_wt = self.thread_worktrees.get(&source.id).cloned();
        self.apply_thread_forked(new_thread, fork_info.clone(), Some(excerpt_draft), inherited_wt);
        Ok((new_id, fork_info))
    }

    /// Updates a workspace's `worktree_policy` in memory (`V3-07`).
    pub fn set_workspace_worktree_policy(
        &mut self,
        project_id: &str,
        policy: WorktreePolicy,
    ) -> bool {
        if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == project_id) {
            ws.worktree_policy = policy;
            true
        } else {
            false
        }
    }

    /// Replaces or upserts an updated [`WorkspaceProject`] from `CoreRuntime` (`V3-07`).
    pub fn upsert_workspace_project(&mut self, project: WorkspaceProject) {
        if let Some(existing) = self.workspaces.iter_mut().find(|w| w.id == project.id) {
            *existing = project;
        } else {
            self.workspaces.insert(0, project);
        }
    }

    /// Selects the target Harness for new threads created from the empty state and aligns
    /// the composer's selected model & thinking level to that Harness.
    pub fn set_new_thread_harness(&mut self, harness: HarnessKind) {
        self.selected_new_thread_harness = harness;
        if self.active_thread_id.is_none() {
            self.ensure_composer_matches_harness(harness, None, None);
        }
    }

    /// Switches to the centered empty state targeting `workspace_id` and `harness`.
    pub fn start_new_thread_with_harness(
        &mut self,
        workspace_id: Option<&str>,
        harness: HarnessKind,
    ) {
        self.start_new_thread(workspace_id);
        self.set_new_thread_harness(harness);
    }

    /// Lists model options belonging specifically to `harness`.
    pub fn models_for_harness(&self, harness: HarnessKind) -> Vec<ModelOption> {
        self.available_models
            .iter()
            .filter(|m| m.harness == harness)
            .cloned()
            .collect()
    }

    /// Looks up cached remote capabilities for `(host_id, shared_workspace_id)` with host-level fallback.
    pub fn remote_capabilities_for(
        &self,
        host_id: &str,
        shared_workspace_id: Option<&str>,
    ) -> Option<&RemoteCapabilitiesResponse> {
        if let Some(sw) = shared_workspace_id
            && let Some(caps) = self
                .remote_capabilities_cache
                .get(&(host_id.to_string(), sw.to_string()))
        {
            return Some(caps);
        }
        self.remote_capabilities_cache
            .get(&(host_id.to_string(), String::new()))
    }

    /// Returns authorized harnesses for the active remote target if capabilities have been loaded.
    pub fn active_remote_allowed_harnesses(&self) -> Option<&[HarnessKind]> {
        let (host_id, sw_id) = if let Some(ref remote) = self.active_remote_thread {
            (
                remote.host_id.as_str(),
                Some(remote.shared_workspace_id.as_str()),
            )
        } else if let Some(ref draft) = self.remote_new_thread_draft {
            (
                draft.host_id.as_str(),
                Some(draft.shared_workspace_id.as_str()),
            )
        } else {
            return None;
        };
        self.remote_capabilities_for(host_id, sw_id)
            .filter(|caps| !caps.harnesses.is_empty())
            .map(|caps| caps.harnesses.as_slice())
    }

    fn synthesize_remote_model_option(&self, harness: HarnessKind, model_id: &str) -> ModelOption {
        if let Some(found) = find_model_option_for_harness(&self.available_models, harness, model_id)
        {
            return found.clone();
        }
        ModelOption {
            id: model_id.to_string(),
            label: model_id.to_string(),
            harness,
            context_window_tokens: None,
            supports_image: None,
            supported_thinking_levels: Vec::new(),
        }
    }

    /// Lists composer model options scoped to [`Self::active_harness`], strictly trimmed to
    /// peer-granted models when targeting a remote thread or remote new-thread draft (`WO-119C-1`).
    pub fn active_available_models(&self) -> Vec<ModelOption> {
        let harness = self.active_harness();
        let remote_scope: Option<(&str, &str, Option<&str>)> =
            if let Some(ref remote) = self.active_remote_thread {
                Some((
                    remote.host_id.as_str(),
                    remote.shared_workspace_id.as_str(),
                    remote
                        .summary
                        .model_id
                        .as_deref()
                        .or(remote.thread.model_id.as_deref()),
                ))
            } else if let Some(ref draft) = self.remote_new_thread_draft {
                Some((
                    draft.host_id.as_str(),
                    draft.shared_workspace_id.as_str(),
                    draft.model_id.as_deref(),
                ))
            } else {
                None
            };

        if let Some((host_id, sw_id, current_model)) = remote_scope {
            if let Some(caps) = self.remote_capabilities_for(host_id, Some(sw_id)) {
                let mut opts: Vec<ModelOption> = caps
                    .models_by_harness
                    .get(&harness)
                    .map(|allowed_ids| {
                        allowed_ids
                            .iter()
                            .map(|mid| self.synthesize_remote_model_option(harness, mid))
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(cur) = current_model.map(str::trim).filter(|s| !s.is_empty())
                    && !opts.iter().any(|m| m.id == cur)
                {
                    opts.insert(0, self.synthesize_remote_model_option(harness, cur));
                }
                return opts;
            }
            let mut fallback = self.models_for_harness(harness);
            if let Some(cur) = current_model.map(str::trim).filter(|s| !s.is_empty())
                && !fallback.iter().any(|m| m.id == cur)
            {
                fallback.insert(0, self.synthesize_remote_model_option(harness, cur));
            }
            if !fallback.is_empty() {
                return fallback;
            }
        }

        let filtered = self.models_for_harness(harness);
        if filtered.is_empty() {
            self.available_models.clone()
        } else {
            filtered
        }
    }

    /// Returns the effective selected model option for the active composer target (remote thread,
    /// remote new-thread draft, or local thread/draft) without mutating local defaults (`WO-119C-1`).
    pub fn active_selected_model(&self) -> Option<ModelOption> {
        if let Some(ref remote) = self.active_remote_thread {
            let mid = remote
                .summary
                .model_id
                .as_deref()
                .or(remote.thread.model_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(id) = mid {
                return Some(self.synthesize_remote_model_option(remote.summary.harness, id));
            }
            return self.active_available_models().into_iter().next();
        }
        if let Some(ref draft) = self.remote_new_thread_draft {
            if let Some(id) = draft
                .model_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(self.synthesize_remote_model_option(draft.harness, id));
            }
            return self.active_available_models().into_iter().next();
        }
        self.selected_model().cloned()
    }

    /// Returns the effective thinking level for the active composer target without reading or
    /// mutating local `self.thinking_level` when viewing a remote target (`WO-119C-1`).
    pub fn active_thinking_level(&self) -> ThinkingLevel {
        if let Some(ref remote) = self.active_remote_thread {
            remote
                .summary
                .thinking_level
                .or(remote.thread.thinking_level)
                .unwrap_or(ThinkingLevel::High)
        } else if let Some(ref draft) = self.remote_new_thread_draft {
            draft.thinking_level
        } else {
            self.thinking_level
        }
    }

    /// Lists thinking levels available for a specific `model_id` under `harness`.
    ///
    /// Prefers the model's explicit `supported_thinking_levels` (e.g. Codex `model/list`
    /// `supportedReasoningEfforts`) when populated; otherwise falls back to the harness-level
    /// `harness_thinking_levels` catalog or `ThinkingLevel::ALL`.
    pub fn available_thinking_levels_for_model(
        &self,
        harness: HarnessKind,
        model_id: Option<&str>,
    ) -> Vec<ThinkingLevel> {
        if let Some(model) = model_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .and_then(|id| find_model_option_for_harness(&self.available_models, harness, id))
            && !model.supported_thinking_levels.is_empty()
        {
            return model.supported_thinking_levels.clone();
        }
        self.harness_thinking_levels
            .get(&harness)
            .filter(|levels| !levels.is_empty())
            .cloned()
            .unwrap_or_else(|| ThinkingLevel::ALL.to_vec())
    }

    /// Lists thinking levels available for `harness` (preferring the active selected model's
    /// advertised capabilities when `harness` is active, then harness-level capabilities, then
    /// `ThinkingLevel::ALL`).
    pub fn available_thinking_levels_for(&self, harness: HarnessKind) -> Vec<ThinkingLevel> {
        let model_id = (self.active_harness() == harness)
            .then_some(self.selected_model_id.as_str())
            .filter(|id| !id.trim().is_empty());
        self.available_thinking_levels_for_model(harness, model_id)
    }

    /// Lists composer thinking levels scoped to [`Self::active_harness`].
    pub fn active_thinking_levels(&self) -> Vec<ThinkingLevel> {
        self.available_thinking_levels_for(self.active_harness())
    }

    /// Ensures composer model & thinking selections belong to `harness` (respecting thread-saved overrides).
    pub fn ensure_composer_matches_harness(
        &mut self,
        harness: HarnessKind,
        preferred_model_id: Option<&str>,
        preferred_thinking: Option<ThinkingLevel>,
    ) {
        if let Some(model_id) = preferred_model_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if let Some(found) =
                find_model_option_for_harness(&self.available_models, harness, model_id)
            {
                self.selected_model_id = found.id.clone();
            } else {
                let belongs_to_other_harness = self
                    .available_models
                    .iter()
                    .find(|m| m.id == model_id)
                    .is_some_and(|m| m.harness != harness);
                if !belongs_to_other_harness {
                    self.selected_model_id = model_id.to_string();
                } else if let Some(first_for_harness) =
                    self.available_models.iter().find(|m| m.harness == harness)
                {
                    self.selected_model_id = first_for_harness.id.clone();
                }
            }
        } else if let Some(found) =
            find_model_option_for_harness(&self.available_models, harness, &self.selected_model_id)
        {
            self.selected_model_id = found.id.clone();
        } else if let Some(first_for_harness) =
            self.available_models.iter().find(|m| m.harness == harness)
        {
            self.selected_model_id = first_for_harness.id.clone();
        }

        if let Some(level) = preferred_thinking {
            self.thinking_level = level;
        }
        let allowed_levels =
            self.available_thinking_levels_for_model(harness, Some(&self.selected_model_id));
        if !allowed_levels.contains(&self.thinking_level) {
            self.thinking_level = if allowed_levels.contains(&ThinkingLevel::High) {
                ThinkingLevel::High
            } else {
                allowed_levels[0]
            };
        }
    }

    pub fn selected_model(&self) -> Option<&ModelOption> {
        let harness = self.active_harness();
        find_model_option_for_harness(&self.available_models, harness, &self.selected_model_id)
            .or_else(|| {
                self.available_models
                    .iter()
                    .find(|m| m.id == self.selected_model_id)
            })
            .or_else(|| self.available_models.iter().find(|m| m.harness == harness))
            .or_else(|| self.available_models.first())
    }

    pub fn select_model(&mut self, model_id: &str) -> bool {
        let active_harness = self.active_harness();
        let matched = self
            .available_models
            .iter()
            .find(|m| m.id == model_id)
            .or_else(|| {
                find_model_option_for_harness(&self.available_models, active_harness, model_id)
            })
            .map(|m| (m.harness, m.id.clone()));
        if let Some((model_harness, canonical_id)) = matched {
            self.selected_model_id = canonical_id.clone();
            if let Some(thread) = self.active_thread_mut() {
                thread.model_id = Some(canonical_id.clone());
            } else {
                self.selected_new_thread_harness = model_harness;
            }
            let allowed_levels =
                self.available_thinking_levels_for_model(model_harness, Some(&canonical_id));
            if !allowed_levels.is_empty() && !allowed_levels.contains(&self.thinking_level) {
                let clamped = if allowed_levels.contains(&ThinkingLevel::High) {
                    ThinkingLevel::High
                } else {
                    allowed_levels[0]
                };
                self.thinking_level = clamped;
                if let Some(thread) = self.active_thread_mut() {
                    thread.thinking_level = Some(clamped);
                }
            }
            true
        } else {
            false
        }
    }

    pub fn cycle_model(&mut self) -> Option<&ModelOption> {
        if self.available_models.is_empty() {
            return None;
        }
        let next_idx = self
            .available_models
            .iter()
            .position(|m| m.id == self.selected_model_id)
            .map_or(0, |idx| (idx + 1) % self.available_models.len());
        let next_id = self.available_models[next_idx].id.clone();
        let next_harness = self.available_models[next_idx].harness;
        self.selected_model_id = next_id.clone();
        if let Some(thread) = self.active_thread_mut() {
            thread.model_id = Some(next_id.clone());
        }
        let allowed_levels =
            self.available_thinking_levels_for_model(next_harness, Some(&next_id));
        if !allowed_levels.is_empty() && !allowed_levels.contains(&self.thinking_level) {
            let clamped = if allowed_levels.contains(&ThinkingLevel::High) {
                ThinkingLevel::High
            } else {
                allowed_levels[0]
            };
            self.thinking_level = clamped;
            if let Some(thread) = self.active_thread_mut() {
                thread.thinking_level = Some(clamped);
            }
        }
        self.available_models.get(next_idx)
    }

    pub fn set_thinking_level(&mut self, level: ThinkingLevel) {
        self.thinking_level = level;
        if let Some(thread) = self.active_thread_mut() {
            thread.thinking_level = Some(level);
        }
    }

    pub fn cycle_thinking_level(&mut self) -> ThinkingLevel {
        let allowed = self.active_thinking_levels();
        let next = if allowed.is_empty() {
            self.thinking_level.next()
        } else if let Some(idx) = allowed.iter().position(|&l| l == self.thinking_level) {
            allowed[(idx + 1) % allowed.len()]
        } else {
            allowed[0]
        };
        self.thinking_level = next;
        if let Some(thread) = self.active_thread_mut() {
            thread.thinking_level = Some(next);
        }
        next
    }

    /// Returns truthful turn metrics for the active thread (remote or local), or all-`None` in empty state.
    pub fn active_turn_metrics(&self) -> TurnMetrics {
        self.active_display_thread()
            .map(|t| t.turn_metrics.clone())
            .unwrap_or_else(TurnMetrics::empty)
    }

    /// Advances `elapsed_secs` on the active thread iff it is currently running.
    pub fn tick_active_turn_elapsed(&mut self, delta_secs: u64) -> bool {
        if delta_secs == 0 {
            return false;
        }
        let Some(thread) = self.active_thread_mut() else {
            return false;
        };
        if !thread.state.is_running() {
            return false;
        }
        let next = thread
            .turn_metrics
            .elapsed_secs
            .unwrap_or(0)
            .saturating_add(delta_secs);
        thread.turn_metrics.elapsed_secs = Some(next);
        true
    }

    /// Aborts the currently running turn on the active thread, settling any streaming message
    /// and in-flight tools, transitioning the thread out of `Running`, and appending a permanent
    /// audit trace entry into the transcript. Returns `None` if no running turn is active.
    pub fn stop_active_turn(&mut self) -> Option<StopTurnOutcome> {
        let thread = self.active_thread_mut()?;
        let had_streaming = thread.transcript.iter().any(|item| {
            matches!(
                item,
                TranscriptItem::AssistantMessage {
                    is_streaming: true,
                    ..
                }
            )
        });
        let needs_attention =
            thread.state == ThreadRunState::NeedsAttention || thread.has_pending_interactions();
        if !thread.state.is_running() && !had_streaming && !needs_attention {
            return None;
        }

        let mut stopped_streaming_items = 0usize;
        let mut interrupted_tool_indices = Vec::new();
        for (idx, item) in thread.transcript.iter_mut().enumerate() {
            match item {
                TranscriptItem::AssistantMessage {
                    is_streaming: true, ..
                } => {
                    item.finish_streaming();
                    stopped_streaming_items += 1;
                }
                TranscriptItem::ToolCall(record) if record.status == ToolStatus::Running => {
                    record.status = ToolStatus::Failed;
                    interrupted_tool_indices.push(idx);
                }
                TranscriptItem::Interaction { card, .. } if card.is_pending() => {
                    card.resolution = Some(InteractionResolution::Settled {
                        reason: "已随回合取消结清".into(),
                    });
                    interrupted_tool_indices.push(idx);
                }
                _ => {}
            }
        }

        thread.pending_interactions.clear();
        thread.state = ThreadRunState::Idle;
        thread.updated_label = "刚刚".into();

        let notice_index = thread.transcript.len();
        let notice_id = format!("{}-stop-{}", thread.id, notice_index + 1);
        let elapsed_suffix = thread
            .turn_metrics
            .format_elapsed()
            .map(|e| format!("（运行 {e}）"))
            .unwrap_or_default();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let ts = crate::store::format_transcript_timestamp_label(now_ms, now_ms);
        thread.transcript.push(TranscriptItem::system_notice(
            notice_id.clone(),
            format!("已手动停止当前回合{elapsed_suffix}，保留已生成内容。"),
            ts,
        ));

        Some(StopTurnOutcome {
            thread_id: thread.id.clone(),
            notice_index,
            notice_id,
            stopped_streaming_items,
            interrupted_tool_indices,
        })
    }

    /// Finds the virtualized list index of `focused_interaction_id` inside the active thread
    /// (supporting both local and opened remote threads).
    pub fn active_focused_interaction_index(&self) -> Option<usize> {
        let target = self.focused_interaction_id.as_deref()?;
        self.active_display_thread()?.find_interaction_index(target)
    }

    /// Total count of pending approvals and questions across local and paired remote hosts (drives inbox badge).
    pub fn pending_interaction_count(&self) -> usize {
        let local: usize = self
            .threads
            .iter()
            .map(|t| t.pending_interactions.len())
            .sum();
        local + self.remote_pending_interaction_count()
    }

    /// Total count of synced pending approvals and questions across non-revoked paired remote hosts (`V3-06`).
    pub fn remote_pending_interaction_count(&self) -> usize {
        self.remote_host_states
            .iter()
            .filter(|(host_id, _)| {
                self.paired_peers
                    .iter()
                    .find(|p| p.host_id == **host_id)
                    .is_none_or(|p| !p.revoked)
            })
            .map(|(_, st)| st.pending_interactions.len())
            .sum()
    }

    /// Synced remote pending interactions matching the active sidebar search query, paired with
    /// each remote host's display name (`@主机名`) and ordered newest-first (`V3-06`).
    pub fn remote_inbox_items(&self) -> Vec<(RemotePendingInteraction, String)> {
        let query = self.filter.search_query.trim().to_lowercase();
        let mut out: Vec<(RemotePendingInteraction, String)> = Vec::new();
        for (host_id, st) in &self.remote_host_states {
            let is_revoked = self
                .paired_peers
                .iter()
                .find(|p| p.host_id == *host_id)
                .is_some_and(|p| p.revoked);
            if is_revoked {
                continue;
            }
            let display_name = self.peer_display_name(host_id);
            let display_lower = display_name.to_lowercase();
            let host_at_lower = format!("@{display_lower}");
            for item in &st.pending_interactions {
                if !query.is_empty()
                    && !item.thread_title.to_lowercase().contains(&query)
                    && !item.summary.to_lowercase().contains(&query)
                    && !item.shared_workspace_id.to_lowercase().contains(&query)
                    && !display_lower.contains(&query)
                    && !host_at_lower.contains(&query)
                {
                    continue;
                }
                out.push((item.clone(), display_name.clone()));
            }
        }
        out.sort_by(|a, b| {
            b.0.updated_at_ms
                .cmp(&a.0.updated_at_ms)
                .then_with(|| a.0.host_id.cmp(&b.0.host_id))
                .then_with(|| a.0.thread_id.cmp(&b.0.thread_id))
                .then_with(|| a.0.interaction_id.cmp(&b.0.interaction_id))
        });
        out
    }

    /// Number of threads belonging to a specific workspace.
    pub fn thread_count_for_workspace(&self, workspace_id: &str) -> usize {
        self.threads
            .iter()
            .filter(|t| t.workspace_id == workspace_id)
            .count()
    }

    /// Number of pending interactions belonging to a specific workspace.
    pub fn pending_count_for_workspace(&self, workspace_id: &str) -> usize {
        self.threads
            .iter()
            .filter(|t| t.workspace_id == workspace_id)
            .map(|t| t.pending_interactions.len())
            .sum()
    }

    /// Threads that currently need user attention, honoring the active search query.
    pub fn needs_you_threads(&self) -> Vec<&ThreadSummary> {
        let query = self.filter.search_query.trim();
        if let Some(ref matched_ids) = self.sqlite_search_result_ids
            && !query.is_empty()
        {
            let matched_set: BTreeSet<&str> = matched_ids.iter().map(String::as_str).collect();
            return self
                .threads
                .iter()
                .filter(|t| t.has_pending_interactions() && matched_set.contains(t.id.as_str()))
                .collect();
        }
        self.threads
            .iter()
            .filter(|t| {
                t.has_pending_interactions()
                    && (query.is_empty() || match_in_memory_thread(t, query).is_some())
            })
            .collect()
    }

    /// Groups threads matching `self.filter` under their local workspace directories.
    ///
    /// When `sqlite_search_result_ids` is populated (SQLite persistence mode), preserves the
    /// authoritative paginated result set returned by SQLite while grouping under workspaces.
    pub fn filtered_workspace_groups(&self) -> Vec<WorkspaceThreadGroup<'_>> {
        if let Some(ref matched_ids) = self.sqlite_search_result_ids {
            let matched_set: BTreeSet<&str> = matched_ids.iter().map(String::as_str).collect();
            return self
                .workspaces
                .iter()
                .filter_map(|workspace| {
                    let threads: Vec<&ThreadSummary> = matched_ids
                        .iter()
                        .filter_map(|id| self.threads.iter().find(|t| t.id == *id))
                        .filter(|t| {
                            t.workspace_id == workspace.id
                                && matched_set.contains(t.id.as_str())
                        })
                        .collect();
                    if threads.is_empty() {
                        None
                    } else {
                        Some(WorkspaceThreadGroup { workspace, threads })
                    }
                })
                .collect();
        }

        self.workspaces
            .iter()
            .filter_map(|workspace| {
                let threads: Vec<&ThreadSummary> = self
                    .threads
                    .iter()
                    .filter(|t| t.workspace_id == workspace.id && self.filter.matches_thread(t))
                    .collect();
                if threads.is_empty() {
                    None
                } else {
                    Some(WorkspaceThreadGroup { workspace, threads })
                }
            })
            .collect()
    }

    pub fn set_nav_tab(&mut self, tab: SidebarNavTab) {
        self.nav_tab = tab;
    }

    pub fn set_search_query(&mut self, query: impl Into<String>) {
        self.filter.search_query = query.into();
        if self.filter.search_query.trim().is_empty() {
            self.search_results_by_thread.clear();
            self.active_search_jump = None;
        }
    }

    pub fn toggle_inbox_filter(&mut self) {
        self.filter.inbox_only = !self.filter.inbox_only;
        if self.filter.inbox_only {
            self.nav_tab = SidebarNavTab::Threads;
        }
    }

    pub fn clear_filters(&mut self) {
        self.filter.search_query.clear();
        self.filter.inbox_only = false;
        self.search_results_by_thread.clear();
        self.active_search_jump = None;
    }

    /// Returns the effective search result metadata (title highlights + body hit snippet/jump seq)
    /// for `thread` when a non-empty sidebar search query is active (`V3-16`).
    pub fn effective_search_result_for(&self, thread: &ThreadSummary) -> Option<ThreadSearchResult> {
        let query = self.filter.search_query.trim();
        if query.is_empty() {
            return None;
        }
        if self.sqlite_search_result_ids.is_some() {
            self.search_results_by_thread.get(&thread.id).cloned()
        } else {
            match_in_memory_thread(thread, query)
        }
    }

    /// Records the active in-transcript search jump target for `thread_id` (`V3-16`).
    pub fn set_active_search_jump(&mut self, target: Option<SearchJumpTarget>) {
        self.active_search_jump = target;
    }

    /// Resolves the 0-based transcript row index of [`Self::active_search_jump`] inside the
    /// currently active thread's loaded transcript, matching by `item_id` or `item_seq`.
    pub fn resolve_active_search_jump_index(&self) -> Option<usize> {
        let jump = self.active_search_jump.as_ref()?;
        let thread = self.active_display_thread()?;
        if thread.id != jump.thread_id {
            return None;
        }
        if let Some(idx) = thread.transcript.iter().position(|item| item.id() == jump.item_id) {
            return Some(idx);
        }
        self.active_thread_item_seqs
            .iter()
            .find_map(|(item_id, seq)| (*seq == jump.item_seq).then_some(item_id.as_str()))
            .and_then(|item_id| thread.transcript.iter().position(|item| item.id() == item_id))
    }

    /// Switches to the centered empty state, optionally targeting a specific workspace.
    pub fn start_new_thread(&mut self, workspace_id: Option<&str>) {
        if let Some(ws_id) = workspace_id
            && self.workspaces.iter().any(|w| w.id == ws_id)
        {
            self.active_workspace_id = ws_id.to_string();
        }
        self.active_thread_id = None;
        self.active_remote_thread = None;
        self.remote_new_thread_draft = None;
        self.viewing_archived_thread = None;
        self.focused_interaction_id = None;
        self.active_search_jump = None;
        // Security invariant (`V3-09`): a brand-new unconfirmed session NEVER inherits `auto`
        // from any previous thread; drop any unsafe preference defensively.
        if self
            .agy_new_thread_mode_pref
            .as_deref()
            .is_some_and(AgyModeOption::is_auto_mode_id)
        {
            self.agy_new_thread_mode_pref = None;
        }
        self.nav_tab = SidebarNavTab::Threads;
        if self.persistence_backed {
            self.evict_inactive_thread_caches(None);
        }
    }

    /// Activates an existing thread and optionally records a pending interaction target
    /// (for inbox jump -> scroll/highlight into the approval or question card).
    ///
    /// In persistence-backed mode, immediately evicts resident transcripts & Diff caches of
    /// all inactive threads so memory does not grow across repeated thread switches.
    pub fn select_thread(&mut self, thread_id: &str, focus_interaction_id: Option<&str>) -> bool {
        let Some(thread) = self.threads.iter().find(|t| t.id == thread_id) else {
            return false;
        };
        let workspace_id = thread.workspace_id.clone();
        let thread_harness = thread.harness;
        let saved_model_id = thread.model_id.clone();
        let saved_thinking = thread.thinking_level;
        let resolved_focus = focus_interaction_id.map(str::to_string).or_else(|| {
            if self.filter.inbox_only {
                thread.first_pending_interaction().map(|p| p.id.clone())
            } else {
                None
            }
        });

        self.active_workspace_id = workspace_id;
        self.active_thread_id = Some(thread_id.to_string());
        self.active_remote_thread = None;
        self.remote_new_thread_draft = None;
        self.viewing_archived_thread = None;
        self.focused_interaction_id = resolved_focus;
        if self
            .active_search_jump
            .as_ref()
            .is_some_and(|jump| jump.thread_id != thread_id)
        {
            self.active_search_jump = None;
        }
        self.ensure_composer_matches_harness(
            thread_harness,
            saved_model_id.as_deref(),
            saved_thinking,
        );
        if self.persistence_backed {
            self.evict_inactive_thread_caches(Some(thread_id));
        } else {
            self.ensure_in_memory_thread_loaded_to_latest_user(thread_id);
        }
        true
    }

    /// In non-persistence (in-memory / demo) mode, auto-prepends `archived_history_pages` when
    /// opening an unloaded thread (or one whose visible tail has no user / parent-session prompt)
    /// until at least `MIN_INITIAL_TRANSCRIPT_ITEMS` items (for unloaded threads) and the most
    /// recent user / parent-session prompt are resident, bounded by `MAX_INITIAL_USER_BACKFILL_ITEMS`
    /// (`WO-014`).
    fn ensure_in_memory_thread_loaded_to_latest_user(&mut self, thread_id: &str) {
        let thread = if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            t
        } else if let Some(ref mut archived) = self.viewing_archived_thread
            && archived.id == thread_id
        {
            archived
        } else {
            return;
        };
        let was_unloaded = !thread.transcript_loaded;
        let min_items = if was_unloaded {
            MIN_INITIAL_TRANSCRIPT_ITEMS
        } else {
            0
        };
        let max_items = thread.transcript.len().max(MAX_INITIAL_USER_BACKFILL_ITEMS);
        let mut has_user = thread.transcript.iter().any(is_user_or_parent_prompt_item);

        while !thread.archived_history_pages.is_empty()
            && thread.transcript.len() < max_items
            && (!has_user || thread.transcript.len() < min_items)
        {
            let Some(page) = thread.archived_history_pages.pop() else {
                break;
            };
            if page.iter().any(is_user_or_parent_prompt_item) {
                has_user = true;
            }
            thread.transcript.splice(0..0, page);
        }
        thread.transcript_loaded = true;
    }

    /// Explicitly releases resident transcript items, archived history pages, embedded Diffs,
    /// and cached payload slices for every thread except `keep_thread_id` (M1-02 memory bound).
    ///
    /// Lightweight `ThreadSummary` index metadata (ID, title, workspace, status, pending count,
    /// `native_session_id`, model/thinking config, `total_transcript_items`) stays intact so the
    /// sidebar remains complete and switching back triggers an on-demand tail page load from SQLite.
    pub fn evict_inactive_thread_caches(
        &mut self,
        keep_thread_id: Option<&str>,
    ) -> CacheEvictionStats {
        let mut stats = CacheEvictionStats::default();
        for thread in &mut self.threads {
            if keep_thread_id == Some(thread.id.as_str()) {
                continue;
            }
            if thread.transcript.is_empty()
                && thread.archived_history_pages.is_empty()
                && !thread.transcript_loaded
            {
                continue;
            }
            let (items, diffs) = thread.evict_cached_view_data();
            stats.evicted_threads += 1;
            stats.evicted_items += items;
            stats.evicted_diff_files += diffs;
        }

        let before_slices = self.payload_slices.len();
        self.payload_slices
            .retain(|_, slice| keep_thread_id == Some(slice.thread_id.as_str()));
        stats.evicted_payload_slices = before_slices.saturating_sub(self.payload_slices.len());

        self.payload_blob_metas
            .retain(|_, meta| keep_thread_id == Some(meta.thread_id.as_str()));

        if keep_thread_id != self.active_thread_id.as_deref() {
            self.active_thread_item_seqs.clear();
        }

        stats
    }

    pub fn payload_blob_meta(&self, item_id: &str) -> Option<&PayloadBlobMeta> {
        self.payload_blob_metas.get(item_id)
    }

    pub fn has_unloaded_payload_blob(&self, item_id: &str) -> bool {
        self.payload_blob_metas.contains_key(item_id) && !self.payload_slices.contains_key(item_id)
    }

    /// Hydrates cold-start workspaces, first page of lightweight thread summaries, and drafts
    /// loaded asynchronously from SQLite (zero transcript items loaded).
    pub fn apply_initial_snapshot(&mut self, snapshot: InitialStoreSnapshot) {
        self.persistence_backed = true;
        self.workspaces = snapshot.projects;
        if self.active_workspace_id.is_empty()
            || !self
                .workspaces
                .iter()
                .any(|w| w.id == self.active_workspace_id)
        {
            self.active_workspace_id = self
                .workspaces
                .first()
                .map(|w| w.id.clone())
                .unwrap_or_default();
        }
        self.hydrate_drafts_from_snapshot(&snapshot.drafts, &snapshot.draft_payloads);
        self.native_session_files = snapshot.native_session_files;
        self.thread_worktrees = snapshot.thread_worktrees;
        self.thread_forks = snapshot.thread_forks;
        self.background_host_mode = snapshot.background_host_mode;
        self.long_session_policy = snapshot.long_session_policy.normalized();
        self.long_session_enabled_threads = snapshot
            .long_session_enabled_threads
            .into_iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();
        self.long_session_phases.clear();
        self.local_host_identity = snapshot.local_host_identity;
        self.paired_peers = snapshot.paired_peers;
        self.shared_workspaces = snapshot.shared_workspaces;
        self.peer_relay_url = snapshot.peer_relay_url;
        self.agy_workspace_commands = snapshot.agy_workspace_commands;
        self.slash_templates = snapshot.slash_templates;
        self.harness_defaults = snapshot.harness_defaults;
        self.reawakened_delegation_thread_ids.clear();
        self.apply_search_page(snapshot.threads_page, false);
    }

    /// Replaces the cached per-harness default model & thinking map after Core persistence (`WO-012`).
    pub fn apply_harness_defaults_updated(
        &mut self,
        defaults: BTreeMap<HarnessKind, HarnessDefaultConfig>,
    ) {
        self.harness_defaults = defaults;
    }

    /// Replaces the cached long-session auto-maintenance policy after Core persistence (`WO-125`).
    pub fn apply_long_session_policy_updated(&mut self, policy: LongSessionPolicyConfig) {
        self.long_session_policy = policy.normalized();
    }

    /// Returns whether long-session auto-maintenance is enabled for `thread_id` (`WO-127`).
    pub fn is_thread_long_session_enabled(&self, thread_id: &str) -> bool {
        self.long_session_enabled_threads.contains(thread_id)
    }

    /// Applies a per-thread long-session auto-maintenance toggle (`WO-127`).
    pub fn apply_thread_long_session_enabled(&mut self, thread_id: String, enabled: bool) {
        let trimmed = thread_id.trim();
        if trimmed.is_empty() {
            return;
        }
        if enabled {
            self.long_session_enabled_threads
                .insert(trimmed.to_string());
        } else {
            self.long_session_enabled_threads.remove(trimmed);
            self.long_session_phases.remove(trimmed);
        }
    }

    /// Updates the cached runtime maintenance phase for `thread_id` (`WO-127`).
    pub fn apply_long_session_phase_updated(&mut self, thread_id: String, phase: LongSessionPhase) {
        if matches!(phase, LongSessionPhase::Normal) {
            self.long_session_phases.remove(&thread_id);
        } else {
            self.long_session_phases.insert(thread_id, phase);
        }
    }

    /// Returns the live maintenance phase for `thread_id`, defaulting to `Normal` (`WO-127`).
    pub fn thread_long_session_phase(&self, thread_id: &str) -> LongSessionPhase {
        self.long_session_phases
            .get(thread_id)
            .cloned()
            .unwrap_or(LongSessionPhase::Normal)
    }

    /// Updates workspace-cached (and optionally live thread-scoped) `agy` slash commands (`V3-10`).
    pub fn apply_agy_commands_updated(
        &mut self,
        workspace_id: String,
        thread_id: Option<String>,
        commands: Vec<AgySlashCommand>,
    ) {
        let normalized = normalize_agy_slash_commands(commands);
        if !workspace_id.trim().is_empty() {
            self.agy_workspace_commands
                .insert(workspace_id, normalized.clone());
        }
        if let Some(tid) = thread_id
            && !tid.trim().is_empty()
        {
            self.agy_thread_commands.insert(tid, normalized);
        }
    }

    /// Replaces the local `/` 3-field prompt templates list hydrated from persistence (`V3-10`).
    pub fn set_slash_templates(&mut self, templates: Vec<SlashPromptTemplate>) {
        self.slash_templates = templates;
    }

    /// Upserts a validated local `/` prompt template in memory (used in demo/unit-test mode
    /// or optimistic UI updates before persistence confirms).
    pub fn upsert_slash_template_local(
        &mut self,
        template: SlashPromptTemplate,
    ) -> Result<(), String> {
        let validated = template.validated()?;
        let key = validated.name.to_ascii_lowercase();
        if let Some(existing) = self
            .slash_templates
            .iter_mut()
            .find(|t| t.name.to_ascii_lowercase() == key)
        {
            *existing = validated;
        } else {
            self.slash_templates.push(validated);
            self.slash_templates.sort_by(|a, b| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            });
        }
        Ok(())
    }

    /// Deletes a local `/` prompt template by name in memory.
    pub fn delete_slash_template_local(&mut self, name: &str) -> bool {
        let key = normalize_slash_command_name(name).to_ascii_lowercase();
        let before = self.slash_templates.len();
        self.slash_templates
            .retain(|t| t.name.to_ascii_lowercase() != key);
        self.slash_templates.len() != before
    }

    /// Resolves the `agy` native command list for the current composer context without ever
    /// spawning `agy.EXE`:
    /// - Active local `agy` thread with live commands -> `AgyCommandsSource::LiveSession`
    /// - Active local `agy` thread without live commands yet, or blank empty-state session ->
    ///   workspace cache from `agy_workspace_commands` (`AgyCommandsSource::WorkspaceCache`)
    /// - Active Codex / Pi / remote thread -> empty (only local `/` templates apply)
    pub fn effective_agy_commands(&self) -> (&[AgySlashCommand], AgyCommandsSource) {
        if self.active_remote_thread.is_some() {
            return (&[], AgyCommandsSource::Empty);
        }
        if let Some(tid) = self.active_thread_id.as_deref() {
            let Some(thread) = self.threads.iter().find(|t| t.id == tid) else {
                return (&[], AgyCommandsSource::Empty);
            };
            if thread.harness != HarnessKind::Agy {
                return (&[], AgyCommandsSource::Empty);
            }
            if let Some(live) = self.agy_thread_commands.get(tid)
                && !live.is_empty()
            {
                return (live.as_slice(), AgyCommandsSource::LiveSession);
            }
            if let Some(cached) = self.agy_workspace_commands.get(&thread.workspace_id)
                && !cached.is_empty()
            {
                return (cached.as_slice(), AgyCommandsSource::WorkspaceCache);
            }
            return (&[], AgyCommandsSource::Empty);
        }

        // Blank / unstarted empty-state session: read同工作区缓存 with zero process spawn!
        if let Some(cached) = self.agy_workspace_commands.get(&self.active_workspace_id)
            && !cached.is_empty()
        {
            return (cached.as_slice(), AgyCommandsSource::WorkspaceCache);
        }
        (&[], AgyCommandsSource::Empty)
    }

    /// Builds the grouped `/` completion projection for the current composer context (`V3-10`).
    pub fn build_slash_menu_projection(
        &self,
        query: &str,
        folded_manually_expanded: bool,
    ) -> SlashMenuProjection {
        let (agy_cmds, agy_source) = self.effective_agy_commands();
        SlashMenuProjection::build(
            query,
            &self.slash_templates,
            agy_cmds,
            agy_source,
            folded_manually_expanded,
        )
    }

    /// Builds the unified `/` completion projection for both new-session drafts and existing
    /// threads, aggregating local 3-field templates, discovered workspace/user skills, and active
    /// harness built-in/protocol commands (`WO-009`).
    pub fn build_unified_slash_menu_projection(
        &self,
        query: &str,
        discovered_skills: &[SlashSkillEntry],
        is_scanning_skills: bool,
        folded_manually_expanded: bool,
    ) -> SlashMenuProjection {
        let is_remote = self.active_remote_thread.is_some();
        let active_harness = self.active_harness();
        if is_remote {
            return SlashMenuProjection::build_unified(
                query,
                Some(active_harness),
                &self.slash_templates,
                &[],
                &[],
                &[],
                AgyCommandsSource::Empty,
                false,
                folded_manually_expanded,
            );
        }

        let (agy_cmds, agy_source, harness_cmds): (
            &[AgySlashCommand],
            AgyCommandsSource,
            Vec<HarnessSlashCommand>,
        ) = match active_harness {
            HarnessKind::Agy => {
                let (cmds, src) = self.effective_agy_commands();
                if !cmds.is_empty() {
                    (cmds, src, Vec::new())
                } else {
                    (
                        &[],
                        AgyCommandsSource::Empty,
                        builtin_slash_commands_for_harness(HarnessKind::Agy),
                    )
                }
            }
            HarnessKind::Codex | HarnessKind::Pi => (
                &[],
                AgyCommandsSource::Empty,
                builtin_slash_commands_for_harness(active_harness),
            ),
        };

        SlashMenuProjection::build_unified(
            query,
            Some(active_harness),
            &self.slash_templates,
            discovered_skills,
            &harness_cmds,
            agy_cmds,
            agy_source,
            is_scanning_skills,
            folded_manually_expanded,
        )
    }

    /// Updates cached lightweight pinned message candidates returned from read-only SQLite lookup (`V3-15`).
    pub fn apply_mention_pinned_messages_loaded(&mut self, messages: Vec<PinnedMessageCandidate>) {
        self.mention_pinned_messages = messages;
    }

    /// Collects local & paired-host historical threads available for `@` quick mention (`V3-15`).
    pub fn collect_mention_thread_candidates(&self) -> Vec<MentionThreadCandidate> {
        let active_ws_id = self
            .active_thread_workspace()
            .map(|w| w.id.as_str())
            .unwrap_or(self.active_workspace_id.as_str());
        let active_local_tid = self.active_thread_id.as_deref();
        let active_remote_key = self
            .active_remote_thread
            .as_ref()
            .map(|r| (r.host_id.as_str(), r.summary.thread_id.as_str()));

        let mut out = Vec::new();
        for thread in &self.threads {
            if Self::is_optimistic_thread_id(&thread.id) {
                continue;
            }
            if active_local_tid == Some(thread.id.as_str()) && self.active_remote_thread.is_none()
            {
                continue;
            }
            out.push(MentionThreadCandidate {
                reference: thread.to_reference(),
                workspace_id: thread.workspace_id.clone(),
                host_display_name: None,
                updated_label: thread.updated_label.clone(),
                updated_at_ms: thread.updated_at_ms,
                is_current_workspace: thread.workspace_id == active_ws_id,
            });
        }

        for (host_id, host_state) in &self.remote_host_states {
            let display_name = self
                .paired_peers
                .iter()
                .find(|p| p.host_id == *host_id)
                .map(|p| p.display_name.clone())
                .unwrap_or_else(|| host_id.clone());
            for summary in &host_state.threads {
                if active_remote_key
                    == Some((summary.host_id.as_str(), summary.thread_id.as_str()))
                {
                    continue;
                }
                out.push(MentionThreadCandidate {
                    reference: summary.to_reference(),
                    workspace_id: summary.shared_workspace_id.clone(),
                    host_display_name: Some(display_name.clone()),
                    updated_label: summary.updated_label.clone(),
                    updated_at_ms: summary.updated_at_ms,
                    is_current_workspace: false,
                });
            }
        }
        out
    }

    /// Collects pinnable messages (`item_seq`) from the currently open thread (local or remote)
    /// merged with read-only historical SQLite candidates (`V3-15`).
    pub fn collect_mention_pinned_message_candidates(&self) -> Vec<PinnedMessageCandidate> {
        let mut seen: BTreeSet<(Option<String>, String, i64)> = BTreeSet::new();
        let mut out = Vec::new();

        // 1. Active remote thread items (exact `item_seq` from `items_by_seq`).
        if let Some(ref remote) = self.active_remote_thread {
            for (&seq, entry) in remote.items_by_seq.iter().rev() {
                if let Some((role, content, timestamp)) = pinnable_item_fields(&entry.item)
                    && seen.insert((Some(remote.host_id.clone()), remote.summary.thread_id.clone(), seq))
                {
                    out.push(PinnedMessageCandidate {
                        thread_id: remote.summary.thread_id.clone(),
                        host_id: Some(remote.host_id.clone()),
                        host_display_name: Some(remote.host_display_name.clone()),
                        thread_title: remote.summary.title.clone(),
                        harness: remote.summary.harness,
                        item_seq: seq,
                        role: role.to_string(),
                        preview: compact_pinned_message_preview(content),
                        timestamp: timestamp.to_string(),
                        is_current_thread: true,
                    });
                }
            }
        } else if let Some(thread) = self.active_thread()
            && !Self::is_optimistic_thread_id(&thread.id)
        {
            // 2. Active local thread resident items (exact `item_seq` from `active_thread_item_seqs`,
            //    or deterministic fallback derived from `earliest_loaded_seq` / 1-based position in demo mode).
            let base_seq = thread.earliest_loaded_seq.unwrap_or(1);
            for (idx, item) in thread.transcript.iter().enumerate().rev() {
                if let Some((role, content, timestamp)) = pinnable_item_fields(item) {
                    let item_seq = self
                        .active_thread_item_seqs
                        .get(item.id())
                        .copied()
                        .unwrap_or(base_seq + idx as i64);
                    if seen.insert((None, thread.id.clone(), item_seq)) {
                        out.push(PinnedMessageCandidate {
                            thread_id: thread.id.clone(),
                            host_id: None,
                            host_display_name: None,
                            thread_title: thread.title.clone(),
                            harness: thread.harness,
                            item_seq,
                            role: role.to_string(),
                            preview: compact_pinned_message_preview(content),
                            timestamp: timestamp.to_string(),
                            is_current_thread: true,
                        });
                    }
                }
            }
        }

        // 3. Cached read-only historical SQLite candidates (deduplicated against active thread).
        let active_local_tid = self.active_thread_id.as_deref();
        for cand in &self.mention_pinned_messages {
            let key = (cand.host_id.clone(), cand.thread_id.clone(), cand.item_seq);
            if seen.insert(key) {
                let mut cloned = cand.clone();
                cloned.is_current_thread =
                    cloned.host_id.is_none() && active_local_tid == Some(cloned.thread_id.as_str());
                out.push(cloned);
            }
        }

        // 4. In-memory/demo fallback when not persistence-backed: surface other resident threads.
        if !self.persistence_backed {
            for thread in &self.threads {
                if Self::is_optimistic_thread_id(&thread.id)
                    || active_local_tid == Some(thread.id.as_str())
                {
                    continue;
                }
                let base_seq = thread.earliest_loaded_seq.unwrap_or(1);
                for (idx, item) in thread.transcript.iter().enumerate().rev() {
                    if let Some((role, content, timestamp)) = pinnable_item_fields(item) {
                        let item_seq = base_seq + idx as i64;
                        if seen.insert((None, thread.id.clone(), item_seq)) {
                            out.push(PinnedMessageCandidate {
                                thread_id: thread.id.clone(),
                                host_id: None,
                                host_display_name: None,
                                thread_title: thread.title.clone(),
                                harness: thread.harness,
                                item_seq,
                                role: role.to_string(),
                                preview: compact_pinned_message_preview(content),
                                timestamp: timestamp.to_string(),
                                is_current_thread: false,
                            });
                        }
                    }
                }
            }
        }

        out
    }

    /// Builds the grouped `@` completion projection across scanned workspace files, historical
    /// threads, and pinned messages (`V3-15`).
    pub fn build_mention_menu_projection(
        &self,
        query: &str,
        workspace_files: &[String],
        is_scanning_files: bool,
        files_truncated: bool,
    ) -> MentionMenuProjection {
        let threads = self.collect_mention_thread_candidates();
        let pinned = self.collect_mention_pinned_message_candidates();
        MentionMenuProjection::build(
            query,
            workspace_files,
            is_scanning_files,
            files_truncated,
            &threads,
            &pinned,
        )
    }

    /// Applies a lightweight 3-field [`SlashPromptTemplate`] once to the composer configuration.
    ///
    /// Semantics (`V3-10`):
    /// - In empty state (`active_thread_id.is_none()`): applies optional `harness`, `model`,
    ///   and `thinking` directly to the composer so the next `SubmitPrompt` freezes those values.
    /// - In an existing local thread: preserves the thread's fixed `harness`; if the template
    ///   omits `harness` or matches the thread's harness, applies optional `model` and `thinking`.
    ///   If the template specifies a different harness, inserts the body without corrupting the
    ///   existing thread's harness and returns an explanatory notice.
    /// - Freeze-on-send invariant: subsequent edits or deletion of the template never mutate any
    ///   already-submitted message or created thread.
    pub fn apply_slash_template(
        &mut self,
        template: &SlashPromptTemplate,
    ) -> ApplySlashTemplateOutcome {
        let mut applied_harness = None;
        let mut applied_model = None;
        let mut applied_thinking = None;
        let mut notice = None;

        if self.active_remote_thread.is_some() {
            if template.harness.is_some() || template.model.is_some() || template.thinking.is_some()
            {
                notice = Some("远端会话已固定模型配置，仅插入模板正文".to_string());
            }
            return ApplySlashTemplateOutcome {
                body: template.body.clone(),
                applied_harness,
                applied_model,
                applied_thinking,
                notice,
            };
        }

        if let Some(active_tid) = self.active_thread_id.clone() {
            let current_harness = self
                .threads
                .iter()
                .find(|t| t.id == active_tid)
                .map(|t| t.harness);
            if let (Some(tpl_harness), Some(thread_harness)) = (template.harness, current_harness)
                && tpl_harness != thread_harness
            {
                notice = Some(format!(
                    "当前会话已绑定 {}，未切换为模板指定的 {}；已插入正文",
                    thread_harness.label(),
                    tpl_harness.label()
                ));
                return ApplySlashTemplateOutcome {
                    body: template.body.clone(),
                    applied_harness,
                    applied_model,
                    applied_thinking,
                    notice,
                };
            }
            if let Some(ref model_id) = template.model
                && !model_id.trim().is_empty()
            {
                let trimmed = model_id.trim().to_string();
                self.selected_model_id = trimmed.clone();
                if let Some(thread) = self.active_thread_mut() {
                    thread.model_id = Some(trimmed.clone());
                }
                applied_model = Some(trimmed);
            }
            if let Some(level) = template.thinking {
                self.set_thinking_level(level);
                applied_thinking = Some(level);
            }
        } else {
            // Blank / unstarted session: apply all present optional 3 fields cleanly.
            if let Some(h) = template.harness {
                self.set_new_thread_harness(h);
                applied_harness = Some(h);
            }
            if let Some(ref model_id) = template.model
                && !model_id.trim().is_empty()
            {
                let trimmed = model_id.trim().to_string();
                if template.harness.is_none()
                    && let Some(found) = self.available_models.iter().find(|m| m.id == trimmed)
                {
                    self.selected_new_thread_harness = found.harness;
                    applied_harness = Some(found.harness);
                }
                self.selected_model_id = trimmed.clone();
                applied_model = Some(trimmed);
            }
            if let Some(level) = template.thinking {
                self.set_thinking_level(level);
                applied_thinking = Some(level);
            }
        }

        ApplySlashTemplateOutcome {
            body: template.body.clone(),
            applied_harness,
            applied_model,
            applied_thinking,
            notice,
        }
    }

    pub fn set_local_host_identity(&mut self, identity: HostIdentitySummary) {
        self.local_host_identity = Some(identity);
    }

    pub fn set_paired_peers(&mut self, peers: Vec<PairedPeerRecord>) {
        self.paired_peers = peers;
        // Reflect revocation state into any cached remote host status.
        for peer in &self.paired_peers {
            if peer.revoked {
                self.pinned_remote_thread_cache
                    .retain(|(h, _), _| h != &peer.host_id);
                if let Some(st) = self.remote_host_states.get_mut(&peer.host_id) {
                    st.status = PeerConnectionStatus::Revoked;
                    st.loading = false;
                    st.shared_workspaces.clear();
                    st.pending_interactions.clear();
                }
            }
        }
    }

    pub fn apply_paired_peer_removed(&mut self, host_id: &str, peers: Vec<PairedPeerRecord>) {
        self.paired_peers = peers;
        self.remote_host_states.remove(host_id);
        self.pinned_remote_thread_cache
            .retain(|(h, _), _| h != host_id);
        if self
            .active_remote_thread
            .as_ref()
            .is_some_and(|view| view.host_id == host_id)
        {
            self.active_remote_thread = None;
        }
        if self
            .remote_new_thread_draft
            .as_ref()
            .is_some_and(|draft| draft.host_id == host_id)
        {
            self.remote_new_thread_draft = None;
        }
        self.remote_capabilities_cache
            .retain(|(h, _), _| h != host_id);
    }

    pub fn set_shared_workspaces(&mut self, workspaces: Vec<SharedWorkspaceRecord>) {
        self.shared_workspaces = workspaces;
    }

    pub fn shared_workspace_for_project(&self, project_id: &str) -> Option<&SharedWorkspaceRecord> {
        self.shared_workspaces
            .iter()
            .find(|ws| ws.project_id == project_id)
    }

    pub fn set_peer_server_listen_addr(&mut self, addr: Option<String>) {
        self.peer_server_listen_addr = addr;
    }

    pub fn set_peer_relay_url(&mut self, relay_url: Option<String>) {
        self.peer_relay_url = relay_url;
        if self.peer_relay_url.is_none() {
            self.peer_relay_connected = false;
            self.peer_relay_status_message = None;
        }
    }

    pub fn set_peer_relay_status(
        &mut self,
        relay_url: Option<String>,
        connected: bool,
        message: Option<String>,
    ) {
        if relay_url.is_some() {
            self.peer_relay_url = relay_url;
        }
        self.peer_relay_connected = connected;
        self.peer_relay_status_message = message;
    }

    pub fn set_peer_active_transport(&mut self, host_id: &str, transport: PeerTransportKind) {
        let entry = self
            .remote_host_states
            .entry(host_id.to_string())
            .or_default();
        entry.active_transport = Some(transport);
    }

    /// Returns the live observed transport kind for `peer` when available, otherwise falls back to
    /// inferring from configured endpoints / `relay_url` (`M7-03`).
    pub fn peer_transport_kind(&self, peer: &PairedPeerRecord) -> PeerTransportKind {
        self.remote_host_states
            .get(&peer.host_id)
            .and_then(|s| s.active_transport)
            .unwrap_or_else(|| infer_peer_transport_kind(peer))
    }

    pub fn peer_display_name(&self, host_id: &str) -> String {
        self.paired_peers
            .iter()
            .find(|p| p.host_id == host_id)
            .map(|p| p.display_name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| host_id.to_string())
    }

    pub fn peer_connection_status(&self, peer: &PairedPeerRecord) -> PeerConnectionStatus {
        if peer.revoked {
            return PeerConnectionStatus::Revoked;
        }
        self.remote_host_states
            .get(&peer.host_id)
            .map(|s| s.status)
            .unwrap_or(PeerConnectionStatus::Idle)
    }

    pub fn mark_remote_host_loading(&mut self, host_id: &str) {
        let entry = self
            .remote_host_states
            .entry(host_id.to_string())
            .or_default();
        entry.loading = true;
        entry.last_error = None;
        if entry.status != PeerConnectionStatus::Online {
            entry.status = PeerConnectionStatus::Reconnecting;
        }
    }

    pub fn mark_remote_host_offline(&mut self, host_id: &str, error: String) {
        let entry = self
            .remote_host_states
            .entry(host_id.to_string())
            .or_default();
        entry.loading = false;
        entry.status = PeerConnectionStatus::Offline;
        entry.last_error = Some(error);
    }

    pub fn apply_remote_host_threads_loaded(&mut self, page: RemoteHostThreadsPage) {
        let host_id = page.host_id.clone();
        for thread in &page.threads {
            self.cache_remote_summary_if_pinned(&host_id, thread);
        }
        let entry = self
            .remote_host_states
            .entry(page.host_id.clone())
            .or_default();
        let same_search = entry.search == page.search;
        let is_unfiltered = page.search.trim().is_empty();
        entry.loading = false;
        entry.status = PeerConnectionStatus::Online;
        entry.last_error = None;
        entry.search = page.search;
        if let Some(workspaces) = page.shared_workspaces {
            entry.shared_workspaces = workspaces;
        }
        if page.is_append {
            entry.next_cursor = page.next_cursor;
            entry.has_more = page.has_more;
            entry.has_appended_pages = true;
            for thread in page.threads {
                if let Some(existing) = entry
                    .threads
                    .iter_mut()
                    .find(|t| t.thread_id == thread.thread_id)
                {
                    *existing = thread;
                } else {
                    entry.threads.push(thread);
                }
            }
        } else if same_search && entry.has_appended_pages && page.has_more && !entry.threads.is_empty()
        {
            // Head refresh (cursor = None) after the user has explicitly paginated deeper: place
            // fresh head items first so newly created remote threads appear immediately at the top
            // and existing items update in place, while preserving already-expanded tail rows.
            // When the user has NOT loaded additional pages (`!has_appended_pages`), replace the
            // head slice directly so stale or archived hydrated ancestors are evicted cleanly.
            let fresh_ids: BTreeSet<String> = page
                .threads
                .iter()
                .map(|t| t.thread_id.clone())
                .collect();
            let preserved_tail: Vec<RemoteThreadSummary> = entry
                .threads
                .iter()
                .filter(|t| !fresh_ids.contains(&t.thread_id))
                .cloned()
                .collect();
            let mut merged = page.threads;
            merged.extend(preserved_tail);
            entry.threads = merged;
        } else {
            let fresh_ids: BTreeSet<String> = page
                .threads
                .iter()
                .map(|t| t.thread_id.clone())
                .collect();
            for t in &entry.threads {
                let key = (host_id.clone(), t.thread_id.clone());
                if !fresh_ids.contains(&t.thread_id)
                    && self.pinned_remote_thread_keys.contains(&key)
                {
                    self.pinned_remote_thread_cache
                        .entry(key)
                        .or_insert_with(|| t.clone());
                }
            }
            if is_unfiltered && !page.has_more {
                self.pinned_remote_thread_cache
                    .retain(|(h, tid), _| h != &host_id || fresh_ids.contains(tid));
            }
            let preserved_pinned: Vec<RemoteThreadSummary> = if is_unfiltered && page.has_more {
                self.pinned_remote_thread_cache
                    .iter()
                    .filter(|((h, tid), _)| {
                        h == &host_id
                            && !fresh_ids.contains(tid)
                            && self
                                .pinned_remote_thread_keys
                                .contains(&(h.clone(), tid.clone()))
                    })
                    .map(|(_, summary)| summary.clone())
                    .collect()
            } else {
                Vec::new()
            };
            let mut merged = page.threads;
            merged.extend(preserved_pinned);
            entry.threads = merged;
            entry.next_cursor = page.next_cursor;
            entry.has_more = page.has_more;
            entry.has_appended_pages = false;
        }

        // Keep currently opened remote thread header/run_state synced with refreshed host summary.
        if let Some(view) = self.active_remote_thread.as_mut()
            && view.host_id == host_id
            && let Some(fresh) = self
                .remote_host_states
                .get(&host_id)
                .and_then(|st| st.threads.iter().find(|t| t.thread_id == view.summary.thread_id))
        {
            view.summary.title = fresh.title.clone();
            view.summary.state = fresh.state.clone();
            view.summary.updated_label = fresh.updated_label.clone();
            view.summary.updated_at_ms = fresh.updated_at_ms;
            view.summary.pending_interaction_count = fresh.pending_interaction_count;
            view.summary.parent_thread_id = fresh.parent_thread_id.clone();
            view.summary.delegation_request_id = fresh.delegation_request_id.clone();
            view.summary.delegation_phase = fresh.delegation_phase;
            view.thread.title = fresh.title.clone();
            view.thread.state = fresh.state.clone();
            view.thread.updated_label = fresh.updated_label.clone();
            view.thread.updated_at_ms = fresh.updated_at_ms;
            view.thread.parent_thread_id = fresh.parent_thread_id.clone();
            view.thread.delegation_request_id = fresh.delegation_request_id.clone();
            view.thread.delegation_phase = fresh.delegation_phase;
        }
    }

    /// Merges synced pending approvals/questions from a remote host into sidebar inbox state (`V3-06`).
    pub fn apply_remote_host_pending_interactions_synced(
        &mut self,
        host_id: &str,
        is_append: bool,
        pending_interactions: Vec<RemotePendingInteraction>,
    ) {
        let entry = self
            .remote_host_states
            .entry(host_id.to_string())
            .or_default();
        if is_append {
            for incoming in pending_interactions {
                if let Some(existing) = entry.pending_interactions.iter_mut().find(|p| {
                    p.thread_id == incoming.thread_id && p.interaction_id == incoming.interaction_id
                }) {
                    *existing = incoming;
                } else {
                    entry.pending_interactions.push(incoming);
                }
            }
        } else {
            let loaded_thread_ids: BTreeSet<&str> = entry
                .threads
                .iter()
                .map(|t| t.thread_id.as_str())
                .collect();
            let preserved_tail: Vec<RemotePendingInteraction> = if entry.has_appended_pages {
                entry
                    .pending_interactions
                    .iter()
                    .filter(|p| {
                        loaded_thread_ids.contains(p.thread_id.as_str())
                            && !pending_interactions.iter().any(|fresh| {
                                fresh.thread_id == p.thread_id
                                    && fresh.interaction_id == p.interaction_id
                            })
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            let mut merged = pending_interactions;
            merged.extend(preserved_tail);
            entry.pending_interactions = merged;
        }
        // Keep per-thread `pending_interaction_count` aligned with synced pending list.
        let mut counts_by_thread: BTreeMap<String, usize> = BTreeMap::new();
        for p in &entry.pending_interactions {
            *counts_by_thread.entry(p.thread_id.clone()).or_insert(0) += 1;
        }
        for row in &mut entry.threads {
            if let Some(&count) = counts_by_thread.get(&row.thread_id) {
                row.pending_interaction_count = count;
            }
        }
    }

    /// Synchronizes a single remote thread's pending interaction list inside `remote_host_states`.
    fn sync_remote_host_pending_for_thread(
        &mut self,
        summary: &RemoteThreadSummary,
        pending: &[PendingInteractionRef],
    ) {
        let entry = self
            .remote_host_states
            .entry(summary.host_id.clone())
            .or_default();
        entry
            .pending_interactions
            .retain(|p| p.thread_id != summary.thread_id);
        for p in pending {
            entry.pending_interactions.push(RemotePendingInteraction {
                host_id: summary.host_id.clone(),
                shared_workspace_id: summary.shared_workspace_id.clone(),
                thread_id: summary.thread_id.clone(),
                thread_title: summary.title.clone(),
                harness: summary.harness,
                interaction_id: p.id.clone(),
                kind: p.kind,
                summary: p.summary.clone(),
                updated_at_ms: summary.updated_at_ms,
            });
        }
        if let Some(row) = entry
            .threads
            .iter_mut()
            .find(|t| t.thread_id == summary.thread_id)
        {
            row.pending_interaction_count = pending.len();
        }
    }

    /// Applies an idempotent `RemoteInteractionResolved` receipt to both the sidebar inbox and
    /// any currently open remote thread view (`V3-06`). Returns the transcript row index to
    /// remeasure when the resolved card belongs to the currently open remote thread.
    pub fn apply_remote_interaction_resolved(
        &mut self,
        host_id: &str,
        thread_id: &str,
        interaction_id: &str,
        resolution: Option<InteractionResolution>,
        state: ThreadRunState,
        pending_interactions: Vec<PendingInteractionRef>,
    ) -> Option<usize> {
        let summary_snapshot = if let Some(view) = self.active_remote_thread.as_ref()
            && view.host_id == host_id
            && view.summary.thread_id == thread_id
        {
            Some(view.summary.clone())
        } else {
            self.remote_host_states
                .get(host_id)
                .and_then(|st| st.threads.iter().find(|t| t.thread_id == thread_id))
                .cloned()
        };

        if let Some(entry) = self.remote_host_states.get_mut(host_id) {
            if let Some(row) = entry
                .threads
                .iter_mut()
                .find(|t| t.thread_id == thread_id)
            {
                row.state = state.clone();
                row.pending_interaction_count = pending_interactions.len();
            }
            if pending_interactions.is_empty() {
                entry
                    .pending_interactions
                    .retain(|p| p.thread_id != thread_id);
            } else if let Some(ref summary) = summary_snapshot {
                self.sync_remote_host_pending_for_thread(summary, &pending_interactions);
            } else {
                entry.pending_interactions.retain(|p| {
                    !(p.thread_id == thread_id && p.interaction_id == interaction_id)
                });
            }
        }

        if let Some(cached) = self
            .pinned_remote_thread_cache
            .get_mut(&(host_id.to_string(), thread_id.to_string()))
        {
            cached.state = state.clone();
            cached.pending_interaction_count = pending_interactions.len();
        }

        if self.focused_interaction_id.as_deref() == Some(interaction_id) {
            self.focused_interaction_id = None;
        }

        let view = self.active_remote_thread.as_mut()?;
        if view.host_id != host_id || view.summary.thread_id != thread_id {
            return None;
        }
        let mut found_idx = None;
        if let Some(res) = resolution {
            for entry in view.items_by_seq.values_mut().rev() {
                if let TranscriptItem::Interaction { card, .. } = &mut entry.item
                    && card.id == interaction_id
                {
                    card.resolution = Some(res.clone());
                    break;
                }
            }
            for (idx, item) in view.thread.transcript.iter_mut().enumerate().rev() {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.id == interaction_id
                {
                    card.resolution = Some(res.clone());
                    found_idx = Some(idx);
                    break;
                }
            }
        }
        view.summary.state = state.clone();
        view.thread.state = state;
        view.thread.pending_interactions = pending_interactions;
        view.summary.pending_interaction_count = view.thread.pending_interactions.len();
        found_idx
    }

    pub fn apply_remote_thread_opened(
        &mut self,
        host_id: String,
        summary: RemoteThreadSummary,
        snapshot: TranscriptPage,
        subscription_id: u64,
    ) {
        self.apply_remote_thread_opened_with_pending(
            host_id,
            summary,
            snapshot,
            Vec::new(),
            subscription_id,
        );
    }

    pub fn apply_remote_thread_opened_with_pending(
        &mut self,
        host_id: String,
        summary: RemoteThreadSummary,
        snapshot: TranscriptPage,
        pending_interactions: Vec<PendingInteractionRef>,
        subscription_id: u64,
    ) {
        let display_name = self.peer_display_name(&host_id);
        self.cache_remote_summary_if_pinned(&host_id, &summary);
        let entry = self.remote_host_states.entry(host_id.clone()).or_default();
        entry.status = PeerConnectionStatus::Online;
        entry.last_error = None;
        if let Some(existing) = entry
            .threads
            .iter_mut()
            .find(|t| t.thread_id == summary.thread_id)
        {
            *existing = summary.clone();
        }
        self.active_thread_id = None;
        self.remote_new_thread_draft = None;
        self.focused_interaction_id = None;
        if self.persistence_backed {
            self.evict_inactive_thread_caches(None);
        }
        let opened = ActiveRemoteThreadState::from_opened_with_pending(
            host_id,
            display_name,
            summary,
            snapshot,
            pending_interactions,
            subscription_id,
        );
        self.sync_remote_host_pending_for_thread(&opened.summary, &opened.thread.pending_interactions);
        self.active_remote_thread = Some(opened);
    }

    /// Fast-path streaming delta commit for the active remote thread (`WO-119B`).
    ///
    /// Mutates only the targeted transcript entry in `items_by_seq` and `thread.transcript`
    /// without cloning `summary`/`pending_interactions` or refreshing sidebar thread rows.
    pub fn apply_remote_thread_stream_delta(
        &mut self,
        host_id: &str,
        thread_id: &str,
        update: &RemoteThreadViewUpdate,
    ) -> Option<StreamApplyResult> {
        debug_assert!(matches!(
            update,
            RemoteThreadViewUpdate::StreamTextDelta { .. }
                | RemoteThreadViewUpdate::ReasoningDelta { .. }
                | RemoteThreadViewUpdate::ToolOutputDelta { .. }
        ));
        let view = self.active_remote_thread.as_mut()?;
        if view.host_id != host_id || view.summary.thread_id != thread_id {
            return None;
        }
        view.apply_update(update)
    }

    pub fn apply_remote_thread_updated(
        &mut self,
        host_id: &str,
        thread_id: &str,
        update: &RemoteThreadViewUpdate,
    ) -> Option<StreamApplyResult> {
        let view = self.active_remote_thread.as_mut()?;
        if view.host_id != host_id || view.summary.thread_id != thread_id {
            return None;
        }
        let res = view.apply_update(update);
        let summary_snapshot = view.summary.clone();
        let pending_list = view.thread.pending_interactions.clone();

        self.cache_remote_summary_if_pinned(host_id, &summary_snapshot);
        if let Some(host_state) = self.remote_host_states.get_mut(host_id)
            && let Some(row) = host_state
                .threads
                .iter_mut()
                .find(|t| t.thread_id == thread_id)
        {
            row.state = summary_snapshot.state.clone();
            row.title = summary_snapshot.title.clone();
            row.total_transcript_items = summary_snapshot.total_transcript_items;
            row.pending_interaction_count = summary_snapshot.pending_interaction_count;
        }
        match update {
            RemoteThreadViewUpdate::InteractionRequested { .. } => {
                self.sync_remote_host_pending_for_thread(&summary_snapshot, &pending_list);
            }
            RemoteThreadViewUpdate::InteractionResolved { interaction_id, .. } => {
                if self.focused_interaction_id.as_deref() == Some(interaction_id.as_str()) {
                    self.focused_interaction_id = None;
                }
                self.sync_remote_host_pending_for_thread(&summary_snapshot, &pending_list);
            }
            _ => {}
        }
        res
    }

    pub fn apply_remote_thread_resynced(
        &mut self,
        host_id: &str,
        thread_id: &str,
        items: Vec<SequencedTranscriptItem>,
        reason: RemoteResyncReason,
    ) -> bool {
        self.apply_remote_thread_resynced_with_meta(host_id, thread_id, items, None, None, reason)
    }

    pub fn apply_remote_thread_resynced_with_meta(
        &mut self,
        host_id: &str,
        thread_id: &str,
        items: Vec<SequencedTranscriptItem>,
        thread: Option<RemoteThreadSummary>,
        pending_interactions: Option<Vec<PendingInteractionRef>>,
        reason: RemoteResyncReason,
    ) -> bool {
        let Some(view) = self.active_remote_thread.as_mut() else {
            return false;
        };
        if view.host_id != host_id || view.summary.thread_id != thread_id {
            return false;
        }
        view.apply_resync_with_meta(items, thread, pending_interactions, reason);
        let summary_snapshot = view.summary.clone();
        let pending_list = view.thread.pending_interactions.clone();
        self.cache_remote_summary_if_pinned(host_id, &summary_snapshot);
        if let Some(host_state) = self.remote_host_states.get_mut(host_id) {
            host_state.status = PeerConnectionStatus::Online;
            host_state.last_error = None;
            if let Some(row) = host_state
                .threads
                .iter_mut()
                .find(|t| t.thread_id == thread_id)
            {
                *row = summary_snapshot.clone();
            }
        }
        self.sync_remote_host_pending_for_thread(&summary_snapshot, &pending_list);
        true
    }

    pub fn apply_remote_thread_closed(&mut self, host_id: &str, thread_id: &str) -> bool {
        if self
            .active_remote_thread
            .as_ref()
            .is_some_and(|v| v.host_id == host_id && v.summary.thread_id == thread_id)
        {
            self.active_remote_thread = None;
            return true;
        }
        false
    }

    pub fn close_active_remote_thread(&mut self) -> bool {
        self.active_remote_thread.take().is_some()
    }

    /// Enters remote new-thread draft mode targeting `(host_id, shared_workspace_id)` without
    /// touching local workspace selection or local default harness/model/thinking preferences (`WO-119C-1`).
    pub fn start_remote_new_thread_draft(
        &mut self,
        host_id: String,
        shared_workspace_id: String,
        workspace_name: Option<String>,
    ) {
        let host_display_name = self.peer_display_name(&host_id);
        let resolved_ws_name = workspace_name
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.remote_host_states
                    .get(&host_id)
                    .and_then(|hs| {
                        hs.shared_workspaces
                            .iter()
                            .find(|sw| sw.shared_workspace_id == shared_workspace_id)
                            .map(|sw| sw.name.clone())
                    })
            })
            .unwrap_or_else(|| shared_workspace_id.clone());
        let (harness, model_id) =
            if let Some(caps) = self.remote_capabilities_for(&host_id, Some(&shared_workspace_id)) {
                let h = caps
                    .harnesses
                    .first()
                    .copied()
                    .unwrap_or(HarnessKind::Codex);
                let m = caps
                    .models_by_harness
                    .get(&h)
                    .and_then(|list| list.first())
                    .cloned();
                (h, m)
            } else {
                (HarnessKind::Codex, None)
            };

        self.active_thread_id = None;
        self.active_remote_thread = None;
        self.viewing_archived_thread = None;
        self.focused_interaction_id = None;
        self.active_search_jump = None;
        self.remote_new_thread_draft = Some(RemoteNewThreadDraft {
            host_id,
            host_display_name,
            shared_workspace_id,
            workspace_name: resolved_ws_name,
            harness,
            model_id,
            thinking_level: ThinkingLevel::High,
        });
        if self.persistence_backed {
            self.evict_inactive_thread_caches(None);
        }
    }

    pub fn clear_remote_new_thread_draft(&mut self) -> bool {
        self.remote_new_thread_draft.take().is_some()
    }

    /// Applies sanitized confirmed file changes loaded from `list_changes` onto the matching
    /// active remote thread view without ever touching local disk (`WO-119C-2`).
    pub fn apply_remote_thread_changes_loaded(
        &mut self,
        host_id: &str,
        thread_id: &str,
        changes: Vec<RemoteChangeSummary>,
    ) -> bool {
        let Some(view) = self.active_remote_thread.as_mut() else {
            return false;
        };
        if view.host_id != host_id || view.summary.thread_id != thread_id {
            return false;
        }
        view.thread.turn_changes = changes
            .iter()
            .map(RemoteChangeSummary::to_unified_diff_file)
            .collect();
        true
    }

    /// Updates a remote thread's effective `model_id` / `thinking_level` in `active_remote_thread`,
    /// sidebar cache, and pinned cache without touching local defaults (`WO-119C-1`).
    pub fn apply_remote_thread_config_updated(
        &mut self,
        host_id: &str,
        thread_id: &str,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    ) -> bool {
        let mut updated = false;
        if let Some(view) = self.active_remote_thread.as_mut()
            && view.host_id == host_id
            && view.summary.thread_id == thread_id
        {
            view.summary.model_id = model_id.clone();
            view.summary.thinking_level = thinking_level;
            view.thread.model_id = model_id.clone();
            view.thread.thinking_level = thinking_level;
            updated = true;
        }
        if let Some(host_state) = self.remote_host_states.get_mut(host_id)
            && let Some(row) = host_state
                .threads
                .iter_mut()
                .find(|t| t.thread_id == thread_id)
        {
            row.model_id = model_id.clone();
            row.thinking_level = thinking_level;
            updated = true;
        }
        if let Some(cached) = self
            .pinned_remote_thread_cache
            .get_mut(&(host_id.to_string(), thread_id.to_string()))
        {
            cached.model_id = model_id;
            cached.thinking_level = thinking_level;
            updated = true;
        }
        updated
    }

    /// Records caller-scoped effective capabilities from a remote paired host and aligns any
    /// matching remote new-thread draft to permitted harness/model options (`WO-119C-1`).
    pub fn apply_remote_capabilities_loaded(&mut self, caps: RemoteCapabilitiesResponse) {
        let key_sw = caps.shared_workspace_id.clone().unwrap_or_default();
        self.remote_capabilities_cache
            .insert((caps.host_id.clone(), key_sw.clone()), caps.clone());
        if !key_sw.is_empty() {
            self.remote_capabilities_cache
                .entry((caps.host_id.clone(), String::new()))
                .or_insert_with(|| caps.clone());
        }
        if let Some(draft) = self.remote_new_thread_draft.as_mut()
            && draft.host_id == caps.host_id
            && (key_sw.is_empty() || draft.shared_workspace_id == key_sw)
        {
            if !caps.harnesses.is_empty() && !caps.harnesses.contains(&draft.harness) {
                draft.harness = caps.harnesses[0];
                draft.model_id = None;
            }
            if let Some(allowed) = caps.models_by_harness.get(&draft.harness)
                && !allowed.is_empty()
            {
                let cur_ok = draft
                    .model_id
                    .as_deref()
                    .is_some_and(|m| allowed.iter().any(|a| a == m));
                if !cur_ok {
                    draft.model_id = Some(allowed[0].clone());
                }
            }
        }
    }

    pub fn extract_cached_remote_excerpt(
        &self,
        reference: &ThreadReference,
        max_bytes: usize,
    ) -> Option<(String, Option<i64>, bool)> {
        let host_id = reference.host_id.as_deref()?.trim();
        let view = self.active_remote_thread.as_ref()?;
        if view.host_id == host_id && view.summary.thread_id == reference.thread_id {
            view.extract_cached_excerpt(max_bytes)
        } else {
            None
        }
    }

    /// Returns the effective [`LifecycleMode`] derived from `background_host_mode` (`M5-04`).
    pub fn lifecycle_mode(&self) -> LifecycleMode {
        LifecycleMode::from_background_host_mode(self.background_host_mode)
    }

    /// Updates the in-memory `background_host_mode` flag after persistence confirmation (`M5-04`).
    pub fn set_background_host_mode(&mut self, enabled: bool) {
        self.background_host_mode = enabled;
    }

    /// Synchronizes the set of user-pinned local thread IDs from `UiPreferences` so pagination and
    /// search resets never drop pinned older sessions (`WO-018`).
    pub fn set_pinned_sidebar_thread_ids(&mut self, ids: BTreeSet<String>) {
        self.pinned_sidebar_thread_ids = ids;
        let allowed = self.collect_pinned_with_resident_descendants();
        self.hydrated_pinned_thread_ids
            .retain(|id| allowed.contains(id));
    }

    fn cache_remote_summary_if_pinned(&mut self, host_id: &str, summary: &RemoteThreadSummary) {
        let key = (host_id.to_string(), summary.thread_id.clone());
        if self.pinned_remote_thread_keys.contains(&key) {
            self.pinned_remote_thread_cache.insert(key, summary.clone());
        }
    }

    /// Synchronizes the set of user-pinned remote `(host_id, thread_id)` keys (`WO-018`),
    /// caching any currently resident remote summaries and evicting unpinned cache entries.
    pub fn set_pinned_remote_thread_keys(&mut self, keys: BTreeSet<(String, String)>) {
        self.pinned_remote_thread_keys = keys;
        self.pinned_remote_thread_cache
            .retain(|k, _| self.pinned_remote_thread_keys.contains(k));
        for (host_id, thread_id) in &self.pinned_remote_thread_keys {
            let key = (host_id.clone(), thread_id.clone());
            if let Some(summary) = self
                .remote_host_states
                .get(host_id)
                .and_then(|st| st.threads.iter().find(|t| t.thread_id == *thread_id))
            {
                self.pinned_remote_thread_cache.insert(key, summary.clone());
            } else if let Some(view) = self.active_remote_thread.as_ref()
                && view.host_id == *host_id
                && view.summary.thread_id == *thread_id
            {
                self.pinned_remote_thread_cache
                    .insert(key, view.summary.clone());
            }
        }
    }

    /// Synchronizes local thread IDs currently open in persisted top session tabs (`WO-026` / `R-031`)
    /// so page-0 search/filter refreshes never evict hydrated cross-page tab roots or their active children.
    pub fn set_session_tab_local_thread_ids(&mut self, ids: BTreeSet<String>) {
        self.session_tab_thread_ids = ids;
    }

    fn collect_with_resident_descendants(&self, roots: &BTreeSet<String>) -> BTreeSet<String> {
        let mut allowed = roots.clone();
        if allowed.is_empty() {
            return allowed;
        }
        let mut changed = true;
        while changed {
            changed = false;
            for thread in &self.threads {
                if !allowed.contains(&thread.id)
                    && thread
                        .parent_thread_id
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|pid| allowed.contains(pid))
                {
                    allowed.insert(thread.id.clone());
                    changed = true;
                }
            }
        }
        allowed
    }

    fn collect_pinned_with_resident_descendants(&self) -> BTreeSet<String> {
        self.collect_with_resident_descendants(&self.pinned_sidebar_thread_ids)
    }

    fn collect_session_tab_with_resident_descendants(&self) -> BTreeSet<String> {
        self.collect_with_resident_descendants(&self.session_tab_thread_ids)
    }

    /// Returns `true` when a delegation phase is settled/interrupted and would normally block
    /// stale cold-start `Running` snapshots from showing as active (`WO-065`, `WO-094`).
    pub fn is_settled_delegation_phase(phase: DelegationPhase) -> bool {
        phase.is_terminal() || phase == DelegationPhase::UnknownDispatch
    }

    /// Resolves the in-memory `delegation_phase` for `thread_id`, masking immutable settled phases
    /// once a delegated child thread has been reawakened for a follow-up turn in this live session
    /// (`WO-094`).
    pub fn effective_delegation_phase(
        &self,
        thread_id: &str,
        phase: Option<DelegationPhase>,
    ) -> Option<DelegationPhase> {
        match phase {
            Some(p)
                if Self::is_settled_delegation_phase(p)
                    && self.reawakened_delegation_thread_ids.contains(thread_id) =>
            {
                None
            }
            other => other,
        }
    }

    fn normalize_refreshed_delegation_phase(
        &mut self,
        thread_id: &str,
        phase: Option<DelegationPhase>,
    ) -> Option<DelegationPhase> {
        match phase {
            Some(p) if !Self::is_settled_delegation_phase(p) => {
                self.reawakened_delegation_thread_ids.remove(thread_id);
                Some(p)
            }
            other => self.effective_delegation_phase(thread_id, other),
        }
    }

    /// Merges lightweight summaries hydrated by `UiCommand::HydratePinnedThreads` for pinned local
    /// threads (and their active descendants) that fell outside page 0 of SQLite pagination (`WO-018`).
    pub fn apply_hydrated_pinned_threads(&mut self, threads: Vec<ThreadSummary>) {
        if threads.is_empty() {
            return;
        }
        let mut newly_hydrated_ids: Vec<String> = Vec::new();
        for mut summary in threads {
            if self.is_thread_archived(&summary.id) {
                continue;
            }
            let id = summary.id.clone();
            summary.delegation_phase =
                self.normalize_refreshed_delegation_phase(&id, summary.delegation_phase);
            self.hydrate_agy_mode_from_summary(&summary);
            self.hydrated_pinned_thread_ids.insert(id.clone());
            newly_hydrated_ids.push(id.clone());
            if let Some(existing) = self.threads.iter_mut().find(|t| t.id == id) {
                let keep_loaded = self.active_thread_id.as_deref() == Some(id.as_str())
                    && existing.transcript_loaded;
                existing.workspace_id = summary.workspace_id;
                existing.title = summary.title;
                existing.harness = summary.harness;
                existing.native_session_id = summary.native_session_id;
                existing.model_id = summary.model_id;
                existing.thinking_level = summary.thinking_level;
                existing.state = summary.state;
                existing.updated_label = summary.updated_label;
                existing.updated_at_ms = summary.updated_at_ms;
                existing.turn_metrics = summary.turn_metrics;
                existing.pending_interactions = summary.pending_interactions;
                existing.total_transcript_items = summary.total_transcript_items;
                existing.has_unread_changes = summary.has_unread_changes;
                existing.parent_thread_id = summary.parent_thread_id;
                existing.delegation_request_id = summary.delegation_request_id;
                existing.delegation_phase = summary.delegation_phase;
                if summary.permission_mode.is_some() {
                    existing.permission_mode = summary.permission_mode;
                }
                if !keep_loaded {
                    existing.has_older_history = summary.has_older_history;
                }
            } else {
                self.threads.push(summary);
            }
        }

        // Retain only hydrated entries that still belong to an active pinned root or its descendants.
        let allowed = self.collect_pinned_with_resident_descendants();
        self.hydrated_pinned_thread_ids
            .retain(|id| allowed.contains(id));

        self.threads
            .sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms).then_with(|| a.id.cmp(&b.id)));

        if self.sqlite_search_result_ids.is_some()
            && self.filter.search_query.trim().is_empty()
        {
            let inbox_only = self.filter.inbox_only;
            let to_append: Vec<String> = newly_hydrated_ids
                .into_iter()
                .filter(|tid| {
                    allowed.contains(tid)
                        && !self.is_thread_archived(tid)
                        && (!inbox_only
                            || self
                                .threads
                                .iter()
                                .find(|t| t.id == *tid)
                                .is_some_and(ThreadSummary::has_pending_interactions))
                })
                .collect();
            if let Some(ref mut result_ids) = self.sqlite_search_result_ids {
                for tid in to_append {
                    if !result_ids.iter().any(|existing| existing == &tid) {
                        result_ids.push(tid);
                    }
                }
            }
        }
    }

    /// Applies one page of SQLite thread title/inbox search results without discarding the
    /// currently open thread's resident transcript.
    pub fn apply_search_page(&mut self, page: ThreadSearchPage, append: bool) {
        let mut next_ids = if append {
            self.sqlite_search_result_ids.clone().unwrap_or_default()
        } else {
            Vec::with_capacity(page.threads.len())
        };

        for mut summary in page.threads {
            let id = summary.id.clone();
            summary.delegation_phase =
                self.normalize_refreshed_delegation_phase(&id, summary.delegation_phase);
            self.hydrate_agy_mode_from_summary(&summary);
            if !next_ids.contains(&id) {
                next_ids.push(id.clone());
            }
            if let Some(existing) = self.threads.iter_mut().find(|t| t.id == id) {
                let keep_loaded = self.active_thread_id.as_deref() == Some(id.as_str())
                    && existing.transcript_loaded;
                existing.workspace_id = summary.workspace_id;
                existing.title = summary.title;
                existing.harness = summary.harness;
                existing.native_session_id = summary.native_session_id;
                existing.model_id = summary.model_id;
                existing.thinking_level = summary.thinking_level;
                existing.state = summary.state;
                existing.updated_label = summary.updated_label;
                existing.updated_at_ms = summary.updated_at_ms;
                existing.turn_metrics = summary.turn_metrics;
                existing.pending_interactions = summary.pending_interactions;
                existing.total_transcript_items = summary.total_transcript_items;
                existing.has_unread_changes = summary.has_unread_changes;
                existing.parent_thread_id = summary.parent_thread_id;
                existing.delegation_request_id = summary.delegation_request_id;
                existing.delegation_phase = summary.delegation_phase;
                if summary.permission_mode.is_some() {
                    existing.permission_mode = summary.permission_mode;
                }
                if !keep_loaded {
                    existing.has_older_history = summary.has_older_history;
                }
            } else {
                self.threads.push(summary);
            }
        }

        // Prune stale inactive index rows that are no longer in the current search result set
        // when starting a fresh page-0 query (preserving the active thread, any pending
        // optimistic local placeholder thread, pinned sidebar threads, open top session tabs,
        // and recently imported threads).
        let preserve_imported = !append && page.query.trim().is_empty() && !page.inbox_only;
        let pinned_keep = self.collect_pinned_with_resident_descendants();
        let session_tab_keep = self.collect_session_tab_with_resident_descendants();
        if !append {
            let active_id = self.active_thread_id.clone();
            let keep_set: BTreeSet<&str> = next_ids.iter().map(String::as_str).collect();
            self.threads.retain(|t| {
                keep_set.contains(t.id.as_str())
                    || active_id.as_deref() == Some(t.id.as_str())
                    || Self::is_optimistic_thread_id(&t.id)
                    || pinned_keep.contains(&t.id)
                    || self.hydrated_pinned_thread_ids.contains(&t.id)
                    || session_tab_keep.contains(&t.id)
                    || (preserve_imported && self.pinned_imported_thread_ids.contains(&t.id))
            });
        }
        if preserve_imported {
            for pinned_id in &self.pinned_imported_thread_ids {
                if self.threads.iter().any(|t| t.id == *pinned_id)
                    && !self.is_thread_archived(pinned_id)
                    && !next_ids.iter().any(|id| id == pinned_id)
                {
                    next_ids.push(pinned_id.clone());
                }
            }
            for pinned_id in pinned_keep.iter().chain(self.hydrated_pinned_thread_ids.iter()) {
                if self.threads.iter().any(|t| t.id == *pinned_id)
                    && !self.is_thread_archived(pinned_id)
                    && !next_ids.iter().any(|id| id == pinned_id)
                {
                    next_ids.push(pinned_id.clone());
                }
            }
            if let Some(ref active_id) = self.active_thread_id
                && self.threads.iter().any(|t| t.id == *active_id)
                && !self.is_thread_archived(active_id)
                && !next_ids.iter().any(|id| id == active_id)
            {
                next_ids.push(active_id.clone());
            }
        } else if !append && page.query.trim().is_empty() && page.inbox_only {
            for pinned_id in pinned_keep.iter().chain(self.hydrated_pinned_thread_ids.iter()) {
                if self
                    .threads
                    .iter()
                    .any(|t| t.id == *pinned_id && t.has_pending_interactions())
                    && !self.is_thread_archived(pinned_id)
                    && !next_ids.iter().any(|id| id == pinned_id)
                {
                    next_ids.push(pinned_id.clone());
                }
            }
        }

        if !append {
            self.search_results_by_thread.clear();
        }
        if !page.query.trim().is_empty() {
            for result in page.results {
                self.search_results_by_thread
                    .insert(result.thread_id.clone(), result);
            }
        } else {
            self.search_results_by_thread.clear();
        }

        self.threads
            .sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms).then_with(|| a.id.cmp(&b.id)));
        self.sqlite_search_result_ids = Some(next_ids);
        self.search_page = page.page;
        self.search_total_matches = page.total_matches;
        self.search_has_more = page.has_more;
    }

    /// Applies an opened/registered workspace returned by `CoreRuntime`.
    pub fn apply_workspace_opened(
        &mut self,
        project: WorkspaceProject,
        all_projects: Vec<WorkspaceProject>,
    ) {
        self.workspaces = all_projects;
        self.active_workspace_id = project.id;
        self.remote_new_thread_draft = None;
    }

    /// Applies workspace removal after all threads were migrated to `ws-uncategorized` (`WO-118`).
    pub fn apply_workspace_removed(
        &mut self,
        removed_project_id: &str,
        projects: Vec<WorkspaceProject>,
        shared_workspaces: Vec<crate::peer::SharedWorkspaceRecord>,
    ) {
        self.workspaces = projects;
        self.shared_workspaces = shared_workspaces;
        for thread in &mut self.threads {
            if thread.workspace_id == removed_project_id {
                thread.workspace_id = UNCATEGORIZED_WORKSPACE_ID.to_string();
            }
        }
        for rec in &mut self.archived_threads {
            if rec.thread.workspace_id == removed_project_id {
                rec.thread.workspace_id = UNCATEGORIZED_WORKSPACE_ID.to_string();
                rec.workspace_name = UNCATEGORIZED_WORKSPACE_NAME.to_string();
            }
        }
        if let Some(ref mut viewing) = self.viewing_archived_thread
            && viewing.workspace_id == removed_project_id
        {
            viewing.workspace_id = UNCATEGORIZED_WORKSPACE_ID.to_string();
        }
        if self.active_workspace_id == removed_project_id {
            if self
                .workspaces
                .iter()
                .any(|w| is_uncategorized_workspace_id(&w.id))
            {
                self.active_workspace_id = UNCATEGORIZED_WORKSPACE_ID.to_string();
            } else {
                self.active_workspace_id = self
                    .workspaces
                    .first()
                    .map(|w| w.id.clone())
                    .unwrap_or_default();
            }
        }
    }

    /// Merges newly imported local sessions and refreshed workspaces into the sidebar model,
    /// immediately exposing new threads in persistence-backed sidebar search views when no
    /// restrictive sidebar filter is active.
    pub fn apply_local_sessions_imported(
        &mut self,
        workspaces: Vec<WorkspaceProject>,
        imported_threads: Vec<ThreadSummary>,
    ) {
        if !workspaces.is_empty() {
            self.workspaces = workspaces;
            if self.active_workspace_id.is_empty()
                || !self
                    .workspaces
                    .iter()
                    .any(|w| w.id == self.active_workspace_id)
            {
                if let Some(first) = self.workspaces.first() {
                    self.active_workspace_id = first.id.clone();
                }
            }
        }
        let no_active_sidebar_filter =
            self.filter.search_query.trim().is_empty() && !self.filter.inbox_only;
        for thread in imported_threads {
            let tid = thread.id.clone();
            self.pinned_imported_thread_ids.insert(tid.clone());
            if let Some(existing) = self.threads.iter_mut().find(|t| t.id == tid) {
                *existing = thread;
            } else {
                self.threads.push(thread);
            }
            if no_active_sidebar_filter
                && let Some(ref mut ids) = self.sqlite_search_result_ids
                && !ids.iter().any(|id| id == &tid)
            {
                ids.insert(0, tid);
                self.search_total_matches = self.search_total_matches.saturating_add(1);
            }
        }
        self.threads.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        if no_active_sidebar_filter && let Some(ref mut ids) = self.sqlite_search_result_ids {
            let order: BTreeMap<&str, usize> = self
                .threads
                .iter()
                .enumerate()
                .map(|(ix, t)| (t.id.as_str(), ix))
                .collect();
            ids.sort_by_key(|id| order.get(id.as_str()).copied().unwrap_or(usize::MAX));
        }
    }

    /// Applies a newly selected thread's SQLite tail page, evicting all inactive thread caches first.
    pub fn apply_thread_tail_page(
        &mut self,
        mut thread_meta: ThreadSummary,
        tail_page: TranscriptPage,
        draft: Option<DraftPayload>,
    ) -> CacheEvictionStats {
        let thread_id = thread_meta.id.clone();
        thread_meta.delegation_phase =
            self.normalize_refreshed_delegation_phase(&thread_id, thread_meta.delegation_phase);
        let eviction = self.evict_inactive_thread_caches(Some(&thread_id));

        self.active_thread_item_seqs.clear();
        for seq_item in &tail_page.items {
            self.active_thread_item_seqs
                .insert(seq_item.item.id().to_string(), seq_item.item_seq);
        }
        thread_meta.transcript = tail_page.items.into_iter().map(|s| s.item).collect();
        thread_meta.archived_history_pages.clear();
        thread_meta.total_transcript_items = tail_page.total_items;
        thread_meta.earliest_loaded_seq = tail_page.earliest_seq;
        thread_meta.latest_loaded_seq = tail_page.latest_seq;
        thread_meta.has_older_history = tail_page.has_more;
        thread_meta.has_newer_history = tail_page.has_newer;
        thread_meta.transcript_loaded = true;

        let thread_harness = thread_meta.harness;
        let saved_model_id = thread_meta.model_id.clone();
        let saved_thinking = thread_meta.thinking_level;
        let workspace_id = thread_meta.workspace_id.clone();
        self.hydrate_agy_mode_from_summary(&thread_meta);
        if thread_meta.permission_mode.is_none()
            && thread_harness == HarnessKind::Agy
            && let Some(live_mode) = self.agy_session_modes.get(&thread_id)
        {
            thread_meta.permission_mode = Some(live_mode.clone());
        }

        for meta in tail_page.payload_blobs {
            self.payload_blob_metas.insert(meta.item_id.clone(), meta);
        }

        let is_archived = self.is_thread_archived(&thread_id);
        if is_archived {
            self.viewing_archived_thread = Some(thread_meta);
        } else {
            self.viewing_archived_thread = None;
            if let Some(existing) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                *existing = thread_meta;
            } else {
                self.threads.insert(0, thread_meta);
            }
        }

        self.active_workspace_id = workspace_id;
        self.active_thread_id = Some(thread_id.clone());
        self.ensure_composer_matches_harness(
            thread_harness,
            saved_model_id.as_deref(),
            saved_thinking,
        );
        self.hydrate_draft_from_db(Some(&thread_id), draft);

        eviction
    }

    /// Prepends an older SQLite transcript page (loaded via `before_seq`) into `thread_id`.
    ///
    /// Returns the number of newly prepended items.
    pub fn apply_older_transcript_page(&mut self, page: TranscriptPage) -> usize {
        let thread = if let Some(pos) = self.threads.iter().position(|t| t.id == page.thread_id) {
            &mut self.threads[pos]
        } else if let Some(ref mut archived) = self.viewing_archived_thread
            && archived.id == page.thread_id
        {
            archived
        } else {
            return 0;
        };
        let existing_ids: BTreeSet<String> = thread
            .transcript
            .iter()
            .map(|item| item.id().to_string())
            .collect();
        let is_active = self.active_thread_id.as_deref() == Some(page.thread_id.as_str());
        if is_active {
            for seq_item in &page.items {
                self.active_thread_item_seqs
                    .insert(seq_item.item.id().to_string(), seq_item.item_seq);
            }
        }
        let older_items: Vec<TranscriptItem> = page
            .items
            .into_iter()
            .map(|s| s.item)
            .filter(|item| !existing_ids.contains(item.id()))
            .collect();
        let count = older_items.len();
        if count > 0 {
            thread.transcript.splice(0..0, older_items);
        }
        if let Some(seq) = page.earliest_seq {
            thread.earliest_loaded_seq = Some(
                thread
                    .earliest_loaded_seq
                    .map_or(seq, |prev| prev.min(seq)),
            );
        }
        if thread.latest_loaded_seq.is_none() {
            thread.latest_loaded_seq = page.latest_seq;
        }
        thread.total_transcript_items = page.total_items;
        thread.has_older_history = page.has_more;

        for meta in page.payload_blobs {
            self.payload_blob_metas.insert(meta.item_id.clone(), meta);
        }
        count
    }

    /// Appends a newer SQLite transcript page (loaded via `after_seq`) into `thread_id` (`WO-115`).
    ///
    /// Returns the number of newly appended items.
    pub fn apply_newer_transcript_page(&mut self, page: TranscriptPage) -> usize {
        let thread = if let Some(pos) = self.threads.iter().position(|t| t.id == page.thread_id) {
            &mut self.threads[pos]
        } else if let Some(ref mut archived) = self.viewing_archived_thread
            && archived.id == page.thread_id
        {
            archived
        } else {
            return 0;
        };
        let existing_ids: BTreeSet<String> = thread
            .transcript
            .iter()
            .map(|item| item.id().to_string())
            .collect();
        let is_active = self.active_thread_id.as_deref() == Some(page.thread_id.as_str());
        if is_active {
            for seq_item in &page.items {
                self.active_thread_item_seqs
                    .insert(seq_item.item.id().to_string(), seq_item.item_seq);
            }
        }
        let newer_items: Vec<TranscriptItem> = page
            .items
            .into_iter()
            .map(|s| s.item)
            .filter(|item| !existing_ids.contains(item.id()))
            .collect();
        let count = newer_items.len();
        if count > 0 {
            thread.transcript.extend(newer_items);
        }
        if let Some(seq) = page.earliest_seq
            && thread.earliest_loaded_seq.is_none()
        {
            thread.earliest_loaded_seq = Some(seq);
        }
        if let Some(seq) = page.latest_seq {
            thread.latest_loaded_seq = Some(
                thread
                    .latest_loaded_seq
                    .map_or(seq, |prev| prev.max(seq)),
            );
        }
        thread.total_transcript_items = page.total_items.max(thread.transcript.len());
        thread.has_newer_history = page.has_newer;

        for meta in page.payload_blobs {
            self.payload_blob_metas.insert(meta.item_id.clone(), meta);
        }
        count
    }

    /// Caches an on-demand [`PayloadSlice`] and injects its text/Diff into the matching resident
    /// tool call card if loaded, returning the transcript row index to remeasure.
    pub fn apply_payload_slice(&mut self, slice: PayloadSlice) -> Option<usize> {
        let thread_id = slice.thread_id.clone();
        let item_id = slice.item_id.clone();
        let mut remeasure_idx = None;

        if let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            for (idx, item) in thread.transcript.iter_mut().enumerate() {
                if let TranscriptItem::ToolCall(record) = item
                    && record.id == item_id
                {
                    record.apply_payload_slice(&slice);
                    remeasure_idx = Some(idx);
                    break;
                }
            }
        }

        self.payload_slices.insert(item_id, slice);
        remeasure_idx
    }

    /// Prefix used for 0ms client-side optimistic placeholder threads before `CoreRuntime`
    /// returns the persisted `thread.id` (`WO-033`).
    pub const OPTIMISTIC_THREAD_ID_PREFIX: &'static str = "pending-new-";

    /// Returns `true` if `thread_id` is an optimistic local placeholder awaiting `CoreRuntime`
    /// confirmation.
    pub fn is_optimistic_thread_id(thread_id: &str) -> bool {
        thread_id.starts_with(Self::OPTIMISTIC_THREAD_ID_PREFIX)
    }

    /// Inserts an immediate 0ms optimistic placeholder thread for an empty-state local submission,
    /// activates it, renders the user's message (with attached reference chips) + processing state,
    /// and clears the empty-state draft without mutating `draft_version` past the submitted version
    /// (`WO-033`).
    pub fn begin_optimistic_new_thread(
        &mut self,
        raw_content: &str,
        references: Vec<ThreadReference>,
    ) -> Option<String> {
        self.begin_optimistic_new_thread_with_images(raw_content, references, Vec::new())
    }

    /// Inserts an immediate 0ms optimistic placeholder thread for an empty-state local submission
    /// supporting text and/or attached local images (`WO-033`/`V3-14`).
    pub fn begin_optimistic_new_thread_with_images(
        &mut self,
        raw_content: &str,
        references: Vec<ThreadReference>,
        images: Vec<ImageAttachment>,
    ) -> Option<String> {
        self.begin_optimistic_new_thread_with_media(raw_content, references, Vec::new(), images)
    }

    /// Inserts an immediate 0ms optimistic placeholder thread for an empty-state local submission
    /// supporting text, inline annotations, and/or attached local images (`WO-033`/`V3-14`/`WO-134`).
    pub fn begin_optimistic_new_thread_with_media(
        &mut self,
        raw_content: &str,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<ImageAttachment>,
    ) -> Option<String> {
        let content = raw_content.trim();
        if content.is_empty() && annotations.is_empty() && images.is_empty() {
            return None;
        }
        let temp_id = format!("{}{}", Self::OPTIMISTIC_THREAD_ID_PREFIX, self.next_thread_seq);
        self.next_thread_seq += 1;
        let harness = self.selected_new_thread_harness;
        let now_ms = crate::store::unix_epoch_ms();
        let title_source = if !content.is_empty() {
            content.to_string()
        } else if !annotations.is_empty() {
            annotations
                .first()
                .map(|ann| {
                    let note = ann.note.trim();
                    if !note.is_empty() {
                        note.to_string()
                    } else if !ann.quote.trim().is_empty() {
                        ann.quote.trim().to_string()
                    } else {
                        "批注".to_string()
                    }
                })
                .unwrap_or_else(|| "批注".to_string())
        } else if images.len() == 1 {
            format!("截图 · {}", images[0].display_name())
        } else {
            format!("截图（{} 张图片）", images.len())
        };
        let optimistic = ThreadSummary {
            id: temp_id.clone(),
            workspace_id: self.active_workspace_id.clone(),
            title: derive_thread_title(&title_source),
            harness,
            native_session_id: None,
            model_id: Some(self.selected_model_id.clone()),
            thinking_level: Some(self.thinking_level),
            state: ThreadRunState::Running {
                action_summary: "正在创建会话，处理中…".into(),
            },
            updated_label: "刚刚".into(),
            updated_at_ms: now_ms,
            turn_metrics: TurnMetrics {
                elapsed_secs: Some(0),
                context_used_tokens: None,
                context_window_tokens: None,
            },
            pending_interactions: Vec::new(),
            transcript: vec![TranscriptItem::user_with_media(
                format!("{temp_id}-msg-1"),
                content,
                {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as i64);
                    crate::store::format_transcript_timestamp_label(now_ms, now_ms)
                },
                references,
                annotations,
                images,
            )],
            archived_history_pages: Vec::new(),
            total_transcript_items: 1,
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

        if self.persistence_backed {
            self.evict_inactive_thread_caches(None);
        }
        self.threads.insert(0, optimistic);
        if let Some(ref mut ids) = self.sqlite_search_result_ids {
            ids.retain(|id| id != &temp_id);
            ids.insert(0, temp_id.clone());
        }
        self.active_thread_id = Some(temp_id.clone());
        self.focused_interaction_id = None;
        self.filter.inbox_only = false;
        self.nav_tab = SidebarNavTab::Threads;

        let empty_ver = self.draft_version_for(None);
        self.clear_draft_if_version_matches(None, empty_ver);

        Some(temp_id)
    }

    /// Seamlessly replaces `temp_thread_id` in-place with the persisted `thread_meta` and
    /// `user_item` returned by `CoreRuntime` for a `SubmitOrigin::User` submission (`WO-033`).
    ///
    /// Background origins (`Delegation` / `WatchWake`) are strictly routed to
    /// [`Self::apply_prompt_submitted`] and NEVER touch `temp_thread_id`.
    pub fn commit_optimistic_new_thread(
        &mut self,
        temp_thread_id: &str,
        mut thread_meta: ThreadSummary,
        user_item: SequencedTranscriptItem,
        origin: &SubmitOrigin,
    ) -> PromptSubmittedOutcome {
        if !origin.is_user() {
            return self.apply_prompt_submitted(thread_meta, user_item, true, origin);
        }

        let thread_id = thread_meta.id.clone();
        let target_workspace_id = thread_meta.workspace_id.clone();
        if let Some(pos) = self
            .workspaces
            .iter()
            .position(|w| w.id == target_workspace_id)
        {
            let mut ws = self.workspaces.remove(pos);
            ws.last_active_label = "刚刚".to_string();
            self.workspaces.insert(0, ws);
        }
        self.disconnect_banners.remove(&thread_id);

        let cleared_matching_draft = match origin.user_draft_key_and_version() {
            Some((draft_key, draft_version)) => {
                let key_opt = if draft_key.is_empty() {
                    None
                } else {
                    Some(draft_key)
                };
                self.clear_draft_if_version_matches(key_opt, draft_version)
            }
            None => false,
        };

        let was_viewing_temp = self.active_thread_id.as_deref() == Some(temp_thread_id);
        let should_focus_real = was_viewing_temp || self.active_thread_id.is_none();
        if should_focus_real {
            self.evict_inactive_thread_caches(Some(&thread_id));
        }

        let created_harness = thread_meta.harness;
        let created_model = thread_meta.model_id.clone();
        let created_thinking = thread_meta.thinking_level;
        self.hydrate_agy_mode_from_summary(&thread_meta);
        if should_focus_real {
            self.active_thread_item_seqs.clear();
            self.active_thread_item_seqs
                .insert(user_item.item.id().to_string(), user_item.item_seq);
        }
        thread_meta.transcript = vec![user_item.item];
        thread_meta.total_transcript_items = 1;
        thread_meta.earliest_loaded_seq = Some(user_item.item_seq);
        thread_meta.latest_loaded_seq = Some(user_item.item_seq);
        thread_meta.has_older_history = false;
        thread_meta.has_newer_history = false;
        thread_meta.transcript_loaded = true;

        // Deduplicate any accidental pre-existing row with the same real ID, then replace the
        // optimistic placeholder in place so sidebar order never jumps and no duplicate exists.
        self.threads.retain(|t| t.id != thread_id);
        if let Some(pos) = self.threads.iter().position(|t| t.id == temp_thread_id) {
            self.threads[pos] = thread_meta;
        } else {
            self.threads.insert(0, thread_meta);
        }

        if let Some(ref mut ids) = self.sqlite_search_result_ids {
            ids.retain(|id| id != &thread_id);
            if let Some(pos) = ids.iter().position(|id| id == temp_thread_id) {
                ids[pos] = thread_id.clone();
            } else {
                ids.insert(0, thread_id.clone());
            }
        }

        // Preserve any follow-up draft the user typed while viewing the optimistic placeholder.
        if let Some(mut temp_draft) = self.drafts.remove(&Some(temp_thread_id.to_string())) {
            temp_draft.draft_key = DraftPayload::draft_key_for(Some(&thread_id));
            self.drafts.insert(Some(thread_id.clone()), temp_draft);
        }

        if should_focus_real {
            self.active_thread_id = Some(thread_id);
            self.selected_new_thread_harness = created_harness;
            self.ensure_composer_matches_harness(
                created_harness,
                created_model.as_deref(),
                created_thinking,
            );
            self.focused_interaction_id = None;
            self.filter.inbox_only = false;
            self.nav_tab = SidebarNavTab::Threads;
        }

        PromptSubmittedOutcome {
            appended_index: Some(0),
            switched_active_thread: should_focus_real,
            cleared_matching_draft,
        }
    }

    /// Rolls back a failed optimistic placeholder thread, restoring the user's original empty-state
    /// draft text and attached references. Returns `true` if the shell was viewing `temp_thread_id`
    /// and was switched back to the empty new-thread state (`WO-033`).
    pub fn rollback_optimistic_new_thread(
        &mut self,
        temp_thread_id: &str,
        saved_text: String,
        saved_references: Vec<ThreadReference>,
    ) -> bool {
        self.rollback_optimistic_new_thread_with_images(
            temp_thread_id,
            saved_text,
            saved_references,
            Vec::new(),
        )
    }

    /// Rolls back a failed optimistic placeholder thread, restoring the user's original empty-state
    /// draft text, references, and attached images (`WO-033`/`V3-14`).
    pub fn rollback_optimistic_new_thread_with_images(
        &mut self,
        temp_thread_id: &str,
        saved_text: String,
        saved_references: Vec<ThreadReference>,
        saved_images: Vec<ImageAttachment>,
    ) -> bool {
        self.threads.retain(|t| t.id != temp_thread_id);
        if let Some(ref mut ids) = self.sqlite_search_result_ids {
            ids.retain(|id| id != temp_thread_id);
        }
        self.drafts.remove(&Some(temp_thread_id.to_string()));

        let entry = self
            .drafts
            .entry(None)
            .or_insert_with(|| DraftPayload::empty_for(None, 0));
        entry.text = saved_text;
        entry.references = saved_references;
        entry.images = saved_images;
        entry.version = entry.version.saturating_add(1);

        if self.active_thread_id.as_deref() == Some(temp_thread_id) {
            self.active_thread_id = None;
            self.focused_interaction_id = None;
            true
        } else {
            false
        }
    }

    /// Applies a persisted prompt submission returned by `CoreRuntime`, strictly isolating
    /// background origins (`Delegation` / `WatchWake`) from user focus and draft state (`M4-06`).
    pub fn apply_prompt_submitted(
        &mut self,
        mut thread_meta: ThreadSummary,
        user_item: SequencedTranscriptItem,
        created_new_thread: bool,
        origin: &SubmitOrigin,
    ) -> PromptSubmittedOutcome {
        let thread_id = thread_meta.id.clone();
        let target_workspace_id = thread_meta.workspace_id.clone();
        // R-010: promote the submitted thread's workspace to the top of `workspaces` to stay
        // synchronized with SQLite `ORDER BY last_active_at_ms DESC`.
        if let Some(pos) = self
            .workspaces
            .iter()
            .position(|w| w.id == target_workspace_id)
        {
            let mut ws = self.workspaces.remove(pos);
            ws.last_active_label = "刚刚".to_string();
            self.workspaces.insert(0, ws);
        }
        self.disconnect_banners.remove(&thread_id);
        self.hydrate_agy_mode_from_summary(&thread_meta);
        if !created_new_thread {
            let existing_settled = self
                .threads
                .iter()
                .find(|t| t.id == thread_id)
                .and_then(|t| t.delegation_phase)
                .is_some_and(Self::is_settled_delegation_phase);
            let incoming_settled = thread_meta
                .delegation_phase
                .is_some_and(Self::is_settled_delegation_phase);
            if existing_settled || incoming_settled {
                self.reawakened_delegation_thread_ids
                    .insert(thread_id.clone());
            }
            thread_meta.delegation_phase = self
                .normalize_refreshed_delegation_phase(&thread_id, thread_meta.delegation_phase);
        }

        if !origin.is_user() {
            // Non-User background submission (Delegation / WatchWake):
            // NEVER switch `active_thread_id`, NEVER evict active caches, NEVER touch drafts.
            if created_new_thread {
                thread_meta.transcript.clear();
                thread_meta.total_transcript_items = thread_meta.total_transcript_items.max(1);
                thread_meta.earliest_loaded_seq = None;
                thread_meta.latest_loaded_seq = None;
                thread_meta.has_older_history = true;
                thread_meta.has_newer_history = false;
                thread_meta.transcript_loaded = false;
                self.threads.retain(|t| t.id != thread_id);
                self.threads.insert(0, thread_meta);
                if let Some(ref mut ids) = self.sqlite_search_result_ids {
                    ids.retain(|id| id != &thread_id);
                    ids.insert(0, thread_id);
                }
                return PromptSubmittedOutcome::default();
            }

            if let Some(existing) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                existing.state = thread_meta.state;
                existing.updated_label = thread_meta.updated_label;
                existing.updated_at_ms = thread_meta.updated_at_ms;
                existing.turn_metrics = thread_meta.turn_metrics;
                existing.total_transcript_items = thread_meta.total_transcript_items;
                existing.parent_thread_id = thread_meta.parent_thread_id;
                existing.delegation_request_id = thread_meta.delegation_request_id;
                existing.delegation_phase = thread_meta.delegation_phase;
                if thread_meta.permission_mode.is_some() {
                    existing.permission_mode = thread_meta.permission_mode;
                }
                let appended_index = if existing.transcript_loaded {
                    if existing
                        .transcript
                        .last()
                        .is_none_or(|last| last.id() != user_item.item.id())
                    {
                        existing.transcript.push(user_item.item);
                    }
                    if existing.earliest_loaded_seq.is_none() {
                        existing.earliest_loaded_seq = Some(user_item.item_seq);
                    }
                    existing.latest_loaded_seq = Some(
                        existing
                            .latest_loaded_seq
                            .map_or(user_item.item_seq, |prev| prev.max(user_item.item_seq)),
                    );
                    existing.transcript.len().checked_sub(1)
                } else {
                    None
                };
                return PromptSubmittedOutcome {
                    appended_index,
                    switched_active_thread: false,
                    cleared_matching_draft: false,
                };
            }

            return PromptSubmittedOutcome::default();
        }

        let cleared_matching_draft = match origin.user_draft_key_and_version() {
            Some((draft_key, draft_version)) => {
                let key_opt = if draft_key.is_empty() {
                    None
                } else {
                    Some(draft_key)
                };
                self.clear_draft_if_version_matches(key_opt, draft_version)
            }
            None => false,
        };

        if created_new_thread {
            self.evict_inactive_thread_caches(Some(&thread_id));
            let created_harness = thread_meta.harness;
            let created_model = thread_meta.model_id.clone();
            let created_thinking = thread_meta.thinking_level;
            self.active_thread_item_seqs.clear();
            self.active_thread_item_seqs
                .insert(user_item.item.id().to_string(), user_item.item_seq);
            thread_meta.transcript = vec![user_item.item];
            thread_meta.total_transcript_items = 1;
            thread_meta.earliest_loaded_seq = Some(user_item.item_seq);
            thread_meta.latest_loaded_seq = Some(user_item.item_seq);
            thread_meta.has_older_history = false;
            thread_meta.has_newer_history = false;
            thread_meta.transcript_loaded = true;
            self.threads.retain(|t| t.id != thread_id);
            self.threads.insert(0, thread_meta);
            if let Some(ref mut ids) = self.sqlite_search_result_ids {
                ids.retain(|id| id != &thread_id);
                ids.insert(0, thread_id.clone());
            }
            self.active_thread_id = Some(thread_id);
            self.selected_new_thread_harness = created_harness;
            self.ensure_composer_matches_harness(
                created_harness,
                created_model.as_deref(),
                created_thinking,
            );
            self.focused_interaction_id = None;
            self.filter.inbox_only = false;
            self.nav_tab = SidebarNavTab::Threads;
            return PromptSubmittedOutcome {
                appended_index: Some(0),
                switched_active_thread: true,
                cleared_matching_draft,
            };
        }

        if let Some(existing) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            existing.state = thread_meta.state;
            existing.updated_label = thread_meta.updated_label;
            existing.updated_at_ms = thread_meta.updated_at_ms;
            existing.turn_metrics = thread_meta.turn_metrics;
            existing.total_transcript_items = thread_meta.total_transcript_items;
            existing.parent_thread_id = thread_meta.parent_thread_id;
            existing.delegation_request_id = thread_meta.delegation_request_id;
            existing.delegation_phase = thread_meta.delegation_phase;
            if thread_meta.permission_mode.is_some() {
                existing.permission_mode = thread_meta.permission_mode;
            }
            let record_active_seq = self.active_thread_id.as_deref() == Some(thread_id.as_str());
            let user_item_id = user_item.item.id().to_string();
            let user_item_seq = user_item.item_seq;
            for item in &mut existing.transcript {
                if matches!(
                    item,
                    TranscriptItem::AssistantMessage {
                        is_streaming: true,
                        ..
                    }
                ) {
                    item.finish_streaming();
                }
            }
            if existing
                .transcript
                .last()
                .is_none_or(|last| last.id() != user_item.item.id())
            {
                existing.transcript.push(user_item.item);
            }
            if existing.earliest_loaded_seq.is_none() {
                existing.earliest_loaded_seq = Some(user_item_seq);
            }
            existing.latest_loaded_seq = Some(
                existing
                    .latest_loaded_seq
                    .map_or(user_item_seq, |prev| prev.max(user_item_seq)),
            );
            existing.transcript_loaded = true;
            if record_active_seq {
                self.active_thread_item_seqs
                    .insert(user_item_id, user_item_seq);
            }
            return PromptSubmittedOutcome {
                appended_index: existing.transcript.len().checked_sub(1),
                switched_active_thread: false,
                cleared_matching_draft,
            };
        }

        PromptSubmittedOutcome {
            appended_index: None,
            switched_active_thread: false,
            cleared_matching_draft,
        }
    }

    /// Applies a persisted `StopTurn` result from `CoreRuntime`.
    pub fn apply_turn_stopped(
        &mut self,
        updated_thread: ThreadSummary,
        notice_item: SequencedTranscriptItem,
    ) -> Option<(usize, Vec<usize>)> {
        let thread = self
            .threads
            .iter_mut()
            .find(|t| t.id == updated_thread.id)?;
        let mut interrupted_tools = Vec::new();
        for (idx, item) in thread.transcript.iter_mut().enumerate() {
            match item {
                TranscriptItem::AssistantMessage {
                    is_streaming: true, ..
                } => item.finish_streaming(),
                TranscriptItem::ToolCall(rec) if rec.status == ToolStatus::Running => {
                    rec.status = ToolStatus::Failed;
                    interrupted_tools.push(idx);
                }
                _ => {}
            }
        }
        thread.state = updated_thread.state;
        thread.updated_label = updated_thread.updated_label;
        thread.updated_at_ms = updated_thread.updated_at_ms;
        thread.pending_interactions = updated_thread.pending_interactions;
        thread.total_transcript_items = updated_thread.total_transcript_items;
        let notice_index = thread.transcript.len();
        if thread
            .transcript
            .last()
            .is_none_or(|last| last.id() != notice_item.item.id())
        {
            thread.transcript.push(notice_item.item);
            Some((notice_index, interrupted_tools))
        } else {
            Some((notice_index.saturating_sub(1), interrupted_tools))
        }
    }

    /// Applies an interaction resolution (approval/question/cancel) persisted by `CoreRuntime`.
    pub fn apply_interaction_resolved(
        &mut self,
        updated_thread: ThreadSummary,
        interaction_id: &str,
        resolution: InteractionResolution,
    ) -> Option<usize> {
        let thread = self
            .threads
            .iter_mut()
            .find(|t| t.id == updated_thread.id)?;
        thread.state = updated_thread.state;
        thread.updated_label = updated_thread.updated_label;
        thread.updated_at_ms = updated_thread.updated_at_ms;
        thread.pending_interactions = updated_thread.pending_interactions;

        let mut row_idx = None;
        for (idx, item) in thread.transcript.iter_mut().enumerate() {
            if let TranscriptItem::Interaction { card, .. } = item
                && card.id == interaction_id
            {
                card.resolution = Some(resolution);
                row_idx = Some(idx);
                break;
            }
        }
        if self.focused_interaction_id.as_deref() == Some(interaction_id) {
            self.focused_interaction_id = None;
        }
        row_idx
    }

    /// Applies a newly pushed bidirectional interaction request (approval/question/elicitation/permissions)
    /// persisted by `CoreRuntime`, updating inbox pending counts and appending/upserting the card.
    pub fn apply_interaction_requested(
        &mut self,
        updated_thread: ThreadSummary,
        seq_item: SequencedTranscriptItem,
    ) -> Option<StreamApplyResult> {
        let thread_id = updated_thread.id.clone();
        if let Some(existing) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            existing.state = updated_thread.state;
            existing.updated_label = updated_thread.updated_label;
            existing.updated_at_ms = updated_thread.updated_at_ms;
            existing.pending_interactions = updated_thread.pending_interactions;
            existing.total_transcript_items = existing
                .total_transcript_items
                .max(updated_thread.total_transcript_items);
        } else if self.is_thread_archived(&thread_id) {
            // B-2 guard: never re-insert an archived thread into `self.threads`.
            if let Some(ref mut viewing) = self.viewing_archived_thread
                && viewing.id == thread_id
            {
                viewing.state = updated_thread.state;
                viewing.updated_label = updated_thread.updated_label;
                viewing.updated_at_ms = updated_thread.updated_at_ms;
                viewing.pending_interactions = updated_thread.pending_interactions;
                viewing.total_transcript_items = viewing
                    .total_transcript_items
                    .max(updated_thread.total_transcript_items);
            }
            return None;
        } else {
            self.threads.insert(0, updated_thread);
        }
        self.apply_transcript_item_upserted(&thread_id, seq_item)
    }

    /// Applies confirmed turn-level unified file changes pushed from `CoreRuntime` (`M1-06`).
    ///
    /// Strictly filters out unconfirmed diffs. Sets `has_unread_changes = true` when new confirmed
    /// changes arrive while the user is not viewing the expanded right-panel "改动" tab for `thread_id`.
    /// Returns `true` if `has_unread_changes` or cached `turn_changes` changed.
    pub fn apply_turn_changes_updated(
        &mut self,
        thread_id: &str,
        changes: Vec<UnifiedDiffFile>,
        viewing_changes_tab: bool,
    ) -> bool {
        let confirmed: Vec<UnifiedDiffFile> = changes
            .into_iter()
            .filter(|f| f.confirmed && !f.path.trim().is_empty())
            .collect();
        let is_active = self.active_thread_id.as_deref() == Some(thread_id);
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return false;
        };

        let content_changed = thread.turn_changes != confirmed;
        if thread.transcript_loaded || is_active {
            thread.turn_changes = confirmed.clone();
        }
        let prev_unread = thread.has_unread_changes;
        if confirmed.is_empty() {
            // R-009: explicit empty diff clears the in-memory unread changes indicator.
            thread.has_unread_changes = false;
        } else if is_active && viewing_changes_tab {
            thread.has_unread_changes = false;
        } else if content_changed || !thread.transcript_loaded {
            thread.has_unread_changes = true;
        }
        thread.updated_label = "刚刚".into();
        content_changed || thread.has_unread_changes != prev_unread
    }

    /// Clears the unread-changes indicator dot for `thread_id`. Returns `true` if it was previously set.
    pub fn mark_thread_changes_read(&mut self, thread_id: &str) -> bool {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return false;
        };
        if thread.has_unread_changes {
            thread.has_unread_changes = false;
            true
        } else {
            false
        }
    }

    /// Updates a thread's saved model/thinking config after confirmation from `CoreRuntime`.
    pub fn apply_thread_config_updated(
        &mut self,
        thread_id: &str,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    ) {
        if let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            thread.model_id = model_id.clone();
            thread.thinking_level = thinking_level;
        }
        if self.active_thread_id.as_deref() == Some(thread_id) {
            if let Some(m) = model_id
                && self.available_models.iter().any(|opt| opt.id == m)
            {
                self.selected_model_id = m;
            }
            if let Some(level) = thinking_level {
                self.thinking_level = level;
            }
        }
    }

    /// Updates a thread's `native_session_id` after confirmation from `CoreRuntime`.
    pub fn apply_native_session_updated(
        &mut self,
        thread_id: &str,
        native_session_id: Option<String>,
    ) {
        if let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            thread.native_session_id = native_session_id;
        }
    }

    /// Updates a thread's title after confirmation from `CoreRuntime` (e.g. manual rename or agy `session.info`).
    pub fn apply_thread_title_updated(&mut self, thread_id: &str, title: String) {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            thread.title = trimmed.to_string();
            thread.updated_label = "刚刚".into();
        }
        if let Some(ref mut viewing) = self.viewing_archived_thread
            && viewing.id == thread_id
        {
            viewing.title = trimmed.to_string();
        }
        for rec in &mut self.archived_threads {
            if rec.thread.id == thread_id {
                rec.thread.title = trimmed.to_string();
            }
            if rec.thread.parent_thread_id.as_deref() == Some(thread_id) {
                rec.parent_title = Some(trimmed.to_string());
            }
        }
    }

    /// Returns `true` when `thread_id` is currently listed in `self.archived_threads` (`WO-007`).
    pub fn is_thread_archived(&self, thread_id: &str) -> bool {
        self.archived_threads
            .iter()
            .any(|rec| rec.thread.id == thread_id)
    }

    /// Returns `true` when the currently active local view is a read-only preview of an archived
    /// thread (`WO-007`, B-2).
    pub fn is_viewing_archived_thread(&self) -> bool {
        self.active_remote_thread.is_none()
            && self
                .viewing_archived_thread
                .as_ref()
                .is_some_and(|t| Some(t.id.as_str()) == self.active_thread_id.as_deref())
    }

    /// Collects all recursive descendant thread IDs beneath `root_thread_id` in `self.threads`
    /// (children, grandchildren, great-grandchildren, ...) with cycle protection (`WO-007`).
    pub fn collect_descendant_thread_ids(&self, root_thread_id: &str) -> Vec<String> {
        let mut children_by_parent: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for t in &self.threads {
            if let Some(pid) = t.parent_thread_id.as_deref().filter(|s| !s.trim().is_empty()) {
                children_by_parent.entry(pid).or_default().push(t.id.as_str());
            }
        }
        let mut visited: BTreeSet<String> = BTreeSet::new();
        visited.insert(root_thread_id.to_string());
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(root_thread_id.to_string());
        let mut descendants = Vec::new();
        while let Some(curr) = queue.pop_front() {
            if let Some(kids) = children_by_parent.get(curr.as_str()) {
                for &kid in kids {
                    if visited.insert(kid.to_string()) {
                        descendants.push(kid.to_string());
                        queue.push_back(kid.to_string());
                    }
                }
            }
        }
        descendants
    }

    /// Recursively counts all descendant child threads beneath `root_thread_id` (`WO-007`).
    pub fn count_descendant_threads(&self, root_thread_id: &str) -> usize {
        self.collect_descendant_thread_ids(root_thread_id).len()
    }

    /// Selects an archived thread for read/view in the center sheet without adding it to the main sidebar (`WO-007`).
    pub fn select_archived_thread_preview(&mut self, thread_id: &str) -> bool {
        let Some(rec) = self
            .archived_threads
            .iter()
            .find(|r| r.thread.id == thread_id)
        else {
            return false;
        };
        let thread = rec.thread.clone();
        let workspace_id = thread.workspace_id.clone();
        let thread_harness = thread.harness;
        let saved_model_id = thread.model_id.clone();
        let saved_thinking = thread.thinking_level;
        self.active_workspace_id = workspace_id;
        self.active_thread_id = Some(thread_id.to_string());
        self.active_remote_thread = None;
        self.remote_new_thread_draft = None;
        self.focused_interaction_id = None;
        self.active_search_jump = None;
        self.viewing_archived_thread = Some(thread);
        self.ensure_composer_matches_harness(
            thread_harness,
            saved_model_id.as_deref(),
            saved_thinking,
        );
        if self.persistence_backed {
            self.evict_inactive_thread_caches(Some(thread_id));
        } else {
            self.ensure_in_memory_thread_loaded_to_latest_user(thread_id);
        }
        true
    }

    /// Replaces the cached list of archived threads loaded from SQLite (`WO-007`).
    pub fn apply_archived_threads_loaded(&mut self, archived_threads: Vec<ArchivedThreadRecord>) {
        self.archived_threads = archived_threads;
        if let Some(ref viewing) = self.viewing_archived_thread {
            let still_archived = self
                .archived_threads
                .iter()
                .any(|rec| rec.thread.id == viewing.id);
            if !still_archived {
                let stale_id = viewing.id.clone();
                self.viewing_archived_thread = None;
                if self.active_thread_id.as_deref() == Some(stale_id.as_str())
                    && !self.threads.iter().any(|t| t.id == stale_id)
                {
                    let ws = self.active_workspace_id.clone();
                    self.start_new_thread(Some(&ws));
                }
            }
        }
    }

    /// Applies an authoritative cascade archive result from `CoreRuntime`:
    /// removes all `archived_ids` from the active sidebar list, refreshes `archived_threads`,
    /// and if the currently selected thread was archived, smoothly switches to another unarchived
    /// thread in the same workspace (or any remaining unarchived thread, or empty new-session state).
    ///
    /// Returns `true` when `active_thread_id` changed.
    pub fn apply_threads_archived(
        &mut self,
        archived_ids: &[String],
        archived_threads: Vec<ArchivedThreadRecord>,
    ) -> bool {
        let archived_set: BTreeSet<&str> = archived_ids.iter().map(String::as_str).collect();
        let prev_active_workspace = self
            .active_thread()
            .map(|t| t.workspace_id.clone())
            .unwrap_or_else(|| self.active_workspace_id.clone());
        let active_was_archived = self
            .active_thread_id
            .as_deref()
            .is_some_and(|id| archived_set.contains(id));

        self.threads
            .retain(|t| !archived_set.contains(t.id.as_str()));
        if let Some(ref mut ids) = self.sqlite_search_result_ids {
            let before = ids.len();
            ids.retain(|id| !archived_set.contains(id.as_str()));
            let removed = before.saturating_sub(ids.len());
            self.search_total_matches = self.search_total_matches.saturating_sub(removed);
        }
        for id in archived_ids {
            self.hydrated_pinned_thread_ids.remove(id);
            self.session_tab_thread_ids.remove(id);
            self.reawakened_delegation_thread_ids.remove(id);
            self.search_results_by_thread.remove(id);
            self.disconnect_banners.remove(id);
            self.agy_background_statuses.remove(id);
            self.agy_plans.remove(id);
        }
        if self
            .viewing_archived_thread
            .as_ref()
            .is_some_and(|t| archived_set.contains(t.id.as_str()))
        {
            self.viewing_archived_thread = None;
        }
        self.archived_threads = archived_threads;

        if !active_was_archived {
            return false;
        }

        // Smoothly switch to another unarchived thread in the same workspace, else any unarchived
        // thread, else fall back to clean new-session empty state.
        let fallback_id = self
            .threads
            .iter()
            .filter(|t| t.workspace_id == prev_active_workspace)
            .max_by_key(|t| t.updated_at_ms)
            .or_else(|| self.threads.iter().max_by_key(|t| t.updated_at_ms))
            .map(|t| t.id.clone());

        if let Some(next_id) = fallback_id {
            self.select_thread(&next_id, None);
        } else {
            self.start_new_thread(Some(&prev_active_workspace));
        }
        true
    }

    /// Applies an authoritative unarchive result from `CoreRuntime`, re-inserting restored
    /// threads into the active list and refreshing `archived_threads` (`WO-007`).
    pub fn apply_threads_unarchived(
        &mut self,
        restored_threads: Vec<ThreadSummary>,
        archived_threads: Vec<ArchivedThreadRecord>,
    ) {
        self.archived_threads = archived_threads;
        for restored in restored_threads {
            self.hydrate_agy_mode_from_summary(&restored);
            if self
                .viewing_archived_thread
                .as_ref()
                .is_some_and(|v| v.id == restored.id)
            {
                let mut promoted = self.viewing_archived_thread.take().unwrap();
                promoted.title = restored.title.clone();
                promoted.updated_at_ms = restored.updated_at_ms;
                promoted.updated_label = restored.updated_label.clone();
                if restored.permission_mode.is_some() {
                    promoted.permission_mode = restored.permission_mode.clone();
                }
                if let Some(existing) = self.threads.iter_mut().find(|t| t.id == promoted.id) {
                    *existing = promoted;
                } else {
                    self.threads.push(promoted);
                }
            } else if let Some(existing) = self.threads.iter_mut().find(|t| t.id == restored.id) {
                *existing = restored.clone();
            } else {
                self.threads.push(restored.clone());
            }

            if self.filter.search_query.trim().is_empty()
                && (!self.filter.inbox_only || restored.has_pending_interactions())
                && let Some(ref mut ids) = self.sqlite_search_result_ids
                && !ids.iter().any(|id| id == &restored.id)
            {
                ids.insert(0, restored.id.clone());
                self.search_total_matches = self.search_total_matches.saturating_add(1);
            }
        }
        self.threads
            .sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms).then_with(|| a.id.cmp(&b.id)));
    }

    /// In-memory cascade archive helper used in replay/demo mode without a backing SQLite worker (`WO-007`).
    pub fn archive_thread_local(&mut self, root_thread_id: &str, now_ms: i64) -> (Vec<String>, bool) {
        if !self.threads.iter().any(|t| t.id == root_thread_id) {
            return (Vec::new(), false);
        }
        let mut subtree_ids = vec![root_thread_id.to_string()];
        subtree_ids.extend(self.collect_descendant_thread_ids(root_thread_id));
        let subtree_set: BTreeSet<&str> = subtree_ids.iter().map(String::as_str).collect();
        let title_by_id: BTreeMap<String, String> = self
            .threads
            .iter()
            .map(|t| (t.id.clone(), t.title.clone()))
            .collect();
        let mut next_archived = self.archived_threads.clone();
        for (idx, tid) in subtree_ids.iter().enumerate() {
            if let Some(thread) = self.threads.iter().find(|t| t.id == *tid).cloned() {
                let ws = self.workspace_by_id(&thread.workspace_id);
                let workspace_name = ws.map(|w| w.name.clone()).unwrap_or_else(|| "工作区".into());
                let workspace_path = ws.map(|w| w.path.clone()).unwrap_or_default();
                let parent_title = thread
                    .parent_thread_id
                    .as_deref()
                    .and_then(|pid| title_by_id.get(pid).cloned());
                let desc_count = self.count_descendant_threads(tid);
                let depth = if idx == 0 {
                    0
                } else {
                    let mut d = 0usize;
                    let mut cur = thread.parent_thread_id.as_deref();
                    let mut seen = BTreeSet::new();
                    while let Some(pid) = cur {
                        if !seen.insert(pid) || !subtree_set.contains(pid) {
                            break;
                        }
                        d += 1;
                        cur = self
                            .threads
                            .iter()
                            .find(|t| t.id == pid)
                            .and_then(|t| t.parent_thread_id.as_deref());
                    }
                    d
                };
                if !next_archived.iter().any(|r| r.thread.id == thread.id) {
                    next_archived.push(ArchivedThreadRecord {
                        thread,
                        workspace_name,
                        workspace_path,
                        archived_at_ms: now_ms,
                        archived_label: "刚刚".to_string(),
                        parent_title,
                        archived_descendant_count: desc_count,
                        hierarchy_depth: depth,
                    });
                }
            }
        }
        let switched = self.apply_threads_archived(&subtree_ids, next_archived);
        (subtree_ids, switched)
    }

    /// In-memory unarchive helper used in replay/demo mode without a backing SQLite worker (`WO-007`).
    pub fn unarchive_thread_local(
        &mut self,
        thread_id: &str,
        include_descendants: bool,
    ) -> Vec<String> {
        let mut target_ids: Vec<String> = Vec::new();
        if !self.archived_threads.iter().any(|r| r.thread.id == thread_id) {
            return target_ids;
        }
        target_ids.push(thread_id.to_string());
        if include_descendants {
            let mut visited: BTreeSet<String> = BTreeSet::new();
            visited.insert(thread_id.to_string());
            let mut queue: VecDeque<String> = VecDeque::new();
            queue.push_back(thread_id.to_string());
            while let Some(curr) = queue.pop_front() {
                for rec in &self.archived_threads {
                    if rec.thread.parent_thread_id.as_deref() == Some(curr.as_str())
                        && visited.insert(rec.thread.id.clone())
                    {
                        target_ids.push(rec.thread.id.clone());
                        queue.push_back(rec.thread.id.clone());
                    }
                }
            }
        }
        let restore_set: BTreeSet<&str> = target_ids.iter().map(String::as_str).collect();
        let mut restored = Vec::new();
        let mut remaining = Vec::new();
        for rec in std::mem::take(&mut self.archived_threads) {
            if restore_set.contains(rec.thread.id.as_str()) {
                restored.push(rec.thread);
            } else {
                remaining.push(rec);
            }
        }
        self.apply_threads_unarchived(restored, remaining);
        target_ids
    }

    /// Updates a thread's persisted `native_session_file` (e.g. Pi JSONL v3 `.jsonl`).
    pub fn apply_native_session_file_updated(
        &mut self,
        thread_id: &str,
        native_session_file: Option<String>,
    ) {
        match native_session_file.filter(|s| !s.trim().is_empty()) {
            Some(path) => {
                self.native_session_files
                    .insert(thread_id.to_string(), path);
            }
            None => {
                self.native_session_files.remove(thread_id);
            }
        }
    }

    /// Stores dynamically discovered thinking levels for `harness` (`M2-02`).
    pub fn apply_thinking_levels_loaded(
        &mut self,
        harness: HarnessKind,
        levels: Vec<ThinkingLevel>,
    ) {
        if levels.is_empty() {
            return;
        }
        self.harness_thinking_levels.insert(harness, levels);
        if self.active_harness() == harness {
            let allowed = self.available_thinking_levels_for(harness);
            if !allowed.is_empty() && !allowed.contains(&self.thinking_level) {
                self.thinking_level = if allowed.contains(&ThinkingLevel::High) {
                    ThinkingLevel::High
                } else {
                    allowed[0]
                };
            }
        }
    }

    /// Replaces the model catalog entries belonging to `harness` with fresh models reported by
    /// the live Harness server (`model/list` or Pi `get_available_models`), keeping other
    /// harnesses' models intact.
    pub fn apply_models_loaded(&mut self, harness: HarnessKind, models: Vec<ModelOption>) {
        if models.is_empty() {
            return;
        }
        let others: Vec<ModelOption> = self
            .available_models
            .iter()
            .filter(|m| m.harness != harness)
            .cloned()
            .collect();
        let mut merged = models;
        merged.extend(others);
        let active_harness = self.active_harness();
        if active_harness == harness {
            if let Some(found) =
                find_model_option_for_harness(&merged, harness, &self.selected_model_id)
            {
                self.selected_model_id = found.id.clone();
            } else if let Some(first) = merged
                .iter()
                .find(|m| m.harness == harness)
                .or(merged.first())
            {
                self.selected_model_id = first.id.clone();
            }
        } else {
            let keep_selected =
                find_model_option_for_harness(&merged, active_harness, &self.selected_model_id)
                    .is_some()
                    || merged.iter().any(|m| m.id == self.selected_model_id);
            if !keep_selected
                && let Some(first) = merged
                    .iter()
                    .find(|m| m.harness == active_harness)
                    .or_else(|| merged.iter().find(|m| m.harness == harness))
                    .or(merged.first())
            {
                self.selected_model_id = first.id.clone();
            }
        }
        self.available_models = merged;
        if active_harness == harness {
            let allowed = self.available_thinking_levels_for(harness);
            if !allowed.is_empty() && !allowed.contains(&self.thinking_level) {
                self.thinking_level = if allowed.contains(&ThinkingLevel::High) {
                    ThinkingLevel::High
                } else {
                    allowed[0]
                };
            }
        }
    }

    /// Applies a full Windows Job Object process-tree memory sample from `CoreRuntime`.
    pub fn apply_memory_telemetry(&mut self, telemetry: &crate::process::ProcessTreeTelemetry) {
        self.memory_readings.apply_process_tree_telemetry(telemetry);
        self.process_reclaim.alive_child_processes = telemetry.alive_child_processes;
        if self.process_reclaim.phase != crate::lifecycle::ReclaimPhase::Reclaiming {
            self.process_reclaim.process_running = telemetry.alive_child_processes > 0;
        }
    }

    /// Applies a process idle-reclaim gate / cold-resume latency report from `CoreRuntime`.
    pub fn apply_process_reclaim_updated(&mut self, report: ProcessReclaimReport) {
        self.harness_reclaim_reports
            .insert(report.harness, report.clone());
        self.process_reclaim = report;
    }

    /// Returns the most recent idle-reclaim / cold-resume report scoped to `harness`.
    pub fn process_reclaim_for(&self, harness: HarnessKind) -> ProcessReclaimReport {
        if let Some(report) = self.harness_reclaim_reports.get(&harness) {
            return report.clone();
        }
        if self.process_reclaim.harness == harness {
            return self.process_reclaim.clone();
        }
        ProcessReclaimReport::default_for_harness(harness)
    }

    /// Updates live agy detached background-task / subagent / wake-observer keepalive status (`M3-03`/`M3-04`).
    pub fn apply_agy_background_status_updated(
        &mut self,
        thread_id: String,
        status: AgyBackgroundStatus,
    ) {
        self.agy_background_statuses.insert(thread_id, status);
    }

    /// Returns the latest agy background/keepalive status for `thread_id`, if any.
    pub fn agy_background_status_for(&self, thread_id: &str) -> Option<&AgyBackgroundStatus> {
        self.agy_background_statuses.get(thread_id)
    }

    /// Overwrites the latest read-only agy execution plan snapshot for `thread_id` (`V3-12`).
    /// Returns `true` when the stored snapshot actually changed.
    pub fn apply_agy_plan_updated(&mut self, thread_id: String, plan: AgyPlanSnapshot) -> bool {
        if plan.is_empty() {
            return self.agy_plans.remove(&thread_id).is_some();
        }
        if self.agy_plans.get(&thread_id) == Some(&plan) {
            return false;
        }
        self.agy_plans.insert(thread_id, plan);
        true
    }

    /// Returns the latest non-empty agy execution plan snapshot for `thread_id`, if any (`V3-12`).
    pub fn agy_plan_for(&self, thread_id: &str) -> Option<&AgyPlanSnapshot> {
        self.agy_plans
            .get(thread_id)
            .filter(|plan| !plan.is_empty())
    }

    /// Hydrates `self.agy_session_modes` from a persisted `ThreadSummary.permission_mode`
    /// without overwriting a fresher live confirmation already present in memory (`WO-026`, `WO-088`).
    fn hydrate_agy_mode_from_summary(&mut self, thread: &ThreadSummary) {
        let Some(raw) = thread.permission_mode.as_deref() else {
            return;
        };
        let normalized = match thread.harness {
            HarnessKind::Agy => {
                let norm = AgyModeOption::normalize_mode_id(raw);
                if norm.is_empty() {
                    return;
                }
                norm
            }
            HarnessKind::Codex => {
                let Some(norm) = normalize_codex_permission_mode(raw) else {
                    return;
                };
                norm
            }
            HarnessKind::Pi => return,
        };
        self.agy_session_modes
            .entry(thread.id.clone())
            .or_insert(normalized);
    }

    /// Applies an authoritative session mode/permission confirmation for `thread_id` (`V3-09`, `WO-088`).
    ///
    /// Never leaks `auto` (or any thread-specific mode) into `agy_new_thread_mode_pref`.
    pub fn apply_session_mode_updated(&mut self, thread_id: &str, mode_id: String) -> bool {
        let is_codex = self
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .or_else(|| {
                self.viewing_archived_thread
                    .as_ref()
                    .filter(|t| t.id == thread_id)
            })
            .is_some_and(|t| t.harness == HarnessKind::Codex);
        let normalized = if is_codex {
            normalize_codex_permission_mode(&mode_id)
                .unwrap_or_else(|| AgyModeOption::normalize_mode_id(&mode_id))
        } else {
            AgyModeOption::normalize_mode_id(&mode_id)
        };
        if normalized.is_empty() {
            return false;
        }
        if let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            thread.permission_mode = Some(normalized.clone());
        }
        if let Some(ref mut archived) = self.viewing_archived_thread
            && archived.id == thread_id
        {
            archived.permission_mode = Some(normalized.clone());
        }
        if self.agy_session_modes.get(thread_id).map(String::as_str) == Some(normalized.as_str()) {
            return false;
        }
        self.agy_session_modes
            .insert(thread_id.to_string(), normalized);
        true
    }

    /// Stores the live `agy` ACP `availableModes` catalog reported by `session/new` or `session/load` (`V3-09`),
    /// always merging the local `--dangerously-skip-permissions` launch option (`WO-002`).
    pub fn apply_agy_modes_loaded(&mut self, modes: Vec<AgyModeOption>) -> bool {
        if modes.is_empty() {
            return false;
        }
        let merged = AgyModeOption::ensure_dangerously_skip_permissions(modes);
        if self.agy_available_modes == merged {
            return false;
        }
        self.agy_available_modes = merged;
        true
    }

    /// Returns the ACP-confirmed `agy` session mode for `thread_id`, if any (`V3-09`).
    pub fn agy_confirmed_mode_for(&self, thread_id: &str) -> Option<&str> {
        self.agy_session_modes.get(thread_id).map(String::as_str)
    }

    /// Returns the live ACP `availableModes` list merged with `--dangerously-skip-permissions`
    /// (or the canonical `agy` catalog before first launch).
    pub fn agy_available_modes(&self) -> Vec<AgyModeOption> {
        if self.agy_available_modes.is_empty() {
            AgyModeOption::default_catalog()
        } else {
            AgyModeOption::ensure_dangerously_skip_permissions(self.agy_available_modes.clone())
        }
    }

    /// Sets the preferred non-`auto` initial mode for an unconfirmed new `agy` thread draft.
    ///
    /// Security invariant (`V3-09`): rejects `auto` outright so an unconfirmed new session can never
    /// auto-escalate without explicit ACP confirmation, while permitting `--dangerously-skip-permissions` (`WO-002`).
    pub fn set_agy_new_thread_mode_pref(&mut self, mode_id: &str) -> Result<(), &'static str> {
        let normalized = AgyModeOption::normalize_mode_id(mode_id);
        if normalized.is_empty() {
            return Err("agy 模式 ID 不能为空");
        }
        if AgyModeOption::is_auto_mode_id(&normalized) {
            return Err("新会话未确认前不可预设 Auto 模式，请先进入会话再手动切换并由 ACP 确认");
        }
        if normalized.eq_ignore_ascii_case(AGY_MODE_DEFAULT) {
            self.agy_new_thread_mode_pref = None;
        } else {
            self.agy_new_thread_mode_pref = Some(normalized);
        }
        Ok(())
    }

    /// Consumes and returns a safe non-`auto`, non-`default` initial mode preference for a newly
    /// created `agy` thread (`V3-09`). Always returns `None` for `auto` or `default`.
    pub fn take_safe_agy_new_thread_mode_pref(&mut self) -> Option<String> {
        self.agy_new_thread_mode_pref
            .take()
            .filter(|m| AgyModeOption::is_safe_initial_mode_id(m))
            .filter(|m| !m.eq_ignore_ascii_case(AGY_MODE_DEFAULT))
    }

    /// Sets the preferred Codex permission mode for a new uncreated Codex thread draft (`WO-088`, `C-01`).
    pub fn set_codex_new_thread_permission_pref(
        &mut self,
        mode_id: Option<&str>,
    ) -> Result<(), &'static str> {
        let Some(raw) = mode_id.map(str::trim).filter(|s| !s.is_empty()) else {
            self.codex_new_thread_permission_pref = None;
            return Ok(());
        };
        let Some(normalized) = normalize_codex_permission_mode(raw) else {
            return Err("不支持的 Codex 权限模式");
        };
        self.codex_new_thread_permission_pref = Some(normalized);
        Ok(())
    }

    /// Consumes and returns the staged Codex new-thread permission preference, if any (`WO-088`, `C-01`).
    pub fn take_codex_new_thread_permission_pref(&mut self) -> Option<String> {
        self.codex_new_thread_permission_pref
            .take()
            .and_then(|m| normalize_codex_permission_mode(&m))
    }

    /// Resolves the composer Codex permission view model for the currently active view (`WO-088`, `C-01`).
    ///
    /// Strictly returns `None` for remote threads and for non-`Codex` harnesses.
    pub fn active_codex_permission_view(&self) -> Option<AgyActiveModeView> {
        if self.active_remote_thread.is_some() {
            return None;
        }
        if self.active_harness() != HarnessKind::Codex {
            return None;
        }
        let available_modes = codex_permission_catalog();
        if let Some(tid) = self
            .active_thread_id
            .as_deref()
            .filter(|tid| !Self::is_optimistic_thread_id(tid))
        {
            let persisted_fallback = self
                .threads
                .iter()
                .find(|t| t.id == tid)
                .or_else(|| {
                    self.viewing_archived_thread
                        .as_ref()
                        .filter(|t| t.id == tid)
                })
                .and_then(|t| t.permission_mode.as_deref())
                .and_then(normalize_codex_permission_mode);
            let confirmed = self
                .agy_confirmed_mode_for(tid)
                .and_then(normalize_codex_permission_mode)
                .or(persisted_fallback);
            Some(AgyActiveModeView {
                thread_id: Some(tid.to_string()),
                mode_id: confirmed.clone().unwrap_or_default(),
                is_confirmed: confirmed.is_some(),
                allow_auto: true,
                available_modes,
            })
        } else {
            let draft_mode = self
                .codex_new_thread_permission_pref
                .as_deref()
                .and_then(normalize_codex_permission_mode)
                .unwrap_or_default();
            Some(AgyActiveModeView {
                thread_id: None,
                mode_id: draft_mode,
                is_confirmed: false,
                allow_auto: true,
                available_modes,
            })
        }
    }

    /// Resolves the composer `agy` execution mode view model for the currently active view (`V3-09`).
    ///
    /// Strictly returns `None` for remote threads (preventing remote privilege escalation) and for
    /// non-`Agy` harnesses (`Codex` / `Pi` never fabricate agy's 4 execution modes).
    pub fn active_agy_mode_view(&self) -> Option<AgyActiveModeView> {
        if self.active_remote_thread.is_some() {
            return None;
        }
        if self.active_harness() != HarnessKind::Agy {
            return None;
        }
        let available_modes = self.agy_available_modes();
        if let Some(tid) = self
            .active_thread_id
            .as_deref()
            .filter(|tid| !Self::is_optimistic_thread_id(tid))
        {
            let persisted_fallback = self
                .threads
                .iter()
                .find(|t| t.id == tid)
                .or_else(|| {
                    self.viewing_archived_thread
                        .as_ref()
                        .filter(|t| t.id == tid)
                })
                .and_then(|t| t.permission_mode.as_deref())
                .map(AgyModeOption::normalize_mode_id)
                .filter(|s| !s.is_empty());
            let confirmed = self
                .agy_confirmed_mode_for(tid)
                .map(str::to_string)
                .or(persisted_fallback);
            Some(AgyActiveModeView {
                thread_id: Some(tid.to_string()),
                mode_id: confirmed
                    .clone()
                    .unwrap_or_else(|| AGY_MODE_DEFAULT.to_string()),
                is_confirmed: confirmed.is_some(),
                allow_auto: true,
                available_modes,
            })
        } else {
            let safe_draft_mode = self
                .agy_new_thread_mode_pref
                .as_deref()
                .filter(|m| AgyModeOption::is_safe_initial_mode_id(m))
                .unwrap_or(AGY_MODE_DEFAULT);
            Some(AgyActiveModeView {
                thread_id: None,
                mode_id: safe_draft_mode.to_string(),
                is_confirmed: false,
                allow_auto: false,
                available_modes,
            })
        }
    }

    pub fn disconnect_banner_for(&self, thread_id: &str) -> Option<&DisconnectBannerState> {
        self.disconnect_banners.get(thread_id)
    }

    pub fn set_disconnect_banner(&mut self, thread_id: String, state: DisconnectBannerState) {
        self.disconnect_banners.insert(thread_id, state);
    }

    pub fn clear_disconnect_banner(&mut self, thread_id: &str) {
        self.disconnect_banners.remove(thread_id);
    }

    /// Updates a thread's run state and measured turn metrics after confirmation from `CoreRuntime`.
    pub fn apply_thread_state_updated(
        &mut self,
        thread_id: &str,
        state: ThreadRunState,
        turn_metrics: TurnMetrics,
    ) {
        if let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            if state.is_running()
                && thread
                    .delegation_phase
                    .is_some_and(Self::is_settled_delegation_phase)
            {
                self.reawakened_delegation_thread_ids
                    .insert(thread_id.to_string());
                thread.delegation_phase = None;
            }
            thread.state = state;
            thread.turn_metrics = turn_metrics;
            thread.updated_label = "刚刚".into();
        }
    }

    /// Updates a thread's live turn metrics (`elapsed_secs`, context tokens) for the 11 DIP status row.
    pub fn apply_turn_metrics_updated(&mut self, thread_id: &str, turn_metrics: TurnMetrics) {
        if let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            thread.turn_metrics = turn_metrics;
        }
    }

    /// Returns the active local thread's rich usage snapshot, if recorded.
    pub fn active_thread_usage(&self) -> Option<&SessionUsageSnapshot> {
        let tid = self.active_thread_id.as_deref()?;
        self.thread_usage.get(tid)
    }

    /// Updates a thread's rich usage/performance/cache/cost snapshot (`WO-007`).
    pub fn apply_thread_usage_updated(&mut self, thread_id: &str, usage: SessionUsageSnapshot) {
        self.thread_usage.insert(thread_id.to_string(), usage);
    }

    /// Updates the cached `agy` account quota state (`WO-007`).
    pub fn apply_agy_quota_updated(
        &mut self,
        quota: Option<AgyQuotaSnapshot>,
        refreshing: bool,
        error: Option<String>,
    ) {
        if quota.is_some() {
            self.agy_quota = quota;
        }
        self.agy_quota_refreshing = refreshing;
        self.agy_quota_error = error;
    }

    /// Inserts or updates a finalized/started transcript item from `CoreRuntime` by `item.id()`.
    pub fn apply_transcript_item_upserted(
        &mut self,
        thread_id: &str,
        seq_item: SequencedTranscriptItem,
    ) -> Option<StreamApplyResult> {
        let is_active = self.active_thread_id.as_deref() == Some(thread_id);
        let item_id = seq_item.item.id().to_string();
        let item_seq = seq_item.item_seq;
        let thread = self.threads.iter_mut().find(|t| t.id == thread_id)?;
        if !thread.transcript_loaded || thread.has_newer_history {
            thread.total_transcript_items = thread.total_transcript_items.max(item_seq.max(0) as usize);
            thread.updated_label = "刚刚".into();
            return None;
        }
        let result = if let Some(index) = thread
            .transcript
            .iter()
            .rposition(|existing| existing.id() == item_id)
        {
            let preserved_expanded = match &thread.transcript[index] {
                TranscriptItem::ToolCall(prev) => prev.expanded,
                _ => false,
            };
            let mut next = seq_item.item;
            if let TranscriptItem::ToolCall(rec) = &mut next {
                rec.expanded = preserved_expanded;
            }
            thread.transcript[index] = next;
            thread.updated_label = "刚刚".into();
            Some(StreamApplyResult::UpdatedExisting { index })
        } else {
            let index = thread.transcript.len();
            thread.transcript.push(seq_item.item);
            thread.total_transcript_items = thread
                .total_transcript_items
                .saturating_add(1)
                .max(thread.transcript.len());
            if thread.earliest_loaded_seq.is_none() {
                thread.earliest_loaded_seq = Some(item_seq);
            }
            thread.latest_loaded_seq = Some(
                thread
                    .latest_loaded_seq
                    .map_or(item_seq, |prev| prev.max(item_seq)),
            );
            thread.updated_label = "刚刚".into();
            Some(StreamApplyResult::AppendedNew { index })
        };
        if is_active {
            self.active_thread_item_seqs.insert(item_id, item_seq);
        }
        result
    }

    /// Appends a streaming reasoning delta (`summaryTextDelta` or `textDelta`) to the matching
    /// reasoning card in `thread_id`, creating the collapsible card on demand if needed.
    pub fn apply_reasoning_delta(
        &mut self,
        thread_id: &str,
        item_id: &str,
        delta: &str,
        is_summary: bool,
    ) -> Option<StreamApplyResult> {
        if delta.is_empty() {
            return None;
        }
        let thread = self.threads.iter_mut().find(|t| t.id == thread_id)?;
        if !thread.transcript_loaded {
            return None;
        }
        if let Some(index) = thread
            .transcript
            .iter()
            .rposition(|item| item.id() == item_id)
            && let TranscriptItem::ToolCall(rec) = &mut thread.transcript[index]
        {
            if let ToolPayload::Text { detail } = &mut rec.payload {
                detail.push_str(delta);
            }
            if is_summary {
                let latest_line = match &rec.payload {
                    ToolPayload::Text { detail } => detail
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .map(|l| l.trim().to_string()),
                    _ => None,
                };
                if let Some(line) = latest_line {
                    rec.summary = format!("思考：{line}");
                    if thread.state.is_running() {
                        thread.state = ThreadRunState::Running {
                            action_summary: rec.summary.clone(),
                        };
                    }
                }
            }
            thread.updated_label = "刚刚".into();
            return Some(StreamApplyResult::UpdatedExisting { index });
        }

        let summary = if is_summary && !delta.trim().is_empty() {
            format!("思考：{}", delta.trim())
        } else {
            "正在思考…".to_string()
        };
        let index = thread.transcript.len();
        thread.transcript.push(TranscriptItem::tool_call(ToolCallRecord {
            id: item_id.to_string(),
            category: ToolCategory::Agent,
            tool_name: "reasoning".to_string(),
            summary: summary.clone(),
            status: ToolStatus::Running,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Text {
                detail: delta.to_string(),
            },
            expanded: false,
        }));
        if thread.state.is_running() && is_summary {
            thread.state = ThreadRunState::Running {
                action_summary: summary,
            };
        }
        thread.updated_label = "刚刚".into();
        Some(StreamApplyResult::AppendedNew { index })
    }

    /// Appends a streaming tool output delta (`commandExecution/outputDelta` or `fileChange/outputDelta`)
    /// to the matching running tool card in `thread_id`.
    pub fn apply_tool_output_delta(
        &mut self,
        thread_id: &str,
        item_id: &str,
        delta: &str,
    ) -> Option<StreamApplyResult> {
        if delta.is_empty() {
            return None;
        }
        let thread = self.threads.iter_mut().find(|t| t.id == thread_id)?;
        if !thread.transcript_loaded {
            return None;
        }
        let index = thread
            .transcript
            .iter()
            .rposition(|item| item.id() == item_id)?;
        if let TranscriptItem::ToolCall(rec) = &mut thread.transcript[index] {
            match &mut rec.payload {
                ToolPayload::Command { output, .. } => output.push_str(delta),
                ToolPayload::Text { detail } => detail.push_str(delta),
                _ => return None,
            }
            thread.updated_label = "刚刚".into();
            return Some(StreamApplyResult::UpdatedExisting { index });
        }
        None
    }

    pub fn select_workspace(&mut self, workspace_id: &str) -> bool {
        if let Some(pos) = self.workspaces.iter().position(|w| w.id == workspace_id) {
            let mut project = self.workspaces.remove(pos);
            project.last_active_label = "刚刚".to_string();
            self.workspaces.insert(0, project);
            self.active_workspace_id = workspace_id.to_string();
            self.remote_new_thread_draft = None;
            true
        } else {
            false
        }
    }

    /// Registers or re-activates a local directory path as a workspace project, promoting
    /// recently opened projects to the top of the list.
    pub fn open_local_workspace(&mut self, raw_path: &str) -> Option<String> {
        let normalized = normalize_local_workspace_path(raw_path);
        if normalized.is_empty() {
            return None;
        }
        if let Some(pos) = self
            .workspaces
            .iter()
            .position(|w| w.path.eq_ignore_ascii_case(&normalized))
        {
            let mut existing = self.workspaces.remove(pos);
            existing.last_active_label = "刚刚".to_string();
            let id = existing.id.clone();
            self.workspaces.insert(0, existing);
            self.active_workspace_id = id.clone();
            return Some(id);
        }

        let id = format!("ws-local-{}", self.next_workspace_seq);
        self.next_workspace_seq += 1;
        let project = WorkspaceProject::from_local_path(id.clone(), &normalized);
        self.workspaces.insert(0, project);
        self.active_workspace_id = id.clone();
        Some(id)
    }

    /// Activates the built-in「未分类」default workspace in memory (offline / test mode),
    /// inserting it if absent and returning [`UNCATEGORIZED_WORKSPACE_ID`] (`WO-113`).
    pub fn open_uncategorized_workspace(&mut self) -> String {
        if let Some(pos) = self
            .workspaces
            .iter()
            .position(|w| is_uncategorized_workspace_id(&w.id))
        {
            let mut existing = self.workspaces.remove(pos);
            existing.name = UNCATEGORIZED_WORKSPACE_NAME.to_string();
            existing.last_active_label = "刚刚".to_string();
            existing.is_unity_project = false;
            self.workspaces.insert(0, existing);
        } else {
            let dir = default_uncategorized_workspace_dir();
            let project = WorkspaceProject::uncategorized_at(&dir.to_string_lossy());
            self.workspaces.insert(0, project);
        }
        self.active_workspace_id = UNCATEGORIZED_WORKSPACE_ID.to_string();
        UNCATEGORIZED_WORKSPACE_ID.to_string()
    }

    pub fn draft_for(&self, thread_id: Option<&str>) -> &str {
        self.drafts
            .get(&thread_id.map(str::to_string))
            .map(|d| d.text.as_str())
            .unwrap_or("")
    }

    pub fn draft_references_for(&self, thread_id: Option<&str>) -> &[ThreadReference] {
        self.drafts
            .get(&thread_id.map(str::to_string))
            .map(|d| d.references.as_slice())
            .unwrap_or(&[])
    }

    pub fn draft_annotations_for(&self, thread_id: Option<&str>) -> &[DraftAnnotation] {
        self.drafts
            .get(&thread_id.map(str::to_string))
            .map(|d| d.annotations.as_slice())
            .unwrap_or(&[])
    }

    pub fn draft_version_for(&self, thread_id: Option<&str>) -> u64 {
        self.drafts
            .get(&thread_id.map(str::to_string))
            .map_or(0, |d| d.version)
    }

    pub fn draft_payload_for(&self, thread_id: Option<&str>) -> DraftPayload {
        self.drafts
            .get(&thread_id.map(str::to_string))
            .cloned()
            .unwrap_or_else(|| DraftPayload::empty_for(thread_id, 0))
    }

    /// Updates composer draft text for `thread_id`, preserving attached references and bumping
    /// the shared monotonic `draft_version`.
    pub fn set_draft(&mut self, thread_id: Option<&str>, text: String) {
        let _ = self.set_draft_text(thread_id, text);
    }

    /// Updates composer draft text for `thread_id`, preserving attached references, bumping
    /// `version` if text changed, and returning the updated [`DraftPayload`].
    pub fn set_draft_text(&mut self, thread_id: Option<&str>, text: String) -> DraftPayload {
        let key = thread_id.map(str::to_string);
        let entry = self
            .drafts
            .entry(key)
            .or_insert_with(|| DraftPayload::empty_for(thread_id, 0));
        if entry.text != text {
            entry.text = text;
            entry.version = entry.version.saturating_add(1);
        }
        entry.clone()
    }

    /// Attaches a deduplicated [`ThreadReference`] chip to `thread_id`'s draft, incrementing
    /// the shared `draft_version`. Returns `None` if an identical reference is already attached.
    pub fn attach_draft_reference(
        &mut self,
        thread_id: Option<&str>,
        reference: ThreadReference,
    ) -> Option<DraftPayload> {
        let key = thread_id.map(str::to_string);
        let entry = self
            .drafts
            .entry(key)
            .or_insert_with(|| DraftPayload::empty_for(thread_id, 0));
        if entry
            .references
            .iter()
            .any(|existing| existing.matches_same_thread(&reference))
        {
            return None;
        }
        entry.references.push(reference);
        entry.version = entry.version.saturating_add(1);
        Some(entry.clone())
    }

    /// Removes a [`ThreadReference`] chip by URI (or thread ID) from `thread_id`'s draft,
    /// incrementing the shared `draft_version`. Returns `None` if no matching chip existed.
    pub fn remove_draft_reference(
        &mut self,
        thread_id: Option<&str>,
        uri_or_thread_id: &str,
    ) -> Option<DraftPayload> {
        let key = thread_id.map(str::to_string);
        let entry = self.drafts.get_mut(&key)?;
        let before = entry.references.len();
        entry
            .references
            .retain(|r| r.uri != uri_or_thread_id && r.thread_id != uri_or_thread_id);
        if entry.references.len() == before {
            return None;
        }
        entry.version = entry.version.saturating_add(1);
        Some(entry.clone())
    }

    /// Inserts or updates a [`DraftAnnotation`] card on `thread_id`'s draft, incrementing the
    /// shared `draft_version` so text, reference chips, and annotations stay under one lock (`V3-11`).
    pub fn upsert_draft_annotation(
        &mut self,
        thread_id: Option<&str>,
        annotation: DraftAnnotation,
    ) -> DraftPayload {
        let key = thread_id.map(str::to_string);
        let entry = self
            .drafts
            .entry(key)
            .or_insert_with(|| DraftPayload::empty_for(thread_id, 0));
        if let Some(existing) = entry.annotations.iter_mut().find(|a| a.id == annotation.id) {
            *existing = annotation;
        } else {
            entry.annotations.push(annotation);
        }
        entry.version = entry.version.saturating_add(1);
        entry.clone()
    }

    /// Updates the note of an existing [`DraftAnnotation`] by ID, incrementing `draft_version`.
    pub fn update_draft_annotation_note(
        &mut self,
        thread_id: Option<&str>,
        annotation_id: &str,
        note: String,
    ) -> Option<DraftPayload> {
        let key = thread_id.map(str::to_string);
        let entry = self.drafts.get_mut(&key)?;
        let existing = entry.annotations.iter_mut().find(|a| a.id == annotation_id)?;
        if existing.note == note {
            return None;
        }
        existing.note = note;
        entry.version = entry.version.saturating_add(1);
        Some(entry.clone())
    }

    /// Removes one [`DraftAnnotation`] by ID from `thread_id`'s draft, incrementing `draft_version`.
    pub fn remove_draft_annotation(
        &mut self,
        thread_id: Option<&str>,
        annotation_id: &str,
    ) -> Option<DraftPayload> {
        let key = thread_id.map(str::to_string);
        let entry = self.drafts.get_mut(&key)?;
        let before = entry.annotations.len();
        entry.annotations.retain(|a| a.id != annotation_id);
        if entry.annotations.len() == before {
            return None;
        }
        entry.version = entry.version.saturating_add(1);
        Some(entry.clone())
    }

    /// Returns attached local [`ImageAttachment`]s for `thread_id`'s draft (`V3-14`).
    pub fn draft_images_for(&self, thread_id: Option<&str>) -> &[ImageAttachment] {
        self.drafts
            .get(&thread_id.map(str::to_string))
            .map(|d| d.images.as_slice())
            .unwrap_or(&[])
    }

    /// Attaches one validated [`ImageAttachment`] to `thread_id`'s draft, enforcing per-message
    /// count and aggregate byte caps and incrementing the shared `draft_version` lock (`V3-14`).
    pub fn attach_draft_image(
        &mut self,
        thread_id: Option<&str>,
        image: ImageAttachment,
    ) -> Result<DraftPayload, String> {
        let key = thread_id.map(str::to_string);
        let entry = self
            .drafts
            .entry(key)
            .or_insert_with(|| DraftPayload::empty_for(thread_id, 0));
        validate_draft_image_addition(&entry.images, &image)?;
        entry.images.push(image);
        entry.version = entry.version.saturating_add(1);
        Ok(entry.clone())
    }

    /// Removes one [`ImageAttachment`] by `attachment_id` from `thread_id`'s draft, incrementing
    /// the shared `draft_version` lock (`V3-14`).
    pub fn remove_draft_image(
        &mut self,
        thread_id: Option<&str>,
        attachment_id: &str,
    ) -> Option<DraftPayload> {
        let key = thread_id.map(str::to_string);
        let entry = self.drafts.get_mut(&key)?;
        let before = entry.images.len();
        entry.images.retain(|img| img.id != attachment_id);
        if entry.images.len() == before {
            return None;
        }
        entry.version = entry.version.saturating_add(1);
        Some(entry.clone())
    }

    /// Returns attached local [`FilePathAttachment`]s for `thread_id`'s draft (`WO-012`).
    pub fn draft_files_for(&self, thread_id: Option<&str>) -> &[FilePathAttachment] {
        self.drafts
            .get(&thread_id.map(str::to_string))
            .map(|d| d.files.as_slice())
            .unwrap_or(&[])
    }

    /// Attaches one deduplicated [`FilePathAttachment`] to `thread_id`'s draft, incrementing the
    /// shared `draft_version` lock (`WO-012`). Returns `None` when an identical path is already
    /// attached.
    pub fn attach_draft_file(
        &mut self,
        thread_id: Option<&str>,
        file: FilePathAttachment,
    ) -> Option<DraftPayload> {
        let key = thread_id.map(str::to_string);
        let entry = self
            .drafts
            .entry(key)
            .or_insert_with(|| DraftPayload::empty_for(thread_id, 0));
        if entry
            .files
            .iter()
            .any(|existing| existing.matches_same_path(&file))
        {
            return None;
        }
        entry.files.push(file);
        entry.version = entry.version.saturating_add(1);
        Some(entry.clone())
    }

    /// Removes one [`FilePathAttachment`] by path from `thread_id`'s draft, incrementing the
    /// shared `draft_version` lock (`WO-012`).
    pub fn remove_draft_file(
        &mut self,
        thread_id: Option<&str>,
        path: &str,
    ) -> Option<DraftPayload> {
        let key = thread_id.map(str::to_string);
        let entry = self.drafts.get_mut(&key)?;
        let before = entry.files.len();
        entry
            .files
            .retain(|f| !FilePathAttachment::matches_path_str(&f.path, path));
        if entry.files.len() == before {
            return None;
        }
        entry.version = entry.version.saturating_add(1);
        Some(entry.clone())
    }

    /// Clears text, references, annotations, images, and files for `thread_id` ONLY when the
    /// current local `version` is `<= expected_version` (guards against late submit receipts wiping
    /// newer edits, `M4-06`/`V3-14`/`WO-012`).
    pub fn clear_draft_if_version_matches(
        &mut self,
        thread_id: Option<&str>,
        expected_version: u64,
    ) -> bool {
        let key = thread_id.map(str::to_string);
        let Some(entry) = self.drafts.get_mut(&key) else {
            return true;
        };
        if entry.version > expected_version {
            return false;
        }
        entry.text.clear();
        entry.references.clear();
        entry.annotations.clear();
        entry.images.clear();
        entry.files.clear();
        entry.version = expected_version;
        true
    }

    /// Hydrates a draft loaded from SQLite without overwriting newer local edits.
    pub fn hydrate_draft_from_db(
        &mut self,
        thread_id: Option<&str>,
        loaded: Option<DraftPayload>,
    ) {
        let key = thread_id.map(str::to_string);
        let existing_version = self.drafts.get(&key).map_or(0, |d| d.version);
        match loaded {
            Some(mut payload) => {
                if payload.version >= existing_version {
                    payload.draft_key = DraftPayload::draft_key_for(thread_id);
                    self.drafts.insert(key, payload);
                }
            }
            None => {
                // Only clear if we have never edited locally (version == 0).
                if existing_version == 0 {
                    self.drafts.remove(&key);
                }
            }
        }
    }

    fn hydrate_drafts_from_snapshot(
        &mut self,
        legacy_drafts: &BTreeMap<Option<String>, String>,
        versioned_drafts: &BTreeMap<Option<String>, DraftPayload>,
    ) {
        if !versioned_drafts.is_empty() {
            for (key, payload) in versioned_drafts {
                self.hydrate_draft_from_db(key.as_deref(), Some(payload.clone()));
            }
            return;
        }
        for (key, text) in legacy_drafts {
            let payload = DraftPayload {
                draft_key: DraftPayload::draft_key_for(key.as_deref()),
                text: text.clone(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
                files: Vec::new(),
                version: 0,
            };
            self.hydrate_draft_from_db(key.as_deref(), Some(payload));
        }
    }

    /// Prepends the next older archived history page into `thread_id`'s transcript.
    ///
    /// Returns the number of prepended items (0 if no older pages remain or thread not found).
    pub fn load_earlier_history(&mut self, thread_id: &str) -> usize {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return 0;
        };
        let Some(page) = thread.archived_history_pages.pop() else {
            return 0;
        };
        let count = page.len();
        thread.transcript.splice(0..0, page);
        count
    }

    /// Prepends older in-memory `archived_history_pages` until `target_item_id` is resident in
    /// `thread_id`'s `transcript` (pure in-memory / demo fallback for Prompt Anchor Rail, `WO-028`).
    pub fn load_earlier_history_until_item(&mut self, thread_id: &str, target_item_id: &str) -> usize {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return 0;
        };
        if thread
            .transcript
            .iter()
            .any(|item| item.id() == target_item_id)
        {
            return 0;
        }
        let mut total_prepended = 0usize;
        while let Some(page) = thread.archived_history_pages.pop() {
            let contains_target = page.iter().any(|item| item.id() == target_item_id);
            total_prepended = total_prepended.saturating_add(page.len());
            thread.transcript.splice(0..0, page);
            if contains_target {
                break;
            }
        }
        total_prepended
    }

    /// Updates the cached SQLite-backed prompt anchors for `thread_id` (`WO-028`).
    pub fn apply_thread_prompt_anchors(
        &mut self,
        thread_id: String,
        anchors: Vec<ThreadPromptAnchor>,
    ) {
        self.prompt_anchors.insert(thread_id, anchors);
    }

    /// Clears cached prompt anchors for `thread_id` (`WO-028`).
    pub fn clear_prompt_anchors_for(&mut self, thread_id: &str) {
        self.prompt_anchors.remove(thread_id);
    }

    /// Returns the prompt anchors for `thread`:
    /// - When `thread` is the active remote thread, derives anchors strictly from the remote
    ///   host's `items_by_seq` (host-isolated, never consulting local SQLite `prompt_anchors`);
    /// - Otherwise prefers the authoritative local SQLite cache populated by
    ///   `CoreEvent::ThreadPromptAnchorsLoaded`, falling back to in-memory derivation (`WO-028`).
    pub fn prompt_anchors_for_thread(&self, thread: &ThreadSummary) -> Vec<ThreadPromptAnchor> {
        if let Some(ref remote) = self.active_remote_thread
            && std::ptr::eq(&remote.thread, thread)
        {
            let sequenced: Vec<(i64, &TranscriptItem)> = remote
                .items_by_seq
                .iter()
                .map(|(seq, entry)| (*seq, &entry.item))
                .collect();
            return build_prompt_anchors_from_items(sequenced);
        }
        if let Some(cached) = self.prompt_anchors.get(&thread.id) {
            return cached.clone();
        }
        let is_active = self.active_thread_id.as_deref() == Some(thread.id.as_str());
        let archived_count: usize = thread.archived_history_pages.iter().map(Vec::len).sum();
        let base_seq: i64 = thread
            .earliest_loaded_seq
            .map(|earliest| earliest.saturating_sub(archived_count as i64).max(1))
            .unwrap_or(1);
        let mut next_seq = base_seq;
        let mut sequenced: Vec<(i64, &TranscriptItem)> =
            Vec::with_capacity(archived_count + thread.transcript.len());
        for page in &thread.archived_history_pages {
            for item in page {
                sequenced.push((next_seq, item));
                next_seq = next_seq.saturating_add(1);
            }
        }
        for item in &thread.transcript {
            let seq = if is_active {
                self.active_thread_item_seqs
                    .get(item.id())
                    .copied()
                    .unwrap_or(next_seq)
            } else {
                next_seq
            };
            next_seq = seq.saturating_add(1);
            sequenced.push((seq, item));
        }
        build_prompt_anchors_from_items(sequenced)
    }

    /// Commits a coalesced [`StreamBatchFlush`] into the target thread's transcript, updating an
    /// existing matching assistant message in place or appending a new streaming assistant message.
    pub fn apply_stream_batch(&mut self, batch: &StreamBatchFlush) -> Option<StreamApplyResult> {
        if batch.delta.is_empty() {
            return None;
        }
        let thread = self.threads.iter_mut().find(|t| t.id == batch.thread_id)?;
        if !thread.transcript_loaded {
            return None;
        }
        if let Some(index) = thread
            .transcript
            .iter()
            .rposition(|item| item.id() == batch.item_id)
        {
            let can_append = matches!(
                &thread.transcript[index],
                TranscriptItem::AssistantMessage {
                    is_streaming: true,
                    ..
                }
            ) && !thread.transcript[index + 1..]
                .iter()
                .any(|item| matches!(item, TranscriptItem::UserMessage { .. }));
            if can_append && thread.transcript[index].append_assistant_delta(&batch.delta) {
                thread.updated_label = "刚刚".into();
                return Some(StreamApplyResult::UpdatedExisting { index });
            }
        }

        let index = thread.transcript.len();
        thread.transcript.push(TranscriptItem::assistant(
            batch.item_id.clone(),
            batch.delta.clone(),
            "刚刚",
            true,
        ));
        thread.updated_label = "刚刚".into();
        Some(StreamApplyResult::AppendedNew { index })
    }

    /// Toggles collapsed/expanded state for a tool call card and returns its transcript index
    /// so the virtual list can remeasure only that row (supports both local and open remote views).
    pub fn toggle_tool_call(&mut self, thread_id: &str, tool_id: &str) -> Option<usize> {
        if let Some(view) = self.active_remote_thread.as_mut()
            && view.thread.id == thread_id
        {
            for entry in view.items_by_seq.values_mut() {
                if let TranscriptItem::ToolCall(record) = &mut entry.item
                    && record.id == tool_id
                {
                    record.toggle_expanded();
                    break;
                }
            }
            for (idx, item) in view.thread.transcript.iter_mut().enumerate() {
                if let TranscriptItem::ToolCall(record) = item
                    && record.id == tool_id
                {
                    record.toggle_expanded();
                    return Some(idx);
                }
            }
            return None;
        }
        let thread = self.threads.iter_mut().find(|t| t.id == thread_id)?;
        for (idx, item) in thread.transcript.iter_mut().enumerate() {
            if let TranscriptItem::ToolCall(record) = item
                && record.id == tool_id
            {
                record.toggle_expanded();
                return Some(idx);
            }
        }
        None
    }

    /// Toggles a single-select or multi-select option on a pending structured question card
    /// (supports both local threads and the currently opened remote thread view, `V3-06`).
    pub fn toggle_question_option(
        &mut self,
        thread_id: &str,
        interaction_id: &str,
        option_id: &str,
    ) -> Option<usize> {
        if let Some(view) = self.active_remote_thread.as_mut()
            && view.thread.id == thread_id
        {
            for entry in view.items_by_seq.values_mut() {
                if let TranscriptItem::Interaction { card, .. } = &mut entry.item
                    && card.id == interaction_id
                {
                    let _ = card.toggle_option(option_id);
                    break;
                }
            }
            for (idx, item) in view.thread.transcript.iter_mut().enumerate() {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.id == interaction_id
                    && card.toggle_option(option_id)
                {
                    return Some(idx);
                }
            }
            return None;
        }
        let thread = self.threads.iter_mut().find(|t| t.id == thread_id)?;
        for (idx, item) in thread.transcript.iter_mut().enumerate() {
            if let TranscriptItem::Interaction { card, .. } = item
                && card.id == interaction_id
                && card.toggle_option(option_id)
            {
                return Some(idx);
            }
        }
        None
    }

    /// Updates draft custom text on a pending structured question card
    /// (supports both local threads and the currently opened remote thread view, `V3-06`).
    pub fn set_question_free_text(
        &mut self,
        thread_id: &str,
        interaction_id: &str,
        text: String,
    ) -> Option<usize> {
        if let Some(view) = self.active_remote_thread.as_mut()
            && view.thread.id == thread_id
        {
            for entry in view.items_by_seq.values_mut() {
                if let TranscriptItem::Interaction { card, .. } = &mut entry.item
                    && card.id == interaction_id
                {
                    let _ = card.set_free_text(text.clone());
                    break;
                }
            }
            for (idx, item) in view.thread.transcript.iter_mut().enumerate() {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.id == interaction_id
                {
                    return card.set_free_text(text).then_some(idx);
                }
            }
            return None;
        }
        let thread = self.threads.iter_mut().find(|t| t.id == thread_id)?;
        for (idx, item) in thread.transcript.iter_mut().enumerate() {
            if let TranscriptItem::Interaction { card, .. } = item
                && card.id == interaction_id
            {
                return card.set_free_text(text).then_some(idx);
            }
        }
        None
    }

    /// Updates draft custom text on one specific prompt of a pending multi-question card (`WO-063`).
    pub fn set_question_prompt_free_text(
        &mut self,
        thread_id: &str,
        interaction_id: &str,
        prompt_index: usize,
        text: String,
    ) -> Option<usize> {
        if let Some(view) = self.active_remote_thread.as_mut()
            && view.thread.id == thread_id
        {
            for entry in view.items_by_seq.values_mut() {
                if let TranscriptItem::Interaction { card, .. } = &mut entry.item
                    && card.id == interaction_id
                {
                    let _ = card.set_prompt_free_text(prompt_index, text.clone());
                    break;
                }
            }
            for (idx, item) in view.thread.transcript.iter_mut().enumerate() {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.id == interaction_id
                {
                    return card
                        .set_prompt_free_text(prompt_index, text)
                        .then_some(idx);
                }
            }
            return None;
        }
        let thread = self.threads.iter_mut().find(|t| t.id == thread_id)?;
        for (idx, item) in thread.transcript.iter_mut().enumerate() {
            if let TranscriptItem::Interaction { card, .. } = item
                && card.id == interaction_id
            {
                return card
                    .set_prompt_free_text(prompt_index, text)
                    .then_some(idx);
            }
        }
        None
    }

    /// Resolves a pending approval card strictly once (subsequent calls return `false` idempotently).
    ///
    /// Records the final decision directly on the card, decrements sidebar inbox pending count by 1,
    /// and transitions the thread run state once all pending interactions on the thread are cleared.
    pub fn resolve_approval(
        &mut self,
        thread_id: &str,
        interaction_id: &str,
        approved: bool,
        note: Option<String>,
    ) -> bool {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return false;
        };
        let normalized_note = note
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());

        let mut summary_for_state = None;
        let mut resolved = false;
        for item in &mut thread.transcript {
            if let TranscriptItem::Interaction { card, .. } = item
                && card.id == interaction_id
            {
                if card.is_resolved() || !matches!(card.payload, InteractionPayload::Approval(_)) {
                    return false;
                }
                card.resolution = Some(if approved {
                    InteractionResolution::Approved {
                        note: normalized_note,
                    }
                } else {
                    InteractionResolution::Rejected {
                        note: normalized_note,
                    }
                });
                summary_for_state = card.resolution_summary();
                resolved = true;
                break;
            }
        }
        if !resolved {
            return false;
        }

        thread
            .pending_interactions
            .retain(|pending| pending.id != interaction_id);
        thread.updated_label = "刚刚".into();

        if thread.pending_interactions.is_empty() && thread.state == ThreadRunState::NeedsAttention
        {
            thread.state = if approved {
                ThreadRunState::Running {
                    action_summary: summary_for_state.unwrap_or_else(|| "审批已通过，继续执行…".into()),
                }
            } else {
                ThreadRunState::Idle
            };
        }
        if self.focused_interaction_id.as_deref() == Some(interaction_id) {
            self.focused_interaction_id = None;
        }
        true
    }

    /// Resolves a pending structured question card strictly once with selected options and/or custom
    /// free text (returns `false` if already resolved or if both selections and text are empty).
    pub fn resolve_question(
        &mut self,
        thread_id: &str,
        interaction_id: &str,
        selected_options: Vec<String>,
        free_text: Option<String>,
    ) -> bool {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return false;
        };
        let normalized_text = free_text
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let mut summary_for_state = None;
        let mut resolved = false;
        for item in &mut thread.transcript {
            if let TranscriptItem::Interaction { card, .. } = item
                && card.id == interaction_id
            {
                if card.is_resolved() {
                    return false;
                }
                let InteractionPayload::Question(detail) = &mut card.payload else {
                    return false;
                };
                // Filter to valid option IDs defined on the question card and preserve order without duplicates.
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
                    normalized_text
                } else {
                    None
                };
                if valid_selected.is_empty() && final_text.is_none() {
                    return false;
                }

                detail.draft_selected = valid_selected.clone();
                detail.draft_free_text = final_text.clone().unwrap_or_default();
                card.resolution = Some(InteractionResolution::Submitted {
                    selected_options: valid_selected,
                    free_text: final_text,
                });
                summary_for_state = card.resolution_summary();
                resolved = true;
                break;
            }
        }
        if !resolved {
            return false;
        }

        thread
            .pending_interactions
            .retain(|pending| pending.id != interaction_id);
        thread.updated_label = "刚刚".into();

        if thread.pending_interactions.is_empty() && thread.state == ThreadRunState::NeedsAttention
        {
            thread.state = ThreadRunState::Running {
                action_summary: summary_for_state.unwrap_or_else(|| "已提交回答，继续执行…".into()),
            };
        }
        if self.focused_interaction_id.as_deref() == Some(interaction_id) {
            self.focused_interaction_id = None;
        }
        true
    }

    /// Resolves a pending multi-question structured card strictly once (`WO-063`).
    pub fn resolve_multi_question(
        &mut self,
        thread_id: &str,
        interaction_id: &str,
        answers: Vec<QuestionPromptAnswer>,
    ) -> bool {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return false;
        };
        let mut summary_for_state = None;
        let mut resolved = false;
        for item in &mut thread.transcript {
            if let TranscriptItem::Interaction { card, .. } = item
                && card.id == interaction_id
            {
                if card.is_resolved() {
                    return false;
                }
                let InteractionPayload::Question(detail) = &mut card.payload else {
                    return false;
                };
                let Some(normalized) = detail.validate_and_apply_multi_answers(&answers) else {
                    return false;
                };
                card.resolution = Some(InteractionResolution::SubmittedMulti {
                    answers: normalized,
                });
                summary_for_state = card.resolution_summary();
                resolved = true;
                break;
            }
        }
        if !resolved {
            return false;
        }
        thread
            .pending_interactions
            .retain(|pending| pending.id != interaction_id);
        thread.updated_label = "刚刚".into();
        if thread.pending_interactions.is_empty() && thread.state == ThreadRunState::NeedsAttention
        {
            thread.state = ThreadRunState::Running {
                action_summary: summary_for_state.unwrap_or_else(|| "已提交回答，继续执行…".into()),
            };
        }
        if self.focused_interaction_id.as_deref() == Some(interaction_id) {
            self.focused_interaction_id = None;
        }
        true
    }

    /// Cancels a pending structured question card strictly once and updates inbox counts.
    pub fn cancel_question(&mut self, thread_id: &str, interaction_id: &str) -> bool {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return false;
        };
        let mut resolved = false;
        for item in &mut thread.transcript {
            if let TranscriptItem::Interaction { card, .. } = item
                && card.id == interaction_id
            {
                if card.is_resolved() || !matches!(card.payload, InteractionPayload::Question(_)) {
                    return false;
                }
                card.resolution = Some(InteractionResolution::Cancelled);
                resolved = true;
                break;
            }
        }
        if !resolved {
            return false;
        }

        thread
            .pending_interactions
            .retain(|pending| pending.id != interaction_id);
        thread.updated_label = "刚刚".into();
        if thread.pending_interactions.is_empty() && thread.state == ThreadRunState::NeedsAttention
        {
            thread.state = ThreadRunState::Idle;
        }
        if self.focused_interaction_id.as_deref() == Some(interaction_id) {
            self.focused_interaction_id = None;
        }
        true
    }

    /// Submits a message from either the centered empty-state composer or the bottom dock.
    ///
    /// - From empty state (`active_thread_id == None`): creates and activates a new thread
    ///   in `active_workspace_id` with the submitted user message as its first turn.
    /// - From an existing thread: appends the user message to that thread.
    pub fn submit_message(&mut self, raw_text: &str) -> Option<String> {
        let content = raw_text.trim();

        if let Some(thread_id) = self.active_thread_id.clone()
            && self.threads.iter().any(|t| t.id == thread_id)
        {
            let references = self.draft_references_for(Some(&thread_id)).to_vec();
            let annotations = self.draft_annotations_for(Some(&thread_id)).to_vec();
            let images = self.draft_images_for(Some(&thread_id)).to_vec();
            let files = self.draft_files_for(Some(&thread_id)).to_vec();
            let composed = compose_prompt_with_file_paths(content, &files);
            if composed.trim().is_empty() && annotations.is_empty() && images.is_empty() {
                return None;
            }
            let thread = self
                .threads
                .iter_mut()
                .find(|t| t.id == thread_id)
                .expect("thread verified to exist");
            let msg_id = format!("{}-msg-{}", thread.id, thread.transcript.len() + 1);
            thread.transcript.push(TranscriptItem::user_with_media(
                msg_id,
                composed,
                "刚刚",
                references,
                annotations,
                images,
            ));
            thread.updated_label = "刚刚".into();
            if matches!(
                thread.state,
                ThreadRunState::Idle | ThreadRunState::Completed
            ) {
                thread.state = ThreadRunState::Running {
                    action_summary: "已发送，等待 Harness 响应…".into(),
                };
                thread.turn_metrics.elapsed_secs = Some(0);
            }
            let ver = self.draft_version_for(Some(&thread_id));
            self.clear_draft_if_version_matches(Some(&thread_id), ver);
            return Some(thread_id);
        }

        let annotations = self.draft_annotations_for(None).to_vec();
        let images = self.draft_images_for(None).to_vec();
        let files = self.draft_files_for(None).to_vec();
        let composed = compose_prompt_with_file_paths(content, &files);
        if composed.trim().is_empty() && annotations.is_empty() && images.is_empty() {
            return None;
        }
        let thread_id = format!("thr-new-{}", self.next_thread_seq);
        self.next_thread_seq += 1;
        let title_source = if !content.is_empty() {
            content.to_string()
        } else if !annotations.is_empty() {
            annotations
                .first()
                .map(|ann| {
                    let note = ann.note.trim();
                    if !note.is_empty() {
                        note.to_string()
                    } else if !ann.quote.trim().is_empty() {
                        ann.quote.trim().to_string()
                    } else {
                        "批注".to_string()
                    }
                })
                .unwrap_or_else(|| "批注".to_string())
        } else if !files.is_empty() {
            if files.len() == 1 {
                files[0].display_name()
            } else {
                format!("文件（{} 个）", files.len())
            }
        } else if images.len() == 1 {
            format!("截图 · {}", images[0].display_name())
        } else {
            format!("截图（{} 张图片）", images.len())
        };
        let title = derive_thread_title(&title_source);
        let harness = self.selected_new_thread_harness;

        let references = self.draft_references_for(None).to_vec();
        let new_thread = ThreadSummary {
            id: thread_id.clone(),
            workspace_id: self.active_workspace_id.clone(),
            title,
            harness,
            native_session_id: None,
            model_id: Some(self.selected_model_id.clone()),
            thinking_level: Some(self.thinking_level),
            state: ThreadRunState::Running {
                action_summary: format!("已创建会话，准备派发给 {}…", harness.label()),
            },
            updated_label: "刚刚".into(),
            updated_at_ms: 0,
            turn_metrics: TurnMetrics {
                elapsed_secs: Some(0),
                context_used_tokens: None,
                context_window_tokens: None,
            },
            pending_interactions: Vec::new(),
            transcript: vec![TranscriptItem::user_with_media(
                format!("{thread_id}-msg-1"),
                composed,
                "刚刚",
                references,
                annotations,
                images,
            )],
            archived_history_pages: Vec::new(),
            total_transcript_items: 1,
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

        self.threads.insert(0, new_thread);
        self.active_thread_id = Some(thread_id.clone());
        self.focused_interaction_id = None;
        // Clear inbox-only filter so the newly created thread is immediately visible in the sidebar.
        self.filter.inbox_only = false;
        self.nav_tab = SidebarNavTab::Threads;
        let ver = self.draft_version_for(None);
        self.clear_draft_if_version_matches(None, ver);

        Some(thread_id)
    }
}

fn pinnable_item_fields(item: &TranscriptItem) -> Option<(&'static str, &str, &str)> {
    match item {
        TranscriptItem::UserMessage {
            content, timestamp, ..
        } if !content.trim().is_empty() => Some(("user", content.as_str(), timestamp.as_str())),
        TranscriptItem::AssistantMessage {
            content,
            timestamp,
            is_streaming: false,
            ..
        } if !content.trim().is_empty() => {
            Some(("assistant", content.as_str(), timestamp.as_str()))
        }
        _ => None,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_data_groups_by_local_workspace_and_counts_pending_interactions() {
        let store = WorkbenchStore::with_demo_data();

        assert_eq!(store.workspaces.len(), 3);
        assert_eq!(store.pending_interaction_count(), 3);

        let groups = store.filtered_workspace_groups();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].workspace.name, "gpui-harness-workbench");
        assert_eq!(groups[0].threads.len(), 3);
        assert_eq!(groups[1].workspace.name, "codex-protocol-lab");
        assert_eq!(groups[1].threads.len(), 2);
        assert_eq!(groups[2].workspace.name, "windows-ime-sandbox");
        assert_eq!(groups[2].threads.len(), 1);
    }

    #[test]
    fn search_query_filters_thread_titles_case_insensitively() {
        let mut store = WorkbenchStore::with_demo_data();
        store.set_search_query("schema");

        let groups = store.filtered_workspace_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].workspace.id, "ws-codex-lab");
        assert_eq!(groups[0].threads.len(), 1);
        assert_eq!(groups[0].threads[0].id, "thr-codex-rpc");

        store.set_search_query("不存在的标题关键字");
        assert!(store.filtered_workspace_groups().is_empty());
    }

    #[test]
    fn inbox_filter_shows_only_pending_threads_and_resolves_focused_interaction_index() {
        let mut store = WorkbenchStore::with_demo_data();
        store.toggle_inbox_filter();
        assert!(store.filter.inbox_only);

        let groups = store.filtered_workspace_groups();
        let visible_ids: Vec<&str> = groups
            .iter()
            .flat_map(|g| g.threads.iter().map(|t| t.id.as_str()))
            .collect();
        assert_eq!(visible_ids, vec!["thr-approval-exec", "thr-ime-dpi"]);

        // Clicking a thread while inbox filter is active automatically focuses its first pending card
        // and resolves its exact virtualized transcript row index.
        assert!(store.select_thread("thr-ime-dpi", None));
        assert_eq!(store.active_thread_id.as_deref(), Some("thr-ime-dpi"));
        assert_eq!(store.active_workspace_id, "ws-ime-sandbox");
        assert_eq!(
            store.focused_interaction_id.as_deref(),
            Some("req-ask-chrome-fallback")
        );
        assert_eq!(store.active_focused_interaction_index(), Some(2));

        // Explicit interaction focus overrides when jumping from the "需要你" section.
        store.toggle_inbox_filter();
        assert!(!store.filter.inbox_only);
        assert!(store.select_thread("thr-approval-exec", Some("req-approve-cargo-test")));
        assert_eq!(
            store.focused_interaction_id.as_deref(),
            Some("req-approve-cargo-test")
        );
        assert_eq!(store.active_focused_interaction_index(), Some(3));
    }

    #[test]
    fn capsule_navigation_switches_between_threads_and_projects_and_opens_workspace() {
        let mut store = WorkbenchStore::with_demo_data();
        assert_eq!(store.nav_tab, SidebarNavTab::Threads);

        store.set_nav_tab(SidebarNavTab::Projects);
        assert_eq!(store.nav_tab, SidebarNavTab::Projects);

        assert!(store.select_workspace("ws-codex-lab"));
        assert_eq!(store.active_workspace_id, "ws-codex-lab");

        let new_ws = store
            .open_local_workspace(r"D:\Projects\my-rust-agent\")
            .expect("valid path registers workspace");
        assert_eq!(store.active_workspace_id, new_ws);
        assert_eq!(store.workspaces[0].name, "my-rust-agent");
        assert_eq!(store.workspaces[0].short_badge, "M");

        // Starting a new thread from a project switches to empty state & Threads tab.
        store.start_new_thread(Some(&new_ws));
        assert!(store.is_empty_state());
        assert_eq!(store.nav_tab, SidebarNavTab::Threads);
    }

    #[test]
    fn empty_state_first_send_creates_and_activates_new_thread_with_user_message() {
        let mut store = WorkbenchStore::with_demo_data();
        store.toggle_inbox_filter();
        store.start_new_thread(Some("ws-codex-lab"));

        assert!(store.is_empty_state());
        assert_eq!(store.submit_message("   \n\t "), None);

        let created_id = store
            .submit_message("实现 Codex app-server 断连后的原生历史核对")
            .expect("non-empty prompt creates thread");

        assert!(!store.is_empty_state());
        assert_eq!(store.active_thread_id.as_deref(), Some(created_id.as_str()));
        assert!(!store.filter.inbox_only);

        let thread = store.active_thread().expect("newly created thread active");
        assert_eq!(thread.workspace_id, "ws-codex-lab");
        assert_eq!(thread.harness, HarnessKind::Codex);
        assert_eq!(thread.transcript.len(), 1);
        assert_eq!(
            thread.transcript[0].copyable_message_text(),
            Some("实现 Codex app-server 断连后的原生历史核对")
        );
    }

    #[test]
    fn store_prepends_archived_history_pages_and_applies_batched_stream_deltas() {
        let mut store = WorkbenchStore::with_demo_data();
        let initial_len = store.active_thread().unwrap().transcript.len();
        let first_id_before = store.active_thread().unwrap().transcript[0].id().to_string();

        // Load one older history page -> prepended at index 0 while preserving prior item IDs.
        let prepended = store.load_earlier_history("thr-m0-layout");
        assert_eq!(prepended, 3);
        let thread = store.active_thread().unwrap();
        assert_eq!(thread.transcript.len(), initial_len + prepended);
        assert_eq!(thread.transcript[prepended].id(), first_id_before);
        assert_eq!(thread.archived_history_page_count(), 1);

        // Stream deltas into a brand-new tail item, then append in place to the same item.
        let first_batch = StreamBatchFlush {
            thread_id: "thr-m0-layout".into(),
            item_id: "msg-stream-99".into(),
            delta: "流式段落第一段".into(),
            merged_chunks: 4,
        };
        let appended = store
            .apply_stream_batch(&first_batch)
            .expect("creates new assistant message");
        assert_eq!(
            appended,
            StreamApplyResult::AppendedNew {
                index: initial_len + prepended
            }
        );

        let second_batch = StreamBatchFlush {
            thread_id: "thr-m0-layout".into(),
            item_id: "msg-stream-99".into(),
            delta: "\n\n```rust\nlet x = 1;".into(),
            merged_chunks: 3,
        };
        let updated = store
            .apply_stream_batch(&second_batch)
            .expect("updates existing assistant message in place");
        assert_eq!(
            updated,
            StreamApplyResult::UpdatedExisting {
                index: initial_len + prepended
            }
        );

        let tail = store.active_thread().unwrap().transcript.last().unwrap();
        assert_eq!(
            tail.copyable_message_text(),
            Some("流式段落第一段\n\n```rust\nlet x = 1;")
        );
    }

    #[test]
    fn tool_call_categories_statuses_expand_toggle_and_unified_diff_stats() {
        let mut store = WorkbenchStore::with_demo_data();
        let thread = store.active_thread().expect("default thread active");

        let tools: Vec<&ToolCallRecord> = thread
            .transcript
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::ToolCall(rec) => Some(rec),
                _ => None,
            })
            .collect();

        // Demo replay covers all 5 categories and all 3 execution statuses.
        for cat in [
            ToolCategory::Read,
            ToolCategory::Edit,
            ToolCategory::Exec,
            ToolCategory::Web,
            ToolCategory::Agent,
        ] {
            assert!(
                tools.iter().any(|t| t.category == cat),
                "missing tool category {cat:?}"
            );
        }
        assert!(tools.iter().any(|t| t.status == ToolStatus::Running));
        assert!(tools.iter().any(|t| t.status == ToolStatus::Succeeded));
        assert!(tools.iter().any(|t| t.status == ToolStatus::Failed));

        // Edit tool parses real unified diffs with exact line numbers and +N -M counts.
        let edit_tool = tools
            .iter()
            .find(|t| t.id == "tool-2")
            .expect("edit tool present");
        let (add, del) = edit_tool.diff_stats().expect("edit tool has diff stats");
        assert_eq!((add, del), (10, 1));
        assert!(edit_tool.expanded);

        // Toggle expand/collapse returns exact row index and flips state cleanly.
        let toggled_idx = store
            .toggle_tool_call("thr-m0-layout", "tool-2")
            .expect("tool-2 toggled");
        match &store.active_thread().unwrap().transcript[toggled_idx] {
            TranscriptItem::ToolCall(rec) => assert!(!rec.expanded),
            other => panic!("expected ToolCall, got {other:?}"),
        }
        assert_eq!(
            store.toggle_tool_call("thr-m0-layout", "tool-2"),
            Some(toggled_idx)
        );
        match &store.active_thread().unwrap().transcript[toggled_idx] {
            TranscriptItem::ToolCall(rec) => assert!(rec.expanded),
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn approval_approve_reject_is_strictly_single_resolution_and_syncs_inbox_filter() {
        let mut store = WorkbenchStore::with_demo_data();
        store.toggle_inbox_filter();
        assert_eq!(store.pending_interaction_count(), 3);

        // Approve the first command approval -> inbox count drops 3 -> 2, card retains conclusion.
        assert!(store.resolve_approval(
            "thr-approval-exec",
            "req-approve-cargo-test",
            true,
            Some("确认只在本地跑单测".into()),
        ));
        assert_eq!(store.pending_interaction_count(), 2);

        // Re-submitting or trying to reject an already-resolved approval is idempotently ignored.
        assert!(!store.resolve_approval(
            "thr-approval-exec",
            "req-approve-cargo-test",
            false,
            None,
        ));
        assert_eq!(store.pending_interaction_count(), 2);

        // Thread still has 1 pending file-change approval, so it remains in inbox filter.
        let visible_mid: Vec<&str> = store
            .filtered_workspace_groups()
            .iter()
            .flat_map(|g| g.threads.iter().map(|t| t.id.as_str()))
            .collect();
        assert_eq!(visible_mid, vec!["thr-approval-exec", "thr-ime-dpi"]);

        // Reject the second approval -> inbox count drops 2 -> 1, thread automatically leaves inbox list.
        assert!(store.resolve_approval(
            "thr-approval-exec",
            "req-approve-patch-window",
            false,
            Some("暂不改窗口代码".into()),
        ));
        assert_eq!(store.pending_interaction_count(), 1);
        assert!(!store.resolve_approval(
            "thr-approval-exec",
            "req-approve-patch-window",
            true,
            None,
        ));

        let visible_after: Vec<&str> = store
            .filtered_workspace_groups()
            .iter()
            .flat_map(|g| g.threads.iter().map(|t| t.id.as_str()))
            .collect();
        assert_eq!(visible_after, vec!["thr-ime-dpi"]);

        // Verify both audit trails are preserved on the transcript cards themselves.
        let approval_thread = store
            .threads
            .iter()
            .find(|t| t.id == "thr-approval-exec")
            .unwrap();
        assert_eq!(approval_thread.state, ThreadRunState::Idle);
        let cmd_card = approval_thread
            .transcript
            .iter()
            .find_map(|it| match it {
                TranscriptItem::Interaction { card, .. }
                    if card.id == "req-approve-cargo-test" =>
                {
                    Some(card)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            cmd_card.resolution_summary().as_deref(),
            Some("已批准：确认只在本地跑单测")
        );
        let file_card = approval_thread
            .transcript
            .iter()
            .find_map(|it| match it {
                TranscriptItem::Interaction { card, .. }
                    if card.id == "req-approve-patch-window" =>
                {
                    Some(card)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            file_card.resolution_summary().as_deref(),
            Some("已拒绝：暂不改窗口代码")
        );
    }

    #[test]
    fn structured_question_supports_single_multi_free_text_cancel_and_idempotency() {
        let mut store = WorkbenchStore::with_demo_data();
        assert_eq!(store.pending_interaction_count(), 3);

        // Single-select question on `thr-ime-dpi`: switching option replaces previous selection.
        assert!(
            store
                .toggle_question_option("thr-ime-dpi", "req-ask-chrome-fallback", "opt-native-fallback")
                .is_some()
        );
        assert!(
            store
                .set_question_free_text(
                    "thr-ime-dpi",
                    "req-ask-chrome-fallback",
                    "125% 多屏也保持一致".into(),
                )
                .is_some()
        );

        // Empty submission is rejected while still pending.
        assert!(!store.resolve_question(
            "thr-ime-dpi",
            "req-ask-chrome-fallback",
            Vec::new(),
            Some("   ".into()),
        ));
        assert_eq!(store.pending_interaction_count(), 3);

        // Valid single-select + free text submission resolves once and decrements inbox count.
        assert!(store.resolve_question(
            "thr-ime-dpi",
            "req-ask-chrome-fallback",
            vec![
                "opt-native-fallback".into(),
                "opt-custom-default".into(), // single-select keeps only the first valid option
            ],
            Some("125% 多屏也保持一致".into()),
        ));
        assert_eq!(store.pending_interaction_count(), 2);

        // Duplicate submit or cancel after resolution is idempotently ignored.
        assert!(!store.resolve_question(
            "thr-ime-dpi",
            "req-ask-chrome-fallback",
            vec!["opt-custom-default".into()],
            None,
        ));
        assert!(!store.cancel_question("thr-ime-dpi", "req-ask-chrome-fallback"));
        assert!(
            store
                .toggle_question_option("thr-ime-dpi", "req-ask-chrome-fallback", "opt-custom-default")
                .is_none()
        );

        let ime_thread = store.threads.iter().find(|t| t.id == "thr-ime-dpi").unwrap();
        let q_card = ime_thread
            .transcript
            .iter()
            .find_map(|it| match it {
                TranscriptItem::Interaction { card, .. }
                    if card.id == "req-ask-chrome-fallback" =>
                {
                    Some(card)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            q_card.resolution_summary().as_deref(),
            Some("已提交：高 DPI 默认切换原生系统标题栏；补充：125% 多屏也保持一致")
        );

        // Multi-select question card supports toggling multiple options and cancellation.
        let mut multi_card = InteractionCard {
            id: "req-multi".into(),
            related_tool_id: None,
            title: "选择验证项".into(),
            summary: "选择验证项".into(),
            payload: InteractionPayload::Question(QuestionDetail {
                prompt: "选择需要启用的检查项：".into(),
                multi_select: true,
                options: vec![
                    QuestionOption {
                        id: "a".into(),
                        label: "Clippy".into(),
                        description: None,
                    },
                    QuestionOption {
                        id: "b".into(),
                        label: "Release".into(),
                        description: None,
                    },
                ],
                allow_free_text: true,
                multiline: false,
                free_text_placeholder: None,
                draft_selected: Vec::new(),
                draft_free_text: String::new(),
                ..Default::default()
            }),
            resolution: None,
        };
        assert!(!multi_card.can_submit_question());
        assert!(multi_card.toggle_option("a"));
        assert!(multi_card.toggle_option("b"));
        assert!(multi_card.can_submit_question());
        if let InteractionPayload::Question(ref q) = multi_card.payload {
            assert_eq!(q.draft_selected, vec!["a", "b"]);
        }
        assert!(multi_card.toggle_option("a"));
        if let InteractionPayload::Question(ref q) = multi_card.payload {
            assert_eq!(q.draft_selected, vec!["b"]);
        }
    }

    #[test]
    fn right_panel_aggregates_only_confirmed_file_changes_and_formats_unmeasured_memory() {
        let store = WorkbenchStore::with_demo_data();

        // Active thread has 2 confirmed diffs (`transcript.rs`, `thread/mod.rs`) and 1 failed unconfirmed diff (`theme/mod.rs`).
        let main_thread = store.active_thread().unwrap();
        let changes = main_thread.confirmed_file_changes();
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].path, "crates/core/src/model/transcript.rs");
        assert_eq!((changes[0].additions, changes[0].deletions), (8, 0));
        assert_eq!(changes[1].path, "crates/app/src/thread/mod.rs");
        assert_eq!((changes[1].additions, changes[1].deletions), (2, 1));
        assert!(
            !changes
                .iter()
                .any(|f| f.path == "crates/app/src/theme/mod.rs"),
            "failed/unconfirmed diff must never appear in confirmed changes"
        );
        assert_eq!(main_thread.confirmed_diff_totals(), (2, 10, 1));

        // Thread with no confirmed edits returns an empty list (clean empty state).
        let empty_changes_thread = store
            .threads
            .iter()
            .find(|t| t.id == "thr-completed-tokens")
            .unwrap();
        assert!(empty_changes_thread.confirmed_file_changes().is_empty());

        // Same-file edits across multiple succeeded tools merge cleanly into one grouped entry.
        let tool_a = ToolCallRecord {
            id: "t-a".into(),
            category: ToolCategory::Edit,
            tool_name: "edit".into(),
            summary: "edit 1".into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Diff {
                files: vec![UnifiedDiffFile::from_unified_diff(
                    "src/lib.rs",
                    "@@ -1,1 +1,2 @@\n fn a() {}\n+fn b() {}",
                    true,
                )],
            },
            expanded: false,
        };
        let tool_b = ToolCallRecord {
            id: "t-b".into(),
            category: ToolCategory::Edit,
            tool_name: "edit".into(),
            summary: "edit 2".into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Diff {
                files: vec![UnifiedDiffFile::from_unified_diff(
                    "src/lib.rs",
                    "@@ -10,2 +11,1 @@\n-fn old() {}\n fn keep() {}",
                    true,
                )],
            },
            expanded: false,
        };
        let merged = aggregate_confirmed_file_changes([&tool_a, &tool_b]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].hunks.len(), 2);
        assert_eq!((merged[0].additions, merged[0].deletions), (1, 1));

        // Memory readings default to explicit unmeasured zero-process state (never fabricated).
        assert_eq!(store.memory_readings.active_harness_processes, 0);
        assert_eq!(store.memory_readings.harness_headline(), "0 进程");
        assert!(store.memory_readings.harness_subtitle().contains("待采样"));
        assert_eq!(MemoryReadings::format_mib(None), "待采样");
        assert_eq!(MemoryReadings::format_mib(Some(51_200)), "50.0 MiB");
    }

    #[test]
    fn model_and_thinking_selection_and_stop_active_turn_write_audit_notice() {
        let mut store = WorkbenchStore::with_demo_data();
        assert_eq!(store.selected_model().unwrap().id, "gpt-5.3-codex");
        assert_eq!(store.thinking_level, ThinkingLevel::High);

        assert!(store.select_model("claude-sonnet-4"));
        assert_eq!(store.selected_model().unwrap().harness, HarnessKind::Pi);
        assert!(!store.select_model("non-existent-model"));

        let next_model = store.cycle_model().unwrap().id.clone();
        assert_eq!(next_model, "gemini-2.5-pro");

        store.set_thinking_level(ThinkingLevel::Low);
        assert_eq!(store.thinking_level, ThinkingLevel::Low);
        assert_eq!(store.cycle_thinking_level(), ThinkingLevel::Medium);

        // Active demo thread is running with an active running tool; stopping writes an audit trail.
        assert!(store.is_active_thread_running());
        assert!(store.tick_active_turn_elapsed(5));
        assert_eq!(store.active_turn_metrics().elapsed_secs, Some(19));

        let len_before = store.active_thread().unwrap().transcript.len();
        let outcome = store.stop_active_turn().expect("running turn stops cleanly");
        assert_eq!(outcome.thread_id, "thr-m0-layout");
        assert_eq!(outcome.notice_index, len_before);
        assert!(!outcome.interrupted_tool_indices.is_empty());
        assert!(!store.is_active_thread_running());
        assert_eq!(store.active_thread().unwrap().state, ThreadRunState::Idle);
        match store.active_thread().unwrap().transcript.last().unwrap() {
            TranscriptItem::SystemNotice { content, .. } => {
                assert!(content.contains("已手动停止当前回合"));
                assert!(content.contains("19s"));
            }
            other => panic!("expected SystemNotice audit trail, got {other:?}"),
        }

        // Calling stop_active_turn again on an idle thread is an idempotent no-op.
        assert!(store.stop_active_turn().is_none());
        assert!(!store.tick_active_turn_elapsed(3));

        // Empty state reports truthful all-None turn metrics (never fabricated).
        let empty = WorkbenchStore::empty_state();
        assert!(empty.is_empty_state());
        assert_eq!(empty.active_turn_metrics(), TurnMetrics::empty());
    }

    #[test]
    fn evict_inactive_thread_caches_releases_transcripts_diffs_and_payload_slices_on_switch() {
        let mut store = WorkbenchStore::with_demo_data();
        store.persistence_backed = true;
        store.payload_blob_metas.insert(
            "tool-2".into(),
            PayloadBlobMeta {
                item_id: "tool-2".into(),
                thread_id: "thr-m0-layout".into(),
                kind: PayloadBlobKind::UnifiedDiff,
                byte_len: 16_384,
                line_count: 420,
            },
        );
        store.payload_slices.insert(
            "tool-2".into(),
            PayloadSlice {
                item_id: "tool-2".into(),
                thread_id: "thr-m0-layout".into(),
                kind: PayloadBlobKind::UnifiedDiff,
                content: "@@ -1,1 +1,2 @@\n line\n+added".into(),
                range: PayloadSliceRange::Bytes {
                    offset: 0,
                    limit: 4096,
                },
                next_cursor: 28,
                total_bytes: 16_384,
                total_lines: 420,
                has_more: true,
            },
        );

        let before_items = store
            .threads
            .iter()
            .find(|t| t.id == "thr-m0-layout")
            .unwrap()
            .transcript
            .len();
        assert!(before_items > 0);
        assert!(
            store
                .threads
                .iter()
                .find(|t| t.id == "thr-m0-layout")
                .unwrap()
                .cached_diff_file_count()
                > 0
        );

        // Switching to `thr-completed-tokens` in persistence-backed mode evicts all inactive caches.
        assert!(store.select_thread("thr-completed-tokens", None));

        let active = store.active_thread().unwrap();
        assert_eq!(active.id, "thr-completed-tokens");
        assert!(!active.transcript.is_empty());

        // Previously active `thr-m0-layout` has all transcript items, archived pages, diffs, and payload slices freed,
        // while lightweight index metadata remains intact for sidebar rendering & SQLite reload.
        let evicted = store
            .threads
            .iter()
            .find(|t| t.id == "thr-m0-layout")
            .unwrap();
        assert!(evicted.transcript.is_empty());
        assert_eq!(evicted.transcript.capacity(), 0);
        assert!(evicted.archived_history_pages.is_empty());
        assert_eq!(evicted.cached_diff_file_count(), 0);
        assert!(!evicted.transcript_loaded);
        assert!(evicted.has_older_history);
        assert_eq!(evicted.title, "M0 工具卡、内联交互与虚拟化转录");
        assert!(evicted.total_transcript_items >= before_items);
        assert!(store.payload_slices.is_empty());
        assert!(store.payload_blob_metas.is_empty());

        // Switching to empty state evicts the remaining active thread cache too.
        store.start_new_thread(None);
        assert!(store.is_empty_state());
        assert!(
            store
                .threads
                .iter()
                .all(|t| t.transcript.is_empty() && !t.transcript_loaded)
        );
    }

    #[test]
    fn r008_apply_stream_batch_skips_unloaded_thread_cache() {
        let mut store = WorkbenchStore::with_demo_data();
        store.persistence_backed = true;
        assert!(store.select_thread("thr-completed-tokens", None));
        let evicted = store
            .threads
            .iter()
            .find(|t| t.id == "thr-m0-layout")
            .unwrap();
        assert!(!evicted.transcript_loaded);
        assert!(evicted.transcript.is_empty());

        let batch = StreamBatchFlush {
            thread_id: "thr-m0-layout".into(),
            item_id: "late-msg-1".into(),
            delta: "orphan stream chunk".into(),
            merged_chunks: 1,
        };
        assert!(store.apply_stream_batch(&batch).is_none());
        let after = store
            .threads
            .iter()
            .find(|t| t.id == "thr-m0-layout")
            .unwrap();
        assert!(after.transcript.is_empty());
        assert!(!after.transcript_loaded);
    }

    #[test]
    fn turn_changes_projection_tracks_unread_dot_and_clears_on_view() {
        let mut store = WorkbenchStore::with_demo_data();
        assert!(store.select_thread("thr-completed-tokens", None));
        let tid = "thr-completed-tokens";
        assert!(!store.active_thread().unwrap().has_unread_changes);
        assert!(store.active_thread().unwrap().confirmed_file_changes().is_empty());

        // Unconfirmed diffs must never enter confirmed_file_changes or light up the unread dot.
        let unconfirmed = UnifiedDiffFile::from_unified_diff(
            "src/unconfirmed.rs",
            "@@ -1,1 +1,2 @@\n a\n+b",
            false,
        );
        store.apply_turn_changes_updated(tid, vec![unconfirmed], false);
        assert!(store.active_thread().unwrap().confirmed_file_changes().is_empty());
        assert!(!store.active_thread().unwrap().has_unread_changes);

        // Confirmed diffs while not viewing the right-panel "改动" tab light up the unread dot.
        let confirmed = UnifiedDiffFile::from_unified_diff(
            "src/real_change.rs",
            "@@ -1,1 +1,3 @@\n fn f() {}\n+fn g() {}\n+fn h() {}",
            true,
        );
        assert!(store.apply_turn_changes_updated(tid, vec![confirmed], false));
        assert!(store.active_thread().unwrap().has_unread_changes);
        assert_eq!(store.active_thread().unwrap().confirmed_file_changes().len(), 1);
        assert_eq!(store.active_thread().unwrap().confirmed_diff_totals(), (1, 2, 0));

        // Switching to the "改动" tab clears the unread dot idempotently.
        assert!(store.mark_thread_changes_read(tid));
        assert!(!store.active_thread().unwrap().has_unread_changes);
        assert!(!store.mark_thread_changes_read(tid));

        // Subsequent confirmed update while actively viewing the "改动" tab keeps unread cleared.
        let confirmed_v2 = UnifiedDiffFile::from_unified_diff(
            "src/real_change.rs",
            "@@ -1,1 +1,2 @@\n fn f() {}\n+fn z() {}",
            true,
        );
        assert!(store.apply_turn_changes_updated(tid, vec![confirmed_v2], true));
        assert!(!store.active_thread().unwrap().has_unread_changes);
        assert_eq!(store.active_thread().unwrap().confirmed_diff_totals(), (1, 1, 0));
    }

    #[test]
    fn r009_duplicate_and_empty_turn_changes_workspace_promotion_and_needs_attention_stop() {
        let mut store = WorkbenchStore::with_demo_data();
        assert!(store.select_thread("thr-completed-tokens", None));
        let tid = "thr-completed-tokens";

        let confirmed = UnifiedDiffFile::from_unified_diff(
            "src/dup.rs",
            "@@ -1,1 +1,2 @@\n fn a() {}\n+fn b() {}",
            true,
        );
        assert!(store.apply_turn_changes_updated(tid, vec![confirmed.clone()], false));
        assert!(store.active_thread().unwrap().has_unread_changes);

        // User reads changes, then identical diff arrives again -> must NOT re-arm unread dot.
        assert!(store.mark_thread_changes_read(tid));
        assert!(!store.active_thread().unwrap().has_unread_changes);
        assert!(!store.apply_turn_changes_updated(tid, vec![confirmed], false));
        assert!(!store.active_thread().unwrap().has_unread_changes);

        // New change lights up unread dot; explicit empty diff must clear in-memory unread dot even
        // when not viewing the "改动" tab.
        let confirmed_v2 = UnifiedDiffFile::from_unified_diff(
            "src/dup.rs",
            "@@ -1,1 +1,3 @@\n fn a() {}\n+fn b() {}\n+fn c() {}",
            true,
        );
        assert!(store.apply_turn_changes_updated(tid, vec![confirmed_v2], false));
        assert!(store.active_thread().unwrap().has_unread_changes);
        assert!(store.apply_turn_changes_updated(tid, Vec::new(), false));
        assert!(!store.active_thread().unwrap().has_unread_changes);
        assert!(store.active_thread().unwrap().confirmed_file_changes().is_empty());

        // Selecting an older workspace promotes it to the top of recent workspaces.
        assert_eq!(store.workspaces[0].id, "ws-workbench");
        assert!(store.select_workspace("ws-ime-sandbox"));
        assert_eq!(store.workspaces[0].id, "ws-ime-sandbox");
        assert_eq!(store.active_workspace_id, "ws-ime-sandbox");

        // R-009: stopping a thread in NeedsAttention settles pending interactions and clears inbox count.
        let pending_before = store.pending_interaction_count();
        assert!(store.select_thread("thr-approval-exec", None));
        assert_eq!(
            store.active_thread().unwrap().state,
            ThreadRunState::NeedsAttention
        );
        assert_eq!(store.active_thread().unwrap().pending_interactions.len(), 2);
        let outcome = store
            .stop_active_turn()
            .expect("NeedsAttention thread must be stoppable");
        assert_eq!(outcome.thread_id, "thr-approval-exec");
        assert_eq!(store.active_thread().unwrap().state, ThreadRunState::Idle);
        assert!(store.active_thread().unwrap().pending_interactions.is_empty());
        assert_eq!(store.pending_interaction_count(), pending_before - 2);
    }

    #[test]
    fn r010_apply_prompt_submitted_promotes_target_workspace_to_top() {
        let mut store = WorkbenchStore::with_demo_data();
        assert_eq!(store.workspaces[0].id, "ws-workbench");
        assert_eq!(store.workspaces[2].id, "ws-ime-sandbox");

        // 1. Existing thread in non-top workspace promotes that workspace to index 0.
        let mut target_thread = store
            .threads
            .iter()
            .find(|t| t.workspace_id == "ws-ime-sandbox")
            .expect("ws-ime-sandbox thread exists")
            .clone();
        target_thread.state = ThreadRunState::Running {
            action_summary: "继续运行".into(),
        };
        let user_item = SequencedTranscriptItem {
            item_seq: 10,
            item: TranscriptItem::user("u-r010-1", "跨工作区继续发言", "刚刚"),
        };
        let origin = SubmitOrigin::user(Some(&target_thread.id), 0);
        assert!(
            store
                .apply_prompt_submitted(target_thread, user_item, false, &origin)
                .appended_index
                .is_some()
        );
        assert_eq!(store.workspaces[0].id, "ws-ime-sandbox");
        assert_eq!(store.workspaces[0].last_active_label, "刚刚");

        // 2. Newly created thread in another non-top workspace also promotes it to index 0.
        let new_thread = ThreadSummary {
            id: "thr-r010-new".into(),
            workspace_id: "ws-codex-lab".into(),
            title: "跨工作区新建会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Running {
                action_summary: "准备派发".into(),
            },
            updated_label: "刚刚".into(),
            updated_at_ms: 2_000_000_000_000,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: 1,
            earliest_loaded_seq: Some(1),
            latest_loaded_seq: Some(1),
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
        let new_user_item = SequencedTranscriptItem {
            item_seq: 1,
            item: TranscriptItem::user("u-r010-2", "在 codex-lab 新建任务", "刚刚"),
        };
        let new_origin = SubmitOrigin::user(None, 0);
        assert_eq!(
            store
                .apply_prompt_submitted(new_thread, new_user_item, true, &new_origin)
                .appended_index,
            Some(0)
        );
        assert_eq!(store.workspaces[0].id, "ws-codex-lab");
    }

    #[test]
    fn ensure_composer_matches_harness_preserves_custom_saved_model_before_live_sync() {
        let mut store = WorkbenchStore::empty_for_persistence();
        // Custom persisted Pi model not present in initial `default_catalog()` MUST be preserved.
        store.ensure_composer_matches_harness(
            HarnessKind::Pi,
            Some("openai/gpt-5.3-codex"),
            Some(ThinkingLevel::Max),
        );
        assert_eq!(store.selected_model_id, "openai/gpt-5.3-codex");
        assert_eq!(store.thinking_level, ThinkingLevel::Max);

        // A model explicitly belonging to a DIFFERENT harness still falls back to a Pi model.
        store.ensure_composer_matches_harness(HarnessKind::Pi, Some("gpt-5.3-codex"), None);
        assert_eq!(store.selected_model_id, "claude-sonnet-4");
    }

    #[test]
    fn m4_06_background_prompt_submitted_never_steals_focus_or_clears_draft_and_chips() {
        let mut store = WorkbenchStore::with_demo_data();
        let active_id = store.active_thread_id.clone().expect("active thread");
        let active_ws = store.active_workspace_id.clone();

        // User edits text and attaches a ThreadReference chip -> shared version increments to 2.
        let p1 = store.set_draft_text(Some(&active_id), "正在编辑的草稿".into());
        assert_eq!(p1.version, 1);
        let ref_a = ThreadReference::local("thr-codex-rpc", "对齐协议", HarnessKind::Codex);
        let p2 = store
            .attach_draft_reference(Some(&active_id), ref_a.clone())
            .expect("attach chip");
        assert_eq!(p2.version, 2);
        // Duplicate chip is ignored without bumping version.
        assert!(
            store
                .attach_draft_reference(Some(&active_id), ref_a.clone())
                .is_none()
        );
        assert_eq!(store.draft_version_for(Some(&active_id)), 2);

        // Background Delegation creates a new child thread -> MUST NOT switch active thread or touch draft!
        let mut child = store.threads[0].clone();
        child.id = "thr-bg-child-1".into();
        child.parent_thread_id = Some(active_id.clone());
        child.delegation_request_id = Some("req-1".into());
        child.delegation_phase = Some(DelegationPhase::Accepted);
        child.transcript.clear();
        let bg_origin = SubmitOrigin::Delegation {
            request_id: "req-1".into(),
            parent_thread_id: active_id.clone(),
        };
        let bg_item = SequencedTranscriptItem {
            item_seq: 1,
            item: TranscriptItem::user("bg-u-1", "子任务执行中", "刚刚"),
        };
        let bg_outcome = store.apply_prompt_submitted(child, bg_item, true, &bg_origin);
        assert!(!bg_outcome.switched_active_thread);
        assert!(!bg_outcome.cleared_matching_draft);
        assert_eq!(store.active_thread_id.as_deref(), Some(active_id.as_str()));
        assert_eq!(store.active_workspace_id, active_ws);
        assert_eq!(store.draft_for(Some(&active_id)), "正在编辑的草稿");
        assert_eq!(
            store.draft_references_for(Some(&active_id)),
            std::slice::from_ref(&ref_a)
        );
        assert!(store.threads.iter().any(|t| t.id == "thr-bg-child-1"));

        // Late User PromptSubmitted receipt (version 1 < current version 2) MUST NOT clear draft or chips!
        let active_meta = store.active_thread().unwrap().clone();
        let late_user_origin = SubmitOrigin::user(Some(&active_id), 1);
        let late_item = SequencedTranscriptItem {
            item_seq: 99,
            item: TranscriptItem::user("u-late-1", "先前发送的消息", "刚刚"),
        };
        let late_outcome =
            store.apply_prompt_submitted(active_meta.clone(), late_item, false, &late_user_origin);
        assert!(!late_outcome.cleared_matching_draft);
        assert_eq!(store.draft_for(Some(&active_id)), "正在编辑的草稿");
        assert_eq!(
            store.draft_references_for(Some(&active_id)),
            std::slice::from_ref(&ref_a)
        );

        // Removing a chip bumps version to 3 without disturbing draft text.
        let p3 = store
            .remove_draft_reference(Some(&active_id), &ref_a.uri)
            .expect("remove chip");
        assert_eq!(p3.version, 3);
        assert!(p3.references.is_empty());
        assert_eq!(store.draft_for(Some(&active_id)), "正在编辑的草稿");

        // Matching User PromptSubmitted receipt (version 3) clears text & references.
        let match_origin = SubmitOrigin::user(Some(&active_id), 3);
        let ok_item = SequencedTranscriptItem {
            item_seq: 100,
            item: TranscriptItem::user("u-ok-2", "正式发送", "刚刚"),
        };
        let ok_outcome = store.apply_prompt_submitted(active_meta, ok_item, false, &match_origin);
        assert!(ok_outcome.cleared_matching_draft);
        assert_eq!(store.draft_for(Some(&active_id)), "");
        assert!(store.draft_references_for(Some(&active_id)).is_empty());
    }

    #[test]
    fn m4_07_thread_summary_delegation_badge_covers_all_phases() {
        let mut base = WorkbenchStore::with_demo_data().threads[0].clone();
        base.pending_interactions.clear();
        base.state = ThreadRunState::Idle;
        assert_eq!(base.delegation_badge(), None);

        base.parent_thread_id = Some("thr-parent".into());
        base.delegation_phase = Some(DelegationPhase::Accepted);
        assert_eq!(base.delegation_badge(), Some(DelegationBadge::Running));
        assert_eq!(DelegationBadge::Running.label(), "运行中");

        base.state = ThreadRunState::NeedsAttention;
        assert_eq!(base.delegation_badge(), Some(DelegationBadge::NeedsApproval));
        assert_eq!(DelegationBadge::NeedsApproval.label(), "待审批");

        base.state = ThreadRunState::Idle;
        base.delegation_phase = Some(DelegationPhase::Succeeded);
        assert_eq!(base.delegation_badge(), Some(DelegationBadge::Completed));

        base.delegation_phase = Some(DelegationPhase::Failed);
        assert_eq!(base.delegation_badge(), Some(DelegationBadge::Failed));

        base.delegation_phase = Some(DelegationPhase::UnknownDispatch);
        assert_eq!(
            base.delegation_badge(),
            Some(DelegationBadge::UnknownDispatch)
        );
        assert_eq!(DelegationBadge::UnknownDispatch.label(), "UnknownDispatch");
    }

    #[test]
    fn m6_06_store_remote_host_grouping_pagination_eviction_and_transport_inference() {
        let mut store = WorkbenchStore::with_demo_data();
        assert!(store.remote_host_states.is_empty());
        assert!(store.active_remote_thread.is_none());

        let peer_ts = PairedPeerRecord {
            host_id: "wb-home".into(),
            display_name: "Home-Win11".into(),
            cert_sha256: "a".repeat(64),
            endpoints: vec!["100.64.12.34:41234".into()],
            relay_url: None,
            paired_at_ms: 1000,
            revoked: false,
            updated_at_ms: 1000,
        };
        let peer_lan = PairedPeerRecord {
            host_id: "wb-lan".into(),
            display_name: "Office-LAN".into(),
            cert_sha256: "b".repeat(64),
            endpoints: vec!["192.168.1.20:41234".into()],
            relay_url: None,
            paired_at_ms: 1000,
            revoked: false,
            updated_at_ms: 1000,
        };
        let peer_relay = PairedPeerRecord {
            host_id: "wb-cloud".into(),
            display_name: "Cloud-Relay".into(),
            cert_sha256: "c".repeat(64),
            endpoints: Vec::new(),
            relay_url: Some("wss://relay.example.com/ws".into()),
            paired_at_ms: 1000,
            revoked: false,
            updated_at_ms: 1000,
        };
        assert_eq!(
            infer_peer_transport_kind(&peer_ts),
            PeerTransportKind::TailscaleDirect
        );
        assert_eq!(infer_peer_transport_kind(&peer_lan), PeerTransportKind::Direct);
        assert_eq!(infer_peer_transport_kind(&peer_relay), PeerTransportKind::Relay);

        store.set_paired_peers(vec![peer_ts.clone(), peer_lan, peer_relay]);
        assert_eq!(
            store.peer_connection_status(&peer_ts),
            PeerConnectionStatus::Idle
        );

        let rt1 = RemoteThreadSummary {
            host_id: "wb-home".into(),
            shared_workspace_id: "sws-repo".into(),
            thread_id: "rthr-1".into(),
            title: "远端构建排查".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 2000,
            total_transcript_items: 2,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let rt2 = RemoteThreadSummary {
            thread_id: "rthr-2".into(),
            title: "远端单测回归".into(),
            ..rt1.clone()
        };

        // First page replaces; second page with `is_append = true` appends without duplicates.
        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-home".into(),
            shared_workspace_id: None,
            search: String::new(),
            threads: vec![rt1.clone()],
            next_cursor: Some("cur-2".into()),
            has_more: true,
            is_append: false,
            shared_workspaces: None,
        });
        assert_eq!(
            store.peer_connection_status(&peer_ts),
            PeerConnectionStatus::Online
        );
        assert_eq!(store.remote_host_states["wb-home"].threads.len(), 1);

        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-home".into(),
            shared_workspace_id: None,
            search: String::new(),
            threads: vec![rt1.clone(), rt2.clone()],
            next_cursor: None,
            has_more: false,
            is_append: true,
            shared_workspaces: None,
        });
        assert_eq!(store.remote_host_states["wb-home"].threads.len(), 2);

        // Opening remote thread activates display thread & switches draft key to remote scoped key.
        store.apply_remote_thread_opened(
            "wb-home".into(),
            rt1.clone(),
            TranscriptPage {
                thread_id: "rthr-1".into(),
                items: vec![SequencedTranscriptItem {
                    item_seq: 1,
                    item: TranscriptItem::assistant("r-msg-1", "远端助手已定位根因", "刚刚", false),
                }],
                earliest_seq: Some(1),
                latest_seq: Some(1),
                total_items: 1,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            },
            7,
        );
        assert!(store.active_thread_id.is_none());
        assert_eq!(
            store.active_composer_draft_key().as_deref(),
            Some("remote::wb-home::rthr-1")
        );
        let cached = store
            .extract_cached_remote_excerpt(&rt1.to_reference(), 1024)
            .expect("cached remote excerpt");
        assert_eq!(cached.0, "远端助手已定位根因");

        // Switching back to a local thread immediately clears active_remote_thread.
        let local_tid = store.threads[0].id.clone();
        assert!(store.select_thread(&local_tid, None));
        assert!(store.active_remote_thread.is_none());

        // Re-open and then remove paired peer -> clears both remote host cache and active view.
        store.apply_remote_thread_opened(
            "wb-home".into(),
            rt1,
            TranscriptPage {
                thread_id: "rthr-1".into(),
                items: Vec::new(),
                earliest_seq: None,
                latest_seq: None,
                total_items: 0,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            },
            8,
        );
        assert!(store.active_remote_thread.is_some());
        store.apply_paired_peer_removed("wb-home", Vec::new());
        assert!(store.active_remote_thread.is_none());
        assert!(!store.remote_host_states.contains_key("wb-home"));
    }

    #[test]
    fn wo_002_remote_host_refresh_syncs_active_remote_lineage_and_delegation_phase() {
        let mut store = WorkbenchStore::empty_state();
        let initial = RemoteThreadSummary {
            host_id: "wb-lab".into(),
            shared_workspace_id: "sws-demo".into(),
            thread_id: "r-child".into(),
            title: "远端子任务".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Running {
                action_summary: "运行中".into(),
            },
            updated_label: "刚刚".into(),
            updated_at_ms: 1000,
            total_transcript_items: 1,
            parent_thread_id: None,
            delegation_request_id: Some("dlg-1".into()),
            delegation_phase: Some(DelegationPhase::Accepted),
            pending_interaction_count: 0,
        };
        store.apply_remote_thread_opened(
            "wb-lab".into(),
            initial.clone(),
            TranscriptPage {
                thread_id: "r-child".into(),
                items: Vec::new(),
                earliest_seq: None,
                latest_seq: None,
                total_items: 1,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            },
            1,
        );

        let refreshed = RemoteThreadSummary {
            state: ThreadRunState::Completed,
            updated_at_ms: 2000,
            parent_thread_id: Some("r-parent".into()),
            delegation_request_id: Some("dlg-1".into()),
            delegation_phase: Some(DelegationPhase::Succeeded),
            ..initial.clone()
        };
        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-lab".into(),
            shared_workspace_id: None,
            search: String::new(),
            threads: vec![refreshed],
            next_cursor: None,
            has_more: false,
            is_append: false,
            shared_workspaces: None,
        });

        let active = store.active_remote_thread().expect("active remote thread");
        assert_eq!(active.summary.parent_thread_id.as_deref(), Some("r-parent"));
        assert_eq!(active.thread.parent_thread_id.as_deref(), Some("r-parent"));
        assert_eq!(
            active.summary.delegation_phase,
            Some(DelegationPhase::Succeeded)
        );
        assert_eq!(
            active.thread.delegation_phase,
            Some(DelegationPhase::Succeeded)
        );

        // Head refresh WITHOUT prior `is_append` pagination must evict stale hydrated ancestors
        // even when `has_more = true`, while refreshing AFTER `is_append = true` preserves tail.
        let parent_p = RemoteThreadSummary {
            thread_id: "r-parent".into(),
            title: "远端父会话".into(),
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            updated_at_ms: 500,
            ..initial.clone()
        };
        let child_c = RemoteThreadSummary {
            thread_id: "r-child".into(),
            title: "远端子会话".into(),
            parent_thread_id: Some("r-parent".into()),
            updated_at_ms: 3000,
            ..initial.clone()
        };
        let filler_f = RemoteThreadSummary {
            thread_id: "r-filler".into(),
            title: "其他会话".into(),
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            updated_at_ms: 2500,
            ..initial.clone()
        };
        // Initial head page includes hydrated ancestor `r-parent` (`has_more = true`, never paginated).
        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-lab".into(),
            shared_workspace_id: None,
            search: String::new(),
            threads: vec![child_c.clone(), filler_f.clone(), parent_p],
            next_cursor: Some("2500:r-filler".into()),
            has_more: true,
            is_append: false,
            shared_workspaces: None,
        });
        assert!(
            store.remote_host_states["wb-lab"]
                .threads
                .iter()
                .any(|t| t.thread_id == "r-parent")
        );

        // Remote archives `r-parent`, restores `r-child`; head refresh excludes `r-parent` (`has_more = true`).
        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-lab".into(),
            shared_workspace_id: None,
            search: String::new(),
            threads: vec![child_c.clone(), filler_f.clone()],
            next_cursor: Some("2500:r-filler".into()),
            has_more: true,
            is_append: false,
            shared_workspaces: None,
        });
        let ids_after_refresh: Vec<&str> = store.remote_host_states["wb-lab"]
            .threads
            .iter()
            .map(|t| t.thread_id.as_str())
            .collect();
        assert_eq!(ids_after_refresh, vec!["r-child", "r-filler"]);
    }

    #[test]
    fn wo_018_r018_pinned_remote_page_two_survives_empty_search_reset_and_cleans_up() {
        let mut store = WorkbenchStore::empty_state();
        let make_remote = |id: &str, title: &str, updated_at_ms: i64| RemoteThreadSummary {
            host_id: "wb-lab".into(),
            shared_workspace_id: "sws-api".into(),
            thread_id: id.into(),
            title: title.into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms,
            total_transcript_items: 4,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let r4 = make_remote("r-4", "最新会话 #4", 4_000);
        let r3 = make_remote("r-3", "较新会话 #3", 3_000);
        let r2 = make_remote("r-2", "第二页会话 #2", 2_000);
        let r1 = make_remote("r-1", "第二页已置顶旧会话 #1", 1_000);

        // 1. Load page 0 then append page 1 (`r-1` is non-active, only on page 1).
        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-lab".into(),
            shared_workspace_id: None,
            search: String::new(),
            threads: vec![r4.clone(), r3.clone()],
            next_cursor: Some("3000:r-3".into()),
            has_more: true,
            is_append: false,
            shared_workspaces: None,
        });
        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-lab".into(),
            shared_workspace_id: None,
            search: String::new(),
            threads: vec![r2.clone(), r1.clone()],
            next_cursor: None,
            has_more: false,
            is_append: true,
            shared_workspaces: None,
        });
        assert!(store.active_remote_thread.is_none());

        // 2. Pin non-active page-2 thread `r-1` -> immediately cached in `pinned_remote_thread_cache`.
        let mut pinned = BTreeSet::new();
        pinned.insert(("wb-lab".to_string(), "r-1".to_string()));
        store.set_pinned_remote_thread_keys(pinned);
        assert!(
            store
                .pinned_remote_thread_cache
                .contains_key(&("wb-lab".to_string(), "r-1".to_string()))
        );

        // 3. Execute a non-matching search that overwrites `remote_host_states["wb-lab"].threads` with `[]`.
        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-lab".into(),
            shared_workspace_id: None,
            search: "zz-no-match".into(),
            threads: Vec::new(),
            next_cursor: None,
            has_more: false,
            is_append: false,
            shared_workspaces: None,
        });
        assert!(store.remote_host_states["wb-lab"].threads.is_empty());
        assert!(
            store
                .pinned_remote_thread_cache
                .contains_key(&("wb-lab".to_string(), "r-1".to_string())),
            "empty search must not evict cached pinned remote summary"
        );

        // 4. Clear search -> unfiltered head refresh (`has_more = true`) backfills pinned `r-1`!
        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-lab".into(),
            shared_workspace_id: None,
            search: String::new(),
            threads: vec![r4.clone(), r3.clone()],
            next_cursor: Some("3000:r-3".into()),
            has_more: true,
            is_append: false,
            shared_workspaces: None,
        });
        let ids_after_clear: Vec<&str> = store.remote_host_states["wb-lab"]
            .threads
            .iter()
            .map(|t| t.thread_id.as_str())
            .collect();
        assert_eq!(ids_after_clear, vec!["r-4", "r-3", "r-1"]);

        // 5. Unpin `r-1` -> clears cache immediately and stops backfilling on subsequent head refresh.
        store.set_pinned_remote_thread_keys(BTreeSet::new());
        assert!(store.pinned_remote_thread_cache.is_empty());
        store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
            host_id: "wb-lab".into(),
            shared_workspace_id: None,
            search: String::new(),
            threads: vec![r4.clone(), r3.clone()],
            next_cursor: Some("3000:r-3".into()),
            has_more: true,
            is_append: false,
            shared_workspaces: None,
        });
        let ids_after_unpin: Vec<&str> = store.remote_host_states["wb-lab"]
            .threads
            .iter()
            .map(|t| t.thread_id.as_str())
            .collect();
        assert_eq!(ids_after_unpin, vec!["r-4", "r-3"]);

        // 6. Removing or revoking the peer cleans up its cached pinned remote summaries.
        let mut re_pinned = BTreeSet::new();
        re_pinned.insert(("wb-lab".to_string(), "r-4".to_string()));
        store.set_pinned_remote_thread_keys(re_pinned.clone());
        assert_eq!(store.pinned_remote_thread_cache.len(), 1);
        store.set_paired_peers(vec![PairedPeerRecord {
            host_id: "wb-lab".into(),
            display_name: "Lab".into(),
            cert_sha256: "f".repeat(64),
            endpoints: vec!["100.64.0.9:41234".into()],
            relay_url: None,
            paired_at_ms: 1000,
            revoked: true,
            updated_at_ms: 2000,
        }]);
        assert!(store.pinned_remote_thread_cache.is_empty());

        store.set_pinned_remote_thread_keys(re_pinned);
        assert_eq!(store.pinned_remote_thread_cache.len(), 1);
        store.apply_paired_peer_removed("wb-lab", Vec::new());
        assert!(store.pinned_remote_thread_cache.is_empty());
    }

    #[test]
    fn store_peer_transport_kind_prefers_live_observed_over_inferred() {
        let mut store = WorkbenchStore::empty_state();
        let peer = PairedPeerRecord {
            host_id: "wb-peer-fb".into(),
            display_name: "Fallback Peer".into(),
            cert_sha256: "d".repeat(64),
            endpoints: vec!["100.64.0.9:41234".into()],
            relay_url: Some("wss://relay.example.com".into()),
            paired_at_ms: 1000,
            revoked: false,
            updated_at_ms: 1000,
        };
        assert_eq!(
            store.peer_transport_kind(&peer),
            PeerTransportKind::TailscaleDirect
        );
        store.set_peer_active_transport(&peer.host_id, PeerTransportKind::Relay);
        assert_eq!(store.peer_transport_kind(&peer), PeerTransportKind::Relay);
        assert_eq!(PeerTransportKind::Relay.label(), "Relay 穿透");
    }

    #[test]
    fn wo061_apply_stream_batch_never_appends_across_finalized_or_newer_user_turn() {
        let mut store = WorkbenchStore::with_demo_data();
        let tid = "thr-m0-layout".to_string();
        let thread = store.threads.iter_mut().find(|t| t.id == tid).unwrap();
        thread.transcript.clear();
        thread.transcript.push(TranscriptItem::user("u-1", "Turn 1", "刚刚"));
        thread.transcript.push(TranscriptItem::assistant(
            "msg-turn-1",
            "Turn 1 reply",
            "刚刚",
            false,
        ));

        // 1. Finalized (`is_streaming == false`) assistant message must NEVER accept late delta.
        let res_after_final = store
            .apply_stream_batch(&StreamBatchFlush {
                thread_id: tid.clone(),
                item_id: "msg-turn-1".into(),
                delta: " leaked".into(),
                merged_chunks: 1,
            })
            .expect("must append new item instead of mutating finalized turn 1 reply");
        assert!(matches!(res_after_final, StreamApplyResult::AppendedNew { index: 2 }));
        assert_eq!(
            store.threads.iter().find(|t| t.id == tid).unwrap().transcript[1]
                .copyable_message_text(),
            Some("Turn 1 reply")
        );

        // 2. Streaming assistant message followed by a newer `UserMessage` must NEVER accept delta.
        let thread = store.threads.iter_mut().find(|t| t.id == tid).unwrap();
        thread.transcript.clear();
        thread.transcript.push(TranscriptItem::user("u-1", "Turn 1", "刚刚"));
        thread.transcript.push(TranscriptItem::assistant(
            "msg-shared",
            "Turn 1 partial",
            "刚刚",
            true,
        ));
        thread.transcript.push(TranscriptItem::user("u-2", "Turn 2", "刚刚"));

        let res_after_user = store
            .apply_stream_batch(&StreamBatchFlush {
                thread_id: tid.clone(),
                item_id: "msg-shared".into(),
                delta: "Turn 2 first chunk".into(),
                merged_chunks: 1,
            })
            .expect("must append new assistant item after Turn 2 user message");
        assert!(matches!(res_after_user, StreamApplyResult::AppendedNew { index: 3 }));
        let updated = store.threads.iter().find(|t| t.id == tid).unwrap();
        assert_eq!(
            updated.transcript[1].copyable_message_text(),
            Some("Turn 1 partial")
        );
        assert_eq!(
            updated.transcript[3].copyable_message_text(),
            Some("Turn 2 first chunk")
        );
    }

    #[test]
    fn wo007_store_descendant_count_cascade_archive_fallback_and_preview() {
        let mut store = WorkbenchStore::with_demo_data();
        // Wire 4-level lineage inside demo threads: root -> child -> grandchild -> great_grandchild.
        assert!(store.threads.len() >= 4);
        let root_id = store.threads[0].id.clone();
        let child_id = store.threads[1].id.clone();
        let grand_id = store.threads[2].id.clone();
        let great_id = store.threads[3].id.clone();
        store.threads[1].parent_thread_id = Some(root_id.clone());
        store.threads[2].parent_thread_id = Some(child_id.clone());
        store.threads[3].parent_thread_id = Some(grand_id.clone());

        assert_eq!(store.count_descendant_threads(&root_id), 3);
        assert_eq!(store.count_descendant_threads(&child_id), 2);
        assert_eq!(store.count_descendant_threads(&grand_id), 1);
        assert_eq!(store.count_descendant_threads(&great_id), 0);

        // Select root and archive it locally -> cascades to all 4 and switches active_thread_id cleanly.
        assert!(store.select_thread(&root_id, None));
        let remaining_before = store.threads.len() - 4;
        let (archived_ids, switched) = store.archive_thread_local(&root_id, 1_766_400_000_000);
        assert!(switched);
        assert_eq!(archived_ids.len(), 4);
        assert_eq!(store.threads.len(), remaining_before);
        assert_eq!(store.archived_threads.len(), 4);
        assert!(store.active_thread_id.as_deref() != Some(root_id.as_str()));

        // Previewing an archived thread displays it via `active_thread()` without leaking it into `store.threads`.
        assert!(store.select_archived_thread_preview(&root_id));
        assert_eq!(store.active_thread_id.as_deref(), Some(root_id.as_str()));
        assert_eq!(store.active_thread().map(|t| t.id.as_str()), Some(root_id.as_str()));
        assert!(!store.threads.iter().any(|t| t.id == root_id));

        // Renaming propagates to both `viewing_archived_thread` and `archived_threads`.
        store.apply_thread_title_updated(&root_id, "归档后重命名标题".into());
        assert_eq!(store.active_thread().map(|t| t.title.as_str()), Some("归档后重命名标题"));
        assert_eq!(
            store
                .archived_threads
                .iter()
                .find(|r| r.thread.id == child_id)
                .and_then(|r| r.parent_title.as_deref()),
            Some("归档后重命名标题")
        );

        // Unarchiving root with descendants restores all 4 back into `store.threads`.
        let restored = store.unarchive_thread_local(&root_id, true);
        assert_eq!(restored.len(), 4);
        assert!(store.archived_threads.is_empty());
        assert!(store.threads.iter().any(|t| t.id == root_id));
        assert!(store.threads.iter().any(|t| t.id == great_id));
    }

    #[test]
    fn wo007_archived_preview_is_read_only_and_never_leaks_back_into_threads() {
        let mut store = WorkbenchStore::with_demo_data();
        let target_id = store.threads[0].id.clone();
        assert!(!store.is_viewing_archived_thread());

        // Archive target thread and open its read-only preview.
        let (archived_ids, _) = store.archive_thread_local(&target_id, 1_766_600_000_000);
        assert!(archived_ids.contains(&target_id));
        assert!(!store.is_viewing_archived_thread());
        assert!(!store.threads.iter().any(|t| t.id == target_id));

        assert!(store.select_archived_thread_preview(&target_id));
        assert!(store.is_viewing_archived_thread());
        assert!(!store.threads.iter().any(|t| t.id == target_id));

        // B-2 guard: an incoming `apply_interaction_requested` for an archived thread must NEVER
        // re-insert it into `store.threads` (prevents ghost sidebar leak).
        let mut stale_thread = store.active_thread().cloned().unwrap();
        stale_thread.state = ThreadRunState::NeedsAttention;
        stale_thread.pending_interactions.push(PendingInteractionRef {
            id: "int-stale-archived".into(),
            kind: PendingInteractionKind::Approval,
            summary: "陈旧审批请求".into(),
        });
        let seq_item = SequencedTranscriptItem {
            item_seq: 99,
            item: TranscriptItem::system_notice("n-stale", "stale notice", "刚刚"),
        };
        assert!(store.apply_interaction_requested(stale_thread, seq_item).is_none());
        assert!(
            !store.threads.iter().any(|t| t.id == target_id),
            "archived thread must never leak back into active `self.threads`"
        );
        assert!(store.is_viewing_archived_thread());

        // Refreshing archived list without `target_id` clears stale preview cleanly.
        store.apply_archived_threads_loaded(Vec::new());
        assert!(!store.is_viewing_archived_thread());
        assert!(store.viewing_archived_thread.is_none());
    }

    #[test]
    fn wo028_prompt_anchors_filter_watch_wake_and_clean_markdown_preview() {
        assert!(is_watch_wake_prompt_text(
            "[workbench thread watch] 子会话已完成"
        ));
        assert!(is_watch_wake_prompt_text(
            "   [workbench thread watch] wake payload"
        ));
        assert!(is_watch_wake_prompt_text(
            "\n  [Workbench Thread Watch] mixed case"
        ));
        assert!(!is_watch_wake_prompt_text("请帮我排查 thread watch 逻辑"));

        let cleaned = clean_markdown_preview(
            "# 性能结论\n- 首屏耗时从 **386 ms** 降至 __94 ms__\n> 执行 `EXPLAIN QUERY PLAN` 查看 [索引设计](https://example.com/spec)\n\n~~旧方案~~ 已废弃",
            200,
        );
        assert_eq!(
            cleaned,
            "性能结论 首屏耗时从 386 ms 降至 94 ms 执行 EXPLAIN QUERY PLAN 查看 索引设计 旧方案 已废弃"
        );
        assert!(!cleaned.contains("**"));
        assert!(!cleaned.contains("__"));
        assert!(!cleaned.contains('`'));
        assert!(!cleaned.contains("https://"));

        // Safe UTF-8 truncation on multi-byte CJK boundaries.
        let truncated = clean_markdown_preview("这是一段包含中文和表情🚀的长文本用于测试安全截断", 10);
        assert_eq!(truncated.chars().count(), 10);
        assert!(truncated.ends_with('…'));

        let items = vec![
            (
                1,
                TranscriptItem::user("u-1", "第一个真实提问：检查 `SQLite` 索引", "10:00"),
            ),
            (
                2,
                TranscriptItem::assistant("a-1a", "中间草稿输出", "10:00", false),
            ),
            (
                3,
                TranscriptItem::assistant(
                    "a-1b",
                    "## 总结\n已定位到 **主查询** 缺少 [复合索引](https://example.com)",
                    "10:01",
                    false,
                ),
            ),
            (
                4,
                TranscriptItem::user(
                    "u-wake-1",
                    "[workbench thread watch] child thread finished",
                    "10:02",
                ),
            ),
            (
                5,
                TranscriptItem::user(
                    "u-wake-2",
                    "  [Workbench Thread Watch] background wake",
                    "10:03",
                ),
            ),
            (
                6,
                TranscriptItem::user("u-2", "第二个真实提问：补齐分页单测", "10:04"),
            ),
            (
                7,
                TranscriptItem::assistant("a-2", "- 已新增 `wo028` 分页测试", "10:05", false),
            ),
        ];

        let anchors = build_prompt_anchors_from_items(items.iter().map(|(seq, it)| (*seq, it)));
        assert_eq!(anchors.len(), 2);
        assert_eq!(anchors[0].turn_index, 1);
        assert_eq!(anchors[0].item_seq, 1);
        assert_eq!(anchors[0].item_id, "u-1");
        assert_eq!(anchors[0].prompt_preview, "第一个真实提问：检查 SQLite 索引");
        assert_eq!(
            anchors[0].reply_preview.as_deref(),
            Some("总结 已定位到 主查询 缺少 复合索引")
        );
        assert_eq!(anchors[0].timestamp, "10:00");

        assert_eq!(anchors[1].turn_index, 2);
        assert_eq!(anchors[1].item_seq, 6);
        assert_eq!(anchors[1].item_id, "u-2");
        assert_eq!(anchors[1].prompt_preview, "第二个真实提问：补齐分页单测");
        assert_eq!(
            anchors[1].reply_preview.as_deref(),
            Some("已新增 wo028 分页测试")
        );
    }

    #[test]
    fn wo026_store_hydrates_persisted_permission_mode_for_agy_threads() {
        let mut store = WorkbenchStore::empty_for_persistence();
        let ws = WorkspaceProject {
            id: "ws-wo026".into(),
            name: "wo026".into(),
            path: r"D:\wo026".into(),
            short_badge: "WO".into(),
            last_active_label: "刚刚".into(),
            worktree_policy: WorktreePolicy::Allow,
            is_unity_project: false,
        };
        let make_agy_thread = |id: &str, mode: Option<&str>| ThreadSummary {
            id: id.into(),
            workspace_id: ws.id.clone(),
            title: format!("agy thread {id}"),
            harness: HarnessKind::Agy,
            native_session_id: Some(format!("nat-{id}")),
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 1_767_000_000_000,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: 1,
            earliest_loaded_seq: Some(1),
            latest_loaded_seq: Some(1),
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: mode.map(str::to_string),
        };

        let snapshot = InitialStoreSnapshot {
            projects: vec![ws.clone()],
            threads_page: ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 20,
                total_matches: 2,
                has_more: false,
                threads: vec![
                    make_agy_thread("thr-agy-skip", Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)),
                    make_agy_thread("thr-agy-auto", Some(AGY_MODE_AUTO)),
                ],
                results: Vec::new(),
            },
            drafts: BTreeMap::new(),
            draft_payloads: BTreeMap::new(),
            native_session_files: BTreeMap::new(),
            thread_worktrees: BTreeMap::new(),
            thread_forks: BTreeMap::new(),
            background_host_mode: false,
            local_host_identity: None,
            paired_peers: Vec::new(),
            shared_workspaces: Vec::new(),
            peer_relay_url: None,
            agy_workspace_commands: BTreeMap::new(),
            slash_templates: Vec::new(),
            harness_defaults: BTreeMap::new(),
            long_session_policy: LongSessionPolicyConfig::default(),
            long_session_enabled_threads: Vec::new(),
        };

        store.apply_initial_snapshot(snapshot);
        assert_eq!(
            store.agy_confirmed_mode_for("thr-agy-skip"),
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
        assert_eq!(store.agy_confirmed_mode_for("thr-agy-auto"), Some(AGY_MODE_AUTO));

        assert!(store.select_thread("thr-agy-skip", None));
        let view_skip = store
            .active_agy_mode_view()
            .expect("active agy mode view must exist for skip-permissions thread");
        assert_eq!(view_skip.mode_id, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS);
        assert!(view_skip.is_confirmed);

        assert!(store.select_thread("thr-agy-auto", None));
        let view_auto = store
            .active_agy_mode_view()
            .expect("active agy mode view must exist for auto thread");
        assert_eq!(view_auto.mode_id, AGY_MODE_AUTO);
        assert!(view_auto.is_confirmed);

        // Refreshing thread list with an empty `permission_mode` must NOT clobber live confirmed mode.
        store.apply_search_page(
            ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 20,
                total_matches: 1,
                has_more: false,
                threads: vec![make_agy_thread("thr-agy-skip", None)],
                results: Vec::new(),
            },
            false,
        );
        assert_eq!(
            store.agy_confirmed_mode_for("thr-agy-skip"),
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
        assert_eq!(
            store
                .threads
                .iter()
                .find(|t| t.id == "thr-agy-skip")
                .and_then(|t| t.permission_mode.as_deref()),
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );

        // Explicit `apply_session_mode_updated` refreshes both `agy_session_modes` and `thread.permission_mode`.
        assert!(store.apply_session_mode_updated("thr-agy-skip", AGY_MODE_PLAN.to_string()));
        assert_eq!(store.agy_confirmed_mode_for("thr-agy-skip"), Some(AGY_MODE_PLAN));
        assert_eq!(
            store
                .threads
                .iter()
                .find(|t| t.id == "thr-agy-skip")
                .and_then(|t| t.permission_mode.as_deref()),
            Some(AGY_MODE_PLAN)
        );
    }

    #[test]
    fn wo034_pi_model_pill_matches_provider_prefixed_and_bare_ids_without_first_model_fallback() {
        let make_model = |id: &str, label: &str, harness: HarnessKind| ModelOption {
            id: id.into(),
            label: label.into(),
            harness,
            context_window_tokens: Some(200_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        };

        let pi_bare_catalog = vec![
            make_model(
                "google-ai-ultra/gemini-3.5-flash-lite",
                "Gemini 3.5 Flash Lite",
                HarnessKind::Pi,
            ),
            make_model("group/deepseek-flash", "DeepSeek Flash", HarnessKind::Pi),
        ];

        // 1. Forward case: thread persists `provider/id` ("magpie/group/deepseek-flash") while
        //    Pi catalog stores bare `id` ("group/deepseek-flash").
        let mut store = WorkbenchStore::empty_for_persistence();
        store.set_new_thread_harness(HarnessKind::Pi);
        store.apply_models_loaded(HarnessKind::Pi, pi_bare_catalog.clone());

        store.ensure_composer_matches_harness(
            HarnessKind::Pi,
            Some("magpie/group/deepseek-flash"),
            Some(ThinkingLevel::High),
        );
        assert_eq!(store.selected_model_id, "group/deepseek-flash");
        assert_eq!(
            store.selected_model().map(|m| m.id.as_str()),
            Some("group/deepseek-flash")
        );
        assert_eq!(store.thinking_level, ThinkingLevel::High);

        // Refreshing catalog while `selected_model_id` holds provider-prefixed form must keep
        // and normalize to `"group/deepseek-flash"` instead of falling back to the first model.
        store.selected_model_id = "magpie/group/deepseek-flash".into();
        assert_eq!(
            store.selected_model().map(|m| m.id.as_str()),
            Some("group/deepseek-flash")
        );
        store.apply_models_loaded(HarnessKind::Pi, pi_bare_catalog.clone());
        assert_eq!(store.selected_model_id, "group/deepseek-flash");
        assert_eq!(
            store.selected_model().map(|m| m.id.as_str()),
            Some("group/deepseek-flash")
        );

        // `select_model` also resolves provider-prefixed Pi IDs to the canonical catalog ID.
        assert!(store.select_model("google-ai-ultra/gemini-3.5-flash-lite"));
        assert!(store.select_model("magpie/group/deepseek-flash"));
        assert_eq!(store.selected_model_id, "group/deepseek-flash");

        // 2. Reverse case: Pi catalog stores `"magpie/group/deepseek-flash"` while thread stores
        //    bare `"group/deepseek-flash"`.
        let pi_prefixed_catalog = vec![
            make_model(
                "google-ai-ultra/gemini-3.5-flash-lite",
                "Gemini 3.5 Flash Lite",
                HarnessKind::Pi,
            ),
            make_model(
                "magpie/group/deepseek-flash",
                "DeepSeek Flash",
                HarnessKind::Pi,
            ),
        ];
        store.apply_models_loaded(HarnessKind::Pi, pi_prefixed_catalog.clone());
        store.ensure_composer_matches_harness(
            HarnessKind::Pi,
            Some("group/deepseek-flash"),
            Some(ThinkingLevel::Medium),
        );
        assert_eq!(store.selected_model_id, "magpie/group/deepseek-flash");
        assert_eq!(
            store.selected_model().map(|m| m.id.as_str()),
            Some("magpie/group/deepseek-flash")
        );

        store.selected_model_id = "group/deepseek-flash".into();
        store.apply_models_loaded(HarnessKind::Pi, pi_prefixed_catalog);
        assert_eq!(store.selected_model_id, "magpie/group/deepseek-flash");

        // 3. Non-Pi harnesses (Codex / Agy) must NEVER perform cross-prefix fuzzy matching.
        let non_pi_catalog = vec![
            make_model("gpt-5.3-codex", "GPT-5.3 Codex", HarnessKind::Codex),
            make_model("openai/gpt-5.4-codex", "GPT-5.4 Codex", HarnessKind::Codex),
            make_model("gemini-2.5-pro", "Gemini 2.5 Pro", HarnessKind::Agy),
            make_model("google/gemini-3-pro", "Gemini 3 Pro", HarnessKind::Agy),
        ];
        assert!(
            find_model_option_for_harness(
                &non_pi_catalog,
                HarnessKind::Codex,
                "openai/gpt-5.3-codex"
            )
            .is_none()
        );
        assert!(
            find_model_option_for_harness(&non_pi_catalog, HarnessKind::Codex, "gpt-5.4-codex")
                .is_none()
        );
        assert!(
            find_model_option_for_harness(
                &non_pi_catalog,
                HarnessKind::Agy,
                "google/gemini-2.5-pro"
            )
            .is_none()
        );
        assert!(
            find_model_option_for_harness(&non_pi_catalog, HarnessKind::Agy, "gemini-3-pro")
                .is_none()
        );
        // Case-insensitive exact match still applies for non-Pi harnesses.
        assert_eq!(
            find_model_option_for_harness(&non_pi_catalog, HarnessKind::Codex, "GPT-5.3-Codex")
                .map(|m| m.id.as_str()),
            Some("gpt-5.3-codex")
        );
        assert_eq!(
            find_model_option_for_harness(&non_pi_catalog, HarnessKind::Agy, "GEMINI-2.5-PRO")
                .map(|m| m.id.as_str()),
            Some("gemini-2.5-pro")
        );

        // Malformed slash or blank inputs must not match.
        assert!(
            find_model_option_for_harness(&pi_bare_catalog, HarnessKind::Pi, "/group/deepseek-flash")
                .is_none()
        );
        assert!(
            find_model_option_for_harness(&pi_bare_catalog, HarnessKind::Pi, "magpie/").is_none()
        );
        assert!(find_model_option_for_harness(&pi_bare_catalog, HarnessKind::Pi, "   ").is_none());
    }

    #[test]
    fn wo014_in_memory_select_thread_backfills_unloaded_tail_to_latest_user_and_min_20() {
        let mut store = WorkbenchStore::with_demo_data();
        let make_tool = |id: &str| {
            TranscriptItem::tool_call(ToolCallRecord {
                id: id.into(),
                category: ToolCategory::Exec,
                tool_name: "bash".into(),
                summary: id.into(),
                status: ToolStatus::Succeeded,
                line_count: Some(1),
                duration_ms: Some(5),
                payload: ToolPayload::Command {
                    command: "true".into(),
                    output: String::new(),
                    exit_code: Some(0),
                    cwd: None,
                },
                expanded: false,
            })
        };

        // Oldest page (still archived after backfill)
        let page_oldest = vec![
            TranscriptItem::user("old-u-1", "更早的用户消息", "09:00"),
            TranscriptItem::assistant("old-a-1", "更早的回复", "09:01", false),
        ];
        // Page containing the latest parent-session prompt + 10 tool calls
        let mut page_mid = vec![TranscriptItem::user(
            "latest-parent-u",
            "主会话任务：排查渲染空白",
            "09:10",
        )];
        for i in 1..=10 {
            page_mid.push(make_tool(&format!("mid-tool-{i}")));
        }
        // Page right before visible tail: 10 tool calls
        let page_near: Vec<TranscriptItem> = (1..=10)
            .map(|i| make_tool(&format!("near-tool-{i}")))
            .collect();
        // Visible unloaded tail: only 5 tool calls, no user message
        let tail: Vec<TranscriptItem> = (1..=5)
            .map(|i| make_tool(&format!("tail-tool-{i}")))
            .collect();

        store.threads.push(ThreadSummary {
            id: "thr-wo014-mem".into(),
            workspace_id: store.workspaces[0].id.clone(),
            title: "未加载内存子会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Running {
                action_summary: "执行中".into(),
            },
            updated_label: "刚刚".into(),
            updated_at_ms: 1_700_000_999_000,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: tail,
            archived_history_pages: vec![page_oldest, page_mid, page_near],
            total_transcript_items: 28,
            earliest_loaded_seq: None,
            latest_loaded_seq: None,
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: false,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: Some("thr-m0-layout".into()),
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        });

        assert!(store.select_thread("thr-wo014-mem", None));
        let active = store.active_thread().expect("selected thread");
        assert!(active.transcript_loaded);
        assert!(active.transcript.len() >= MIN_INITIAL_TRANSCRIPT_ITEMS);
        assert_eq!(active.transcript.len(), 26);
        assert_eq!(active.transcript[0].id(), "latest-parent-u");
        assert_eq!(active.archived_history_pages.len(), 1);
        assert!(active.has_more_history());

        // Manually loading remaining earlier history prepends oldest page cleanly.
        assert_eq!(store.load_earlier_history("thr-wo014-mem"), 2);
        let active = store.active_thread().unwrap();
        assert_eq!(active.transcript.len(), 28);
        assert_eq!(active.transcript[0].id(), "old-u-1");
        assert!(!active.has_more_history());
    }

    #[test]
    fn wo052_normalize_local_workspace_path_unifies_separators_and_preserves_drive_root() {
        assert_eq!(normalize_local_workspace_path("   "), "");
        assert_eq!(normalize_local_workspace_path("C:"), r"C:\");
        assert_eq!(normalize_local_workspace_path(r"C:\"), r"C:\");
        assert_eq!(normalize_local_workspace_path("C:/"), r"C:\");

        #[cfg(windows)]
        {
            assert_eq!(
                normalize_local_workspace_path("C:/Users/x/repo"),
                r"C:\Users\x\repo"
            );
            assert_eq!(
                normalize_local_workspace_path("C:/Users/x/repo/"),
                r"C:\Users\x\repo"
            );
            assert_eq!(
                normalize_local_workspace_path(r"C:\Users\x\repo\"),
                r"C:\Users\x\repo"
            );
            assert_eq!(
                normalize_local_workspace_path("C:/Users/x/repo"),
                normalize_local_workspace_path(r"C:\Users\x\repo\")
            );
        }

        #[cfg(not(windows))]
        {
            assert_eq!(normalize_local_workspace_path("/work/repo/"), "/work/repo");
            assert_eq!(normalize_local_workspace_path("/"), "/");
        }
    }

    #[test]
    fn wo_058_store_dynamic_per_model_thinking_levels_and_clamp_on_model_switch() {
        let mut store = WorkbenchStore::empty_for_persistence();
        store.set_new_thread_harness(HarnessKind::Codex);

        let astra_levels = vec![
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::XHigh,
            ThinkingLevel::Max,
            ThinkingLevel::Ultra,
        ];
        let legacy_levels = vec![
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ];
        store.apply_models_loaded(
            HarnessKind::Codex,
            vec![
                ModelOption {
                    id: "gpt-6.3-astra".into(),
                    label: "GPT-6.3 Astra".into(),
                    harness: HarnessKind::Codex,
                    context_window_tokens: Some(400_000),
                    supports_image: Some(true),
                    supported_thinking_levels: astra_levels.clone(),
                },
                ModelOption {
                    id: "gpt-5.2-codex".into(),
                    label: "GPT-5.2 Codex".into(),
                    harness: HarnessKind::Codex,
                    context_window_tokens: Some(200_000),
                    supports_image: Some(true),
                    supported_thinking_levels: legacy_levels.clone(),
                },
            ],
        );

        assert!(store.select_model("gpt-6.3-astra"));
        assert_eq!(store.active_thinking_levels(), astra_levels);
        store.set_thinking_level(ThinkingLevel::Ultra);
        assert_eq!(store.thinking_level, ThinkingLevel::Ultra);
        // Cycling wraps within Astra's 6 dynamic levels (Ultra -> Low, skipping Off).
        assert_eq!(store.cycle_thinking_level(), ThinkingLevel::Low);
        store.set_thinking_level(ThinkingLevel::Ultra);

        // Switching to a 3-level Codex model narrows options and clamps Ultra -> High safely.
        assert!(store.select_model("gpt-5.2-codex"));
        assert_eq!(store.active_thinking_levels(), legacy_levels);
        assert_eq!(store.thinking_level, ThinkingLevel::High);

        // Switching back to Astra restores all 6 dynamic thinking levels.
        assert!(store.select_model("gpt-6.3-astra"));
        assert_eq!(store.active_thinking_levels(), astra_levels);
    }

    #[test]
    fn wo_093_b1_codex_auto_sets_explicit_workspace_write_turn_sandbox_policy() {
        let auto = codex_permission_policy(Some(CODEX_MODE_AUTO));
        assert_eq!(auto.approval_policy, Some("on-request"));
        assert_eq!(auto.approvals_reviewer, Some("auto_review"));
        assert_eq!(auto.sandbox_start, Some("workspace-write"));
        assert_eq!(
            auto.turn_sandbox_policy,
            Some(serde_json::json!({ "type": "workspaceWrite" }))
        );
    }

    #[test]
    fn wo_094_reawakened_settled_delegation_clears_stale_phase_and_survives_refreshes() {
        let mut store = WorkbenchStore::with_demo_data();
        let parent_id = store.threads[0].id.clone();
        let mut child = store.threads[0].clone();
        child.id = "thr-wo094-child".into();
        child.parent_thread_id = Some(parent_id);
        child.delegation_request_id = Some("dlg-wo094".into());
        child.delegation_phase = Some(DelegationPhase::Succeeded);
        child.state = ThreadRunState::Completed;
        child.updated_at_ms = 1_700_000_001_000;
        store.threads.push(child.clone());

        // 1. Reawaken via user follow-up prompt submission carrying immutable SQLite `Succeeded`.
        let mut submitted_meta = child.clone();
        submitted_meta.state = ThreadRunState::Running {
            action_summary: "跟进处理中".into(),
        };
        submitted_meta.updated_at_ms = 1_700_000_099_000;
        let user_item = SequencedTranscriptItem {
            item_seq: 42,
            item: TranscriptItem::user("u-wo094-1", "继续跟进这个子任务", "刚刚"),
        };
        let origin = SubmitOrigin::user(Some(&child.id), 0);
        store.apply_prompt_submitted(submitted_meta.clone(), user_item, false, &origin);

        let resident = store
            .threads
            .iter()
            .find(|t| t.id == "thr-wo094-child")
            .expect("child present");
        assert!(resident.state.is_running());
        assert_eq!(resident.delegation_phase, None);
        assert!(store.reawakened_delegation_thread_ids.contains("thr-wo094-child"));

        // 2. Subsequent search-page, pinned-thread hydration, and tail-page refreshes with stale
        //    SQLite `delegation_phase = Some(Succeeded)` must NOT re-mask the live running turn.
        store.apply_search_page(
            ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 50,
                total_matches: 1,
                has_more: false,
                threads: vec![submitted_meta.clone()],
                results: Vec::new(),
            },
            false,
        );
        assert_eq!(
            store
                .threads
                .iter()
                .find(|t| t.id == "thr-wo094-child")
                .unwrap()
                .delegation_phase,
            None
        );

        store.apply_hydrated_pinned_threads(vec![submitted_meta.clone()]);
        assert_eq!(
            store
                .threads
                .iter()
                .find(|t| t.id == "thr-wo094-child")
                .unwrap()
                .delegation_phase,
            None
        );

        store.apply_thread_tail_page(
            submitted_meta.clone(),
            TranscriptPage {
                thread_id: child.id.clone(),
                items: Vec::new(),
                earliest_seq: None,
                latest_seq: None,
                total_items: 1,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            },
            None,
        );
        assert_eq!(
            store
                .threads
                .iter()
                .find(|t| t.id == "thr-wo094-child")
                .unwrap()
                .delegation_phase,
            None
        );

        // 3. Direct ThreadStateUpdated(Running) also reawakens a settled child thread.
        let mut child2 = child.clone();
        child2.id = "thr-wo094-child-2".into();
        child2.delegation_phase = Some(DelegationPhase::Failed);
        child2.state = ThreadRunState::Idle;
        store.threads.push(child2);
        store.apply_thread_state_updated(
            "thr-wo094-child-2",
            ThreadRunState::Running {
                action_summary: "重试执行".into(),
            },
            TurnMetrics::empty(),
        );
        let resident2 = store
            .threads
            .iter()
            .find(|t| t.id == "thr-wo094-child-2")
            .expect("child2 present");
        assert!(resident2.state.is_running());
        assert_eq!(resident2.delegation_phase, None);
        assert_eq!(
            store.effective_delegation_phase(
                "thr-wo094-child-2",
                Some(DelegationPhase::Failed)
            ),
            None
        );
    }
}
