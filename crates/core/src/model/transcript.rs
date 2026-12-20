//! Pure, GPUI-free transcript domain model for M0-06 and M0-07.
//!
//! Provides:
//! - [`TranscriptItem`] covering user messages, Markdown assistant messages, and compact
//!   tool/interaction placeholders reserved for M0-08/09
//! - Lightweight streaming-safe Markdown block & inline parser (headings, paragraphs,
//!   ordered/unordered lists, blockquotes, inline code/bold/italic, fenced code blocks
//!   including unclosed streaming fences)
//! - [`StreamDeltaBatcher`] for time-window / byte-threshold coalescing of high-frequency tokens
//! - [`ScrollAnchorState`] explicit reading-anchor state machine (`AtBottom` / `Detached`)
//!   supporting tail-following, upward reading lock, jump-to-bottom, history prepend compensation,
//!   and `focused_interaction_id` index lookup
//! - [`TranscriptSelection`] stable block-keyed UTF-8 text selection that survives tail
//!   streaming appends and history prepends without losing or corrupting selection indices

use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::annotations::DraftAnnotation;
use super::attachments::ImageAttachment;
use super::cards::{InteractionCard, ToolCallRecord};
use super::composer::ThreadReference;

/// Default batching interval for coalescing streaming token deltas (milliseconds).
pub const DEFAULT_STREAM_FLUSH_INTERVAL_MS: u64 = 32;
/// Default buffered byte threshold that triggers an immediate stream delta commit.
pub const DEFAULT_STREAM_MAX_BUFFERED_BYTES: usize = 256;
/// Prefix identifying system-generated `[workbench thread watch]` wake user messages (`WO-029`).
pub const WORKBENCH_WATCH_WAKE_PREFIX: &str = "[workbench thread watch]";
/// Prefix identifying system-generated `[workbench child stall check]` parent inspection prompts (`WO-028`).
pub const WORKBENCH_CHILD_STALL_CHECK_PREFIX: &str = "[workbench child stall check]";

/// Returns `true` when `content` is a system-generated `[workbench thread watch]` wake message.
pub fn is_watch_wake_user_message(content: &str) -> bool {
    content.trim_start().starts_with(WORKBENCH_WATCH_WAKE_PREFIX)
}

/// Returns `true` when `content` is a system-generated `[workbench child stall check]` message.
pub fn is_child_stall_check_user_message(content: &str) -> bool {
    let trimmed = content.trim_start();
    trimmed
        .get(..WORKBENCH_CHILD_STALL_CHECK_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(WORKBENCH_CHILD_STALL_CHECK_PREFIX))
}

/// Returns `true` when `content` is a system-generated watch wake or child stall check message.
pub fn is_system_watch_wake_message(content: &str) -> bool {
    is_watch_wake_user_message(content) || is_child_stall_check_user_message(content)
}

/// Inline styling classification for a rendered span inside prose blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InlineStyleKind {
    Plain,
    Code,
    Strong,
    Emphasis,
}

/// Non-overlapping UTF-8 byte range inside a block's rendered text carrying an inline style.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyledRange {
    pub start: usize,
    pub end: usize,
    pub kind: InlineStyleKind,
}

/// Merged highlight span combining inline Markdown styling and optional active text selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    pub range: Range<usize>,
    pub style: InlineStyleKind,
    pub selected: bool,
}

/// Single list entry inside a parsed [`MarkdownBlock::List`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkdownListItem {
    /// Stable block-scoped identifier (`<item_id>#b<block_ix>-i<entry_ix>`).
    pub id: String,
    /// Display marker (`•` for unordered lists or `1.` / `2.` for ordered lists).
    pub marker: String,
    /// Rendered plain text for this list entry (selectable and UTF-8 exact).
    pub text: String,
    /// Non-overlapping inline style ranges referencing `text`.
    pub ranges: Vec<StyledRange>,
}

/// Parsed Markdown block belonging to an assistant message, with a deterministic stable `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkdownBlock {
    Heading {
        id: String,
        level: u8,
        text: String,
        ranges: Vec<StyledRange>,
    },
    Paragraph {
        id: String,
        text: String,
        ranges: Vec<StyledRange>,
    },
    List {
        id: String,
        ordered: bool,
        items: Vec<MarkdownListItem>,
    },
    Blockquote {
        id: String,
        text: String,
        ranges: Vec<StyledRange>,
    },
    CodeBlock {
        id: String,
        language: Option<String>,
        code: String,
        closed: bool,
    },
}

impl MarkdownBlock {
    pub fn id(&self) -> &str {
        match self {
            Self::Heading { id, .. }
            | Self::Paragraph { id, .. }
            | Self::List { id, .. }
            | Self::Blockquote { id, .. }
            | Self::CodeBlock { id, .. } => id.as_str(),
        }
    }

    /// Looks up exact selectable text if `block_id` matches this block or one of its list entries.
    pub fn selectable_text(&self, block_id: &str) -> Option<&str> {
        match self {
            Self::Heading { id, text, .. }
            | Self::Paragraph { id, text, .. }
            | Self::Blockquote { id, text, .. } => (id == block_id).then_some(text.as_str()),
            Self::CodeBlock { id, code, .. } => (id == block_id).then_some(code.as_str()),
            Self::List { items, .. } => items
                .iter()
                .find(|entry| entry.id == block_id)
                .map(|entry| entry.text.as_str()),
        }
    }
}

/// One row rendered by the virtualized conversation transcript list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TranscriptItem {
    UserMessage {
        id: String,
        content: String,
        timestamp: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        references: Vec<ThreadReference>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        annotations: Vec<DraftAnnotation>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
    AssistantMessage {
        id: String,
        content: String,
        timestamp: String,
        blocks: Vec<MarkdownBlock>,
        is_streaming: bool,
    },
    /// Rounded collapsible tool-call card with command output or unified Diff (M0-08).
    ToolCall(ToolCallRecord),
    /// Inline approval or structured question card with single-resolution audit trail (M0-09).
    Interaction {
        item_id: String,
        card: InteractionCard,
    },
    /// Concise transcript audit notice (e.g. user manually stopped an active turn, M0-10).
    SystemNotice {
        id: String,
        content: String,
        timestamp: String,
    },
}

impl TranscriptItem {
    pub fn user(
        id: impl Into<String>,
        content: impl Into<String>,
        timestamp: impl Into<String>,
    ) -> Self {
        Self::user_with_references(id, content, timestamp, Vec::new())
    }

