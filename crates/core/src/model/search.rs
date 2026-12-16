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

/// Match quality tier for a single term or whole thread (`Exact > Prefix/MultiTermFull > Typo > Subsequence > Partial`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SearchMatchTier {
    Partial = 0,
    Subsequence = 1,
    Typo = 2,
    MultiTermFull = 3,
    Exact = 4,
}

/// Per-term match quality against a text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermMatchOutcome {
    pub kind: TermMatchKind,
    /// Intra-tier score (higher is better).
    pub score: u32,
}

/// How a single query term matched inside target text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TermMatchKind {
    Subsequence = 1,
    Typo = 2,
    Exact = 3,
}

const MAX_SUBSEQUENCE_CHAR_GAP: usize = 8;

#[derive(Debug, Clone, Copy)]
struct IndexedChar {
    folded: char,
    orig: char,
    start: usize,
    end: usize,
}

fn build_indexed_chars(text: &str) -> Vec<IndexedChar> {
    text.char_indices()
        .map(|(start, orig)| IndexedChar {
            folded: fold_search_char(orig),
            orig,
            start,
            end: start + orig.len_utf8(),
        })
        .collect()
}

#[inline]
fn is_word_boundary(chars: &[IndexedChar], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = chars[idx - 1].orig;
    let curr = chars[idx].orig;
    if !prev.is_alphanumeric() {
        return true;
    }
    // camelCase boundary (e.g. `camelCase` -> `C`)
    !prev.is_uppercase() && curr.is_uppercase()
}

#[inline]
fn is_identifier_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

/// Extracts `(char_start, char_end, byte_start, byte_end)` tokens for Damerau-Levenshtein matching.
/// Emits full identifier runs (`foo_bar_baz`, `gpui-harness`) plus `_`/`-` sub-tokens of length >= 3.
fn extract_identifier_tokens(chars: &[IndexedChar]) -> Vec<(usize, usize, usize, usize)> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if !is_identifier_char(chars[i].folded) {
            i += 1;
            continue;
        }
        let run_start = i;
        while i < chars.len() && is_identifier_char(chars[i].folded) {
            i += 1;
        }
        let run_end = i;
        if run_end - run_start >= 3 {
            tokens.push((
                run_start,
                run_end,
                chars[run_start].start,
                chars[run_end - 1].end,
            ));
        }

        // Also emit `_` / `-` separated sub-tokens so typos in compound names match cleanly.
        let mut sub_start = run_start;
        for j in run_start..=run_end {
            let is_sep = j == run_end || chars[j].folded == '_' || chars[j].folded == '-';
            if is_sep {
                if j - sub_start >= 3 && (sub_start > run_start || j < run_end) {
                    tokens.push((sub_start, j, chars[sub_start].start, chars[j - 1].end));
                }
                sub_start = j + 1;
            }
        }
    }
    tokens
}

/// Optimal String Alignment (restricted Damerau-Levenshtein) distance bounded by `max_dist`.
fn bounded_damerau_levenshtein(a: &[char], b: &[char], max_dist: usize) -> Option<usize> {
    let m = a.len();
    let n = b.len();
    if m.abs_diff(n) > max_dist {
        return None;
    }
    if m == 0 {
        return (n <= max_dist).then_some(n);
    }
    if n == 0 {
        return (m <= max_dist).then_some(m);
    }

    let width = n + 1;
    let mut dp = vec![0usize; (m + 1) * width];
    for i in 0..=m {
        dp[i * width] = i;
    }
    for (j, slot) in dp.iter_mut().enumerate().take(n + 1) {
        *slot = j;
    }

    for i in 1..=m {
        let mut row_min = usize::MAX;
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut val = (dp[(i - 1) * width + j] + 1)
                .min(dp[i * width + (j - 1)] + 1)
                .min(dp[(i - 1) * width + (j - 1)] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                val = val.min(dp[(i - 2) * width + (j - 2)] + 1);
            }
            dp[i * width + j] = val;
            row_min = row_min.min(val);
        }
        // Early-exit when even the minimum possible path exceeds `max_dist` + remaining tail diff.
        if row_min > max_dist + (m - i) {
            return None;
        }
    }

    let dist = dp[m * width + n];
    (dist <= max_dist).then_some(dist)
}

