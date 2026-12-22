//! Active-thread `TextViewState` cache, streaming `push_str` synchronization,
//! cross-block / cross-message selection inspection, persistent `RangeHighlight` syncing,
//! floating "添加批注" button & input popover, and cache eviction on thread switch (`V3-11`).

use std::collections::HashMap;
use std::ops::Range;

use gpui::{
    App, AppContext as _, Bounds, Context, Entity, Hsla, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, SharedString,
    StatefulInteractiveElement, Styled, Window, div, point, prelude::FluentBuilder as _, px, svg,
};
use gpui_base::{ElementExt as _, GlobalState, TextSelection};
use gpui_component::input::{Input, InputState};
use gpui_component::text::{CaretAffinity, RangeHighlight, TextViewState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    AnchorLinkifiedMarkdown, AnnotationSourceSpan, DraftAnnotation, ThreadSummary, TranscriptItem,
    linkify_annotation_anchors_markdown,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

use crate::right_panel::files::{GitGroup, git_base, git_patch};

/// Reachability classification for a draft annotation (`005` / C5):
/// cleanly separates unloaded history pages (`NeedPage`) from genuinely mutated/stale quotes (`Stale`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationReachability {
    Ready,
    NeedPage,
    Loading,
    Stale,
    Unavailable,
}

pub fn classify_annotation_reachability(
    ann: &DraftAnnotation,
    thread: Option<&ThreadSummary>,
    is_stale: bool,
    is_loading_page: bool,
) -> AnnotationReachability {
    if is_stale {
        return AnnotationReachability::Stale;
    }
    if workbench_core::model::parse_file_preview_annotation_target(&ann.target_item_id).is_some()
        || DiffAnchor::decode(ann).is_some()
    {
        return AnnotationReachability::Ready;
    }
    let Some(thread) = thread else {
        return AnnotationReachability::Unavailable;
    };
    if thread
        .transcript
        .iter()
        .any(|it| it.id() == ann.target_item_id)
    {
        AnnotationReachability::Ready
    } else if is_loading_page {
        AnnotationReachability::Loading
    } else if thread.has_more_history() {
        AnnotationReachability::NeedPage
    } else {
        AnnotationReachability::Unavailable
    }
}

/// Versioned target ID travels through the existing SQLite draft and queue codecs.
/// The human-readable quote is also sent to the harness, which does not see target IDs.
const DIFF_TARGET: &str = "workbench-diff-v1|";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffAnchor {
    pub thread: String,
    pub root: String,
    pub path: String,
    pub base: String,
    pub group: GitGroup,
    pub old: bool,
    pub number: u32,
    pub original: String,
    pub stale: bool,
}

impl DiffAnchor {
    pub fn label(&self) -> String {
        format!(
            "{} · {} {} · {} · {}",
            self.path,
            if self.old { "旧" } else { "新" },
            self.number,
            self.group.label(),
            self.base.chars().take(10).collect::<String>()
        )
    }

    pub fn annotation(&self, id: String, note: String) -> DraftAnnotation {
        let escape = |s: &str| s.replace('%', "%25").replace('|', "%7C");
        let target = format!(
            "{DIFF_TARGET}{}|{}|{}|{}|{}|{}|{}|{}",
            escape(&self.thread),
            escape(&self.root),
            escape(&self.path),
            escape(&self.base),
            self.group.label(),
            self.old,
            self.number,
            self.stale
        );
        let label = self.label();
        let quote = format!("{label}\n{}", self.original);
        DraftAnnotation::new(id, target, label.len() + 1..quote.len(), quote, note)
    }

    pub fn decode(a: &DraftAnnotation) -> Option<Self> {
        let mut parts = a.target_item_id.strip_prefix(DIFF_TARGET)?.split('|');
        let unescape = |s: &str| s.replace("%7C", "|").replace("%25", "%");
        let thread = unescape(parts.next()?);
        let root = unescape(parts.next()?);
        let path = unescape(parts.next()?);
        let base = unescape(parts.next()?);
        let kind = parts.next()?;
        let group = GitGroup::ALL.into_iter().find(|g| g.label() == kind)?;
        let old = parts.next()?.parse().ok()?;
        let number = parts.next()?.parse().ok()?;
        let stale = parts.next()?.parse().ok()?;
        if parts.next().is_some() || number == 0 {
            return None;
        }
        let original = a.quote.get(a.primary_range())?.to_owned();
        Some(Self {
            thread,
            root,
            path,
            base,
            group,
            old,
            number,
            original,
            stale,
        })
    }

    /// Resolve against the same side and Git layer, never against an unrelated working copy.
    pub fn current(&self) -> Option<Self> {
        let base = git_base(&self.root).ok()?;
        let patch = git_patch(&self.root, self.group, &self.path).ok()?;
        let line = patch
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .find(|l| (if self.old { l.old_line } else { l.new_line }) == Some(self.number))?;
        Some(Self {
            base,
            original: line.content.clone(),
            stale: false,
            ..self.clone()
        })
    }

    pub fn mark_stale(&mut self, ann: &mut DraftAnnotation) {
        self.stale = true;
        ann.target_item_id = self.annotation(String::new(), String::new()).target_item_id;
    }

    /// Only an explicit rebind may replace the original snapshot and clear a latched stale flag.
    pub fn rebind(&self, ann: &mut DraftAnnotation) {
        let mut next = self.clone();
        next.stale = false;
        *ann = next.annotation(ann.id.clone(), ann.note.clone());
    }
}

/// Cheap owner and snapshot check for the draft and queue trays. Never run Git during paint.
pub(crate) fn blocked_diff_target(ann: &DraftAnnotation, key: Option<&str>) -> bool {
    ann.target_item_id.starts_with(DIFF_TARGET)
        && DiffAnchor::decode(ann).is_none_or(|a| a.stale || key != Some(a.thread.as_str()))
}

/// Submission boundary for drafts and queued messages. Recheck the disk even if the
/// inspector is closed. Unreadable or malformed diff anchors fail closed.
pub fn has_stale_annotations(annotations: &[DraftAnnotation]) -> bool {
    annotations.iter().any(|ann| {
        ann.target_item_id.starts_with(DIFF_TARGET)
            && DiffAnchor::decode(ann).is_none_or(|a| a.stale || a.current().as_ref() != Some(&a))
    })
}

/// One non-identity replacement `(raw_range -> display_range)` recorded while transforming a
/// user message into line-break-preserving Markdown (`WO-013`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DisplayReplacement {
    raw_start: usize,
    raw_end: usize,
    display_start: usize,
    display_end: usize,
}

/// Line-break-preserving Markdown projection for a `TranscriptItem::UserMessage`, retaining exact
/// bidirectional UTF-8 byte-offset mapping between the original `raw` user text and the `display`
/// Markdown passed to `TextViewState` (`WO-013`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMessageMarkdown {
    pub display: String,
    replacements: Vec<DisplayReplacement>,
}

impl UserMessageMarkdown {
    pub fn unchanged(raw: &str) -> Self {
        Self {
            display: raw.to_string(),
            replacements: Vec::new(),
        }
    }

    /// Maps a UTF-8 byte offset in the original raw user message to the corresponding offset in
    /// `display`. When `prefer_end` is `true` and `raw_offset` lands strictly inside a replaced
    /// line-ending span, returns the end of the replacement so range endpoints stay monotonic.
    fn raw_to_display_offset_inner(&self, raw_offset: usize, prefer_end: bool) -> usize {
        let mut last_raw_end = 0usize;
        let mut last_display_end = 0usize;
        for rep in &self.replacements {
            if raw_offset <= rep.raw_start {
                return (last_display_end + (raw_offset - last_raw_end)).min(self.display.len());
            }
            if raw_offset < rep.raw_end {
                let target = if prefer_end {
                    rep.display_end
                } else {
                    rep.display_start
                };
                return target.min(self.display.len());
            }
            last_raw_end = rep.raw_end;
            last_display_end = rep.display_end;
        }
        (last_display_end + raw_offset.saturating_sub(last_raw_end)).min(self.display.len())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn raw_to_display_offset(&self, raw_offset: usize) -> usize {
        self.raw_to_display_offset_inner(raw_offset, false)
    }

    fn display_to_raw_offset_inner(
        &self,
        display_offset: usize,
        raw_len: usize,
        prefer_end: bool,
    ) -> usize {
        let mut last_raw_end = 0usize;
        let mut last_display_end = 0usize;
        for rep in &self.replacements {
            if display_offset <= rep.display_start {
                return (last_raw_end + (display_offset - last_display_end)).min(raw_len);
            }
            if display_offset < rep.display_end {
                let target = if prefer_end {
                    rep.raw_end
                } else {
                    rep.raw_start
                };
                return target.min(raw_len);
            }
            last_raw_end = rep.raw_end;
            last_display_end = rep.display_end;
        }
        (last_raw_end + display_offset.saturating_sub(last_display_end)).min(raw_len)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn display_to_raw_offset(&self, display_offset: usize, raw_len: usize) -> usize {
        self.display_to_raw_offset_inner(display_offset, raw_len, false)
    }

    pub fn raw_to_display_range(&self, raw_range: Range<usize>) -> Range<usize> {
        let start = self.raw_to_display_offset_inner(raw_range.start, false);
        let end = self.raw_to_display_offset_inner(raw_range.end, true);
        start..end.max(start)
    }

    pub fn display_to_raw_range(&self, display_range: Range<usize>, raw_len: usize) -> Range<usize> {
        let start = self.display_to_raw_offset_inner(display_range.start, raw_len, false);
        let end = self.display_to_raw_offset_inner(display_range.end, raw_len, true);
        start..end.max(start)
    }
}

#[derive(Debug, Clone, Copy)]
struct RawLineSpan {
    content_start: usize,
    content_end: usize,
    eol_start: usize,
    eol_end: usize,
}

fn split_raw_lines(raw: &str) -> Vec<RawLineSpan> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut lines = Vec::new();
    let mut i = 0usize;
    let mut line_start = 0usize;

    while i < len {
        if bytes[i] == b'\r' {
            let eol_end = if i + 1 < len && bytes[i + 1] == b'\n' {
                i + 2
            } else {
                i + 1
            };
            lines.push(RawLineSpan {
                content_start: line_start,
                content_end: i,
                eol_start: i,
                eol_end,
            });
            i = eol_end;
            line_start = i;
        } else if bytes[i] == b'\n' {
            lines.push(RawLineSpan {
                content_start: line_start,
                content_end: i,
                eol_start: i,
                eol_end: i + 1,
            });
            i += 1;
            line_start = i;
        } else {
            i += 1;
        }
    }

    if line_start < len {
        lines.push(RawLineSpan {
            content_start: line_start,
            content_end: len,
            eol_start: len,
            eol_end: len,
        });
    }

    lines
}

fn is_blank_line(line: &str) -> bool {
    line.bytes().all(|b| matches!(b, b' ' | b'\t'))
}

fn leading_indent_columns(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols = (cols / 4 + 1) * 4,
            _ => break,
        }
    }
    cols
}

fn strip_up_to_3_spaces(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i] == b' ' && i < 3 {
        i += 1;
    }
    if i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        return None;
    }
    Some(&line[i..])
}