    pub fn user_with_references(
        id: impl Into<String>,
        content: impl Into<String>,
        timestamp: impl Into<String>,
        references: Vec<ThreadReference>,
    ) -> Self {
        Self::user_with_attachments(id, content, timestamp, references, Vec::new())
    }

    pub fn user_with_attachments(
        id: impl Into<String>,
        content: impl Into<String>,
        timestamp: impl Into<String>,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
    ) -> Self {
        Self::user_with_media(id, content, timestamp, references, annotations, Vec::new())
    }

    pub fn user_with_media(
        id: impl Into<String>,
        content: impl Into<String>,
        timestamp: impl Into<String>,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<ImageAttachment>,
    ) -> Self {
        Self::UserMessage {
            id: id.into(),
            content: content.into(),
            timestamp: timestamp.into(),
            references,
            annotations,
            images,
        }
    }

    pub fn assistant(
        id: impl Into<String>,
        content: impl Into<String>,
        timestamp: impl Into<String>,
        is_streaming: bool,
    ) -> Self {
        let id = id.into();
        let content = content.into();
        let blocks = parse_markdown_blocks(&id, &content);
        Self::AssistantMessage {
            id,
            content,
            timestamp: timestamp.into(),
            blocks,
            is_streaming,
        }
    }

    pub fn tool_call(record: ToolCallRecord) -> Self {
        Self::ToolCall(record)
    }

    pub fn interaction(item_id: impl Into<String>, card: InteractionCard) -> Self {
        Self::Interaction {
            item_id: item_id.into(),
            card,
        }
    }

    pub fn system_notice(
        id: impl Into<String>,
        content: impl Into<String>,
        timestamp: impl Into<String>,
    ) -> Self {
        Self::SystemNotice {
            id: id.into(),
            content: content.into(),
            timestamp: timestamp.into(),
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::UserMessage { id, .. }
            | Self::AssistantMessage { id, .. }
            | Self::SystemNotice { id, .. } => id.as_str(),
            Self::ToolCall(record) => record.id.as_str(),
            Self::Interaction { item_id, .. } => item_id.as_str(),
        }
    }

    /// Stable selectable block ID for a user message bubble.
    pub fn user_block_id(item_id: &str) -> String {
        format!("{item_id}#user")
    }

    /// Returns lossless original UTF-8 message source text for whole-message copy.
    pub fn copyable_message_text(&self) -> Option<&str> {
        match self {
            Self::UserMessage { content, .. } | Self::AssistantMessage { content, .. } => {
                Some(content.as_str())
            }
            Self::ToolCall(_) | Self::Interaction { .. } | Self::SystemNotice { .. } => None,
        }
    }

    /// Returns the referenced interaction ID if this row is an interaction card.
    pub fn interaction_id(&self) -> Option<&str> {
        match self {
            Self::Interaction { card, .. } => Some(card.id.as_str()),
            _ => None,
        }
    }

    /// Resolves selectable plain text for a specific `block_id` inside this item.
    pub fn selectable_block_text(&self, block_id: &str) -> Option<&str> {
        match self {
            Self::UserMessage { id, content, .. } => {
                (Self::user_block_id(id) == block_id).then_some(content.as_str())
            }
            Self::AssistantMessage { blocks, .. } => {
                blocks.iter().find_map(|b| b.selectable_text(block_id))
            }
            Self::ToolCall(_) | Self::Interaction { .. } | Self::SystemNotice { .. } => None,
        }
    }

    /// Appends a coalesced text delta to an assistant message and updates its parsed blocks.
    ///
    /// Preceding closed blocks retain identical deterministic IDs and contents so any active
    /// selection on earlier blocks remains untouched.
    pub fn append_assistant_delta(&mut self, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        if let Self::AssistantMessage {
            id,
            content,
            blocks,
            is_streaming,
            ..
        } = self
        {
            content.push_str(delta);
            *blocks = parse_markdown_blocks(id, content);
            *is_streaming = true;
            true
        } else {
            false
        }
    }

    /// Marks an assistant message as no longer streaming.
    pub fn finish_streaming(&mut self) {
        if let Self::AssistantMessage { is_streaming, .. } = self {
            *is_streaming = false;
        }
    }
}

/// Finds the virtualized transcript index corresponding to `focused_interaction_id`.
pub fn find_interaction_item_index(items: &[TranscriptItem], interaction_id: &str) -> Option<usize> {
    items
        .iter()
        .position(|item| item.interaction_id() == Some(interaction_id))
}