fn max_typo_distance_for_term(needle: &[char]) -> Option<usize> {
    if needle.len() < 4 || !needle.iter().all(|&c| is_identifier_char(c)) {
        return None;
    }
    if needle.len() <= 5 { Some(1) } else { Some(2) }
}

fn find_exact_spans_in_chars(chars: &[IndexedChar], needle: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    if needle.is_empty() || needle.len() > chars.len() {
        return spans;
    }
    let mut i = 0usize;
    while i + needle.len() <= chars.len() {
        let matched = needle
            .iter()
            .enumerate()
            .all(|(off, expected)| chars[i + off].folded == *expected);
        if matched {
            spans.push((chars[i].start, chars[i + needle.len() - 1].end));
            i += needle.len();
        } else {
            i += 1;
        }
    }
    spans
}

/// Finds best typo (Damerau-Levenshtein) token matches in `chars` for `needle`.
/// Returns `(best_dist, byte_spans)`.
fn find_typo_matches_in_chars(
    chars: &[IndexedChar],
    needle: &[char],
) -> Option<(usize, Vec<(usize, usize)>)> {
    let max_dist = max_typo_distance_for_term(needle)?;
    let tokens = extract_identifier_tokens(chars);
    if tokens.is_empty() {
        return None;
    }

    let mut token_buf: Vec<char> = Vec::new();
    let mut best_dist = usize::MAX;
    let mut best_spans: Vec<(usize, usize)> = Vec::new();

    for (cs, ce, bs, be) in tokens {
        let tok_len = ce - cs;
        if tok_len.abs_diff(needle.len()) > max_dist {
            continue;
        }
        token_buf.clear();
        token_buf.extend(chars[cs..ce].iter().map(|c| c.folded));
        let Some(dist) = bounded_damerau_levenshtein(needle, &token_buf, max_dist) else {
            continue;
        };
        if dist == 0 || dist * 2 >= needle.len().min(tok_len) {
            continue;
        }
        if dist < best_dist {
            best_dist = dist;
            best_spans.clear();
            best_spans.push((bs, be));
        } else if dist == best_dist {
            best_spans.push((bs, be));
        }
    }

    if best_spans.is_empty() {
        None
    } else {
        Some((best_dist, best_spans))
    }
}

/// Finds the tightest valid discrete character subsequence match for `needle` in `chars`.
/// Returns `(compactness_score, matched_char_indices)`.
fn find_best_subsequence_in_chars(
    chars: &[IndexedChar],
    needle: &[char],
) -> Option<(u32, Vec<usize>)> {
    let m = needle.len();
    if m < 2 || chars.len() < m {
        return None;
    }
    let ascii_only = needle.iter().all(|c| c.is_ascii());
    let max_span = m.saturating_mul(4).saturating_add(4);

    let mut best_score = 0u32;
    let mut best_positions: Option<Vec<usize>> = None;
    let mut fwd_positions = vec![0usize; m];

    for start_idx in 0..=chars.len() - m {
        if chars[start_idx].folded != needle[0] {
            continue;
        }
        if ascii_only && !is_word_boundary(chars, start_idx) {
            continue;
        }

        // Forward scan within `max_span`.
        fwd_positions[0] = start_idx;
        let mut needle_idx = 1usize;
        let window_limit = (start_idx + max_span).min(chars.len());
        let mut scan = start_idx + 1;
        while scan < window_limit && needle_idx < m {
            if chars[scan].orig == '\n' || chars[scan].orig == '\r' {
                break;
            }
            if chars[scan].folded == needle[needle_idx] {
                fwd_positions[needle_idx] = scan;
                needle_idx += 1;
            }
            scan += 1;
        }
        if needle_idx < m {
            continue;
        }

        // Backward tighten from the last matched position to minimize span & gaps.
        let end_idx = fwd_positions[m - 1];
        let mut tightened = vec![0usize; m];
        tightened[m - 1] = end_idx;
        let mut cur = end_idx;
        let mut ok = true;
        for k in (0..m - 1).rev() {
            let mut found = None;
            let mut back = cur;
            while back > start_idx {
                back -= 1;
                if chars[back].folded == needle[k] {
                    found = Some(back);
                    break;
                }
            }
            let Some(pos) = found else {
                ok = false;
                break;
            };
            tightened[k] = pos;
            cur = pos;
        }
        if !ok {
            continue;
        }

        if ascii_only && !is_word_boundary(chars, tightened[0]) {
            continue;
        }

        let span = tightened[m - 1] - tightened[0] + 1;
        if span > max_span {
            continue;
        }

        let mut max_gap = 0usize;
        let mut adjacent_pairs = 0u32;
        let mut has_newline = false;
        for pair in tightened.windows(2) {
            let gap = pair[1] - pair[0] - 1;
            if gap > MAX_SUBSEQUENCE_CHAR_GAP {
                max_gap = gap;
                break;
            }
            if (pair[0] + 1..pair[1]).any(|idx| chars[idx].orig == '\n' || chars[idx].orig == '\r') {
                has_newline = true;
                break;
            }
            if gap == 0 {
                adjacent_pairs += 1;
            }
            max_gap = max_gap.max(gap);
        }
        if has_newline || max_gap > MAX_SUBSEQUENCE_CHAR_GAP {
            continue;
        }

        let boundary_hits = tightened
            .iter()
            .filter(|&&idx| is_word_boundary(chars, idx))
            .count() as u32;
        // Compactness score: favor minimal total span, adjacent pairs, and word-boundary hits.
        let tightness_bonus = (max_span + 1 - span) as u32 * 4;
        let score = 20 + tightness_bonus + adjacent_pairs * 6 + boundary_hits * 5;
        if score > best_score {
            best_score = score;
            best_positions = Some(tightened);
        }
    }

    best_positions.map(|pos| (best_score, pos))
}

