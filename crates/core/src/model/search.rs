//! Pure, GPUI-free full-text search domain models, clean indexable-body extraction
//! (strictly excluding tool logs, `payload_blobs`, streaming drafts, and V3-11 annotation
//! wrapper tags), UTF-8-safe highlight span matching, and compact snippet generation (`V3-16`).

use serde::{Deserialize, Serialize};

use super::transcript::TranscriptItem;
use super::ThreadSummary;

/// Default maximum character width for a sidebar search match snippet.
pub const DEFAULT_SEARCH_SNIPPET_MAX_CHARS: usize = 76;

/// Non-empty UTF-8 byte range `[start, end)` highlighting a matched search term inside text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHighlightSpan {
    pub start: usize,
    pub end: usize,
}

impl SearchHighlightSpan {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub fn as_range(&self) -> std::ops::Range<usize> {
        self.start..self.end
    }
}

/// Indexed message role for full-text search hits (`user` or finalized `assistant` only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMatchRole {
    User,
    Assistant,
}

impl SearchMatchRole {
    pub const fn code(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::User => "我",
            Self::Assistant => "助手",
        }
    }
}

/// One matched transcript message excerpt & jump target associated with a search result (`V3-16`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSearchHit {
    pub item_seq: i64,
    pub item_id: String,
    pub role: SearchMatchRole,
    /// Single-line snippet centered around the first matched term.
    pub snippet: String,
    /// Non-overlapping UTF-8 byte ranges within `snippet` to highlight in the sidebar.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snippet_highlights: Vec<SearchHighlightSpan>,
    /// UTF-8 byte range within the original message `content` for in-transcript highlight & reveal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_highlight: Option<SearchHighlightSpan>,
}

/// Per-thread full-text search match details returned alongside `ThreadSummary` (`V3-16`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSearchResult {
    pub thread_id: String,
    pub title_matched: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub title_highlights: Vec<SearchHighlightSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_hit: Option<TranscriptSearchHit>,
    #[serde(default)]
    pub body_match_count: usize,
}

/// Active in-transcript search jump target recorded when clicking a sidebar search result (`V3-16`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchJumpTarget {
    pub thread_id: String,
    pub item_seq: i64,
    pub item_id: String,
    pub query: String,
    pub source_highlight: Option<SearchHighlightSpan>,
}

/// Splits a user search query on Unicode whitespace into deduplicated non-empty terms.
pub fn split_search_terms(query: &str) -> Vec<&str> {
    let mut terms = Vec::new();
    for raw in query.split_whitespace() {
        if raw.is_empty() {
            continue;
        }
        if !terms.iter().any(|existing: &&str| existing.eq_ignore_ascii_case(raw)) {
            terms.push(raw);
        }
    }
    terms
}