/// Parses Markdown text into stable-ID blocks safe for incremental streaming (including
/// unclosed fenced code blocks and incomplete inline formatting tokens).
pub fn parse_markdown_blocks(item_id: &str, markdown: &str) -> Vec<MarkdownBlock> {
    let lines: Vec<&str> = markdown.split('\n').map(strip_cr).collect();
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // 1. Fenced code block (``` or ~~~)
        if let Some((fence_char, fence_len, language)) = parse_fence_open(line) {
            let block_id = format!("{item_id}#b{}", blocks.len());
            i += 1;
            let mut code_lines = Vec::new();
            let mut closed = false;

            while i < lines.len() {
                if is_fence_close(lines[i], fence_char, fence_len) {
                    closed = true;
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }

            blocks.push(MarkdownBlock::CodeBlock {
                id: block_id,
                language,
                code: code_lines.join("\n"),
                closed,
            });
            continue;
        }

        // 2. ATX heading (# .. ######)
        if let Some((level, heading_raw)) = parse_heading_line(trimmed) {
            let block_id = format!("{item_id}#b{}", blocks.len());
            let (text, ranges) = parse_inline_spans(heading_raw);
            blocks.push(MarkdownBlock::Heading {
                id: block_id,
                level,
                text,
                ranges,
            });
            i += 1;
            continue;
        }

        // 3. Blockquote (> ...)
        if trimmed.starts_with('>') {
            let block_id = format!("{item_id}#b{}", blocks.len());
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let t = lines[i].trim();
                if let Some(rest) = t.strip_prefix('>') {
                    let cleaned = rest.strip_prefix(' ').unwrap_or(rest);
                    quote_lines.push(cleaned);
                    i += 1;
                } else {
                    break;
                }
            }
            let joined = quote_lines.join("\n");
            let (text, ranges) = parse_inline_spans(&joined);
            blocks.push(MarkdownBlock::Blockquote {
                id: block_id,
                text,
                ranges,
            });
            continue;
        }

        // 4. Unordered or ordered list
        if let Some((ordered, _, _)) = parse_list_item_line(line) {
            let block_idx = blocks.len();
            let block_id = format!("{item_id}#b{block_idx}");
            let mut items = Vec::new();

            while i < lines.len() {
                let Some((item_ordered, marker, first_line)) = parse_list_item_line(lines[i])
                else {
                    break;
                };
                if item_ordered != ordered {
                    break;
                }
                let mut item_text_parts = vec![first_line];
                i += 1;

                // Collect indented continuation lines belonging to this list entry.
                while i < lines.len() {
                    let next = lines[i];
                    let next_trimmed = next.trim();
                    if next_trimmed.is_empty()
                        || parse_fence_open(next).is_some()
                        || parse_heading_line(next_trimmed).is_some()
                        || next_trimmed.starts_with('>')
                        || parse_list_item_line(next).is_some()
                    {
                        break;
                    }
                    if next.starts_with("  ") || next.starts_with('\t') {
                        item_text_parts.push(next_trimmed);
                        i += 1;
                    } else {
                        break;
                    }
                }

                let joined = item_text_parts.join("\n");
                let (text, ranges) = parse_inline_spans(&joined);
                let entry_id = format!("{block_id}-i{}", items.len());
                items.push(MarkdownListItem {
                    id: entry_id,
                    marker,
                    text,
                    ranges,
                });
            }

            blocks.push(MarkdownBlock::List {
                id: block_id,
                ordered,
                items,
            });
            continue;
        }

        // 5. Paragraph (until blank line or another block opener)
        let block_id = format!("{item_id}#b{}", blocks.len());
        let mut para_lines = Vec::new();
        while i < lines.len() {
            let current = lines[i];
            let current_trimmed = current.trim();
            if current_trimmed.is_empty() {
                break;
            }
            if !para_lines.is_empty()
                && (parse_fence_open(current).is_some()
                    || parse_heading_line(current_trimmed).is_some()
                    || current_trimmed.starts_with('>')
                    || parse_list_item_line(current).is_some())
            {
                break;
            }
            para_lines.push(current);
            i += 1;
        }
        let joined = para_lines.join("\n");
        let (text, ranges) = parse_inline_spans(&joined);
        blocks.push(MarkdownBlock::Paragraph {
            id: block_id,
            text,
            ranges,
        });
    }

    blocks
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn parse_fence_open(line: &str) -> Option<(char, usize, Option<String>)> {
    let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let rest = &line[leading_spaces..];
    let first = rest.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = rest.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let info = rest[count..].trim();
    // Backtick fence info strings cannot contain backticks (otherwise it's inline code).
    if first == '`' && info.contains('`') {
        return None;
    }
    let language = info
        .split_whitespace()
        .next()
        .filter(|lang| !lang.is_empty())
        .map(str::to_string);
    Some((first, count, language))
}

fn is_fence_close(line: &str, fence_char: char, min_len: usize) -> bool {
    let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &line[leading_spaces..];
    let count = rest.chars().take_while(|&c| c == fence_char).count();
    count >= min_len && rest[count..].trim().is_empty()
}

fn parse_heading_line(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if rest.is_empty() {
        return Some((hashes as u8, ""));
    }
    let content = rest.strip_prefix(' ')?;
    Some((hashes as u8, content.trim_end_matches('#').trim()))
}

fn parse_list_item_line(line: &str) -> Option<(bool, String, &str)> {
    let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let rest = &line[leading_spaces..];
    // Unordered: `- `, `* `, `+ `
    if let Some(after) = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
    {
        return Some((false, "•".to_string(), after.trim_start()));
    }

    // Ordered: `<digits>. ` or `<digits>) `
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 || digits_len > 9 {
        return None;
    }
    let after_digits = &rest[digits_len..];
    let (sep, content) = if let Some(c) = after_digits.strip_prefix(". ") {
        ('.', c)
    } else {
        let c = after_digits.strip_prefix(") ")?;
        (')', c)
    };
    let marker = format!("{}{sep}", &rest[..digits_len]);
    Some((true, marker, content.trim_start()))
}

/// Parses inline Markdown spans (`` `code` ``, `**strong**`, `*emphasis*`) into clean display text
/// and sorted, non-overlapping UTF-8 byte ranges. Unclosed markers stay literal (streaming-safe).
pub fn parse_inline_spans(raw: &str) -> (String, Vec<StyledRange>) {
    let mut out = String::with_capacity(raw.len());
    let mut ranges = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(rel_end) = raw[i + 1..].find('`') {
                let code_slice = &raw[i + 1..i + 1 + rel_end];
                if !code_slice.is_empty() && !code_slice.contains('\n') {
                    let start = out.len();
                    out.push_str(code_slice);
                    let end = out.len();
                    ranges.push(StyledRange {
                        start,
                        end,
                        kind: InlineStyleKind::Code,
                    });
                    i += rel_end + 2;
                    continue;
                }
            }
            out.push('`');
            i += 1;
            continue;
        }

        // Bold: **...**
        if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            if let Some(rel_end) = raw[i + 2..].find("**") {
                let inner = &raw[i + 2..i + 2 + rel_end];
                if !inner.is_empty() && !inner.contains('\n') {
                    let start = out.len();
                    out.push_str(inner);
                    let end = out.len();
                    ranges.push(StyledRange {
                        start,
                        end,
                        kind: InlineStyleKind::Strong,
                    });
                    i += rel_end + 4;
                    continue;
                }
            }
            out.push_str("**");
            i += 2;
            continue;
        }

        // Italic: *...*
        if bytes[i] == b'*' {
            let next_not_space = raw[i + 1..]
                .chars()
                .next()
                .is_some_and(|ch| !ch.is_whitespace() && ch != '*');
            if next_not_space && let Some(rel_end) = raw[i + 1..].find('*') {
                let inner = &raw[i + 1..i + 1 + rel_end];
                if !inner.is_empty() && !inner.contains('\n') && !inner.ends_with(' ') {
                    let start = out.len();
                    out.push_str(inner);
                    let end = out.len();
                    ranges.push(StyledRange {
                        start,
                        end,
                        kind: InlineStyleKind::Emphasis,
                    });
                    i += rel_end + 2;
                    continue;
                }
            }
            out.push('*');
            i += 1;
            continue;
        }

        // Regular UTF-8 character
        let ch = raw[i..].chars().next().expect("valid UTF-8 char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, ranges)
}