fn evaluate_term_in_chars(chars: &[IndexedChar], term: &str) -> Option<TermMatchOutcome> {
    let needle: Vec<char> = term.chars().map(fold_search_char).collect();
    if needle.is_empty() || needle.len() > chars.len() {
        return None;
    }

    let exact_spans = find_exact_spans_in_chars(chars, &needle);
    if !exact_spans.is_empty() {
        // Bonus when the exact match starts at a word/token boundary.
        let boundary_bonus = chars
            .windows(needle.len())
            .enumerate()
            .any(|(idx, w)| {
                is_word_boundary(chars, idx)
                    && w.iter()
                        .zip(needle.iter())
                        .all(|(c, &expected)| c.folded == expected)
            });
        return Some(TermMatchOutcome {
            kind: TermMatchKind::Exact,
            score: 100 + u32::from(boundary_bonus) * 20,
        });
    }

    if let Some((dist, _)) = find_typo_matches_in_chars(chars, &needle) {
        let score = if dist == 1 { 75 } else { 55 };
        return Some(TermMatchOutcome {
            kind: TermMatchKind::Typo,
            score,
        });
    }

    if let Some((sub_score, _)) = find_best_subsequence_in_chars(chars, &needle) {
        return Some(TermMatchOutcome {
            kind: TermMatchKind::Subsequence,
            score: sub_score.min(49),
        });
    }

    None
}

/// Evaluates all query terms against a single `text`, returning per-term match outcomes (same length as `terms`).
pub fn evaluate_text_terms(text: &str, terms: &[&str]) -> Vec<Option<TermMatchOutcome>> {
    if text.is_empty() || terms.is_empty() {
        return vec![None; terms.len()];
    }
    let chars = build_indexed_chars(text);
    terms
        .iter()
        .map(|term| evaluate_term_in_chars(&chars, term))
        .collect()
}