/// Strips leading CommonMark blockquote markers (`>`) and returns `(depth, remainder)`.
fn strip_blockquote_markers(mut line: &str) -> (usize, &str) {
    let mut depth = 0usize;
    loop {
        let Some(rest) = strip_up_to_3_spaces(line) else {
            break;
        };
        let Some(after_gt) = rest.strip_prefix('>') else {
            break;
        };
        depth += 1;
        line = after_gt.strip_prefix(' ').unwrap_or(after_gt);
    }
    (depth, line)
}

fn parse_fence_open(line: &str) -> Option<(u8, usize)> {
    let rest = strip_up_to_3_spaces(line)?;
    let bytes = rest.as_bytes();
    let ch = *bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let count = bytes.iter().take_while(|&&b| b == ch).count();
    if count < 3 {
        return None;
    }
    let info = &rest[count..];
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((ch, count))
}

fn is_fence_close(line: &str, fence_ch: u8, fence_len: usize) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let count = bytes.iter().take_while(|&&b| b == fence_ch).count();
    if count < fence_len {
        return false;
    }
    rest[count..].bytes().all(|b| matches!(b, b' ' | b'\t'))
}

fn is_atx_heading(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return false;
    }
    hashes == bytes.len() || matches!(bytes[hashes], b' ' | b'\t')
}

fn is_thematic_break(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let Some(&ch) = rest.as_bytes().first() else {
        return false;
    };
    if !matches!(ch, b'-' | b'_' | b'*') {
        return false;
    }
    let mut count = 0usize;
    for b in rest.bytes() {
        if b == ch {
            count += 1;
        } else if !matches!(b, b' ' | b'\t') {
            return false;
        }
    }
    count >= 3
}

fn is_setext_underline(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let trimmed = rest.trim_end_matches([' ', '\t']);
    let Some(&first) = trimmed.as_bytes().first() else {
        return false;
    };
    matches!(first, b'=' | b'-') && trimmed.bytes().all(|b| b == first)
}

fn is_list_item_start(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if matches!(first, b'-' | b'+' | b'*') {
        return bytes.len() == 1 || matches!(bytes[1], b' ' | b'\t');
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&digits)
        && digits < bytes.len()
        && matches!(bytes[digits], b'.' | b')')
    {
        return digits + 1 == bytes.len() || matches!(bytes[digits + 1], b' ' | b'\t');
    }
    false
}

fn is_blockquote_line(line: &str) -> bool {
    strip_up_to_3_spaces(line).is_some_and(|rest| rest.starts_with('>'))
}

fn is_blank_blockquote_line(line: &str) -> bool {
    strip_up_to_3_spaces(line).is_some_and(|rest| {
        rest.starts_with('>') && rest.bytes().all(|b| matches!(b, b'>' | b' ' | b'\t'))
    })
}

fn is_table_delimiter_row(line: &str) -> bool {
    let trimmed = line.trim_matches([' ', '\t']);
    if trimmed.is_empty() || !trimmed.contains('|') || !trimmed.contains('-') {
        return false;
    }
    trimmed
        .bytes()
        .all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
}

fn is_link_reference_definition(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let Some(after_open) = rest.strip_prefix('[') else {
        return false;
    };
    let bytes = after_open.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b']' {
            return i > 0 && bytes.get(i + 1) == Some(&b':');
        }
        i += 1;
    }
    false
}

fn is_html_block_line(line: &str) -> bool {
    strip_up_to_3_spaces(line).is_some_and(|rest| rest.starts_with('<'))
}

fn is_non_paragraph_line(line: &str) -> bool {
    is_atx_heading(line)
        || is_thematic_break(line)
        || is_link_reference_definition(line)
        || is_html_block_line(line)
}

fn starts_markdown_block(line: &str) -> bool {
    parse_fence_open(line).is_some()
        || is_atx_heading(line)
        || is_thematic_break(line)
        || is_setext_underline(line)
        || is_list_item_start(line)
        || is_blockquote_line(line)
        || is_link_reference_definition(line)
        || is_html_block_line(line)
        || leading_indent_columns(line) >= 4
}

/// Returns the minimal ASCII spaces needed at the end of `line` to form a CommonMark hard break
/// (`  \n`), reusing any trailing ASCII spaces already present on `line`.
fn hard_break_spaces(line: &str) -> &'static str {
    let trailing_spaces = line.bytes().rev().take_while(|&b| b == b' ').count();
    match trailing_spaces {
        0 => "  ",
        1 => " ",
        _ => "",
    }
}

/// Checks whether a backtick run of exact length `ticks` appears on `lines[idx]` (starting at byte
/// `offset_in_line`) or on any subsequent line within the same paragraph (before a blank line or
/// fenced code block).
fn has_matching_inline_code_close(
    lines: &[RawLineSpan],
    raw: &str,
    start_idx: usize,
    start_offset_in_line: usize,
    ticks: usize,
) -> bool {
    for (rel, line) in lines[start_idx..].iter().enumerate() {
        let text = &raw[line.content_start..line.content_end];
        if rel > 0 && (is_blank_line(text) || parse_fence_open(text).is_some()) {
            return false;
        }
        let bytes = text.as_bytes();
        let mut j = if rel == 0 { start_offset_in_line } else { 0 };
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
                if run == ticks {
                    return true;
                }
                j += run;
            } else {
                j += 1;
            }
        }
    }
    false
}

fn update_inline_code_ticks(
    lines: &[RawLineSpan],
    raw: &str,
    idx: usize,
    open_ticks: &mut Option<usize>,
) {
    let text = &raw[lines[idx].content_start..lines[idx].content_end];
    let bytes = text.as_bytes();
    let mut j = 0usize;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
            j += run;
            match *open_ticks {
                Some(expected) if run == expected => {
                    *open_ticks = None;
                }
                None if has_matching_inline_code_close(lines, raw, idx, j, run) => {
                    *open_ticks = Some(run);
                }
                _ => {}
            }
        } else {
            j += 1;
        }
    }
}

fn emit_replacement(
    display: &mut String,
    replacements: &mut Vec<DisplayReplacement>,
    raw: &str,
    raw_start: usize,
    raw_end: usize,
    replacement: &str,
) {
    let display_start = display.len();
    display.push_str(replacement);
    let display_end = display.len();
    if &raw[raw_start..raw_end] != replacement {
        replacements.push(DisplayReplacement {
            raw_start,
            raw_end,
            display_start,
            display_end,
        });
    }
}