/// One coalesced batch emitted by [`StreamDeltaBatcher`] for committing to the tail assistant item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamBatchFlush {
    pub thread_id: String,
    pub item_id: String,
    pub delta: String,
    pub merged_chunks: usize,
}

/// Coalesces high-frequency streaming token deltas by frame/time window or byte threshold
/// so the virtualized transcript list does not relayout on every single token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamDeltaBatcher {
    pub flush_interval_ms: u64,
    pub max_buffered_bytes: usize,
    pending_thread_id: Option<String>,
    pending_item_id: Option<String>,
    buffer: String,
    first_delta_at_ms: Option<u64>,
    merged_chunks: usize,
}

impl Default for StreamDeltaBatcher {
    fn default() -> Self {
        Self::new(
            DEFAULT_STREAM_FLUSH_INTERVAL_MS,
            DEFAULT_STREAM_MAX_BUFFERED_BYTES,
        )
    }
}

impl StreamDeltaBatcher {
    pub fn new(flush_interval_ms: u64, max_buffered_bytes: usize) -> Self {
        Self {
            flush_interval_ms,
            max_buffered_bytes: max_buffered_bytes.max(1),
            pending_thread_id: None,
            pending_item_id: None,
            buffer: String::new(),
            first_delta_at_ms: None,
            merged_chunks: 0,
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.buffer.is_empty()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffer.len()
    }

    pub fn buffered_chunks(&self) -> usize {
        self.merged_chunks
    }

    /// Buffers a token delta and returns a ready batch immediately when:
    /// - the target `(thread_id, item_id)` changes (flushing the previous target first), OR
    /// - buffered bytes reach `max_buffered_bytes`, OR
    /// - elapsed time since the first buffered delta reaches `flush_interval_ms`.
    pub fn push_delta(
        &mut self,
        thread_id: &str,
        item_id: &str,
        delta: &str,
        now_ms: u64,
    ) -> Vec<StreamBatchFlush> {
        if delta.is_empty() {
            return Vec::new();
        }

        let mut emitted = Vec::new();
        let target_changed = self.pending_thread_id.as_deref() != Some(thread_id)
            || self.pending_item_id.as_deref() != Some(item_id);

        if self.has_pending()
            && target_changed
            && let Some(flushed) = self.flush_now()
        {
            emitted.push(flushed);
        }

        if !self.has_pending() {
            self.pending_thread_id = Some(thread_id.to_string());
            self.pending_item_id = Some(item_id.to_string());
            self.first_delta_at_ms = Some(now_ms);
        }

        self.buffer.push_str(delta);
        self.merged_chunks += 1;

        let elapsed = self
            .first_delta_at_ms
            .map_or(0, |first| now_ms.saturating_sub(first));
        if (self.buffer.len() >= self.max_buffered_bytes || elapsed >= self.flush_interval_ms)
            && let Some(flushed) = self.flush_now()
        {
            emitted.push(flushed);
        }

        emitted
    }

    /// Flushes the buffered batch if the configured time window has elapsed.
    pub fn poll_flush(&mut self, now_ms: u64) -> Option<StreamBatchFlush> {
        let first = self.first_delta_at_ms?;
        if self.has_pending() && now_ms.saturating_sub(first) >= self.flush_interval_ms {
            self.flush_now()
        } else {
            None
        }
    }

    /// Returns remaining milliseconds before the pending batch is due to flush, or `None` if idle.
    ///
    /// Used to re-arm the UI flush timer when an OS timer wakes slightly early (< `flush_interval_ms`).
    pub fn remaining_flush_ms(&self, now_ms: u64) -> Option<u64> {
        if !self.has_pending() {
            return None;
        }
        let first = self.first_delta_at_ms?;
        let elapsed = now_ms.saturating_sub(first);
        Some(self.flush_interval_ms.saturating_sub(elapsed))
    }

    /// Forces immediate emission of any buffered deltas (e.g., on turn completion).
    pub fn flush_now(&mut self) -> Option<StreamBatchFlush> {
        if self.buffer.is_empty() {
            return None;
        }
        let thread_id = self.pending_thread_id.take()?;
        let item_id = self.pending_item_id.take()?;
        let delta = std::mem::take(&mut self.buffer);
        let merged_chunks = self.merged_chunks;
        self.first_delta_at_ms = None;
        self.merged_chunks = 0;

        Some(StreamBatchFlush {
            thread_id,
            item_id,
            delta,
            merged_chunks,
        })
    }
}

/// Explicit reading-anchor state machine for virtualized transcript scrolling.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ScrollAnchorState {
    /// Viewport follows the latest tail content automatically.
    #[default]
    AtBottom,
    /// User scrolled away from the bottom; reading position is locked to `anchor_item_id`.
    Detached {
        anchor_item_id: String,
        offset_px: f32,
    },
}

/// Concrete scroll command emitted by [`ScrollAnchorState`] for the GPUI `ListState`.
#[derive(Debug, Clone, PartialEq)]
pub enum ScrollCommand {
    None,
    ScrollToBottom,
    KeepAnchored,
    ScrollToItemOffset { index: usize, offset_px: f32 },
    RevealItem { index: usize },
}

impl ScrollAnchorState {
    pub fn is_at_bottom(&self) -> bool {
        matches!(self, Self::AtBottom)
    }

    /// Floating "回到底部" button is visible whenever the reader has scrolled off the tail.
    pub fn show_jump_to_bottom(&self) -> bool {
        matches!(self, Self::Detached { .. })
    }

    /// Updates anchor state after user scroll input.
    pub fn on_user_scroll(&mut self, at_bottom: bool, top_item_id: Option<&str>, offset_px: f32) {
        if at_bottom {
            *self = Self::AtBottom;
        } else if let Some(item_id) = top_item_id {
            *self = Self::Detached {
                anchor_item_id: item_id.to_string(),
                offset_px: offset_px.max(0.0),
            };
        }
    }

    /// Decides whether appending streaming text or a new tail item should scroll to bottom.
    pub fn on_tail_appended(&self) -> ScrollCommand {
        match self {
            Self::AtBottom => ScrollCommand::ScrollToBottom,
            Self::Detached { .. } => ScrollCommand::KeepAnchored,
        }
    }