/// Checks whether an aggregated per-term outcome slice satisfies our multi-term relevance threshold
/// and computes `(SearchMatchTier, matched_count, quality_score)`.
pub fn summarize_thread_term_outcomes(
    outcomes: &[Option<TermMatchOutcome>],
    terms: &[&str],
    has_single_field_exact_all: bool,
) -> Option<(SearchMatchTier, usize, u32)> {
    if terms.is_empty() || outcomes.len() != terms.len() {
        return None;
    }
    let total = terms.len();
    let matched_count = outcomes.iter().filter(|o| o.is_some()).count();
    if matched_count == 0 {
        return None;
    }

    let mut min_kind = TermMatchKind::Exact;
    let mut score_sum = 0u32;
    for outcome in outcomes.iter().flatten() {
        min_kind = min_kind.min(outcome.kind);
        score_sum = score_sum.saturating_add(outcome.score);
    }

    if matched_count == total {
        let tier = if has_single_field_exact_all {
            SearchMatchTier::Exact
        } else {
            match min_kind {
                TermMatchKind::Exact => SearchMatchTier::MultiTermFull,
                TermMatchKind::Typo => SearchMatchTier::Typo,
                TermMatchKind::Subsequence => SearchMatchTier::Subsequence,
            }
        };
        return Some((tier, matched_count, score_sum));
    }

    // Partial multi-term loose matching (`total >= 2`): require >= 50% term coverage, and for
    // 2-term queries where only 1 term matched, guard against noisy 1-char or 2-char subsequence hits.
    if total >= 2 && matched_count * 2 >= total {
        if total == 2 && matched_count == 1 {
            let valid_single = outcomes
                .iter()
                .zip(terms.iter())
                .any(|(opt, term)| match opt {
                    Some(o) => {
                        let char_len = term.chars().count();
                        match o.kind {
                            TermMatchKind::Exact | TermMatchKind::Typo => char_len >= 2,
                            TermMatchKind::Subsequence => char_len >= 3,
                        }
                    }
                    None => false,
                });
            if !valid_single {
                return None;
            }
        }
        return Some((SearchMatchTier::Partial, matched_count, score_sum));
    }

    None
}