/// Formats a user message for `TextViewState::markdown` so single `\n` line breaks, empty lines,
/// and CRLF endings render faithfully as typed while keeping fenced/indented code blocks, lists,
/// tables, links, inline code, and plain-text copy clean (`WO-013`).
pub fn format_user_message_markdown(raw: &str) -> UserMessageMarkdown {
    if raw.is_empty() || !raw.bytes().any(|b| matches!(b, b'\n' | b'\r')) {
        return UserMessageMarkdown::unchanged(raw);
    }

    let lines = split_raw_lines(raw);
    if lines.is_empty() {
        return UserMessageMarkdown::unchanged(raw);
    }

    let mut display = String::with_capacity(raw.len() + lines.len() * 3);
    let mut replacements = Vec::new();
    // Active fenced code block: `(blockquote_depth, fence_byte, fence_len)`.
    let mut active_fence: Option<(usize, u8, usize)> = None;
    let mut in_indented_code = false;
    let mut in_table = false;
    let mut in_list_context = false;
    let mut can_start_indented_code = true;
    let mut inline_code_ticks: Option<usize> = None;

    let is_table_header_at = |line_ix: usize| -> bool {
        let cur = &raw[lines[line_ix].content_start..lines[line_ix].content_end];
        cur.contains('|')
            && line_ix + 1 < lines.len()
            && is_table_delimiter_row(
                &raw[lines[line_ix + 1].content_start..lines[line_ix + 1].content_end],
            )
    };

    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        let text = &raw[line.content_start..line.content_end];
        let has_eol = line.eol_start < line.eol_end;

        // 1. Inside an active fenced code block (top-level or inside a blockquote): preserve exact
        //    code lines and only normalize CRLF/CR to LF.
        if let Some((fence_bq_depth, fch, flen)) = active_fence {
            let (cur_bq_depth, inner) = strip_blockquote_markers(text);
            if fence_bq_depth > 0 && cur_bq_depth < fence_bq_depth {
                // Blockquote ended; close the blockquoted fence and reprocess this line normally.
                active_fence = None;
                can_start_indented_code = true;
                continue;
            }
            display.push_str(text);
            if has_eol {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
            if is_fence_close(inner, fch, flen) {
                active_fence = None;
                can_start_indented_code = true;
            }
            idx += 1;
            continue;
        }

        // 2. Standalone blank line (e.g., leading blank line, blank line inside indented code,
        //    or blank line(s) immediately following a closing code fence).
        if is_blank_line(text) {
            if !in_indented_code && idx > 0 {
                let mut next_non_blank = idx + 1;
                while next_non_blank < lines.len()
                    && is_blank_line(
                        &raw[lines[next_non_blank].content_start..lines[next_non_blank].content_end],
                    )
                {
                    next_non_blank += 1;
                }
                let blank_count = next_non_blank - idx;
                if blank_count >= 2 && next_non_blank < lines.len() {
                    let next_text = &raw
                        [lines[next_non_blank].content_start..lines[next_non_blank].content_end];
                    if !starts_markdown_block(next_text) && !is_table_header_at(next_non_blank) {
                        let sep_start = line.content_start;
                        let sep_end = lines[next_non_blank - 1].eol_end;
                        let extra = blank_count - 1;
                        let mut rep = String::with_capacity(1 + extra * 4);
                        rep.push('\n');
                        for _ in 0..extra {
                            rep.push_str("<br>");
                        }
                        emit_replacement(
                            &mut display,
                            &mut replacements,
                            raw,
                            sep_start,
                            sep_end,
                            &rep,
                        );
                        inline_code_ticks = None;
                        in_table = false;
                        in_list_context = false;
                        can_start_indented_code = true;
                        idx = next_non_blank;
                        continue;
                    }
                }
            }
            display.push_str(text);
            if has_eol {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
            inline_code_ticks = None;
            in_table = false;
            if !in_indented_code {
                in_list_context = false;
                can_start_indented_code = true;
            }
            idx += 1;
            continue;
        }

        // 3. Indented code block continuation / start (4+ leading columns after blank/block).
        if leading_indent_columns(text) >= 4 && (in_indented_code || can_start_indented_code) {
            in_indented_code = true;
            in_table = false;
            in_list_context = false;
            inline_code_ticks = None;
            display.push_str(text);
            if has_eol {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
            idx += 1;
            continue;
        }
        in_indented_code = false;

        // 4. Opening a fenced code block (top-level or inside a blockquote).
        let (bq_depth, bq_inner) = strip_blockquote_markers(text);
        if let Some((fch, flen)) = parse_fence_open(bq_inner) {
            active_fence = Some((bq_depth, fch, flen));
            in_table = false;
            in_list_context = false;
            inline_code_ticks = None;
            can_start_indented_code = false;
            display.push_str(text);
            if has_eol {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
            idx += 1;
            continue;
        }

        // 5. Track GFM tables and list context.
        if !in_table && is_table_header_at(idx) {
            in_table = true;
            in_list_context = false;
            inline_code_ticks = None;
        } else if in_table && !text.contains('|') {
            in_table = false;
        }

        let line_is_list_start = !in_table && is_list_item_start(text);
        if line_is_list_start {
            in_list_context = true;
        }
        let line_is_blockquote = !in_table && is_blockquote_line(text);
        let line_is_non_paragraph = in_table || is_non_paragraph_line(text);
        let line_is_plain_paragraph = !line_is_non_paragraph
            && !line_is_blockquote
            && !in_list_context
            && !is_setext_underline(text);

        if !in_table && !line_is_non_paragraph {
            update_inline_code_ticks(&lines, raw, idx, &mut inline_code_ticks);
        } else {
            inline_code_ticks = None;
        }

        // Emit this non-blank line's content verbatim.
        display.push_str(text);

        // Look ahead to see if one or more blank lines immediately follow `lines[idx]`.
        let mut next_non_blank = idx + 1;
        while next_non_blank < lines.len()
            && is_blank_line(&raw[lines[next_non_blank].content_start..lines[next_non_blank].content_end])
        {
            next_non_blank += 1;
        }
        let blank_count = next_non_blank - (idx + 1);

        if blank_count > 0 {
            let sep_start = line.eol_start;
            let sep_end = lines[next_non_blank - 1].eol_end;
            inline_code_ticks = None;
            in_table = false;

            if next_non_blank == lines.len() {
                // Trailing blank lines at EOF: normalize each line ending to `\n`.
                let mut normalized = String::with_capacity(blank_count + 1);
                for span in &lines[idx..next_non_blank] {
                    if span.eol_start < span.eol_end {
                        normalized.push('\n');
                    }
                }
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &normalized);
                idx = next_non_blank;
                continue;
            }

            let next_text = &raw[lines[next_non_blank].content_start..lines[next_non_blank].content_end];
            let next_is_plain_paragraph =
                !starts_markdown_block(next_text) && !is_table_header_at(next_non_blank);

            if line_is_plain_paragraph && next_is_plain_paragraph {
                // Keep both paragraphs inside one Markdown paragraph with exact hard break +
                // inline `<br>` nodes so visual blank lines and plain-text copy match the raw
                // newline count 1:1 without introducing spaces or `&nbsp;`.
                let spaces = hard_break_spaces(text);
                let mut rep = String::with_capacity(spaces.len() + 1 + blank_count * 5);
                rep.push_str(spaces);
                rep.push('\n');
                for _ in 0..blank_count {
                    rep.push_str("<br>\n");
                }
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &rep);
                in_list_context = false;
                can_start_indented_code = false;
            } else if blank_count == 1 {
                // Preserve clean standard Markdown block separation around headings, lists,
                // code fences, blockquotes, tables, and rules.
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, "\n\n");
                in_list_context = false;
                can_start_indented_code = true;
            } else if next_is_plain_paragraph {
                // Extra blank lines after a non-paragraph block (e.g. closing code fence) before
                // a plain paragraph: keep `\n\n` plus `(blank_count - 1)` inline `<br>` tags
                // prefixed directly onto the next paragraph line (so CommonMark parses them
                // inline rather than as a zero-height standalone HTML block).
                let extra = blank_count - 1;
                let mut rep = String::with_capacity(2 + extra * 4);
                rep.push_str("\n\n");
                for _ in 0..extra {
                    rep.push_str("<br>");
                }
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &rep);
                in_list_context = false;
                can_start_indented_code = true;
            } else if line_is_plain_paragraph && !text.ends_with('\\') {
                // Extra blank lines after a plain paragraph before a Markdown block (e.g. code
                // fence): attach `(blank_count - 1)` inline `<br>` tags to the preceding paragraph
                // before `\n\n`.
                let extra = blank_count - 1;
                let mut rep = String::with_capacity(extra * 4 + 2);
                for _ in 0..extra {
                    rep.push_str("<br>");
                }
                rep.push_str("\n\n");
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &rep);
                in_list_context = false;
                can_start_indented_code = true;
            } else {
                // Both sides are block constructs (e.g. two code fences): preserve normalized LF
                // count without mutating block syntax.
                let normalized = "\n".repeat(blank_count + 1);
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &normalized);
                in_list_context = false;
                can_start_indented_code = true;
            }

            idx = next_non_blank;
            continue;
        }

        // No blank line follows: check whether a single line break to the next non-blank line
        // should become a CommonMark hard break (`  \n`).
        if has_eol && idx + 1 < lines.len() {
            let next_text = &raw[lines[idx + 1].content_start..lines[idx + 1].content_end];
            let (_, next_bq_inner) = strip_blockquote_markers(next_text);
            let next_opens_fence = parse_fence_open(next_bq_inner).is_some();
            let next_is_blockquote = is_blockquote_line(next_text);
            let should_hard_break = inline_code_ticks.is_none()
                && !in_table
                && !line_is_non_paragraph
                && !is_blank_blockquote_line(text)
                && !next_opens_fence
                && !is_atx_heading(next_text)
                && !is_thematic_break(next_text)
                && !is_setext_underline(next_text)
                && !is_list_item_start(next_text)
                && !is_link_reference_definition(next_text)
                && !is_html_block_line(next_text)
                && !is_blank_blockquote_line(next_text)
                && !is_table_header_at(idx + 1)
                && (line_is_blockquote || !next_is_blockquote);

            if should_hard_break {
                let rep = match hard_break_spaces(text) {
                    "" => "\n",
                    " " => " \n",
                    _ => "  \n",
                };
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, rep);
            } else {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
        } else if has_eol {
            emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
        }

        can_start_indented_code = line_is_non_paragraph;
        idx += 1;
    }

    UserMessageMarkdown {
        display,
        replacements,
    }
}

/// Matches `gpui_base::text::state::MAX_SYNC_FULL_REPLACE_BYTES` (4 KiB): full replacements at or
/// below this size parse synchronously in `TextViewState::set_text`, whereas larger ones parse
/// asynchronously on the background parser thread.
const TEXT_VIEW_SYNC_REPLACE_LIMIT: usize = 4 * 1024;

/// Fast check for whether `text` already contains a GFM table header + delimiter pair
/// (e.g. `| A | B |\n| --- | --- |` or `A | B\n--- | ---`, including inside blockquotes).
///
/// Used on streaming newline deltas so GFM tables reparse cleanly without sacrificing the
/// zero-rebuild `push_str` path for ordinary prose, lists, or code containing `|`.
fn contains_gfm_table(text: &str) -> bool {
    if !text.contains('|') || !text.contains('-') || !text.contains('\n') {
        return false;
    }
    let mut prev_has_pipe = false;
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (_, inner) = strip_blockquote_markers(line);
        if prev_has_pipe && is_table_delimiter_row(inner) {
            return true;
        }
        prev_has_pipe = inner.contains('|');
    }
    false
}

/// Returns `true` when a streaming append should force a full `TextViewState` reparse instead of
/// `TextViewState::push_str` (`WO-015`).
///
/// Only triggers when the incoming `delta` contains a line break and the accumulated Markdown
/// already contains a GFM table header + delimiter row; non-table streams keep the zero-rebuild
/// `push_str` fast path.
fn should_reparse_streaming_markdown_table(display: &str, delta: &str) -> bool {
    delta.contains('\n') && contains_gfm_table(display)
}

/// Conservative check run once when a streaming message finalizes (`is_streaming: true -> false`).
///
/// Any multi-line message containing `|` (including GFM tables whose final row had no trailing
/// newline) forces one authoritative full reparse on completion.
fn may_contain_markdown_table(text: &str) -> bool {
    text.contains('|') && text.contains('\n')
}

/// Forces `TextViewState` to execute a full from-scratch Markdown reparse of `text` without
/// recreating the `Entity<TextViewState>` (`WO-015`).
///
/// `gpui-base`'s `TextViewState::set_text` returns early when `self.text == text` and redirects
/// to incremental `push_str` whenever `text` starts with `self.text`. Pivoting through a
/// non-prefix intermediate value bypasses both shortcuts:
/// - For `text.len() <= 4 KiB`, `set_text("")` + `set_text(text)` completes synchronously within
///   the same `Entity::update` closure with zero intermediate blank frame.
/// - For `text.len() > 4 KiB`, pivoting through a `text.len() + 1` sentinel stays above the sync
///   replace threshold so the currently painted document is never blanked while the background
///   parser completes the authoritative full replacement.
fn force_full_reparse_text_view(
    tv: &mut TextViewState,
    text: &str,
    cx: &mut Context<TextViewState>,
) {
    if text.is_empty() {
        tv.set_text("", cx);
        return;
    }
    if text.len() <= TEXT_VIEW_SYNC_REPLACE_LIMIT {
        tv.set_text("", cx);
        tv.set_text(text, cx);
    } else {
        let prefix = if text.starts_with('\n') { ' ' } else { '\n' };
        let mut sentinel = String::with_capacity(text.len() + 1);
        sentinel.push(prefix);
        sentinel.push_str(text);
        tv.set_text(&sentinel, cx);
        tv.set_text(text, cx);
    }
}

/// Cached `TextViewState` and source-to-display offset map for one message in the active thread.
pub struct CachedMessageTextView {
    pub state: Entity<TextViewState>,
    pub raw_content: String,
    pub linkified: AnchorLinkifiedMarkdown,
    pub user_markdown: Option<UserMessageMarkdown>,
    pub is_streaming: bool,
    pub applied_highlight_sig: Vec<(usize, usize, u8)>,
}

impl CachedMessageTextView {
    pub fn display_text(&self) -> &str {
        match &self.user_markdown {
            Some(user_md) => &user_md.display,
            None => &self.linkified.display,
        }
    }

    pub fn raw_to_display_range(&self, raw_range: Range<usize>) -> Range<usize> {
        match &self.user_markdown {
            Some(user_md) => user_md.raw_to_display_range(raw_range),
            None => self.linkified.raw_to_display_range(raw_range),
        }
    }

    pub fn display_to_raw_range(&self, display_range: Range<usize>) -> Range<usize> {
        match &self.user_markdown {
            Some(user_md) => user_md.display_to_raw_range(display_range, self.raw_content.len()),
            None => self
                .linkified
                .display_to_raw_range(display_range, self.raw_content.len()),
        }
    }
}

/// Snapshot of a completed-message selection eligible for creating a new inline annotation.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotatableSelection {
    pub target_item_id: String,
    pub source_range: Range<usize>,
    pub extra_ranges: Vec<AnnotationSourceSpan>,
    pub quote: String,
    pub anchor_point: Point<Pixels>,
}

/// Open state of the floating inline annotation input popover.
#[derive(Debug, Clone)]
pub struct PendingAnnotationPopover {
    pub editing_annotation_id: Option<String>,
    pub target_item_id: String,
    pub source_range: Range<usize>,
    pub extra_ranges: Vec<AnnotationSourceSpan>,
    pub quote: String,
    pub anchor_point: Point<Pixels>,
}