    /// User clicked the floating "回到底部" button (or submitted a new prompt).
    pub fn jump_to_bottom(&mut self) -> ScrollCommand {
        *self = Self::AtBottom;
        ScrollCommand::ScrollToBottom
    }

    /// Compensates scroll offset after prepending older history pages at the front of `items`,
    /// keeping the previously read item locked in place without jumping to top or bottom.
    pub fn on_history_prepended(
        &mut self,
        items: &[TranscriptItem],
        fallback_top_anchor: Option<(&str, f32)>,
    ) -> ScrollCommand {
        let (target_id, offset_px) = match self {
            Self::Detached {
                anchor_item_id,
                offset_px,
            } => (anchor_item_id.clone(), *offset_px),
            Self::AtBottom => {
                let Some((id, off)) = fallback_top_anchor else {
                    return ScrollCommand::None;
                };
                let clamped = off.max(0.0);
                *self = Self::Detached {
                    anchor_item_id: id.to_string(),
                    offset_px: clamped,
                };
                (id.to_string(), clamped)
            }
        };

        if let Some(index) = items.iter().position(|item| item.id() == target_id) {
            ScrollCommand::ScrollToItemOffset { index, offset_px }
        } else {
            ScrollCommand::None
        }
    }

    /// Locates `interaction_id` in `items` and produces a scroll command to reveal that card.
    pub fn focus_interaction(
        &mut self,
        items: &[TranscriptItem],
        interaction_id: &str,
    ) -> Option<ScrollCommand> {
        let index = find_interaction_item_index(items, interaction_id)?;
        if index + 1 == items.len() {
            *self = Self::AtBottom;
        } else {
            *self = Self::Detached {
                anchor_item_id: items[index].id().to_string(),
                offset_px: 0.0,
            };
        }
        Some(ScrollCommand::RevealItem { index })
    }
}

/// Stable identifier targeting one selectable text segment inside a transcript item.
///
/// Keyed by `(item_id, block_id)` rather than list index so streaming appends and history
/// prepends never invalidate or shift existing selections.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SelectionBlockKey {
    pub item_id: String,
    pub block_id: String,
}

impl SelectionBlockKey {
    pub fn new(item_id: impl Into<String>, block_id: impl Into<String>) -> Self {
        Self {
            item_id: item_id.into(),
            block_id: block_id.into(),
        }
    }
}

/// Active in-segment or in-code-block UTF-8 byte selection state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptSelection {
    pub block: SelectionBlockKey,
    pub anchor_byte: usize,
    pub focus_byte: usize,
    pub dragging: bool,
}

impl TranscriptSelection {
    pub fn start(block: SelectionBlockKey, text: &str, byte_idx: usize) -> Self {
        let snapped = snap_to_char_boundary(text, byte_idx);
        Self {
            block,
            anchor_byte: snapped,
            focus_byte: snapped,
            dragging: true,
        }
    }

    pub fn from_range(block: SelectionBlockKey, text: &str, range: Range<usize>) -> Self {
        let start = snap_to_char_boundary(text, range.start);
        let end = snap_to_char_boundary(text, range.end);
        Self {
            block,
            anchor_byte: start,
            focus_byte: end,
            dragging: false,
        }
    }

    pub fn extend(&mut self, text: &str, byte_idx: usize) {
        self.focus_byte = snap_to_char_boundary(text, byte_idx);
    }

    pub fn finish_drag(&mut self) {
        self.dragging = false;
    }

    /// Returns the ordered non-empty UTF-8 byte range if this selection targets `key`.
    pub fn selected_range_for(&self, key: &SelectionBlockKey, text: &str) -> Option<Range<usize>> {
        if &self.block != key {
            return None;
        }
        let a = snap_to_char_boundary(text, self.anchor_byte);
        let b = snap_to_char_boundary(text, self.focus_byte);
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        (start < end).then_some(start..end)
    }

    /// Extracts the exact UTF-8 selected substring from `items` without mutating or resetting state.
    pub fn extract_text<'a>(&self, items: &'a [TranscriptItem]) -> Option<&'a str> {
        let item = items.iter().find(|it| it.id() == self.block.item_id)?;
        let block_text = item.selectable_block_text(&self.block.block_id)?;
        let range = self.selected_range_for(&self.block, block_text)?;
        block_text.get(range)
    }
}