/// Finds all non-overlapping UTF-8 byte ranges in `text` matching any term in `terms`
/// (exact ASCII case-insensitive substring first; falls back to typo / discrete subsequence
/// fuzzy highlighting when a term has no exact match).
pub fn find_highlight_spans(text: &str, terms: &[&str]) -> Vec<SearchHighlightSpan> {
    if text.is_empty() || terms.is_empty() {
        return Vec::new();
    }

    let chars = build_indexed_chars(text);
    if chars.is_empty() {
        return Vec::new();
    }

    let mut raw_spans: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        let needle: Vec<char> = term.chars().map(fold_search_char).collect();
        if needle.is_empty() || needle.len() > chars.len() {
            continue;
        }

        // 1. Exact substring matches (always preferred when present).
        let exact = find_exact_spans_in_chars(&chars, &needle);
        if !exact.is_empty() {
            raw_spans.extend(exact);
            continue;
        }

        // 2. Typo (Damerau-Levenshtein) token match fallback.
        if let Some((_, typo_spans)) = find_typo_matches_in_chars(&chars, &needle) {
            raw_spans.extend(typo_spans);
            continue;
        }

        // 3. Discrete character subsequence fallback.
        if let Some((_, positions)) = find_best_subsequence_in_chars(&chars, &needle) {
            for pos in positions {
                raw_spans.push((chars[pos].start, chars[pos].end));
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

/// Returns `true` when every search term appears in `text` (ASCII case-insensitive exact match).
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

/// Builds a compact single-line snippet centered around the first matched term (or fuzzy cluster)
/// together with exact UTF-8 highlight spans for both the snippet and the original message `content`.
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
        .map(|first| {
            let s = collapsed[..first.start].chars().count();
            let mut e = collapsed[..first.end].chars().count();
            // Keep compact fuzzy subsequence characters together in the centered window when possible.
            for span in collapsed_spans.iter().skip(1) {
                let next_e = collapsed[..span.end].chars().count();
                if next_e.saturating_sub(s) <= max_chars && next_e.saturating_sub(e) <= MAX_SUBSEQUENCE_CHAR_GAP + 2 {
                    e = next_e;
                } else {
                    break;
                }
            }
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
/// following the exact same title + clean-body boundary and fuzzy ranking as SQLite search.
pub fn match_in_memory_thread(thread: &ThreadSummary, query: &str) -> Option<ThreadSearchResult> {
    let terms = split_search_terms(query);
    if terms.is_empty() {
        return None;
    }

    let title_outcomes = evaluate_text_terms(&thread.title, &terms);
    let title_all_exact = title_outcomes
        .iter()
        .all(|o| matches!(o, Some(m) if m.kind == TermMatchKind::Exact));
    let title_any = title_outcomes.iter().any(|o| o.is_some());

    let mut combined_outcomes = title_outcomes.clone();
    let mut has_single_msg_exact_all = false;
    let mut body_match_count = 0usize;
    let mut best_msg: Option<(usize, TermMatchKind, u32, i64, String, SearchMatchRole, String)> =
        None;

    for (idx, item) in thread.transcript.iter().enumerate() {
        let Some((role, clean_content)) = extract_indexable_transcript_content(item) else {
            continue;
        };
        let msg_outcomes = evaluate_text_terms(&clean_content, &terms);
        let msg_matched_count = msg_outcomes.iter().filter(|o| o.is_some()).count();
        if msg_matched_count == 0 {
            continue;
        }
        let msg_all_exact = msg_outcomes
            .iter()
            .all(|o| matches!(o, Some(m) if m.kind == TermMatchKind::Exact));
        if msg_all_exact {
            has_single_msg_exact_all = true;
        }
        for (slot, candidate) in combined_outcomes.iter_mut().zip(msg_outcomes.iter()) {
            if let Some(cand) = candidate {
                let replace = match slot {
                    None => true,
                    Some(prev) => (cand.kind, cand.score) > (prev.kind, prev.score),
                };
                if replace {
                    *slot = Some(*cand);
                }
            }
        }
        body_match_count += 1;

        let mut msg_min_kind = TermMatchKind::Exact;
        let mut msg_score = 0u32;
        for o in msg_outcomes.iter().flatten() {
            msg_min_kind = msg_min_kind.min(o.kind);
            msg_score = msg_score.saturating_add(o.score);
        }
        let seq = (idx + 1) as i64;
        let cand_rank = (msg_matched_count, msg_min_kind, msg_score, seq);
        let is_better = match best_msg {
            None => true,
            Some((prev_cnt, prev_kind, prev_score, prev_seq, ..)) => {
                cand_rank > (prev_cnt, prev_kind, prev_score, prev_seq)
            }
        };
        if is_better {
            best_msg = Some((
                msg_matched_count,
                msg_min_kind,
                msg_score,
                seq,
                item.id().to_string(),
                role,
                clean_content,
            ));
        }
    }

    summarize_thread_term_outcomes(
        &combined_outcomes,
        &terms,
        title_all_exact || has_single_msg_exact_all,
    )?;

    let title_highlights = if title_any {
        find_highlight_spans(&thread.title, &terms)
    } else {
        Vec::new()
    };
    let title_matched = title_any && !title_highlights.is_empty();

    let best_hit = best_msg.map(|(_, _, _, item_seq, item_id, role, clean_content)| {
        let (snippet, snippet_highlights, source_highlight) =
            build_match_snippet(&clean_content, &terms, DEFAULT_SEARCH_SNIPPET_MAX_CHARS);
        TranscriptSearchHit {
            item_seq,
            item_id,
            role,
            snippet,
            snippet_highlights,
            source_highlight,
        }
    });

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

    #[test]
    fn fuzzy_subsequence_typo_and_utf8_highlights_work_safely() {
        // 1. Chinese discrete subsequence (`公争` -> `公会争霸`).
        let zh_text = "🚀 准备工作：今天开启公会争霸活动配置，请检查！";
        let zh_terms = split_search_terms("公争");
        let zh_spans = find_highlight_spans(zh_text, &zh_terms);
        assert_eq!(zh_spans.len(), 2);
        assert_eq!(&zh_text[zh_spans[0].as_range()], "公");
        assert_eq!(&zh_text[zh_spans[1].as_range()], "争");

        // 2. Identifier discrete subsequence (`ftsjmp` -> `fts5_jump`).
        let id_text = "调用 fts5_jump 完成快速跳转";
        let id_terms = split_search_terms("ftsjmp");
        let id_spans = find_highlight_spans(id_text, &id_terms);
        assert!(!id_spans.is_empty());
        let id_joined: String = id_spans.iter().map(|s| &id_text[s.as_range()]).collect();
        assert_eq!(id_joined, "ftsjmp");

        // 3. Mixed Chinese + English subsequence (`wt禁用` -> `worktree 禁用`) + snippet centering.
        let mixed = "说明文字很多很多很多，然后启用了 worktree 禁用策略以保护主分支，后续省略。";
        let mixed_terms = split_search_terms("wt禁用");
        let (snippet, snippet_hl, source_hl) = build_match_snippet(mixed, &mixed_terms, 32);
        assert!(!snippet.is_empty());
        assert!(!snippet_hl.is_empty());
        for span in &snippet_hl {
            assert!(snippet.is_char_boundary(span.start));
            assert!(snippet.is_char_boundary(span.end));
        }
        let joined_mixed: String = snippet_hl.iter().map(|s| &snippet[s.as_range()]).collect();
        assert_eq!(joined_mixed, "wt禁用");
        let src = source_hl.expect("mixed source highlight");
        assert!(mixed.is_char_boundary(src.start));
        assert!(mixed.is_char_boundary(src.end));

        // 4. Exact prefix (`worktre` -> `worktre`) vs Damerau-Levenshtein typo/transposition
        //    (`wokrtree` / `wroktre` / `worktere` -> `worktree`, `annotaton` -> `annotation`).
        let typo_text = "请检查 worktree 与 annotation 逻辑是否正确";
        assert_eq!(
            find_highlight_spans(typo_text, &["worktre"]),
            vec![SearchHighlightSpan::new(10, 17)]
        );
        assert_eq!(&typo_text[10..17], "worktre");
        for typo_query in ["wokrtree", "wroktre", "worktere"] {
            let terms = split_search_terms(typo_query);
            let spans = find_highlight_spans(typo_text, &terms);
            assert_eq!(spans.len(), 1, "expected typo match for {typo_query}");
            assert_eq!(&typo_text[spans[0].as_range()], "worktree");
        }
        let ann_spans = find_highlight_spans(typo_text, &["annotaton"]);
        assert_eq!(ann_spans.len(), 1);
        assert_eq!(&typo_text[ann_spans[0].as_range()], "annotation");

        // 5. Distant noise must NOT match discrete subsequence across long prose.
        let distant = "先发布一份公告说明情况，中间隔了很多无关上下文文字描述内容非常长，最后才提到毫无关系的争议话题";
        assert!(find_highlight_spans(distant, &["公争"]).is_empty());
    }

    #[test]
    fn match_in_memory_thread_supports_fuzzy_and_strictly_excludes_non_indexable_items() {
        let mut store = crate::model::WorkbenchStore::with_demo_data();
        let thread = &mut store.threads[0];
        thread.title = "🚀 公会争霸 worktree 禁用排查".into();
        thread.transcript = vec![
            TranscriptItem::user(
                "u1",
                format_prompt_with_annotations(
                    "调用 fts5_jump 处理 annotation 缓存",
                    &[DraftAnnotation::new(
                        "ann-x",
                        "a1",
                        0..4,
                        "SECRET_QUOTE_ONLY",
                        "SECRET_NOTE_ONLY",
                    )],
                ),
                "刚刚",
            ),
            TranscriptItem::assistant("a-stream", "流式草稿 STREAM_FUZZY_SECRET", "刚刚", true),
            TranscriptItem::tool_call(ToolCallRecord {
                id: "t1".into(),
                category: ToolCategory::Exec,
                tool_name: "shell".into(),
                summary: "cargo test".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(1),
                duration_ms: Some(5),
                payload: ToolPayload::Command {
                    command: "cargo test".into(),
                    output: "TOOL_FUZZY_SECRET_LOG".into(),
                    exit_code: Some(0),
                    cwd: None,
                },
                expanded: false,
            }),
        ];

        let title_hit = match_in_memory_thread(thread, "公争").expect("fuzzy title hit");
        assert!(title_hit.title_matched);
        assert_eq!(title_hit.title_highlights.len(), 2);

        let body_hit = match_in_memory_thread(thread, "annotaton").expect("fuzzy body typo");
        let hit = body_hit.body_hit.expect("body hit");
        assert_eq!(hit.item_id, "u1");
        assert!(!hit.snippet_highlights.is_empty());

        let loose_hit = match_in_memory_thread(thread, "ftsjmp 禁用 不存在关键词")
            .expect("partial multi-term loose hit");
        assert!(loose_hit.title_matched);
        assert!(loose_hit.body_hit.is_some());

        for secret_query in [
            "SECRET_QUOTE_ONLY",
            "SECRET_NOTE_ONLY",
            "STREAM_FUZZY_SECRET",
            "TOOL_FUZZY_SECRET_LOG",
            "STREAM_FUZZY_SECRE",
            "TOOL_FUZZY_SECRE",
        ] {
            assert!(
                match_in_memory_thread(thread, secret_query).is_none(),
                "excluded token '{secret_query}' must not match via fuzzy search"
            );
        }
    }
}