/// Per-active-thread cache of `Entity<TextViewState>` instances.
///
/// Strictly evicted whenever switching threads (in lockstep with
/// `WorkbenchStore::evict_inactive_thread_caches`) so inactive threads hold zero GPUI text-view
/// entities or highlight caches in memory.
#[derive(Default)]
pub struct TranscriptTextViewCache {
    active_thread_id: Option<String>,
    entries: HashMap<String, CachedMessageTextView>,
}

impl TranscriptTextViewCache {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, item_id: &str) -> Option<&CachedMessageTextView> {
        self.entries.get(item_id)
    }

    /// Releases every cached `Entity<TextViewState>` when switching threads (or entering empty
    /// state), guaranteeing zero leaks across repeated thread switches (`V3-11`).
    pub fn evict_for_thread_switch(&mut self, next_thread_id: Option<String>) -> usize {
        let evicted = self.entries.len();
        self.entries.clear();
        self.active_thread_id = next_thread_id;
        evicted
    }

    /// Drops cached entries whose message IDs are no longer in `thread` (for example after resync).
    pub fn retain_thread_items(&mut self, thread: &ThreadSummary) {
        if self.active_thread_id.as_deref() != Some(thread.id.as_str()) {
            self.entries.clear();
            self.active_thread_id = Some(thread.id.clone());
            return;
        }
        self.entries
            .retain(|id, _| thread.transcript.iter().any(|item| item.id() == id.as_str()));
    }

    /// Appends a streaming delta directly via `TextViewState::push_str` without rebuilding the
    /// entity or reparsing earlier blocks from scratch, except when a streaming GFM table receives
    /// a newline delta (`WO-015`), in which case it forces a full reparse so table rows cannot
    /// fracture into plain paragraphs mid-stream.
    pub fn push_stream_delta(&mut self, item_id: &str, delta: &str, cx: &mut App) -> bool {
        if delta.is_empty() {
            return false;
        }
        let Some(entry) = self.entries.get_mut(item_id) else {
            return false;
        };
        if entry.user_markdown.is_some() {
            return false;
        }
        entry.raw_content.push_str(delta);
        entry.linkified.display.push_str(delta);
        entry.is_streaming = true;
        if should_reparse_streaming_markdown_table(&entry.linkified.display, delta) {
            let next_display = entry.linkified.display.clone();
            entry.state.update(cx, |tv, cx| {
                force_full_reparse_text_view(tv, &next_display, cx);
            });
        } else {
            entry.state.update(cx, |tv, cx| {
                tv.push_str(delta, cx);
            });
        }
        true
    }

    /// Lazily creates or updates the line-break-preserving `Entity<TextViewState>` for one
    /// `TranscriptItem::UserMessage` in the active thread (`WO-013`).
    pub fn ensure_user_message(
        &mut self,
        thread_id: &str,
        item_id: &str,
        raw_content: &str,
        cx: &mut App,
    ) -> Entity<TextViewState> {
        if self.active_thread_id.as_deref() != Some(thread_id) {
            self.entries.clear();
            self.active_thread_id = Some(thread_id.to_string());
        }

        if let Some(entry) = self.entries.get_mut(item_id) {
            if entry.raw_content == raw_content && !entry.is_streaming && entry.user_markdown.is_some()
            {
                return entry.state.clone();
            }
            let next_user_md = format_user_message_markdown(raw_content);
            let display_changed = next_user_md.display != entry.display_text();
            let next_display = next_user_md.display.clone();
            entry.raw_content = raw_content.to_string();
            entry.is_streaming = false;
            entry.linkified = AnchorLinkifiedMarkdown::unchanged("");
            entry.user_markdown = Some(next_user_md);
            if display_changed {
                entry.applied_highlight_sig.clear();
                entry.state.update(cx, |tv, cx| {
                    tv.set_text(&next_display, cx);
                });
            }
            return entry.state.clone();
        }

        let user_md = format_user_message_markdown(raw_content);
        let initial_display = user_md.display.clone();
        let state = cx.new(|cx| {
            TextViewState::markdown(&initial_display, cx)
                .selectable(true)
                .hit_testable(true)
        });
        self.entries.insert(
            item_id.to_string(),
            CachedMessageTextView {
                state: state.clone(),
                raw_content: raw_content.to_string(),
                linkified: AnchorLinkifiedMarkdown::unchanged(""),
                user_markdown: Some(user_md),
                is_streaming: false,
                applied_highlight_sig: Vec::new(),
            },
        );
        state
    }

    /// Lazily creates or updates the `Entity<TextViewState>` for one message in the active thread.
    ///
    /// - Streaming appends call `TextViewState::push_str` (zero full rebuild).
    /// - Finalized assistant messages with valid `[#N]` anchors rewrite only prose anchor tokens
    ///   while keeping exact bidirectional byte-offset mapping for highlights and selections.
    /// - Existing `UserMessage` entries created via [`Self::ensure_user_message`] keep their
    ///   line-break-preserving formatting when touched by generic jump/reveal callers.
    pub fn ensure_message(
        &mut self,
        thread_id: &str,
        item_id: &str,
        raw_content: &str,
        is_streaming: bool,
        anchor_max_index: usize,
        cx: &mut App,
    ) -> Entity<TextViewState> {
        if self.active_thread_id.as_deref() != Some(thread_id) {
            self.entries.clear();
            self.active_thread_id = Some(thread_id.to_string());
        }

        if !is_streaming
            && anchor_max_index == 0
            && self
                .entries
                .get(item_id)
                .is_some_and(|entry| entry.user_markdown.is_some())
        {
            return self.ensure_user_message(thread_id, item_id, raw_content, cx);
        }

        let effective_anchor_max = if is_streaming { 0 } else { anchor_max_index };

        if let Some(entry) = self.entries.get_mut(item_id) {
            // Fast path: unchanged raw content and streaming/anchor status.
            if entry.user_markdown.is_none()
                && entry.raw_content == raw_content
                && entry.is_streaming == is_streaming
            {
                if effective_anchor_max == 0 && entry.linkified.edits.is_empty() {
                    return entry.state.clone();
                }
                let expected =
                    linkify_annotation_anchors_markdown(raw_content, item_id, effective_anchor_max);
                if expected.display == entry.linkified.display {
                    return entry.state.clone();
                }
                entry.linkified = expected;
                entry.applied_highlight_sig.clear();
                let next_display = entry.linkified.display.clone();
                entry.state.update(cx, |tv, cx| {
                    tv.set_text(&next_display, cx);
                });
                return entry.state.clone();
            }

            // Streaming append fast path: extend incrementally via `push_str`, except when a
            // streaming GFM table receives a newline delta (`WO-015`).
            if is_streaming
                && entry.user_markdown.is_none()
                && entry.linkified.edits.is_empty()
                && !entry.raw_content.is_empty()
                && let Some(delta) = raw_content.strip_prefix(entry.raw_content.as_str())
            {
                entry.raw_content.push_str(delta);
                entry.linkified.display.push_str(delta);
                entry.is_streaming = true;
                if should_reparse_streaming_markdown_table(&entry.linkified.display, delta) {
                    let next_display = entry.linkified.display.clone();
                    entry.state.update(cx, |tv, cx| {
                        force_full_reparse_text_view(tv, &next_display, cx);
                    });
                } else {
                    entry.state.update(cx, |tv, cx| {
                        tv.push_str(delta, cx);
                    });
                }
                return entry.state.clone();
            }

            // Full update (e.g., stream finished and anchors became eligible, or text replaced).
            // When finalizing a streamed message that may contain a Markdown table (`WO-015`),
            // force one authoritative full reparse even if `display_changed == false`.
            let was_streaming = entry.is_streaming;
            let next_linkified =
                linkify_annotation_anchors_markdown(raw_content, item_id, effective_anchor_max);
            let display_changed = next_linkified.display != entry.display_text();
            let force_table_reparse = was_streaming
                && !is_streaming
                && may_contain_markdown_table(&next_linkified.display);
            entry.raw_content = raw_content.to_string();
            entry.is_streaming = is_streaming;
            entry.user_markdown = None;
            entry.linkified = next_linkified;
            if display_changed || force_table_reparse {
                entry.applied_highlight_sig.clear();
                let next_display = entry.linkified.display.clone();
                entry.state.update(cx, |tv, cx| {
                    if force_table_reparse {
                        force_full_reparse_text_view(tv, &next_display, cx);
                    } else {
                        tv.set_text(&next_display, cx);
                    }
                });
            }
            return entry.state.clone();
        }

        let linkified =
            linkify_annotation_anchors_markdown(raw_content, item_id, effective_anchor_max);
        let initial_display = linkified.display.clone();
        let state = cx.new(|cx| {
            TextViewState::markdown(&initial_display, cx)
                .selectable(true)
                .hit_testable(true)
        });
        self.entries.insert(
            item_id.to_string(),
            CachedMessageTextView {
                state: state.clone(),
                raw_content: raw_content.to_string(),
                linkified,
                user_markdown: None,
                is_streaming,
                applied_highlight_sig: Vec::new(),
            },
        );
        state
    }

    /// Synchronizes persistent `RangeHighlight` overlays across all cached `TextViewState` entries
    /// for unsent draft annotations, submitted thread annotations, and an optional active search
    /// jump match highlight (`V3-11` / `V3-16`).
    pub fn sync_range_highlights(
        &mut self,
        thread: &ThreadSummary,
        draft_annotations: &[DraftAnnotation],
        focused_annotation_id: Option<&str>,
        search_highlight: Option<(&str, Range<usize>)>,
        theme: &GpuiTheme,
        cx: &mut App,
    ) {
        if self.active_thread_id.as_deref() != Some(thread.id.as_str()) {
            return;
        }

        // Collect desired source highlights keyed by target_item_id: (source_start, source_end, kind).
        // kind: 0 = submitted, 1 = draft, 2 = focused annotation jump, 3 = full-text search jump.
        type PendingHighlight = (Range<usize>, u8, Hsla);
        let mut by_item: HashMap<&str, Vec<PendingHighlight>> = HashMap::new();

        for item in &thread.transcript {
            if let TranscriptItem::UserMessage { annotations, .. } = item {
                for ann in annotations {
                    let is_focused = focused_annotation_id == Some(ann.id.as_str());
                    let (kind, color) = if is_focused {
                        (2, theme.annotation_focused_highlight())
                    } else {
                        (0, theme.annotation_submitted_highlight())
                    };
                    for (tid, range) in ann.all_spans() {
                        if range.start < range.end {
                            by_item.entry(tid).or_default().push((range, kind, color));
                        }
                    }
                }
            }
        }

        for ann in draft_annotations {
            let is_focused = focused_annotation_id == Some(ann.id.as_str());
            let (kind, color) = if is_focused {
                (2, theme.annotation_focused_highlight())
            } else {
                (1, theme.annotation_draft_highlight())
            };
            for (tid, range) in ann.all_spans() {
                if range.start < range.end {
                    by_item.entry(tid).or_default().push((range, kind, color));
                }
            }
        }

        if let Some((target_item_id, range)) = search_highlight
            && range.start < range.end
        {
            by_item
                .entry(target_item_id)
                .or_default()
                .push((range, 3, theme.search_match_highlight()));
        }

        for (item_id, entry) in &mut self.entries {
            if entry.is_streaming {
                if !entry.applied_highlight_sig.is_empty() {
                    entry.applied_highlight_sig.clear();
                    entry.state.update(cx, |tv, cx| tv.clear_range_highlights(cx));
                }
                continue;
            }

            let desired = by_item.get(item_id.as_str());
            let next_sig: Vec<(usize, usize, u8)> = desired
                .map(|list| list.iter().map(|(r, k, _)| (r.start, r.end, *k)).collect())
                .unwrap_or_default();

            if next_sig == entry.applied_highlight_sig {
                continue;
            }

            if next_sig.is_empty() {
                entry.applied_highlight_sig.clear();
                entry.state.update(cx, |tv, cx| tv.clear_range_highlights(cx));
                continue;
            }

            let desired = desired.expect("non-empty signature implies desired list");
            let linkified = &entry.linkified;
            let user_markdown = entry.user_markdown.as_ref();
            let applied = entry.state.update(cx, |tv, cx| {
                let rendered = tv.rendered_text();
                let mut highlights = Vec::with_capacity(desired.len());
                for (raw_range, _kind, color) in desired {
                    let display_range = match user_markdown {
                        Some(umd) => umd.raw_to_display_range(raw_range.clone()),
                        None => linkified.raw_to_display_range(raw_range.clone()),
                    };
                    if let Some(rendered_range) = rendered.range_for_source(display_range) {
                        highlights.push(RangeHighlight::new(rendered_range, *color));
                    }
                }
                if highlights.is_empty() {
                    tv.clear_range_highlights(cx);
                    false
                } else {
                    tv.set_range_highlights(highlights, cx).is_ok()
                }
            });

            if applied {
                entry.applied_highlight_sig = next_sig;
            } else {
                entry.applied_highlight_sig.clear();
            }
        }
    }

    /// Calls `TextViewState::reveal_range` on `item_id` for the given raw Markdown source range.
    pub fn reveal_source_range(
        &self,
        item_id: &str,
        raw_source_range: Range<usize>,
        cx: &mut App,
    ) -> bool {
        let Some(entry) = self.entries.get(item_id) else {
            return false;
        };
        let display_range = entry.raw_to_display_range(raw_source_range);
        entry.state.update(cx, |tv, cx| {
            let rendered = tv.rendered_text();
            if let Some(rendered_range) = rendered.range_for_source(display_range) {
                tv.reveal_range(rendered_range, cx).is_ok()
            } else if !rendered.is_empty() {
                tv.reveal_range(0..0, cx).is_ok()
            } else {
                false
            }
        })
    }

    /// Inspects the current window-level `TextSelection` across cached `TextViewState`s in
    /// document order and returns an [`AnnotatableSelection`] if and only if:
    /// - A non-empty selection exists and pointer dragging has settled (`!is_selecting()`);
    /// - Every participating message is finalized (`!is_streaming`);
    /// - At least one participating message exposes a valid `selected_source_range()`.
    pub fn inspect_annotatable_selection(
        &self,
        thread: &ThreadSummary,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnnotatableSelection> {
        if self.active_thread_id.as_deref() != Some(thread.id.as_str()) {
            return None;
        }
        if !TextSelection::has_selection(window, cx) {
            return None;
        }

        // Wait until the drag gesture ends before showing the floating button.
        if self.entries.values().any(|e| e.state.read(cx).is_selecting()) {
            return None;
        }

        let mut selected_spans: Vec<(String, Range<usize>, Option<Bounds<Pixels>>)> = Vec::new();
        let mut fallback_quotes: Vec<String> = Vec::new();

        for item in &thread.transcript {
            let (item_id, is_streaming) = match item {
                TranscriptItem::AssistantMessage {
                    id, is_streaming, ..
                } => (id.as_str(), *is_streaming),
                TranscriptItem::UserMessage { id, .. } => (id.as_str(), false),
                _ => continue,
            };

            let Some(entry) = self.entries.get(item_id) else {
                continue;
            };
            let tv = entry.state.read(cx);
            let Some(display_range) = tv.selected_source_range() else {
                continue;
            };
            let selected_piece = tv.selected_text();
            if selected_piece.trim().is_empty() {
                continue;
            }

            // Hard V3-11 rule: NEVER allow annotating a streaming (unfinished) reply.
            if is_streaming || entry.is_streaming {
                return None;
            }

            let caret_bounds = tv
                .bounds_for_source_offset(display_range.end, CaretAffinity::Upstream)
                .or_else(|| {
                    tv.bounds_for_source_offset(display_range.start, CaretAffinity::Downstream)
                })
                .or_else(|| {
                    let b = tv.bounds();
                    (!b.is_empty()).then_some(b)
                });
            let raw_range = entry.display_to_raw_range(display_range);
            if raw_range.start >= raw_range.end {
                continue;
            }
            selected_spans.push((item_id.to_string(), raw_range, caret_bounds));
            fallback_quotes.push(selected_piece);
        }

        if selected_spans.is_empty() {
            return None;
        }

        let window_quote = TextSelection::selected_text(window, cx);
        let quote = if !window_quote.trim().is_empty() {
            window_quote.trim().to_string()
        } else {
            fallback_quotes.join("\n").trim().to_string()
        };
        if quote.is_empty() {
            return None;
        }

        let anchor_bounds = selected_spans
            .iter()
            .rev()
            .find_map(|(_, _, b)| *b)
            .or_else(|| selected_spans.first().and_then(|(_, _, b)| *b))?;
        let anchor_point = point(anchor_bounds.origin.x, anchor_bounds.origin.y);

        let mut iter = selected_spans.into_iter();
        let (target_item_id, source_range, _) = iter.next()?;
        let extra_ranges = iter
            .map(|(tid, range, _)| AnnotationSourceSpan {
                target_item_id: tid,
                source_start: range.start,
                source_end: range.end,
            })
            .collect();

        Some(AnnotatableSelection {
            target_item_id,
            source_range,
            extra_ranges,
            quote,
            anchor_point,
        })
    }
}