/// Removes any V3-11 inline annotation transport wrapper tags (`<user_annotations>...</user_annotations>`
/// and its leading `[Inline Annotations ...]` header line) so synthetic annotation scaffolding can
/// never pollute the FTS5 index even if encountered in imported or legacy user messages.
pub fn strip_annotation_wrapper_tags(raw: &str) -> String {
    const OPEN_TAG: &str = "<user_annotations>";
    const CLOSE_TAG: &str = "</user_annotations>";
    const HEADER_PREFIX: &str = "[Inline Annotations (";

    if !raw.contains(OPEN_TAG) {
        return raw.to_string();
    }

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;

    while let Some(open_idx) = rest.find(OPEN_TAG) {
        let mut before = &rest[..open_idx];
        // Strip the immediately preceding `[Inline Annotations (...)]\n` boilerplate line if present.
        let before_trimmed_nl = before.trim_end_matches(['\r', '\n']);
        if let Some(last_line_start) = before_trimmed_nl.rfind('\n').map(|i| i + 1).or(Some(0)) {
            let last_line = &before_trimmed_nl[last_line_start..];
            if last_line.starts_with(HEADER_PREFIX) && last_line.ends_with(']') {
                before = &before_trimmed_nl[..last_line_start];
            }
        }
        out.push_str(before);

        let after_open = &rest[open_idx + OPEN_TAG.len()..];
        if let Some(close_idx) = after_open.find(CLOSE_TAG) {
            rest = &after_open[close_idx + CLOSE_TAG.len()..];
            rest = rest.trim_start_matches(['\r', '\n']);
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Extracts clean indexable body text for `transcript_fts` (`V3-16`).
///
/// Strict index boundary:
/// - `UserMessage`: indexed after stripping any V3-11 annotation wrapper tags (empty bodies skipped).
/// - `AssistantMessage { is_streaming: false, .. }`: indexed (empty bodies skipped).
/// - Streaming `AssistantMessage`, `ToolCall`, `Interaction`, `SystemNotice`: NEVER indexed.
pub fn extract_indexable_transcript_content(
    item: &TranscriptItem,
) -> Option<(SearchMatchRole, String)> {
    match item {
        TranscriptItem::UserMessage { content, .. } => {
            let cleaned = strip_annotation_wrapper_tags(content);
            if cleaned.trim().is_empty() {
                None
            } else {
                Some((SearchMatchRole::User, cleaned))
            }
        }
        TranscriptItem::AssistantMessage {
            content,
            is_streaming: false,
            ..
        } => {
            if content.trim().is_empty() {
                None
            } else {
                Some((SearchMatchRole::Assistant, content.clone()))
            }
        }
        TranscriptItem::AssistantMessage {
            is_streaming: true, ..
        }
        | TranscriptItem::ToolCall(_)
        | TranscriptItem::Interaction { .. }
        | TranscriptItem::SystemNotice { .. } => None,
    }
}

#[inline]
fn fold_search_char(ch: char) -> char {
    ch.to_ascii_lowercase()
}

/// Finds all non-overlapping UTF-8 byte ranges in `text` matching any term in `terms`
/// (ASCII case-insensitive, exact Unicode char boundaries for Chinese and code identifiers).
pub fn find_highlight_spans(text: &str, terms: &[&str]) -> Vec<SearchHighlightSpan> {
    if text.is_empty() || terms.is_empty() {
        return Vec::new();
    }

    let haystack: Vec<(char, usize, usize)> = text
        .char_indices()
        .map(|(start, ch)| (fold_search_char(ch), start, start + ch.len_utf8()))
        .collect();
    if haystack.is_empty() {
        return Vec::new();
    }

    let mut raw_spans: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        let needle: Vec<char> = term.chars().map(fold_search_char).collect();
        if needle.is_empty() || needle.len() > haystack.len() {
            continue;
        }
        let mut i = 0usize;
        while i + needle.len() <= haystack.len() {
            let matched = needle
                .iter()
                .enumerate()
                .all(|(off, expected)| haystack[i + off].0 == *expected);
            if matched {
                let start = haystack[i].1;
                let end = haystack[i + needle.len() - 1].2;
                raw_spans.push((start, end));
                i += needle.len();
            } else {
                i += 1;
            }
        }
    }

    if raw_spans.is_empty() {
        return Vec::new();
    }

    raw_spans.sort_unstable_by_key(|&(start, end)| (start, end));
    let mut merged: Vec<SearchHighlightSpan> = Vec::with_capacity(raw_spans.len());
    for (start, end) in raw_spans {
        if start >= end || end > text.len() {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.end
        {
            if end > last.end {
                last.end = end;
            }
        } else {
            merged.push(SearchHighlightSpan::new(start, end));
        }
    }
    merged
}

/// Returns `true` when every search term appears in `text` (ASCII case-insensitive).
pub fn text_matches_all_terms(text: &str, terms: &[&str]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let haystack: Vec<char> = text.chars().map(fold_search_char).collect();
    terms.iter().all(|term| {
        let needle: Vec<char> = term.chars().map(fold_search_char).collect();
        !needle.is_empty()
            && needle.len() <= haystack.len()
            && haystack.windows(needle.len()).any(|w| w == needle.as_slice())
    })
}

/// Builds a compact single-line snippet centered around the first matched term together with
/// exact UTF-8 highlight spans for both the snippet and the original message `content`.
pub fn build_match_snippet(
    content: &str,
    terms: &[&str],
    max_chars: usize,
) -> (
    String,
    Vec<SearchHighlightSpan>,
    Option<SearchHighlightSpan>,
) {
    let max_chars = max_chars.max(16);
    let source_spans = find_highlight_spans(content, terms);
    let source_highlight = source_spans.first().cloned();

    let collapsed = content.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return (String::new(), Vec::new(), source_highlight);
    }

    let chars: Vec<(usize, char)> = collapsed.char_indices().collect();
    let total_chars = chars.len();
    if total_chars <= max_chars {
        let highlights = find_highlight_spans(&collapsed, terms);
        return (collapsed, highlights, source_highlight);
    }

    let collapsed_spans = find_highlight_spans(&collapsed, terms);
    let (match_char_start, match_char_end) = collapsed_spans
        .first()
        .map(|span| {
            let s = collapsed[..span.start].chars().count();
            let e = collapsed[..span.end].chars().count();
            (s, e)
        })
        .unwrap_or((0, 0));

    let match_len = match_char_end.saturating_sub(match_char_start);
    let context_before = if match_len >= max_chars {
        0
    } else {
        (max_chars - match_len) / 3
    };
    let mut win_start = match_char_start.saturating_sub(context_before);
    let win_end = (win_start + max_chars).min(total_chars);
    if win_end - win_start < max_chars {
        win_start = win_end.saturating_sub(max_chars);
    }

    let byte_start = chars[win_start].0;
    let byte_end = if win_end < total_chars {
        chars[win_end].0
    } else {
        collapsed.len()
    };

    let mut snippet = String::with_capacity(byte_end - byte_start + 8);
    if win_start > 0 {
        snippet.push('…');
    }
    snippet.push_str(&collapsed[byte_start..byte_end]);
    if win_end < total_chars {
        snippet.push('…');
    }

    let snippet_highlights = find_highlight_spans(&snippet, terms);
    (snippet, snippet_highlights, source_highlight)
}

/// Evaluates an in-memory `ThreadSummary` against `query` (used in demo / non-SQLite mode)
/// following the exact same title + clean-body boundary as SQLite FTS5 search.
pub fn match_in_memory_thread(thread: &ThreadSummary, query: &str) -> Option<ThreadSearchResult> {
    let terms = split_search_terms(query);
    if terms.is_empty() {
        return None;
    }

    let title_matched = text_matches_all_terms(&thread.title, &terms);
    let title_highlights = if title_matched {
        find_highlight_spans(&thread.title, &terms)
    } else {
        Vec::new()
    };

    let mut body_match_count = 0usize;
    let mut best_hit: Option<TranscriptSearchHit> = None;

    for (idx, item) in thread.transcript.iter().enumerate() {
        let Some((role, clean_content)) = extract_indexable_transcript_content(item) else {
            continue;
        };
        if !text_matches_all_terms(&clean_content, &terms) {
            continue;
        }
        body_match_count += 1;
        let (snippet, snippet_highlights, source_highlight) =
            build_match_snippet(&clean_content, &terms, DEFAULT_SEARCH_SNIPPET_MAX_CHARS);
        best_hit = Some(TranscriptSearchHit {
            item_seq: (idx + 1) as i64,
            item_id: item.id().to_string(),
            role,
            snippet,
            snippet_highlights,
            source_highlight,
        });
    }

    if !title_matched && best_hit.is_none() {
        return None;
    }

    Some(ThreadSearchResult {
        thread_id: thread.id.clone(),
        title_matched,
        title_highlights,
        body_hit: best_hit,
        body_match_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        DraftAnnotation, ToolCallRecord, ToolPayload, ToolStatus, format_prompt_with_annotations,
    };
    use crate::theme::ToolCategory;

    #[test]
    fn strip_annotation_wrapper_removes_v3_11_scaffolding_and_keeps_clean_user_body() {
        let ann = DraftAnnotation::new(
            "ann-1",
            "msg-a-1",
            0..12,
            "SECRET_QUOTE_TOKEN",
            "ANNOTATION_NOTE_TOKEN",
        );
        let packed = format_prompt_with_annotations("请排查 ERR_AUTH_403 权限问题", &[ann]);
        let cleaned = strip_annotation_wrapper_tags(&packed);
        assert_eq!(cleaned, "请排查 ERR_AUTH_403 权限问题");
        assert!(!cleaned.contains("user_annotations"));
        assert!(!cleaned.contains("quoted_excerpt"));
        assert!(!cleaned.contains("SECRET_QUOTE_TOKEN"));
        assert!(!cleaned.contains("ANNOTATION_NOTE_TOKEN"));
    }

    #[test]
    fn extract_indexable_content_enforces_strict_boundary() {
        let user = TranscriptItem::user("u1", "你好 ERR_CONNECTION_REFUSED", "刚刚");
        assert_eq!(
            extract_indexable_transcript_content(&user),
            Some((SearchMatchRole::User, "你好 ERR_CONNECTION_REFUSED".into()))
        );

        let streaming = TranscriptItem::assistant("a1", "流式中间态 SECRET_STREAM", "刚刚", true);
        assert_eq!(extract_indexable_transcript_content(&streaming), None);

        let finalized = TranscriptItem::assistant("a2", "最终回答 snake_case_fn", "刚刚", false);
        assert_eq!(
            extract_indexable_transcript_content(&finalized),
            Some((SearchMatchRole::Assistant, "最终回答 snake_case_fn".into()))
        );

        let tool = TranscriptItem::tool_call(ToolCallRecord {
            id: "t1".into(),
            category: ToolCategory::Exec,
            tool_name: "shell".into(),
            summary: "cargo test".into(),
            status: ToolStatus::Succeeded,
            line_count: Some(1),
            duration_ms: Some(12),
            payload: ToolPayload::Command {
                command: "cargo test".into(),
                exit_code: Some(0),
                output: "TOOL_ONLY_SECRET_LOG".into(),
                cwd: None,
            },
            expanded: false,
        });
        assert_eq!(extract_indexable_transcript_content(&tool), None);

        let notice = TranscriptItem::system_notice("n1", "已手动停止", "刚刚");
        assert_eq!(extract_indexable_transcript_content(&notice), None);
    }

    #[test]
    fn snippet_and_highlights_stay_utf8_exact_for_chinese_and_code_identifiers() {
        let content = "前置背景说明很多文字很多文字，然后我们在鉴权中间件中捕获了 ERR_AUTH_403（权限拒绝）并调用 snake_case_fn 刷新令牌，后续日志已归档。";
        let terms = split_search_terms("权限 ERR_AUTH_403");
        let (snippet, snippet_hl, source_hl) = build_match_snippet(content, &terms, 48);

        assert!(!snippet.is_empty());
        assert!(!snippet_hl.is_empty());
        for span in &snippet_hl {
            assert!(snippet.is_char_boundary(span.start));
            assert!(snippet.is_char_boundary(span.end));
            let piece = &snippet[span.start..span.end];
            assert!(piece.eq_ignore_ascii_case("ERR_AUTH_403") || piece == "权限");
        }
        let src = source_hl.expect("source highlight");
        assert!(content.is_char_boundary(src.start));
        assert!(content.is_char_boundary(src.end));
        assert_eq!(&content[src.start..src.end], "ERR_AUTH_403");
    }
}