/// Snaps an arbitrary byte index downward to a valid UTF-8 character boundary within `text`.
pub fn snap_to_char_boundary(text: &str, byte_idx: usize) -> usize {
    let mut idx = byte_idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Computes a double-click word range around `byte_idx`, supporting ASCII identifiers, CJK runs,
/// and punctuation cleanly on UTF-8 boundaries.
pub fn word_range_at(text: &str, byte_idx: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let idx = snap_to_char_boundary(text, byte_idx);
    let pivot = if idx == text.len() {
        text.char_indices().next_back().map_or(0, |(pos, _)| pos)
    } else {
        idx
    };
    let Some(ch) = text[pivot..].chars().next() else {
        return 0..0;
    };
    let class = char_word_class(ch);

    let mut start = pivot;
    for (pos, prev_ch) in text[..pivot].char_indices().rev() {
        if char_word_class(prev_ch) == class {
            start = pos;
        } else {
            break;
        }
    }

    let mut end = pivot + ch.len_utf8();
    for (rel_pos, next_ch) in text[end..].char_indices() {
        if char_word_class(next_ch) == class {
            end = pivot + ch.len_utf8() + rel_pos + next_ch.len_utf8();
        } else {
            break;
        }
    }

    start..end
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Word,
    Cjk,
    Whitespace,
    Punct,
}

fn char_word_class(ch: char) -> WordClass {
    if ch.is_whitespace() {
        WordClass::Whitespace
    } else if is_cjk(ch) {
        WordClass::Cjk
    } else if ch.is_alphanumeric() || ch == '_' {
        WordClass::Word
    } else {
        WordClass::Punct
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x3040..=0x30FF
    )
}

/// Combines sorted non-overlapping inline [`StyledRange`]s with an optional selection range into
/// sorted, non-overlapping [`HighlightSpan`]s suitable for `gpui::StyledText::with_highlights`.
pub fn merge_highlight_spans(
    text_len: usize,
    base: &[StyledRange],
    selection: Option<Range<usize>>,
) -> Vec<HighlightSpan> {
    if text_len == 0 {
        return Vec::new();
    }

    let sel = selection
        .map(|r| r.start.min(text_len)..r.end.min(text_len))
        .filter(|r| r.start < r.end);

    let mut points = Vec::with_capacity(base.len() * 2 + 4);
    for r in base {
        let s = r.start.min(text_len);
        let e = r.end.min(text_len);
        if s < e {
            points.push(s);
            points.push(e);
        }
    }
    if let Some(ref s) = sel {
        points.push(s.start);
        points.push(s.end);
    }
    points.sort_unstable();
    points.dedup();

    let mut spans = Vec::new();
    for pair in points.windows(2) {
        let start = pair[0];
        let end = pair[1];
        if start >= end {
            continue;
        }
        let style = base
            .iter()
            .find(|r| r.start <= start && end <= r.end)
            .map_or(InlineStyleKind::Plain, |r| r.kind);
        let selected = sel
            .as_ref()
            .is_some_and(|s| s.start <= start && end <= s.end);
        if style != InlineStyleKind::Plain || selected {
            spans.push(HighlightSpan {
                range: start..end,
                style,
                selected,
            });
        }
    }

    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::cards::{ApprovalDetail, ApprovalTargetKind, InteractionPayload};

    #[test]
    fn markdown_parser_handles_headings_lists_quotes_inline_code_and_fenced_blocks() {
        let md = "\
## 架构说明

先检查 `ListState` 与 **锚点锁定** 的 *状态机*。

> 滚离底部后绝不自动拉回。
> 历史向上分页必须保持当前行不动。

- 第一项：`StreamDeltaBatcher` 批量合并
- 第二项：支持中英文 UTF-8 划选

1. 运行 `cargo test --workspace`
2. 核对零警告构建

```rust
fn main() {
    let label = \"你好，世界\";
    println!(\"{label}\");
}
```";

        let blocks = parse_markdown_blocks("msg-1", md);
        assert_eq!(blocks.len(), 6);

        assert!(matches!(
            &blocks[0],
            MarkdownBlock::Heading { id, level: 2, text, .. }
            if id == "msg-1#b0" && text == "架构说明"
        ));

        match &blocks[1] {
            MarkdownBlock::Paragraph { id, text, ranges } => {
                assert_eq!(id, "msg-1#b1");
                assert_eq!(text, "先检查 ListState 与 锚点锁定 的 状态机。");
                assert_eq!(ranges.len(), 3);
                assert_eq!(&text[ranges[0].start..ranges[0].end], "ListState");
                assert_eq!(ranges[0].kind, InlineStyleKind::Code);
                assert_eq!(&text[ranges[1].start..ranges[1].end], "锚点锁定");
                assert_eq!(ranges[1].kind, InlineStyleKind::Strong);
                assert_eq!(&text[ranges[2].start..ranges[2].end], "状态机");
                assert_eq!(ranges[2].kind, InlineStyleKind::Emphasis);
            }
            other => panic!("expected Paragraph, got {other:?}"),
        }

        match &blocks[2] {
            MarkdownBlock::Blockquote { text, .. } => {
                assert_eq!(
                    text,
                    "滚离底部后绝不自动拉回。\n历史向上分页必须保持当前行不动。"
                );
            }
            other => panic!("expected Blockquote, got {other:?}"),
        }

        match &blocks[3] {
            MarkdownBlock::List { ordered, items, .. } => {
                assert!(!ordered);
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].marker, "•");
                assert_eq!(items[0].text, "第一项：StreamDeltaBatcher 批量合并");
                assert_eq!(items[1].id, "msg-1#b3-i1");
            }
            other => panic!("expected unordered List, got {other:?}"),
        }

        match &blocks[4] {
            MarkdownBlock::List { ordered, items, .. } => {
                assert!(ordered);
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].marker, "1.");
                assert_eq!(items[1].marker, "2.");
            }
            other => panic!("expected ordered List, got {other:?}"),
        }

        match &blocks[5] {
            MarkdownBlock::CodeBlock {
                id,
                language,
                code,
                closed,
            } => {
                assert_eq!(id, "msg-1#b5");
                assert_eq!(language.as_deref(), Some("rust"));
                assert!(*closed);
                assert_eq!(
                    code,
                    "fn main() {\n    let label = \"你好，世界\";\n    println!(\"{label}\");\n}"
                );
            }
            other => panic!("expected CodeBlock, got {other:?}"),
        }
    }

    #[test]
    fn markdown_parser_renders_unclosed_streaming_code_fence_and_unclosed_inline_safely() {
        let partial = "正在输出代码 `未闭合行内：\n\n```powershell\n    cargo test --workspace\n    # 中文缩进保留";
        let blocks = parse_markdown_blocks("msg-stream", partial);
        assert_eq!(blocks.len(), 2);

        match &blocks[0] {
            MarkdownBlock::Paragraph { text, ranges, .. } => {
                assert_eq!(text, "正在输出代码 `未闭合行内：");
                assert!(ranges.is_empty());
            }
            other => panic!("expected Paragraph, got {other:?}"),
        }

        match &blocks[1] {
            MarkdownBlock::CodeBlock {
                language,
                code,
                closed,
                ..
            } => {
                assert_eq!(language.as_deref(), Some("powershell"));
                assert!(!*closed);
                assert_eq!(code, "    cargo test --workspace\n    # 中文缩进保留");
            }
            other => panic!("expected unclosed CodeBlock, got {other:?}"),
        }
    }

    #[test]
    fn stream_delta_batcher_coalesces_by_time_window_byte_threshold_and_target_switch() {
        let mut batcher = StreamDeltaBatcher::new(32, 20);

        // Rapid deltas within window and below byte threshold stay buffered.
        assert!(batcher.push_delta("thr-1", "msg-a", "你", 100).is_empty());
        assert!(batcher.push_delta("thr-1", "msg-a", "好", 110).is_empty());
        assert!(batcher.has_pending());
        assert_eq!(batcher.buffered_chunks(), 2);
        assert_eq!(batcher.remaining_flush_ms(125), Some(7));
        assert!(batcher.poll_flush(125).is_none());

        // Time window elapsed -> single merged batch emitted.
        assert_eq!(batcher.remaining_flush_ms(132), Some(0));
        let flushed = batcher.poll_flush(132).expect("window elapsed");
        assert_eq!(batcher.remaining_flush_ms(132), None);
        assert_eq!(flushed.thread_id, "thr-1");
        assert_eq!(flushed.item_id, "msg-a");
        assert_eq!(flushed.delta, "你好");
        assert_eq!(flushed.merged_chunks, 2);
        assert!(!batcher.has_pending());

        // Exceeding byte threshold triggers immediate emission.
        let immediate = batcher.push_delta("thr-1", "msg-a", "01234567890123456789", 140);
        assert_eq!(immediate.len(), 1);
        assert_eq!(immediate[0].delta, "01234567890123456789");

        // Target switch flushes old item immediately before buffering the new item.
        assert!(batcher.push_delta("thr-1", "msg-a", "old", 150).is_empty());
        let switched = batcher.push_delta("thr-1", "msg-b", "new", 155);
        assert_eq!(switched.len(), 1);
        assert_eq!(switched[0].item_id, "msg-a");
        assert_eq!(switched[0].delta, "old");
        let tail = batcher.flush_now().expect("pending new item");
        assert_eq!(tail.item_id, "msg-b");
        assert_eq!(tail.delta, "new");
    }

    #[test]
    fn scroll_anchor_follows_bottom_locks_when_detached_and_compensates_history_prepend() {
        let mut anchor = ScrollAnchorState::default();
        assert!(anchor.is_at_bottom());
        assert!(!anchor.show_jump_to_bottom());
        assert_eq!(anchor.on_tail_appended(), ScrollCommand::ScrollToBottom);

        // User scrolls upward away from bottom -> locked to anchor item & shows jump button.
        anchor.on_user_scroll(false, Some("msg-10"), 42.5);
        assert!(!anchor.is_at_bottom());
        assert!(anchor.show_jump_to_bottom());
        assert_eq!(anchor.on_tail_appended(), ScrollCommand::KeepAnchored);

        // Prepending 3 older items shifts `msg-10` from index 0 to index 3 while keeping offset_px.
        let items = vec![
            TranscriptItem::user("old-1", "older 1", "10:00"),
            TranscriptItem::user("old-2", "older 2", "10:01"),
            TranscriptItem::user("old-3", "older 3", "10:02"),
            TranscriptItem::user("msg-10", "anchored item", "11:00"),
            TranscriptItem::assistant("msg-11", "latest reply", "11:01", false),
        ];
        let compensated = anchor.on_history_prepended(&items, None);
        assert_eq!(
            compensated,
            ScrollCommand::ScrollToItemOffset {
                index: 3,
                offset_px: 42.5,
            }
        );

        // Clicking "回到底部" restores tail following and hides jump button.
        assert_eq!(anchor.jump_to_bottom(), ScrollCommand::ScrollToBottom);
        assert!(anchor.is_at_bottom());
        assert!(!anchor.show_jump_to_bottom());
    }

    #[test]
    fn focused_interaction_lookup_drives_virtual_list_reveal_index() {
        let approval = InteractionCard {
            id: "req-approve-cargo-test".into(),
            related_tool_id: None,
            title: "命令审批".into(),
            summary: "批准执行 cargo test".into(),
            payload: InteractionPayload::Approval(ApprovalDetail {
                target: ApprovalTargetKind::Command,
                command: Some("cargo test".into()),
                cwd: None,
                diff_files: Vec::new(),
                reason: None,
            }),
            resolution: None,
        };
        let items = vec![
            TranscriptItem::user("u1", "hi", "14:00"),
            TranscriptItem::assistant("a1", "working", "14:01", false),
            TranscriptItem::interaction("int-1", approval),
            TranscriptItem::assistant("a2", "trailing note", "14:02", false),
        ];

        assert_eq!(
            find_interaction_item_index(&items, "req-approve-cargo-test"),
            Some(2)
        );
        assert_eq!(find_interaction_item_index(&items, "missing"), None);

        let mut anchor = ScrollAnchorState::AtBottom;
        let cmd = anchor.focus_interaction(&items, "req-approve-cargo-test");
        assert_eq!(cmd, Some(ScrollCommand::RevealItem { index: 2 }));
        assert_eq!(
            anchor,
            ScrollAnchorState::Detached {
                anchor_item_id: "int-1".into(),
                offset_px: 0.0,
            }
        );
    }

    #[test]
    fn utf8_selection_extracts_exact_text_and_survives_streaming_appends_and_history_prepends() {
        let mut items = vec![
            TranscriptItem::user("u1", "第一条问题：检查中文选区", "14:00"),
            TranscriptItem::assistant(
                "a1",
                "历史段落：确保 `UTF-8` 中文与缩进逐字还原。\n\n```rust\nfn demo() {\n    // 保留四空格缩进\n    println!(\"你好\");\n}\n```",
                "14:01",
                false,
            ),
            TranscriptItem::assistant("a2", "正在流式生成的尾条消息：", "14:02", true),
        ];

        // Select UTF-8 slice inside historical assistant code block (`a1#b1`).
        let code_key = SelectionBlockKey::new("a1", "a1#b1");
        let code_text = items[1]
            .selectable_block_text("a1#b1")
            .expect("code block exists");
        let start = code_text.find("    // 保留四空格缩进").unwrap();
        let end = code_text.find("\n}").unwrap();
        let code_selection = TranscriptSelection::from_range(code_key.clone(), code_text, start..end);
        let expected_code_slice = "    // 保留四空格缩进\n    println!(\"你好\");";
        assert_eq!(
            code_selection.extract_text(&items),
            Some(expected_code_slice)
        );

        // Select prefix inside the actively streaming tail message (`a2#b0`).
        let tail_key = SelectionBlockKey::new("a2", "a2#b0");
        let tail_text = items[2]
            .selectable_block_text("a2#b0")
            .expect("tail paragraph exists");
        let tail_end = "正在流式生成".len();
        let tail_selection = TranscriptSelection::from_range(tail_key, tail_text, 0..tail_end);
        assert_eq!(tail_selection.extract_text(&items), Some("正在流式生成"));

        // Stream additional tokens into tail item, append a brand new item, AND prepend older history.
        assert!(items[2].append_assistant_delta("新增流式内容\n\n```bash\necho ok\n```"));
        items.push(TranscriptItem::assistant("a3", "新追加的回复", "14:03", false));
        items.insert(0, TranscriptItem::user("old-0", "更早的历史消息", "13:00"));

        // Both historical code selection AND streaming tail prefix selection remain completely intact!
        assert_eq!(
            code_selection.extract_text(&items),
            Some(expected_code_slice)
        );
        assert_eq!(tail_selection.extract_text(&items), Some("正在流式生成"));

        // Whole-message copy restores verbatim UTF-8 source without corruption.
        assert_eq!(
            items[2].copyable_message_text(),
            Some("历史段落：确保 `UTF-8` 中文与缩进逐字还原。\n\n```rust\nfn demo() {\n    // 保留四空格缩进\n    println!(\"你好\");\n}\n```")
        );
    }

    #[test]
    fn merge_highlight_spans_produces_sorted_non_overlapping_ranges_with_selection() {
        let (text, ranges) = parse_inline_spans("检查 `ListState` 与 **锚点**");
        let sel_start = text.find("State").unwrap();
        let sel_end = text.find("锚点").unwrap() + "锚".len();
        let merged = merge_highlight_spans(text.len(), &ranges, Some(sel_start..sel_end));

        assert!(!merged.is_empty());
        for pair in merged.windows(2) {
            assert!(pair[0].range.end <= pair[1].range.start);
        }
        for span in &merged {
            assert!(text.is_char_boundary(span.range.start));
            assert!(text.is_char_boundary(span.range.end));
        }
        assert!(merged.iter().any(|s| s.style == InlineStyleKind::Code && s.selected));
        assert!(merged.iter().any(|s| s.style == InlineStyleKind::Strong && s.selected));
    }

    #[test]
    fn snap_to_char_boundary_and_word_range_handle_multibyte_utf8() {
        let s = "你好 world_123 测试";
        // Byte 1 is inside '你' (3 bytes) -> snaps safely to 0.
        assert_eq!(snap_to_char_boundary(s, 1), 0);
        assert_eq!(snap_to_char_boundary(s, 999), s.len());

        let w_pos = s.find("world").unwrap() + 2;
        assert_eq!(&s[word_range_at(s, w_pos)], "world_123");

        let zh_pos = s.find("测试").unwrap();
        assert_eq!(&s[word_range_at(s, zh_pos)], "测试");
    }

    #[test]
    fn reverse_drag_selection_and_streaming_code_fence_closure_preserve_selected_utf8() {
        let mut items = vec![TranscriptItem::assistant(
            "stream-1",
            "第一段说明：中文选区。\n\n```rust\n    let value = \"保留缩进\";",
            "14:20",
            true,
        )];

        // Reverse drag (anchor > focus) inside the unclosed streaming code block.
        let code_key = SelectionBlockKey::new("stream-1", "stream-1#b1");
        let code_text = items[0]
            .selectable_block_text("stream-1#b1")
            .expect("unclosed code block exists");
        let sel_start = code_text.find("let value").unwrap();
        let sel_end = code_text.len();
        let mut sel = TranscriptSelection::start(code_key.clone(), code_text, sel_end);
        sel.extend(code_text, sel_start);
        sel.finish_drag();
        assert_eq!(sel.extract_text(&items), Some("let value = \"保留缩进\";"));

        // Close the code fence and stream a trailing paragraph -> selection in block #b1 survives!
        assert!(items[0].append_assistant_delta("\n    println!(\"{value}\");\n```\n\n收尾段落。"));
        assert_eq!(sel.extract_text(&items), Some("let value = \"保留缩进\";"));

        // Verify the block transitioned from unclosed -> closed and a trailing paragraph appeared.
        match &items[0] {
            TranscriptItem::AssistantMessage { blocks, .. } => {
                assert_eq!(blocks.len(), 3);
                assert!(matches!(
                    &blocks[1],
                    MarkdownBlock::CodeBlock { closed: true, .. }
                ));
                assert!(matches!(
                    &blocks[2],
                    MarkdownBlock::Paragraph { text, .. } if text == "收尾段落。"
                ));
            }
            other => panic!("expected AssistantMessage, got {other:?}"),
        }
    }

    #[test]
    fn wo_032_user_message_references_serde_backward_compatibility() {
        use super::super::{HarnessKind, ThreadReference};

        // 1. Legacy SQLite JSON without `references` field deserializes cleanly with empty Vec.
        let legacy_json = r#"{"UserMessage":{"id":"u-legacy-1","content":"历史消息","timestamp":"10:00"}}"#;
        let parsed: TranscriptItem =
            serde_json::from_str(legacy_json).expect("legacy UserMessage JSON must deserialize");
        match &parsed {
            TranscriptItem::UserMessage {
                id,
                content,
                timestamp,
                references,
                annotations,
                images,
            } => {
                assert_eq!(id, "u-legacy-1");
                assert_eq!(content, "历史消息");
                assert_eq!(timestamp, "10:00");
                assert!(references.is_empty());
                assert!(annotations.is_empty());
                assert!(images.is_empty());
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }

        // 2. Empty `references` is omitted when serializing to preserve historical JSON shape.
        let serialized_empty = serde_json::to_string(&parsed).expect("serialize empty refs");
        assert!(
            !serialized_empty.contains("\"references\""),
            "empty references must be omitted by skip_serializing_if, got: {serialized_empty}"
        );

        // 3. Populated local & remote references roundtrip cleanly without altering copy/selection text.
        let refs = vec![
            ThreadReference::local("thr-a", "出一道高二物理题", HarnessKind::Pi),
            ThreadReference::remote("wb-office-01", "thr-b", "远端构建排障", HarnessKind::Codex),
        ];
        let with_refs = TranscriptItem::user_with_references("u-ref-1", "总结会话", "刚刚", refs.clone());
        assert_eq!(with_refs.copyable_message_text(), Some("总结会话"));
        assert_eq!(
            with_refs.selectable_block_text(&TranscriptItem::user_block_id("u-ref-1")),
            Some("总结会话")
        );

        let json = serde_json::to_string(&with_refs).expect("serialize user message with refs");
        let roundtripped: TranscriptItem =
            serde_json::from_str(&json).expect("deserialize user message with refs");
        assert_eq!(roundtripped, with_refs);
        match roundtripped {
            TranscriptItem::UserMessage {
                content,
                references,
                ..
            } => {
                assert_eq!(content, "总结会话");
                assert_eq!(references, refs);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }
}