fn compact_inline_quote(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let short: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

/// Renders the compact inline selection note trigger positioned near the active
/// text selection. Clicking swaps seamlessly in-place to the live single-line note input bubble
/// without stealing `Ctrl+C` focus before the user opts to annotate (`WO-050` AC-2).
pub fn render_floating_annotate_button(
    theme: &GpuiTheme,
    selection: &AnnotatableSelection,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const PILL_H: f32 = 38.0;
    const PILL_MAX_W: f32 = 280.0;
    let max_w = (viewport_width - 24.0).clamp(180.0, PILL_MAX_W);
    let x = f32::from(selection.anchor_point.x)
        .clamp(12.0, (viewport_width - max_w - 12.0).max(12.0));
    let raw_y = f32::from(selection.anchor_point.y) - PILL_H - 10.0;
    let y = if raw_y >= 56.0 {
        raw_y
    } else {
        (f32::from(selection.anchor_point.y) + 24.0)
            .clamp(56.0, (viewport_height - PILL_H - 12.0).max(56.0))
    };
    let quote_preview = compact_inline_quote(&selection.quote, 14);
    let captured = selection.clone();

    div()
        .id("floating-add-annotation-btn")
        .absolute()
        .occlude()
        .left(px(x))
        .top(px(y))
        .h(px(PILL_H))
        .max_w(px(max_w))
        .pl(px(10.))
        .pr(px(8.))
        .rounded(px(10.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .cursor_pointer()
        .hover(|s| s.bg(theme.hover).border_color(theme.brand.opacity(0.45)))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        // Prevent TextSelectionLayer from clearing the active selection on mouse-down.
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            GlobalState::suppress_text_selection(cx);
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.open_annotation_popover_from_selection(captured.clone(), window, cx);
        }))
        .child(
            svg()
                .path(IconName::MessageSquare.path())
                .size(px(14.))
                .flex_shrink_0()
                .text_color(theme.brand),
        )
        .when(!quote_preview.is_empty(), |row| {
            row.child(
                div()
                    .max_w(px(108.))
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .truncate()
                    .child(quote_preview),
            )
            .child(div().w(px(1.)).h(px(16.)).bg(theme.line_strong).flex_shrink_0())
        })
        .child(
            div()
                .text_size(theme.fonts.caption())
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .flex_shrink_0()
                .child("写批注…"),
        )
        .child(
            div()
                .h(px(24.))
                .px(px(6.))
                .rounded(theme.r_control)
                .bg(theme.accent_soft)
                .flex()
                .items_center()
                .flex_shrink_0()
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.accent_ink)
                        .child("↵"),
                ),
        )
        .keep_text_selection("keep-floating-add-annotation-btn")
}

/// Renders the compact single-line inline annotation input bubble anchored
/// directly near the selected passage (or clicked composer capsule). Supports `Enter` to save
/// and `Esc` / click-outside to cancel with zero modal chrome (`WO-050` AC-2).
pub fn render_annotation_popover(
    theme: &GpuiTheme,
    popover: &PendingAnnotationPopover,
    input: &Entity<InputState>,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const POP_H: f32 = 38.0;
    let pop_w = (viewport_width - 24.0).clamp(280.0, 450.0);
    let x = f32::from(popover.anchor_point.x)
        .clamp(12.0, (viewport_width - pop_w - 12.0).max(12.0));
    let raw_y = f32::from(popover.anchor_point.y) - POP_H - 10.0;
    let y = if raw_y >= 56.0 {
        raw_y
    } else {
        (f32::from(popover.anchor_point.y) + 24.0)
            .clamp(56.0, (viewport_height - POP_H - 12.0).max(56.0))
    };

    let quote_preview = compact_inline_quote(&popover.quote, 18);
    let quote_tooltip = compact_inline_quote(&popover.quote, 120);
    let editing_id = popover.editing_annotation_id.clone();
    let can_confirm = !input.read(cx).value().trim().is_empty();

    div()
        .id("floating-annotation-popover")
        .absolute()
        .occlude()
        .left(px(x))
        .top(px(y))
        .w(px(pop_w))
        .h(px(POP_H))
        .pl(px(10.))
        .pr(px(7.))
        .rounded(px(10.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            GlobalState::suppress_text_selection(cx);
            cx.stop_propagation();
        })
        .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.cancel_annotation_popover(cx);
        }))
        .child(
            svg()
                .path(IconName::MessageSquare.path())
                .size(px(14.))
                .flex_shrink_0()
                .text_color(theme.brand),
        )
        .child({
            let tip = quote_tooltip.clone();
            if let Some(edit_id) = editing_id {
                div()
                    .id("btn-inline-annotation-quote-jump")
                    .max_w(px(112.))
                    .px(px(4.))
                    .h(px(24.))
                    .rounded(theme.r_chip)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover).text_color(theme.text))
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .tooltip(move |window, cx| {
                        Tooltip::new(format!("定位原文 · {tip}")).build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.jump_to_draft_annotation_by_id(&edit_id, cx);
                    }))
                    .child(
                        div()
                            .min_w(px(0.))
                            .text_size(theme.fonts.caption())
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(quote_preview),
                    )
                    .into_any_element()
            } else {
                div()
                    .id("inline-annotation-quote-preview")
                    .max_w(px(112.))
                    .flex_shrink_0()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(
                        div()
                            .min_w(px(0.))
                            .text_size(theme.fonts.caption())
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(quote_preview),
                    )
                    .into_any_element()
            }
        })
        .child(div().w(px(1.)).h(px(18.)).bg(theme.line_strong).flex_shrink_0())
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .px(px(4.))
                .text_size(px(theme.typo.ui_size))
                .text_color(theme.text)
                .child(
                    Input::new(input)
                        .appearance(false)
                        .bordered(false)
                        .text_size(px(theme.typo.ui_size)),
                ),
        )
        .child(
            div()
                .id("btn-confirm-annotation-popover")
                .h(px(26.))
                .px(px(8.))
                .rounded(theme.r_control)
                .flex_shrink_0()
                .bg(if can_confirm {
                    theme.accent_soft
                } else {
                    theme.inset
                })
                .border_1()
                .border_color(if can_confirm {
                    theme.brand.opacity(0.32)
                } else {
                    theme.line
                })
                .tooltip(|window, cx| Tooltip::new("Enter 保存").build(window, cx))
                .when(can_confirm, |btn| {
                    btn.cursor_pointer()
                        .hover(|s| s.bg(theme.brand.opacity(0.24)))
                })
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    if can_confirm {
                        this.confirm_annotation_popover(window, cx);
                    }
                }))
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(if can_confirm {
                            theme.accent_ink
                        } else {
                            theme.text_ghost
                        })
                        .child("↵"),
                ),
        )
        .child(
            div()
                .id("btn-cancel-annotation-popover")
                .h(px(26.))
                .px(px(6.))
                .rounded(theme.r_control)
                .flex_shrink_0()
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover).text_color(theme.text))
                .tooltip(|window, cx| Tooltip::new("Esc 取消").build(window, cx))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.cancel_annotation_popover(cx);
                }))
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .child("Esc"),
                ),
        )
        .keep_text_selection("keep-floating-annotation-popover")
}

/// Renders compact clickable anchor jump pills (e.g. `↩ #1`, `↩ #2`) under an assistant reply
/// whenever the reply actually cited matching annotation indices.
///
/// When the model (e.g. a smaller Pi model) omitted anchors, callers skip rendering this strip
/// altogether so normal Markdown reading stays completely clean and unaffected.
pub fn render_anchor_jump_pills(
    theme: &GpuiTheme,
    assistant_item_id: &str,
    referenced_indices: &[usize],
    annotations: &[DraftAnnotation],
    shell: gpui::WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!(
            "anchor-pills-{assistant_item_id}"
        )))
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.))
        .children(referenced_indices.iter().filter_map(|&num| {
            let ann = annotations.get(num.checked_sub(1)?)?;
            let preview = ann.compact_quote(16);
            let label = if preview.is_empty() {
                format!("↩ #{num}")
            } else {
                format!("↩ #{num} · {preview}")
            };
            let target_assistant_id = assistant_item_id.to_string();
            let shell = shell.clone();
            Some(
                div()
                    .id(SharedString::from(format!(
                        "btn-anchor-jump-{assistant_item_id}-{num}"
                    )))
                    .h(px(26.))
                    .px(px(7.))
                    .rounded(theme.r_chip)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .flex()
                    .items_center()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        GlobalState::suppress_text_selection(cx);
                        cx.stop_propagation();
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = shell.update(cx, |this, cx| {
                            this.jump_to_message_annotation_anchor(&target_assistant_id, num, cx);
                        });
                    })
                    .child(
                        div()
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(label),
                    ),
            )
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::FontConfig;
    use std::sync::{Arc, Mutex};
    use workbench_core::model::{HarnessKind, ThreadRunState, TurnMetrics};
    use workbench_core::theme::ThemeMode;

    #[test]
    fn wo039_stale_diff_survives_edit_roundtrip_and_requires_explicit_rebind() {
        let mut line = DiffAnchor {
            thread: "parent".into(),
            root: "D:/tree|2".into(),
            path: "src/文件%7C.rs".into(),
            base: "abc".into(),
            group: GitGroup::Staged,
            old: true,
            number: 409,
            original: "    old\n".into(),
            stale: false,
        };
        let mut ann = line.annotation("a".into(), "check".into());
        assert_eq!(DiffAnchor::decode(&ann), Some(line.clone()));
        line.mark_stale(&mut ann);
        ann.note = "edited".into();
        assert!(has_stale_annotations(std::slice::from_ref(&ann)));
        assert!(DiffAnchor::decode(&ann).unwrap().stale);
        line.original = "new".into();
        line.rebind(&mut ann);
        let updated = DiffAnchor::decode(&ann).unwrap();
        assert!(!updated.stale);
        assert_eq!(updated.original, "new");
        assert_eq!(ann.note, "edited");
        assert!(!has_stale_annotations(&[DraftAnnotation::new(
            "b",
            "msg",
            0..1,
            "x",
            "y"
        )]));
    }

    #[test]
    fn wo039_external_edit_then_rebind_or_remove() {
        use std::{fs, process::Command};
        let dir = std::env::temp_dir().join(format!(
            "wo039-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&dir)
                .status()
                .unwrap()
                .success()
        );
        let root = dir.to_str().unwrap();
        let file = dir.join("text.txt");
        fs::write(&file, "one\ntwo\n").unwrap();
        let mut anchor = DiffAnchor {
            thread: "parent".into(),
            root: root.into(),
            path: "text.txt".into(),
            base: git_base(root).unwrap(),
            group: GitGroup::Untracked,
            old: false,
            number: 2,
            original: "two".into(),
            stale: false,
        };
        let mut draft = vec![anchor.annotation("a".into(), "note".into())];
        assert!(!has_stale_annotations(&draft));
        fs::write(&file, "one\nchanged\n").unwrap();
        assert!(has_stale_annotations(&draft));
        anchor.mark_stale(&mut draft[0]);
        draft[0].note = "edited".into();
        fs::write(&file, "one\ntwo\n").unwrap();
        assert!(has_stale_annotations(&draft));
        anchor.current().unwrap().rebind(&mut draft[0]);
        assert!(!has_stale_annotations(&draft));
        fs::remove_file(&file).unwrap();
        assert!(has_stale_annotations(&draft));
        draft.clear();
        assert!(!has_stale_annotations(&draft));
        fs::remove_dir_all(dir).unwrap();
    }

    fn sample_thread(id: &str, items: Vec<TranscriptItem>) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            workspace_id: "ws-1".into(),
            title: format!("Thread {id}"),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 1000,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: items,
            archived_history_pages: Vec::new(),
            total_transcript_items: 2,
            earliest_loaded_seq: Some(1),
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
        }
    }

    #[test]
    fn v3_11_text_view_cache_reuses_entity_on_stream_push_str_and_evicts_all_on_thread_switch() {
        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let theme = GpuiTheme::new(ThemeMode::Light, FontConfig::detect(cx));
            let mut cache = TranscriptTextViewCache::default();

            // 1. Streaming assistant message: create once and append incrementally via `push_str`.
            let tv_stream = cache.ensure_message("thr-a", "msg-a-1", "第一段正文", true, 0, cx);
            let initial_entity_id = tv_stream.entity_id();

            assert!(cache.push_stream_delta("msg-a-1", "\n\n```rust\nfn main() {}\n```", cx));
            let tv_after_delta = cache.ensure_message(
                "thr-a",
                "msg-a-1",
                "第一段正文\n\n```rust\nfn main() {}\n```\n\n- 列表项一",
                true,
                0,
                cx,
            );
            assert_eq!(
                tv_after_delta.entity_id(),
                initial_entity_id,
                "streaming append must reuse the same Entity<TextViewState> via push_str"
            );

            // 2. Finalize message + add an assistant reply with `[#1]` anchor and a Pi weak-model reply without anchors.
            let final_md = "第一段正文\n\n```rust\nfn main() {}\n```\n\n- 列表项一";
            let _ = cache.ensure_message("thr-a", "msg-a-1", final_md, false, 0, cx);
            let _ = cache.ensure_message(
                "thr-a",
                "msg-a-2",
                "针对 [#1] 建议补充边界测试。",
                false,
                1,
                cx,
            );
            let _ = cache.ensure_message(
                "thr-a",
                "msg-pi-weak",
                "普通 Markdown 回复，未包含编号锚点。",
                false,
                1,
                cx,
            );
            assert_eq!(cache.len(), 3);
            assert_eq!(
                cache
                    .get("msg-a-2")
                    .expect("cached anchored reply")
                    .linkified
                    .referenced_indices,
                vec![1]
            );
            assert!(
                cache
                    .get("msg-pi-weak")
                    .expect("cached weak reply")
                    .linkified
                    .referenced_indices
                    .is_empty(),
                "weak-model reply without anchors must degrade cleanly with zero edits"
            );

            // 3. Persistent range highlight + reveal_range on finalized message.
            let ann = DraftAnnotation::new(
                "ann-ui-1",
                "msg-a-1",
                0.."第一段正文".len(),
                "第一段正文",
                "请补充说明",
            );
            let thread_a = sample_thread(
                "thr-a",
                vec![
                    TranscriptItem::assistant("msg-a-1", final_md, "10:00", false),
                    TranscriptItem::assistant("msg-a-2", "针对 [#1] 建议补充边界测试。", "10:01", false),
                ],
            );
            cache.sync_range_highlights(
                &thread_a,
                std::slice::from_ref(&ann),
                Some("ann-ui-1"),
                None,
                &theme,
                cx,
            );
            assert_eq!(
                cache
                    .get("msg-a-1")
                    .expect("cached msg-a-1")
                    .applied_highlight_sig
                    .len(),
                1
            );
            assert!(cache.reveal_source_range("msg-a-1", ann.primary_range(), cx));

            // 4. Thread switch MUST synchronously evict every cached `Entity<TextViewState>`.
            let evicted = cache.evict_for_thread_switch(Some("thr-b".into()));
            assert_eq!(evicted, 3);
            assert!(cache.is_empty());
            assert_eq!(cache.len(), 0);

            // 5. V3-17 right-panel `syntect` highlighter, Artifact annotation reuse, and preview cache eviction.
            crate::right_panel::files::verify_v3_17_headless_preview_and_cache_eviction(cx);

            // 6. V3-11 `ElementExt::keep_text_selection` compiles & attaches cleanly onto GPUI containers
            //    without panicking in headless context.
            use gpui_base::ElementExt as _;
            let _keep_btn = div()
                .id("probe-keep-btn")
                .child("添加批注")
                .keep_text_selection("keep-floating-add-annotation-btn");
            let _keep_pop = div()
                .id("probe-keep-popover")
                .child("批注框")
                .keep_text_selection("keep-floating-annotation-popover");

            // 7. WO-013: UserMessage line-break preservation, blank lines, CRLF, fenced code blocks,
            //    plain copy without trailing spaces, and annotation highlight/reveal alignment.
            verify_wo_013_user_message_linebreaks_headless(&theme, cx);

            // 8. WO-015: Long Markdown table streaming across fragmented chunks + finalization.
            verify_wo_015_markdown_table_streaming_headless(cx);

            // 9. WO-013: Inline table rendering style + TableLightbox headless lifecycle.
            crate::thread::table::verify_wo_013_table_parsing_and_lightbox_headless(&theme, cx);

            *verified_flag.lock().unwrap() = true;
            cx.quit();
        });

        assert!(*verified.lock().unwrap(), "headless GPUI verification must execute");
    }

    fn verify_wo_013_user_message_linebreaks_headless(theme: &GpuiTheme, cx: &mut App) {
        let mut cache = TranscriptTextViewCache::default();

        // Single newline (exact bug repro: Latin -> CJK soft break must NOT collapse into space).
        let raw_single = "feat\n需要在设置中支持每个harness设置默认模型";
        let tv_single = cache.ensure_user_message("thr-wo013", "user-1", raw_single, cx);
        let rendered_single = tv_single.read(cx).rendered_text();
        assert_eq!(
            rendered_single.as_str(),
            "feat\n需要在设置中支持每个harness设置默认模型\n",
            "single newline in UserMessage must render as a real line break without trailing spaces"
        );
        // Generic `ensure_message` (used by jump/search helpers) must NOT clobber cached UserMessage formatting.
        let tv_after_generic =
            cache.ensure_message("thr-wo013", "user-1", raw_single, false, 0, cx);
        assert_eq!(tv_after_generic.entity_id(), tv_single.entity_id());
        assert_eq!(
            tv_after_generic.read(cx).rendered_text().as_str(),
            "feat\n需要在设置中支持每个harness设置默认模型\n"
        );

        // CJK-to-CJK single newline must NOT be joined with zero space by gpui-base's join_soft_breaks.
        let raw_cjk = "第一行中文\n第二行中文\n第三行中文";
        let tv_cjk = cache.ensure_user_message("thr-wo013", "user-cjk", raw_cjk, cx);
        assert_eq!(
            tv_cjk.read(cx).rendered_text().as_str(),
            "第一行中文\n第二行中文\n第三行中文\n"
        );

        // Single & multiple blank lines must preserve exact newline counts without `&nbsp;` or spaces.
        let raw_blanks = "第一段\n\n第二段\n\n\n第三段";
        let tv_blanks = cache.ensure_user_message("thr-wo013", "user-blanks", raw_blanks, cx);
        assert_eq!(
            tv_blanks.read(cx).rendered_text().as_str(),
            "第一段\n\n第二段\n\n\n第三段\n"
        );

        // CRLF normalization must not leave `\r` or collapse line breaks.
        let raw_crlf = "feat\r\n第二行\r\n\r\n第三行";
        let tv_crlf = cache.ensure_user_message("thr-wo013", "user-crlf", raw_crlf, cx);
        assert_eq!(
            tv_crlf.read(cx).rendered_text().as_str(),
            "feat\n第二行\n\n第三行\n"
        );

        // Fenced code blocks must keep internal line breaks verbatim without extra trailing spaces.
        let raw_code = "说明\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n结束";
        let tv_code = cache.ensure_user_message("thr-wo013", "user-code", raw_code, cx);
        assert_eq!(
            tv_code.read(cx).rendered_text().as_str(),
            "说明\nfn main() {\n    println!(\"hi\");\n}\n结束\n"
        );

        // Annotation range highlight + reveal on a multi-line UserMessage (mapping raw -> display).
        let target_phrase = "第三行";
        let phrase_start = raw_crlf.find(target_phrase).expect("phrase present");
        let phrase_range = phrase_start..phrase_start + target_phrase.len();
        let ann = DraftAnnotation::new(
            "ann-user-wo013",
            "user-crlf",
            phrase_range.clone(),
            target_phrase,
            "检查第三行",
        );
        let thread = sample_thread(
            "thr-wo013",
            vec![TranscriptItem::user("user-crlf", raw_crlf, "10:00")],
        );
        cache.sync_range_highlights(
            &thread,
            std::slice::from_ref(&ann),
            Some("ann-user-wo013"),
            None,
            theme,
            cx,
        );
        assert_eq!(
            cache
                .get("user-crlf")
                .expect("cached user-crlf")
                .applied_highlight_sig
                .len(),
            1,
            "highlight on line after CRLF and blank line must map and apply cleanly"
        );
        assert!(cache.reveal_source_range("user-crlf", phrase_range, cx));

        // Select-all plain copy must produce exact clean lines with zero injected trailing spaces or `<br>`.
        tv_single.update(cx, |tv, cx| tv.select_all(cx));
        assert_eq!(
            tv_single.read(cx).selected_text(),
            "feat\n需要在设置中支持每个harness设置默认模型\n"
        );
        tv_blanks.update(cx, |tv, cx| tv.select_all(cx));
        assert_eq!(
            tv_blanks.read(cx).selected_text(),
            "第一段\n\n第二段\n\n\n第三段\n"
        );
    }

    fn verify_wo_015_markdown_table_streaming_headless(cx: &mut App) {
        let mut cache = TranscriptTextViewCache::default();

        // 1. Repro Figure 1: long 14-row GFM table (WO-001..WO-014) streamed across awkward
        //    mid-row chunk boundaries (including mid-row 4 `WO-004` split) and finalized with
        //    identical display text (`display_changed == false`).
        let chunks = [
            "已完成工单总览如下：\n\n| 工单 | 核心改动 | 审查 | 状态 |\n",
            "| --- | --- | --- |",
            " --- |\n| WO-001 | 默认模型配置 | R-1 approve | 已合并 |\n",
            "| WO-002 | 窗口最小尺寸约束 | R-1 approve | 已合并 |\n| WO-003 | 工具执行摘要折叠 | R-1 approve | 已合并 |\n",
            "| WO-004 | 将每个工具拆分",
            "为独立卡片 | R-2 approve | 已合并 |\n",
            "| WO-005 | 流式日志虚拟化 | R-1 approve | 已合并 |\n| WO-006 | 搜索高亮定位 | R-1 approve | 已合并 |\n",
            "| WO-007 | 侧栏项目排序 | R-1 approve | 已合并 |\n| WO-008 | 终端输出复制 | R-1 approve | 已合并 |\n",
            "| WO-009 | 会话恢复兜底 | R-1 approve | 已合并 |\n| WO-010 | 右栏预览缓存 | R-1 approve | 已合并 |\n",
            "| WO-011 | 主题切换平滑过渡 | R-1 approve | 已合并 |\n| WO-012 | 默认思考档位继承 | R-1 approve | 已合并 |\n",
            "| WO-013 | 用户消息保留换行 | R-1 approve | 已合并 |\n",
            "| WO-014 | 任务运行中会话排队模式 | R-1 approve | 已合并 |",
        ];
        let full_table_md: String = chunks.concat();
        assert!(
            full_table_md.len() <= TEXT_VIEW_SYNC_REPLACE_LIMIT,
            "repro table fixture should exercise synchronous full reparse"
        );

        let reference_tv = cx.new(|cx| TextViewState::markdown(&full_table_md, cx));
        let expected_rendered = reference_tv.read(cx).rendered_text().as_str().to_string();
        assert!(
            !expected_rendered.contains('|'),
            "reference parsed GFM table must not leak raw pipe delimiters into rendered text"
        );
        assert!(expected_rendered.contains("WO-004"));
        assert!(expected_rendered.contains("将每个工具拆分为独立卡片"));
        assert!(expected_rendered.contains("WO-014"));

        // Start streaming with chunk 0.
        let mut accumulated = chunks[0].to_string();
        let tv = cache.ensure_message("thr-wo015", "msg-table", &accumulated, true, 0, cx);
        let initial_entity_id = tv.entity_id();

        // Stream chunks 1..=9 via `push_stream_delta`.
        for chunk in &chunks[1..=9] {
            accumulated.push_str(chunk);
            assert!(cache.push_stream_delta("msg-table", chunk, cx));
        }

        // Mid-stream check right after row 4..12 newline deltas: row 4 must already be intact in
        // the parsed table with zero raw `|` delimiters leaked as plain paragraph text.
        let mid_rendered = tv.read(cx).rendered_text().as_str().to_string();
        assert!(
            !mid_rendered.contains('|'),
            "mid-stream table refresh must prevent row 4..12 from fracturing into raw pipe text: {mid_rendered:?}"
        );
        assert!(mid_rendered.contains("WO-004"));
        assert!(mid_rendered.contains("将每个工具拆分为独立卡片"));
        assert!(mid_rendered.contains("WO-012"));

        // Feed chunk 10 (contains `\n`) through `ensure_message`'s streaming append branch.
        accumulated.push_str(chunks[10]);
        let tv_streaming =
            cache.ensure_message("thr-wo015", "msg-table", &accumulated, true, 0, cx);
        assert_eq!(
            tv_streaming.entity_id(),
            initial_entity_id,
            "streaming table refresh must reuse the cached Entity<TextViewState>"
        );
        assert!(
            tv_streaming
                .read(cx)
                .rendered_text()
                .as_str()
                .contains("WO-013"),
            "ensure_message streaming newline branch must refresh GFM table synchronously"
        );

        // Feed final row `WO-014` without trailing newline (keeps `push_str` path during streaming).
        accumulated.push_str(chunks[11]);
        assert!(cache.push_stream_delta("msg-table", chunks[11], cx));
        assert_eq!(accumulated, full_table_md);

        // Finalize (`is_streaming: true -> false`) with identical display text (`display_changed == false`):
        // must still force an authoritative full reparse so the final row `WO-014` and full table
        // match the fresh reference parse byte-for-byte.
        let tv_final =
            cache.ensure_message("thr-wo015", "msg-table", &full_table_md, false, 0, cx);
        assert_eq!(
            tv_final.entity_id(),
            initial_entity_id,
            "finalizing streamed table must reuse the same Entity<TextViewState>"
        );
        assert_eq!(
            tv_final.read(cx).rendered_text().as_str(),
            expected_rendered.as_str(),
            "finalized streamed table must match fresh full parse without truncated rows or raw pipes"
        );
        let wo014_start = full_table_md.find("WO-014").expect("WO-014 present");
        assert!(
            cache.reveal_source_range("msg-table", wo014_start..wo014_start + "WO-014".len(), cx),
            "source range on the last streamed table row must resolve cleanly after finalization"
        );

        // 2. Pipe-less-edge GFM table where a chunk lands right after `\n` before the row's first `|`
        //    (temporarily closing the table into a trailing Paragraph during streaming), then completes.
        let no_outer_chunks = [
            "工单 | 说明 | 状态\n--- | --- | ---\nWO-001 | 初始化 | 已合并\nWO-002 | 样式 | 已合并\n",
            "WO-003 | 折叠 | 已合并\nWO-004",
            " | 拆分为独立卡片 | 已合并\nWO-005 | 流式修复 | 已合并",
        ];
        let full_no_outer: String = no_outer_chunks.concat();
        let ref_no_outer = cx.new(|cx| TextViewState::markdown(&full_no_outer, cx));
        let expected_no_outer = ref_no_outer.read(cx).rendered_text().as_str().to_string();
        assert!(!expected_no_outer.contains('|'));

        let tv_no_outer = cache.ensure_message(
            "thr-wo015",
            "msg-table-no-outer",
            no_outer_chunks[0],
            true,
            0,
            cx,
        );
        assert!(cache.push_stream_delta("msg-table-no-outer", no_outer_chunks[1], cx));
        assert!(cache.push_stream_delta("msg-table-no-outer", no_outer_chunks[2], cx));
        let tv_no_outer_final = cache.ensure_message(
            "thr-wo015",
            "msg-table-no-outer",
            &full_no_outer,
            false,
            0,
            cx,
        );
        assert_eq!(tv_no_outer_final.entity_id(), tv_no_outer.entity_id());
        assert_eq!(
            tv_no_outer_final.read(cx).rendered_text().as_str(),
            expected_no_outer.as_str(),
            "table split mid-row before first pipe must recover completely on newline refresh & finalization"
        );

        // 3. Large (`> 4 KiB`) table message must pivot via the non-blanking sentinel branch without
        //    clearing the already-rendered document while async replacement runs.
        let small_prefix = "| 编号 | 描述 |\n| --- | --- |\n| R-001 | 初始行 |\n";
        let tv_large = cache.ensure_message("thr-wo015", "msg-table-large", small_prefix, true, 0, cx);
        let before_large = tv_large.read(cx).rendered_text().as_str().to_string();
        assert!(before_large.contains("初始行"));
        let mut large_delta = String::new();
        for i in 2..=120 {
            large_delta.push_str(&format!(
                "| R-{i:03} | 这是一段用于超过四千字节同步替换阈值的长表格单元格内容 |\n"
            ));
        }
        let full_large = format!("{small_prefix}{large_delta}");
        assert!(full_large.len() > TEXT_VIEW_SYNC_REPLACE_LIMIT);
        assert!(cache.push_stream_delta("msg-table-large", &large_delta, cx));
        assert!(
            !tv_large.read(cx).rendered_text().as_str().is_empty(),
            "forcing full reparse above 4 KiB must not synchronously blank the currently painted document"
        );
        let tv_large_final =
            cache.ensure_message("thr-wo015", "msg-table-large", &full_large, false, 0, cx);
        assert_eq!(tv_large_final.entity_id(), tv_large.entity_id());
    }

    #[test]
    fn wo_013_format_user_message_preserves_single_newlines_and_reuses_trailing_spaces() {
        let formatted =
            format_user_message_markdown("feat\n需要在设置中支持每个harness设置默认模型");
        assert_eq!(
            formatted.display,
            "feat  \n需要在设置中支持每个harness设置默认模型"
        );

        // Single trailing space only adds one space; two+ trailing spaces add zero.
        assert_eq!(
            format_user_message_markdown("line1 \nline2").display,
            "line1  \nline2"
        );
        assert_eq!(
            format_user_message_markdown("line1  \nline2").display,
            "line1  \nline2"
        );
        assert_eq!(
            format_user_message_markdown("单行无换行").display,
            "单行无换行"
        );
        assert!(format_user_message_markdown("单行无换行").replacements.is_empty());
    }

    #[test]
    fn wo_013_format_user_message_preserves_single_and_multiple_blank_lines() {
        assert_eq!(
            format_user_message_markdown("第一段\n\n第二段").display,
            "第一段  \n<br>\n第二段"
        );
        assert_eq!(
            format_user_message_markdown("第一段\n\n\n第二段").display,
            "第一段  \n<br>\n<br>\n第二段"
        );
        assert_eq!(
            format_user_message_markdown("第一段\n   \n\t\n第二段").display,
            "第一段  \n<br>\n<br>\n第二段"
        );
        // Trailing backslash before blank line must NOT escape `<br>`.
        assert_eq!(
            format_user_message_markdown("C:\\Users\\demo\\\n\n下一段").display,
            "C:\\Users\\demo\\  \n<br>\n下一段"
        );
        // Trailing backslash before single newline must still break cleanly.
        assert_eq!(
            format_user_message_markdown("C:\\Users\\demo\\\n下一行").display,
            "C:\\Users\\demo\\  \n下一行"
        );
    }

    #[test]
    fn wo_013_format_user_message_normalizes_crlf_and_cr() {
        assert_eq!(
            format_user_message_markdown("feat\r\n第二行\r\n\r\n第三行").display,
            "feat  \n第二行  \n<br>\n第三行"
        );
        assert_eq!(
            format_user_message_markdown("a\rb\r\rc").display,
            "a  \nb  \n<br>\nc"
        );
        assert!(
            !format_user_message_markdown("```rust\r\nfn main() {}\r\n```")
                .display
                .contains('\r')
        );
    }

    #[test]
    fn wo_013_format_user_message_does_not_corrupt_code_blocks_or_inline_code() {
        let fenced_backticks = "请看代码：\n```rust\nfn main() {\n    let a = 1;\n\n    let b = 2;\n}\n```\n结束";
        assert_eq!(
            format_user_message_markdown(fenced_backticks).display,
            fenced_backticks,
            "fenced code block lines and internal blank lines must remain untouched"
        );

        let fenced_tildes = "~~~python\ndef f():\n    return 1\n~~~\n\n\n后续";
        assert_eq!(
            format_user_message_markdown(fenced_tildes).display,
            "~~~python\ndef f():\n    return 1\n~~~\n\n<br>后续"
        );

        // Unclosed fence must still protect all following code lines.
        let unclosed = "```sh\necho a\necho b";
        assert_eq!(format_user_message_markdown(unclosed).display, unclosed);

        // Indented code block after blank line must remain untouched.
        let indented = "示例：\n\n    let x = 1;\n    let y = 2;";
        assert_eq!(format_user_message_markdown(indented).display, indented);

        // Multi-line inline code span must NOT get injected trailing spaces inside backticks.
        let multiline_inline = "检查 `foo\nbar` 完成\n下一行";
        assert_eq!(
            format_user_message_markdown(multiline_inline).display,
            "检查 `foo\nbar` 完成  \n下一行"
        );

        // Unclosed single backtick is literal text and must NOT suppress subsequent line breaks.
        let stray_backtick = "这里有个反引号 `\n第二行仍然换行";
        assert_eq!(
            format_user_message_markdown(stray_backtick).display,
            "这里有个反引号 `  \n第二行仍然换行"
        );
    }

    #[test]
    fn wo_013_format_user_message_preserves_markdown_blocks_and_links() {
        // Lists: separate items keep `\n`, continuation line inside item gets hard break,
        // blank line after list terminates the list cleanly.
        let list_msg = "- 第一项\n  延续行\n- 第二项\n\n列表后的正文";
        assert_eq!(
            format_user_message_markdown(list_msg).display,
            "- 第一项  \n  延续行\n- 第二项\n\n列表后的正文"
        );

        // Blockquotes preserve single newlines inside quote, keep blank quote separator.
        let quote_msg = "> 引用第一行\n> 引用第二行\n>\n> 引用第二段";
        assert_eq!(
            format_user_message_markdown(quote_msg).display,
            "> 引用第一行  \n> 引用第二行\n>\n> 引用第二段"
        );

        // GFM table stays intact without trailing spaces injected onto rows.
        let table_msg = "| 列1 | 列2 |\n| --- | --- |\n| a | b |\n\n表后说明";
        assert_eq!(format_user_message_markdown(table_msg).display, table_msg);

        // Headings and URLs stay clean (trailing spaces terminate autolink cleanly).
        let heading_and_link = "# 标题\nhttps://example.com/path\n下一行";
        assert_eq!(
            format_user_message_markdown(heading_and_link).display,
            "# 标题\nhttps://example.com/path  \n下一行"
        );
    }

    #[test]
    fn wo_013_user_message_markdown_bidirectional_offset_mapping_roundtrips_utf8_and_crlf() {
        let raw = "feat\r\n需要在设置中支持默认模型\r\n\r\n第三段正文\n```rust\nlet x = 1;\n```\n尾部";
        let mapped = format_user_message_markdown(raw);

        for needle in [
            "feat",
            "需要在设置中支持默认模型",
            "第三段正文",
            "let x = 1;",
            "尾部",
        ] {
            let raw_start = raw.find(needle).expect("needle in raw");
            let raw_range = raw_start..raw_start + needle.len();
            let disp_range = mapped.raw_to_display_range(raw_range.clone());
            assert_eq!(
                &mapped.display[disp_range.clone()],
                needle,
                "raw_to_display_range must locate exact slice for {needle:?}"
            );
            assert_eq!(
                mapped.display_to_raw_range(disp_range, raw.len()),
                raw_range,
                "display_to_raw_range must round-trip exact raw range for {needle:?}"
            );
            assert_eq!(
                mapped.raw_to_display_offset(raw_start),
                mapped.display.find(needle).expect("needle in display")
            );
            assert_eq!(
                mapped.display_to_raw_offset(
                    mapped.display.find(needle).expect("needle in display"),
                    raw.len()
                ),
                raw_start
            );
        }
    }

    #[test]
    fn wo_015_gfm_table_detection_distinguishes_tables_from_ordinary_pipes_and_code() {
        // Positive GFM table forms (standard, alignment colons, no outer pipes, CRLF, blockquote).
        assert!(contains_gfm_table("| 工单 | 状态 |\n| --- | --- |\n| WO-001 | 完成 |"));
        assert!(contains_gfm_table("| 左 | 中 | 右 |\n| :--- | :---: | ---: |\n| a | b | c |"));
        assert!(contains_gfm_table("A | B\n--- | ---\n1 | 2"));
        assert!(contains_gfm_table("| A | B |\r\n| --- | --- |\r\n| 1 | 2 |"));
        assert!(contains_gfm_table("> | A | B |\n> | --- | --- |\n> | 1 | 2 |"));

        // Negative forms: prose, code with `||`/`-`, horizontal rule after pipe line, single line.
        assert!(!contains_gfm_table("普通多行正文\n第二行\n- 列表项"));
        assert!(!contains_gfm_table("```rust\nif a || b {\n    let x = y - 1;\n}\n```"));
        assert!(!contains_gfm_table("cmd1 | cmd2\n---"));
        assert!(!contains_gfm_table("| 单行无换行 | --- |"));

        // Streaming reparse gate: only fires when a GFM table receives a newline delta.
        let table_md = "| 工单 | 状态 |\n| --- | --- |\n| WO-001 | 完成 |\n";
        assert!(should_reparse_streaming_markdown_table(table_md, " | 完成 |\n"));
        assert!(!should_reparse_streaming_markdown_table(table_md, " | 完成 |"));
        assert!(!should_reparse_streaming_markdown_table(
            "```rust\nif a || b {\n    let x = 1 - 2;\n}\n```",
            "\n}\n"
        ));

        // Finalization gate: catches any multi-line message containing `|`.
        assert!(may_contain_markdown_table("| A | B |\n| --- | --- |\n| 1 | 2 |"));
        assert!(may_contain_markdown_table("A | B\nC | D"));
        assert!(!may_contain_markdown_table("单行含 | 管道符"));
        assert!(!may_contain_markdown_table("多行普通文本\n没有管道符"));
    }
}
