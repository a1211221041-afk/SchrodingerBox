//! Center conversation paper sheet (`r-xl = 22 DIP`, exact `48 DIP` header,
//! centered empty state with workspace selector & composer card, virtualized `gpui::list`
//! transcript with reading anchor / jump-to-bottom / history pagination, segment & code-block
//! selection, whole-message copy, and bottom floating dock).

pub mod annotations;
pub mod prompt_rail;
pub mod table;
pub mod watch_notice;
pub mod watchdog;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    Animation, AnimationExt as _, AnyElement, AppContext as _, Context, CursorStyle, Entity,
    FocusHandle, FollowMode, Hsla, Image, InteractiveElement, IntoElement, KeyDownEvent,
    ListAlignment, ListOffset, ListState, MouseButton, ObjectFit, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, StyledImage as _, Task, WeakEntity, Window,
    div, img, list, prelude::FluentBuilder as _, px, svg,
};
use gpui_base::{GlobalState, TextSelectionScopeId};
use gpui_component::input::{InputState, Textarea, TextareaState};
use gpui_component::text::{TextView, TextViewState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::harness::pi::PI_NOT_SIGNED_IN_PREFIX;
use workbench_core::layout::{
    LayoutMetrics, MAIN_CONTENT_COMPOSER_EXTRA, MainContentResizeSide, THREAD_HEADER_HEIGHT,
    WINDOW_CONTROL_SIZE, WindowChromeMode, WindowControlsSlot,
};
use workbench_core::lifecycle::DisconnectBannerState;
use workbench_core::model::{
    ActiveRemoteThreadState, AgyBackgroundStatus, DraftAnnotation, FORK_DISK_DISCLAIMER,
    FilePathAttachment, ForkMode, HarnessKind, ScrollAnchorState, ScrollCommand, StreamApplyResult,
    StreamDeltaBatcher, ThreadForkInfo, ThreadPromptAnchor, ThreadReference, ThreadRunState,
    ThreadSummary, ThreadWorktreeInfo, ToolCallRecord, TranscriptItem, WorkbenchStore,
    format_fork_origin_summary, is_child_stall_check_user_message, is_system_watch_wake_message,
    is_watch_wake_user_message, split_trailing_file_paths,
};
use workbench_core::peer::PairedPeerRecord;
use workbench_core::theme::{SignalPriority, ThemeMode};

use crate::cards::{
    TurnProcessSummary, render_interaction_card, render_tool_call_card,
    render_tool_call_group_card, render_turn_process_card, summarize_turn_process,
};
use crate::composer::{
    ComposerCardProps, ComposerPlacement, ComposerPopupMenu, format_composer_status_strip,
    format_reference_chip_title, format_reference_host_tag, render_composer_card,
};
use crate::layout::{WorkbenchShell, WorkspaceQuickMenuTarget};
use crate::theme::{GpuiTheme, WishSlipColors};
use crate::thread::annotations::{
    TranscriptTextViewCache, partition_quotes_and_noted_annotations, render_anchor_jump_pills,
    resolve_display_user_message_annotations, resolve_numbered_assistant_annotations,
};
use crate::thread::watch_notice::{
    WatchNoticeRenderState, parse_watch_wake_notice, render_watch_wake_notice,
};
use crate::window::{drag_spacer, render_window_controls};

const LIST_OVERDRAW_PX: f32 = 360.0;
const COPIED_FEEDBACK_DURATION: Duration = crate::theme::INLINE_CHECK_DURATION;

/// Embedded full-color brand mark (`sb-icon.svg`) decoded once into GPUI's image cache
/// so the empty-state welcome hero preserves both the black rounded box and white silhouette.
fn sb_brand_icon_image() -> Arc<Image> {
    static ICON: std::sync::LazyLock<Arc<Image>> = std::sync::LazyLock::new(|| {
        Arc::new(Image::from_bytes(
            gpui::ImageFormat::Svg,
            include_bytes!("../../assets/sb-icon.svg").to_vec(),
        ))
    });
    ICON.clone()
}

/// Sub-row rendered inside an expanded [`TranscriptDisplayRow::TurnProcess`] container (`WO-006`).
/// Preserves WO-005 consecutive tool-call grouping inside each turn's folded process section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessDisplayItem {
    Single {
        transcript_index: usize,
    },
    ToolGroup {
        group_key: String,
        range: Range<usize>,
    },
}

/// Logical display row rendered by the virtualized transcript `ListState` (`WO-005` / `WO-006`).
///
/// - While a turn is still thinking/executing tools (no final assistant reply at turn end yet),
///   items render live with adjacent runs of `>= 2` [`TranscriptItem::ToolCall`] collapsed into
///   [`Self::ToolGroup`] (`WO-005`).
/// - Once a turn's final assistant reply begins streaming (or finishes), all preceding process
///   items in that turn fold into a single [`Self::TurnProcess`] row ("思考与执行过程 · 已结束"),
///   cleanly isolated above the final reply [`Self::Single`] (`WO-006`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptDisplayRow {
    Single {
        transcript_index: usize,
    },
    ToolGroup {
        group_key: String,
        range: Range<usize>,
    },
    TurnProcess {
        turn_key: String,
        range: Range<usize>,
        items: Vec<ProcessDisplayItem>,
    },
}

impl TranscriptDisplayRow {
    pub fn first_transcript_index(&self) -> usize {
        match self {
            Self::Single { transcript_index } => *transcript_index,
            Self::ToolGroup { range, .. } => range.start,
            Self::TurnProcess { range, items, .. } => items
                .first()
                .map(|sub| match sub {
                    ProcessDisplayItem::Single { transcript_index } => *transcript_index,
                    ProcessDisplayItem::ToolGroup { range, .. } => range.start,
                })
                .unwrap_or(range.start),
        }
    }

    pub fn item_count(&self) -> usize {
        match self {
            Self::Single { .. } => 1,
            Self::ToolGroup { range, .. } | Self::TurnProcess { range, .. } => range.len(),
        }
    }

    fn structural_signature(&self) -> (u8, usize, usize) {
        match self {
            Self::Single { .. } => (0, 1, 0),
            Self::ToolGroup { range, .. } => (1, range.len(), 0),
            Self::TurnProcess { range, items, .. } => (2, range.len(), items.len()),
        }
    }
}

/// Complete projection between raw `thread.transcript` indices and virtualized display rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptDisplayProjection {
    pub rows: Vec<TranscriptDisplayRow>,
    pub row_keys: Vec<String>,
    pub item_to_row: Vec<usize>,
}

impl TranscriptDisplayProjection {
    pub fn display_row_for_transcript_index(&self, raw_index: usize) -> Option<usize> {
        self.item_to_row
            .get(raw_index)
            .copied()
            .filter(|&row_ix| row_ix < self.rows.len())
    }

    pub fn find_tool_group(&self, group_key: &str) -> Option<(usize, Range<usize>)> {
        for (row_ix, row) in self.rows.iter().enumerate() {
            match row {
                TranscriptDisplayRow::ToolGroup {
                    group_key: key,
                    range,
                } if key == group_key => return Some((row_ix, range.clone())),
                TranscriptDisplayRow::TurnProcess { items, .. } => {
                    for sub in items {
                        if let ProcessDisplayItem::ToolGroup {
                            group_key: key,
                            range,
                        } = sub
                            && key == group_key
                        {
                            return Some((row_ix, range.clone()));
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    pub fn display_row_for_group_key(&self, group_key: &str) -> Option<usize> {
        self.find_tool_group(group_key).map(|(row_ix, _)| row_ix)
    }

    pub fn find_turn_process(&self, turn_key: &str) -> Option<(usize, Range<usize>)> {
        self.rows
            .iter()
            .enumerate()
            .find_map(|(row_ix, row)| match row {
                TranscriptDisplayRow::TurnProcess {
                    turn_key: key,
                    range,
                    ..
                } if key == turn_key => Some((row_ix, range.clone())),
                _ => None,
            })
    }

    pub fn display_row_for_turn_key(&self, turn_key: &str) -> Option<usize> {
        self.find_turn_process(turn_key).map(|(row_ix, _)| row_ix)
    }

    /// Resolves `(display_row_index, enclosing_turn_key, enclosing_tool_group_key)` for a raw
    /// transcript index so search/annotation/tool jumps can auto-expand both an outer folded turn
    /// process section and any inner tool group in one step.
    pub fn enclosing_groups_for_transcript_index(
        &self,
        raw_index: usize,
    ) -> Option<(usize, Option<String>, Option<String>)> {
        let display_ix = self.display_row_for_transcript_index(raw_index)?;
        match self.rows.get(display_ix)? {
            TranscriptDisplayRow::Single { .. } => Some((display_ix, None, None)),
            TranscriptDisplayRow::ToolGroup { group_key, .. } => {
                Some((display_ix, None, Some(group_key.clone())))
            }
            TranscriptDisplayRow::TurnProcess {
                turn_key, items, ..
            } => {
                let inner_group = items.iter().find_map(|sub| match sub {
                    ProcessDisplayItem::ToolGroup { group_key, range }
                        if range.contains(&raw_index) =>
                    {
                        Some(group_key.clone())
                    }
                    _ => None,
                });
                Some((display_ix, Some(turn_key.clone()), inner_group))
            }
        }
    }
}

const INTRA_ROW_HEADER_PX: f32 = crate::cards::CARD_RAIL_ROW_MIN_HEIGHT + 2.0; // 26px min-h + 2px gap = 28px
const INTRA_ROW_COLLAPSED_TOOL_PX: f32 = crate::cards::CARD_RAIL_ROW_MIN_HEIGHT + 2.0; // 28px per collapsed tool row
const INTRA_ROW_EXPANDED_TOOL_PX: f32 = 120.0;
const INTRA_ROW_CONTEXT_MARGIN_PX: f32 = 56.0;

fn estimate_process_item_height_px(item: Option<&TranscriptItem>) -> f32 {
    match item {
        Some(TranscriptItem::ToolCall(rec)) => {
            if rec.expanded {
                INTRA_ROW_EXPANDED_TOOL_PX
            } else {
                INTRA_ROW_COLLAPSED_TOOL_PX
            }
        }
        Some(TranscriptItem::AssistantMessage { content, .. }) => {
            let lines = content.lines().count().clamp(1, 12) as f32;
            48.0 + lines * 20.0
        }
        Some(TranscriptItem::Interaction { .. }) => 120.0,
        Some(TranscriptItem::SystemNotice { .. }) => 36.0,
        Some(TranscriptItem::UserMessage { .. }) | None => INTRA_ROW_COLLAPSED_TOOL_PX,
    }
}

/// Estimates the vertical pixel offset (`offset_in_item`) inside an expanded `ToolGroup` or
/// `TurnProcess` row so jumping to an item deep inside a long collapsed group scrolls the target
/// into the visible viewport rather than landing at `offset_in_item = 0` (`WO-030`).
pub(crate) fn estimate_intra_row_offset_for_display_row(
    row: &TranscriptDisplayRow,
    thread: &ThreadSummary,
    transcript_index: usize,
    is_group_expanded: impl Fn(&str) -> bool,
) -> f32 {
    match row {
        TranscriptDisplayRow::Single { .. } => 0.0,
        TranscriptDisplayRow::ToolGroup { range, .. } => {
            if transcript_index <= range.start || !range.contains(&transcript_index) {
                return 0.0;
            }
            let mut y = INTRA_ROW_HEADER_PX;
            for idx in range.start..transcript_index {
                y += estimate_process_item_height_px(thread.transcript.get(idx));
            }
            (y - INTRA_ROW_CONTEXT_MARGIN_PX).max(0.0)
        }
        TranscriptDisplayRow::TurnProcess { range, items, .. } => {
            if !range.contains(&transcript_index) {
                return 0.0;
            }
            let mut y = INTRA_ROW_HEADER_PX + 4.0;
            for sub in items {
                match sub {
                    ProcessDisplayItem::Single {
                        transcript_index: idx,
                    } => {
                        if *idx == transcript_index {
                            break;
                        }
                        y += estimate_process_item_height_px(thread.transcript.get(*idx)) + 6.0;
                    }
                    ProcessDisplayItem::ToolGroup {
                        group_key,
                        range: grp_range,
                    } => {
                        if grp_range.contains(&transcript_index) {
                            y += INTRA_ROW_HEADER_PX;
                            for idx in grp_range.start..transcript_index {
                                y += estimate_process_item_height_px(thread.transcript.get(idx));
                            }
                            break;
                        }
                        if is_group_expanded(group_key) {
                            y += INTRA_ROW_HEADER_PX;
                            for idx in grp_range.clone() {
                                y += estimate_process_item_height_px(thread.transcript.get(idx));
                            }
                            if grp_range.len() >= 5 {
                                y += INTRA_ROW_HEADER_PX;
                            }
                            y += 6.0;
                        } else {
                            y += INTRA_ROW_COLLAPSED_TOOL_PX + 6.0;
                        }
                    }
                }
            }
            if y <= INTRA_ROW_CONTEXT_MARGIN_PX {
                0.0
            } else {
                (y - INTRA_ROW_CONTEXT_MARGIN_PX).max(0.0)
            }
        }
    }
}

const AGY_BACKGROUND_SETTLEMENT_ID_PREFIX: &str = "agy-bg-settled-";

/// Returns `true` when `item` is an `agy` background-task settlement `SystemNotice`
/// (e.g. `后台任务 <id> 已结清（finished…）` / `后台任务 <id> 已取消（cancelled）`) that should
/// stay hidden from the conversation stream (`WO-103`) while remaining persisted in storage
/// and reflected by the underlying tool card.
pub fn is_hidden_background_task_settlement_notice(item: &TranscriptItem) -> bool {
    let TranscriptItem::SystemNotice { id, content, .. } = item else {
        return false;
    };
    if id.starts_with(AGY_BACKGROUND_SETTLEMENT_ID_PREFIX) {
        return true;
    }
    let trimmed = content.trim_start();
    trimmed.starts_with("后台任务")
        && (trimmed.contains("已结清") || trimmed.contains("已取消"))
}

/// Identifies the final assistant reply index for a single turn body `body_start..turn_end`
/// when that turn also has at least one preceding process item ready to fold (`WO-006`).
///
/// Returns `None` when:
/// - the turn has not produced a trailing assistant reply yet (still thinking/running tools),
/// - the turn is a pure-text reply with no preceding process items, or
/// - an unresolved pending interaction card sits inside the process region (never hide approvals).
fn find_turn_final_reply_with_process(
    items: &[TranscriptItem],
    body_start: usize,
    turn_end: usize,
) -> Option<usize> {
    if body_start >= turn_end {
        return None;
    }
    let mut effective_end = turn_end;
    while effective_end > body_start
        && matches!(
            items[effective_end - 1],
            TranscriptItem::SystemNotice { .. }
        )
    {
        effective_end -= 1;
    }
    if effective_end <= body_start {
        return None;
    }
    let final_reply_idx = effective_end - 1;
    if !matches!(
        items[final_reply_idx],
        TranscriptItem::AssistantMessage { .. }
    ) {
        return None;
    }
    if final_reply_idx <= body_start {
        return None;
    }
    let has_visible_process_item = items[body_start..final_reply_idx]
        .iter()
        .any(|item| !is_hidden_background_task_settlement_notice(item));
    if !has_visible_process_item {
        return None;
    }
    let has_pending_interaction = items[body_start..final_reply_idx]
        .iter()
        .any(|item| matches!(item, TranscriptItem::Interaction { card, .. } if card.is_pending()));
    if has_pending_interaction {
        return None;
    }
    Some(final_reply_idx)
}

fn build_process_sub_items(
    items: &[TranscriptItem],
    range: Range<usize>,
) -> Vec<ProcessDisplayItem> {
    let mut sub_items = Vec::with_capacity(range.len());
    let mut i = range.start;
    while i < range.end {
        if is_hidden_background_task_settlement_notice(&items[i]) {
            i += 1;
            continue;
        }
        if matches!(items[i], TranscriptItem::ToolCall(_)) {
            let start = i;
            let mut end = i + 1;
            while end < range.end && matches!(items[end], TranscriptItem::ToolCall(_)) {
                end += 1;
            }
            if end - start >= 2 {
                sub_items.push(ProcessDisplayItem::ToolGroup {
                    group_key: items[start].id().to_string(),
                    range: start..end,
                });
            } else {
                sub_items.push(ProcessDisplayItem::Single {
                    transcript_index: start,
                });
            }
            i = end;
        } else {
            sub_items.push(ProcessDisplayItem::Single {
                transcript_index: i,
            });
            i += 1;
        }
    }
    sub_items
}

fn push_live_slice_rows(
    items: &[TranscriptItem],
    range: Range<usize>,
    rows: &mut Vec<TranscriptDisplayRow>,
    row_keys: &mut Vec<String>,
    item_to_row: &mut [usize],
) {
    let mut i = range.start;
    while i < range.end {
        if is_hidden_background_task_settlement_notice(&items[i]) {
            i += 1;
            continue;
        }
        let row_idx = rows.len();
        if matches!(items[i], TranscriptItem::ToolCall(_)) {
            let start = i;
            let mut end = i + 1;
            while end < range.end && matches!(items[end], TranscriptItem::ToolCall(_)) {
                end += 1;
            }
            if end - start >= 2 {
                let group_key = items[start].id().to_string();
                rows.push(TranscriptDisplayRow::ToolGroup {
                    group_key: group_key.clone(),
                    range: start..end,
                });
                row_keys.push(group_key);
                for slot in &mut item_to_row[start..end] {
                    *slot = row_idx;
                }
            } else {
                rows.push(TranscriptDisplayRow::Single {
                    transcript_index: start,
                });
                row_keys.push(items[start].id().to_string());
                item_to_row[start] = row_idx;
            }
            i = end;
        } else {
            rows.push(TranscriptDisplayRow::Single {
                transcript_index: i,
            });
            row_keys.push(items[i].id().to_string());
            item_to_row[i] = row_idx;
            i += 1;
        }
    }
}

/// Projects a raw transcript slice into virtualized display rows (`WO-005` + `WO-006`):
/// - Segments turns at each [`TranscriptItem::UserMessage`] boundary (leading items without a user
///   message form the initial turn).
/// - While a turn has not started its final assistant reply, emits live rows with consecutive runs
///   of `>= 2` [`TranscriptItem::ToolCall`] items grouped into [`TranscriptDisplayRow::ToolGroup`].
/// - Once a turn's final assistant reply appears (streaming or finished) and has preceding process
///   items, folds those process items into [`TranscriptDisplayRow::TurnProcess`] above the isolated
///   final reply row.
pub fn build_transcript_display_projection(
    items: &[TranscriptItem],
) -> TranscriptDisplayProjection {
    let mut rows = Vec::with_capacity(items.len());
    let mut row_keys = Vec::with_capacity(items.len());
    let mut item_to_row = vec![usize::MAX; items.len()];

    let mut turn_start = 0usize;
    while turn_start < items.len() {
        let body_start = if matches!(items[turn_start], TranscriptItem::UserMessage { .. }) {
            let row_idx = rows.len();
            rows.push(TranscriptDisplayRow::Single {
                transcript_index: turn_start,
            });
            row_keys.push(items[turn_start].id().to_string());
            item_to_row[turn_start] = row_idx;
            turn_start + 1
        } else {
            turn_start
        };

        let mut turn_end = body_start;
        while turn_end < items.len()
            && !matches!(items[turn_end], TranscriptItem::UserMessage { .. })
        {
            turn_end += 1;
        }

        if let Some(final_reply_idx) =
            find_turn_final_reply_with_process(items, body_start, turn_end)
        {
            let process_range = body_start..final_reply_idx;
            let turn_key = format!("turn:{}", items[turn_start].id());
            let sub_items = build_process_sub_items(items, process_range.clone());
            let process_row_idx = rows.len();
            rows.push(TranscriptDisplayRow::TurnProcess {
                turn_key: turn_key.clone(),
                range: process_range.clone(),
                items: sub_items,
            });
            row_keys.push(turn_key);
            for idx in process_range {
                if !is_hidden_background_task_settlement_notice(&items[idx]) {
                    item_to_row[idx] = process_row_idx;
                }
            }

            // Final assistant reply and any visible trailing SystemNotice stay isolated below
            // TurnProcess, omitting hidden background-task settlement notices (`WO-103`).
            for idx in final_reply_idx..turn_end {
                if is_hidden_background_task_settlement_notice(&items[idx]) {
                    continue;
                }
                let row_idx = rows.len();
                rows.push(TranscriptDisplayRow::Single {
                    transcript_index: idx,
                });
                row_keys.push(items[idx].id().to_string());
                item_to_row[idx] = row_idx;
            }
        } else {
            push_live_slice_rows(
                items,
                body_start..turn_end,
                &mut rows,
                &mut row_keys,
                &mut item_to_row,
            );
        }

        turn_start = turn_end;
    }

    TranscriptDisplayProjection {
        rows,
        row_keys,
        item_to_row,
    }
}

/// Minimal virtual-list mutation needed to transform `old_rows` into `new_rows` without disturbing
/// untouched rows or active text selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayListPatch {
    None,
    Reset(usize),
    Remeasure(Range<usize>),
    Splice {
        old_range: Range<usize>,
        new_count: usize,
    },
}

pub fn compute_display_list_patch(
    old_rows: &[TranscriptDisplayRow],
    old_keys: &[String],
    old_list_count: usize,
    new_rows: &[TranscriptDisplayRow],
    new_keys: &[String],
    same_thread: bool,
) -> DisplayListPatch {
    if !same_thread || old_list_count != old_rows.len() {
        return DisplayListPatch::Reset(new_rows.len());
    }

    let old_len = old_rows.len();
    let new_len = new_rows.len();
    let min_len = old_len.min(new_len);

    let mut prefix = 0usize;
    while prefix < min_len
        && old_keys[prefix] == new_keys[prefix]
        && old_rows[prefix].structural_signature() == new_rows[prefix].structural_signature()
    {
        prefix += 1;
    }

    if prefix == old_len && prefix == new_len {
        return DisplayListPatch::None;
    }

    let mut suffix = 0usize;
    while suffix < (old_len - prefix).min(new_len - prefix) {
        let old_ix = old_len - 1 - suffix;
        let new_ix = new_len - 1 - suffix;
        if old_keys[old_ix] == new_keys[new_ix]
            && old_rows[old_ix].structural_signature() == new_rows[new_ix].structural_signature()
        {
            suffix += 1;
        } else {
            break;
        }
    }

    let old_end = old_len - suffix;
    let new_end = new_len - suffix;
    if old_end - prefix == new_end - prefix {
        if prefix < old_end {
            DisplayListPatch::Remeasure(prefix..old_end)
        } else {
            DisplayListPatch::None
        }
    } else {
        DisplayListPatch::Splice {
            old_range: prefix..old_end,
            new_count: new_end - prefix,
        }
    }
}

fn matches_process_sub_items(
    sub_items: &[ProcessDisplayItem],
    items: &[TranscriptItem],
    range: Range<usize>,
) -> bool {
    let mut expected_next = range.start;
    for sub in sub_items {
        while expected_next < range.end
            && is_hidden_background_task_settlement_notice(&items[expected_next])
        {
            expected_next += 1;
        }
        match sub {
            ProcessDisplayItem::Single { transcript_index } => {
                let idx = *transcript_index;
                if idx != expected_next
                    || idx >= range.end
                    || is_hidden_background_task_settlement_notice(&items[idx])
                {
                    return false;
                }
                if matches!(items[idx], TranscriptItem::ToolCall(_)) {
                    let prev_is_tool =
                        idx > range.start && matches!(items[idx - 1], TranscriptItem::ToolCall(_));
                    let next_is_tool = idx + 1 < range.end
                        && matches!(items[idx + 1], TranscriptItem::ToolCall(_));
                    if prev_is_tool || next_is_tool {
                        return false;
                    }
                }
                expected_next += 1;
            }
            ProcessDisplayItem::ToolGroup {
                group_key,
                range: g_range,
            } => {
                if g_range.start != expected_next
                    || g_range.len() < 2
                    || g_range.end > range.end
                    || items[g_range.start].id() != group_key.as_str()
                {
                    return false;
                }
                if !items[g_range.clone()]
                    .iter()
                    .all(|it| matches!(it, TranscriptItem::ToolCall(_)))
                {
                    return false;
                }
                let prev_is_tool = g_range.start > range.start
                    && matches!(items[g_range.start - 1], TranscriptItem::ToolCall(_));
                let next_is_tool = g_range.end < range.end
                    && matches!(items[g_range.end], TranscriptItem::ToolCall(_));
                if prev_is_tool || next_is_tool {
                    return false;
                }
                expected_next = g_range.end;
            }
        }
    }
    while expected_next < range.end
        && is_hidden_background_task_settlement_notice(&items[expected_next])
    {
        expected_next += 1;
    }
    expected_next == range.end
}

fn matches_live_slice_rows(
    projection: &TranscriptDisplayProjection,
    items: &[TranscriptItem],
    range: Range<usize>,
    row_cursor: &mut usize,
) -> bool {
    let mut expected_next = range.start;
    while expected_next < range.end {
        if is_hidden_background_task_settlement_notice(&items[expected_next]) {
            expected_next += 1;
            continue;
        }
        let Some(row) = projection.rows.get(*row_cursor) else {
            return false;
        };
        let key = projection.row_keys[*row_cursor].as_str();
        match row {
            TranscriptDisplayRow::Single { transcript_index } => {
                let idx = *transcript_index;
                if idx != expected_next || idx >= range.end || items[idx].id() != key {
                    return false;
                }
                if matches!(items[idx], TranscriptItem::ToolCall(_)) {
                    let prev_is_tool =
                        idx > range.start && matches!(items[idx - 1], TranscriptItem::ToolCall(_));
                    let next_is_tool = idx + 1 < range.end
                        && matches!(items[idx + 1], TranscriptItem::ToolCall(_));
                    if prev_is_tool || next_is_tool {
                        return false;
                    }
                }
                expected_next += 1;
            }
            TranscriptDisplayRow::ToolGroup {
                group_key,
                range: g_range,
            } => {
                if g_range.start != expected_next
                    || g_range.len() < 2
                    || g_range.end > range.end
                    || group_key.as_str() != key
                    || items[g_range.start].id() != key
                {
                    return false;
                }
                if !items[g_range.clone()]
                    .iter()
                    .all(|it| matches!(it, TranscriptItem::ToolCall(_)))
                {
                    return false;
                }
                let prev_is_tool = g_range.start > range.start
                    && matches!(items[g_range.start - 1], TranscriptItem::ToolCall(_));
                let next_is_tool = g_range.end < range.end
                    && matches!(items[g_range.end], TranscriptItem::ToolCall(_));
                if prev_is_tool || next_is_tool {
                    return false;
                }
                expected_next = g_range.end;
            }
            TranscriptDisplayRow::TurnProcess { .. } => return false,
        }
        *row_cursor += 1;
    }
    true
}

/// Zero-allocation structural check verifying whether `projection` already matches `items`.
/// Used as a fast path in `sync_with_thread` to avoid per-frame String/Vec allocations (`P2-4`).
fn projection_matches_transcript(
    projection: &TranscriptDisplayProjection,
    items: &[TranscriptItem],
) -> bool {
    if projection.item_to_row.len() != items.len()
        || projection.rows.len() != projection.row_keys.len()
    {
        return false;
    }

    let mut row_cursor = 0usize;
    let mut turn_start = 0usize;
    while turn_start < items.len() {
        let body_start = if matches!(items[turn_start], TranscriptItem::UserMessage { .. }) {
            let Some(TranscriptDisplayRow::Single { transcript_index }) =
                projection.rows.get(row_cursor)
            else {
                return false;
            };
            if *transcript_index != turn_start
                || projection.row_keys[row_cursor].as_str() != items[turn_start].id()
            {
                return false;
            }
            row_cursor += 1;
            turn_start + 1
        } else {
            turn_start
        };

        let mut turn_end = body_start;
        while turn_end < items.len()
            && !matches!(items[turn_end], TranscriptItem::UserMessage { .. })
        {
            turn_end += 1;
        }

        if let Some(final_reply_idx) =
            find_turn_final_reply_with_process(items, body_start, turn_end)
        {
            let expected_range = body_start..final_reply_idx;
            let Some(TranscriptDisplayRow::TurnProcess {
                turn_key,
                range,
                items: sub_items,
            }) = projection.rows.get(row_cursor)
            else {
                return false;
            };
            let key = projection.row_keys[row_cursor].as_str();
            if *range != expected_range
                || turn_key.as_str() != key
                || turn_key.strip_prefix("turn:") != Some(items[turn_start].id())
                || !matches_process_sub_items(sub_items, items, expected_range)
            {
                return false;
            }
            row_cursor += 1;

            for idx in final_reply_idx..turn_end {
                if is_hidden_background_task_settlement_notice(&items[idx]) {
                    continue;
                }
                let Some(TranscriptDisplayRow::Single { transcript_index }) =
                    projection.rows.get(row_cursor)
                else {
                    return false;
                };
                if *transcript_index != idx
                    || projection.row_keys[row_cursor].as_str() != items[idx].id()
                {
                    return false;
                }
                row_cursor += 1;
            }
        } else if !matches_live_slice_rows(projection, items, body_start..turn_end, &mut row_cursor)
        {
            return false;
        }

        turn_start = turn_end;
    }

    row_cursor == projection.rows.len()
}

/// Thread-scoped state key preventing tool group expansion collisions across threads.
pub fn tool_group_state_key(thread_id: &str, group_key: &str) -> String {
    format!("{thread_id}\0{group_key}")
}

/// Thread-scoped state key persisting user manual expansion of a folded turn process (`WO-006`).
pub fn turn_process_state_key(thread_id: &str, turn_key: &str) -> String {
    format!("{thread_id}\0turn\0{turn_key}")
}

fn migrate_one_tool_group_for_prepend(
    expanded: &mut BTreeSet<String>,
    thread_id: &str,
    items: &[TranscriptItem],
    group_key: &str,
    range: &Range<usize>,
) {
    let canonical = tool_group_state_key(thread_id, group_key);
    let mut stale_member_keys = Vec::new();
    for idx in range.clone().skip(1) {
        if let Some(it) = items.get(idx) {
            let member_key = tool_group_state_key(thread_id, it.id());
            if expanded.contains(&member_key) {
                stale_member_keys.push(member_key);
            }
        }
    }
    if !stale_member_keys.is_empty() {
        for stale in stale_member_keys {
            expanded.remove(&stale);
        }
        expanded.insert(canonical);
    }
}

/// Preserves expanded state when upward history pagination merges an older trailing tool call
/// ahead of an already-expanded group (shifting its leading item ID), while removing stale
/// member keys so a subsequently collapsed group never resurrects on future prepends (`P2-2`).
pub fn migrate_expanded_tool_groups_for_prepend(
    expanded: &mut BTreeSet<String>,
    thread_id: &str,
    items: &[TranscriptItem],
    rows: &[TranscriptDisplayRow],
) {
    for row in rows {
        match row {
            TranscriptDisplayRow::ToolGroup { group_key, range } => {
                migrate_one_tool_group_for_prepend(expanded, thread_id, items, group_key, range);
            }
            TranscriptDisplayRow::TurnProcess {
                items: sub_items, ..
            } => {
                for sub in sub_items {
                    if let ProcessDisplayItem::ToolGroup { group_key, range } = sub {
                        migrate_one_tool_group_for_prepend(
                            expanded, thread_id, items, group_key, range,
                        );
                    }
                }
            }
            TranscriptDisplayRow::Single { .. } => {}
        }
    }
}

/// Preserves expanded state when upward history pagination prepends a user message or earlier
/// process items ahead of a previously user-less leading turn (`WO-006`).
pub fn migrate_expanded_turn_processes_for_prepend(
    expanded_turns: &mut BTreeSet<String>,
    thread_id: &str,
    items: &[TranscriptItem],
    rows: &[TranscriptDisplayRow],
) {
    for row in rows {
        let TranscriptDisplayRow::TurnProcess {
            turn_key, range, ..
        } = row
        else {
            continue;
        };
        let canonical = turn_process_state_key(thread_id, turn_key);
        let mut stale_member_keys = Vec::new();
        for idx in range.clone() {
            if let Some(it) = items.get(idx) {
                let candidate_turn_key = format!("turn:{}", it.id());
                let member_key = turn_process_state_key(thread_id, &candidate_turn_key);
                if member_key != canonical && expanded_turns.contains(&member_key) {
                    stale_member_keys.push(member_key);
                }
            }
        }
        if !stale_member_keys.is_empty() {
            for stale in stale_member_keys {
                expanded_turns.remove(&stale);
            }
            expanded_turns.insert(canonical);
        }
    }
}

#[derive(Default)]
struct TranscriptDisplayCache {
    thread_id: Option<String>,
    projection: TranscriptDisplayProjection,
    dirty: bool,
    pending_remeasure_transcript_indices: Vec<usize>,
    pending_scroll_to_transcript_index: Option<usize>,
    pending_scroll_to_bottom: bool,
}

/// Self-contained grouping & virtual-list synchronization engine shared by [`TranscriptController`]
/// and unit tests without requiring a GPUI window context.
#[derive(Default)]
struct ToolGroupViewState {
    cache: RefCell<TranscriptDisplayCache>,
    expanded: RefCell<BTreeSet<String>>,
    expanded_turns: RefCell<BTreeSet<String>>,
}

impl ToolGroupViewState {
    fn new(initial_thread_id: Option<String>) -> Self {
        Self {
            cache: RefCell::new(TranscriptDisplayCache {
                thread_id: initial_thread_id,
                ..Default::default()
            }),
            expanded: RefCell::new(BTreeSet::new()),
            expanded_turns: RefCell::new(BTreeSet::new()),
        }
    }

    fn expand_enclosing_for_jump(
        &self,
        list_state: &ListState,
        thread_id: &str,
        display_ix: usize,
        turn_to_expand: Option<&str>,
        group_to_expand: Option<&str>,
    ) {
        let mut changed = false;
        if let Some(turn_key) = turn_to_expand {
            let state_key = turn_process_state_key(thread_id, turn_key);
            if self.expanded_turns.borrow_mut().insert(state_key) {
                changed = true;
            }
        }
        if let Some(group_key) = group_to_expand {
            let state_key = tool_group_state_key(thread_id, group_key);
            if self.expanded.borrow_mut().insert(state_key) {
                changed = true;
            }
        }
        if changed {
            list_state.remeasure_items(display_ix..display_ix + 1);
        }
    }

    fn sync_with_thread(&self, list_state: &ListState, thread: &ThreadSummary) {
        // Fast path (`P2-4`): skip full projection rebuild when no pending mutations exist and
        // the cached projection already mirrors `thread.transcript` and `list_state`.
        {
            let cache = self.cache.borrow();
            let already_synced = !cache.dirty
                && cache.pending_remeasure_transcript_indices.is_empty()
                && cache.pending_scroll_to_transcript_index.is_none()
                && !cache.pending_scroll_to_bottom
                && cache.thread_id.as_deref() == Some(thread.id.as_str())
                && list_state.item_count() == cache.projection.rows.len()
                && projection_matches_transcript(&cache.projection, &thread.transcript);
            if already_synced {
                return;
            }
        }

        let new_projection = build_transcript_display_projection(&thread.transcript);
        let (pending_remeasures, has_rows, pending_scroll_bottom, target_display_scroll) = {
            let mut cache = self.cache.borrow_mut();
            let same_thread = cache.thread_id.as_deref() == Some(thread.id.as_str());
            let patch = compute_display_list_patch(
                &cache.projection.rows,
                &cache.projection.row_keys,
                list_state.item_count(),
                &new_projection.rows,
                &new_projection.row_keys,
                same_thread,
            );

            match patch {
                DisplayListPatch::None => {}
                DisplayListPatch::Reset(count) => {
                    list_state.reset(count);
                }
                DisplayListPatch::Remeasure(range) => {
                    list_state.remeasure_items(range);
                }
                DisplayListPatch::Splice {
                    old_range,
                    new_count,
                } => {
                    list_state.splice(old_range, new_count);
                }
            }

            let pending_remeasures =
                std::mem::take(&mut cache.pending_remeasure_transcript_indices);
            let pending_scroll_item = cache.pending_scroll_to_transcript_index.take();
            let pending_scroll_bottom = std::mem::take(&mut cache.pending_scroll_to_bottom);

            cache.thread_id = Some(thread.id.clone());
            cache.projection = new_projection;
            cache.dirty = false;

            let mapped_remeasures: Vec<usize> = pending_remeasures
                .into_iter()
                .filter_map(|raw_idx| cache.projection.display_row_for_transcript_index(raw_idx))
                .filter(|&display_ix| display_ix < cache.projection.rows.len())
                .collect();

            let target_scroll = pending_scroll_item.and_then(|raw_idx| {
                cache
                    .projection
                    .enclosing_groups_for_transcript_index(raw_idx)
                    .map(|(display_ix, turn_key, group_key)| {
                        (raw_idx, display_ix, turn_key, group_key)
                    })
            });

            (
                mapped_remeasures,
                !cache.projection.rows.is_empty(),
                pending_scroll_bottom,
                target_scroll,
            )
        };

        let mut remeasured_rows = BTreeSet::new();
        for display_ix in pending_remeasures {
            if remeasured_rows.insert(display_ix) {
                list_state.remeasure_items(display_ix..display_ix + 1);
            }
        }

        if let Some((raw_idx, display_ix, turn_to_expand, group_to_expand)) = target_display_scroll
        {
            self.expand_enclosing_for_jump(
                list_state,
                &thread.id,
                display_ix,
                turn_to_expand.as_deref(),
                group_to_expand.as_deref(),
            );
            let offset_px = self.estimate_intra_row_jump_offset_px(thread, display_ix, raw_idx);
            list_state.pause_following_tail();
            list_state.scroll_to(ListOffset {
                item_ix: display_ix,
                offset_in_item: px(offset_px),
            });
            return;
        }

        if pending_scroll_bottom && has_rows {
            list_state.set_follow_mode(FollowMode::Tail);
            list_state.scroll_to_end();
        }
    }

    /// Reads one display row safely during `gpui::list` item rendering without ever mutating
    /// `cache.projection` or `ListState`, preserving the cache/list mirror invariant (`P2-1`).
    fn display_row_at(
        &self,
        thread: &ThreadSummary,
        display_ix: usize,
    ) -> Option<(TranscriptDisplayRow, usize)> {
        {
            let cache = self.cache.borrow();
            let cache_valid = !cache.dirty
                && cache.thread_id.as_deref() == Some(thread.id.as_str())
                && cache.projection.item_to_row.len() == thread.transcript.len();
            if cache_valid {
                let total = cache.projection.rows.len();
                return cache
                    .projection
                    .rows
                    .get(display_ix)
                    .cloned()
                    .map(|row| (row, total));
            }
        }
        let fallback = build_transcript_display_projection(&thread.transcript);
        let total = fallback.rows.len();
        fallback
            .rows
            .get(display_ix)
            .cloned()
            .map(|row| (row, total))
    }

    fn is_tool_group_expanded(&self, thread_id: &str, group_key: &str) -> bool {
        self.expanded
            .borrow()
            .contains(&tool_group_state_key(thread_id, group_key))
    }

    fn is_turn_process_expanded(&self, thread_id: &str, turn_key: &str) -> bool {
        self.expanded_turns
            .borrow()
            .contains(&turn_process_state_key(thread_id, turn_key))
    }

    fn remeasure_toggled_row(
        &self,
        list_state: &ListState,
        scroll_anchor: &mut ScrollAnchorState,
        thread: &ThreadSummary,
        ix: usize,
        now_expanded: bool,
    ) {
        // A pointer/keyboard toggle in a laid-out viewport must preserve
        // the exact top row and its intra-row offset. Only an initial,
        // unmeasured list needs a programmatic reveal.
        let measured = list_state.viewport_bounds().size.height > px(0.);
        if measured && let Some((id, offset)) = self.top_anchor_snapshot(list_state, thread) {
            scroll_anchor.on_user_scroll(false, Some(&id), offset);
        }
        list_state.remeasure_items(ix..ix + 1);
        if now_expanded && !measured {
            list_state.scroll_to_reveal_item(ix);
        }
    }

    fn toggle_turn_process(
        &self,
        list_state: &ListState,
        scroll_anchor: &mut ScrollAnchorState,
        thread_id: &str,
        turn_key: &str,
        active_thread: Option<&ThreadSummary>,
    ) -> bool {
        let key = turn_process_state_key(thread_id, turn_key);
        let now_expanded = {
            let mut set = self.expanded_turns.borrow_mut();
            if set.remove(&key) {
                false
            } else {
                set.insert(key);
                true
            }
        };
        if let Some(thread) = active_thread.filter(|t| t.id == thread_id) {
            self.sync_with_thread(list_state, thread);
            let found = {
                let cache = self.cache.borrow();
                cache
                    .projection
                    .find_turn_process(turn_key)
                    .map(|(ix, range)| (ix, range, cache.projection.rows.len()))
            };
            if let Some((ix, range, row_count)) = found {
                // Defensive cleanup: when collapsing a turn process, clear stale member turn keys
                // inside its range so later upward prepends never resurrect it.
                if !now_expanded {
                    let mut set = self.expanded_turns.borrow_mut();
                    for idx in range.clone() {
                        if let Some(it) = thread.transcript.get(idx) {
                            let stale_turn_key = format!("turn:{}", it.id());
                            set.remove(&turn_process_state_key(thread_id, &stale_turn_key));
                        }
                    }
                }
                list_state.pause_following_tail();
                // Sync `ScrollAnchorState` so expanding (or collapsing above the tail) detaches
                // from tail-following and incoming streaming deltas never yank the viewport back.
                if (now_expanded || (scroll_anchor.is_at_bottom() && ix + 1 < row_count))
                    && let Some(anchor_id) =
                        thread.transcript.get(range.start).map(TranscriptItem::id)
                {
                    scroll_anchor.on_user_scroll(false, Some(anchor_id), 0.0);
                }
                self.remeasure_toggled_row(list_state, scroll_anchor, thread, ix, now_expanded);
            }
        }
        now_expanded
    }

    fn toggle_tool_group(
        &self,
        list_state: &ListState,
        scroll_anchor: &mut ScrollAnchorState,
        thread_id: &str,
        group_key: &str,
        active_thread: Option<&ThreadSummary>,
    ) -> bool {
        let key = tool_group_state_key(thread_id, group_key);
        let now_expanded = {
            let mut set = self.expanded.borrow_mut();
            if set.remove(&key) {
                false
            } else {
                set.insert(key);
                true
            }
        };
        if let Some(thread) = active_thread.filter(|t| t.id == thread_id) {
            self.sync_with_thread(list_state, thread);
            let found = {
                let cache = self.cache.borrow();
                cache
                    .projection
                    .find_tool_group(group_key)
                    .map(|(ix, range)| (ix, range, cache.projection.rows.len()))
            };
            if let Some((ix, range, row_count)) = found {
                // Defensive cleanup (`P2-2`): when collapsing a group, clear any stale member keys
                // inside its range so later upward prepends can never resurrect it.
                if !now_expanded {
                    let mut set = self.expanded.borrow_mut();
                    for idx in range.clone() {
                        if let Some(it) = thread.transcript.get(idx) {
                            set.remove(&tool_group_state_key(thread_id, it.id()));
                        }
                    }
                }
                // Pause tail-following & detach `ScrollAnchorState` so expanding a group at bottom
                // does not get yanked back to tail by incoming streaming deltas (`P1-2` / `WO-006`).
                list_state.pause_following_tail();
                if (now_expanded || (scroll_anchor.is_at_bottom() && ix + 1 < row_count))
                    && let Some(anchor_id) =
                        thread.transcript.get(range.start).map(TranscriptItem::id)
                {
                    scroll_anchor.on_user_scroll(false, Some(anchor_id), 0.0);
                }
                self.remeasure_toggled_row(list_state, scroll_anchor, thread, ix, now_expanded);
            }
        }
        now_expanded
    }

    /// Estimates a reasonable positive pixel offset within an expanded `ToolGroup` or
    /// `TurnProcess` display row so jumping to a target item near the tail of a long collapsed
    /// group scrolls it into view instead of landing at `offset_in_item = 0` (`WO-030`).
    fn estimate_intra_row_jump_offset_px(
        &self,
        thread: &ThreadSummary,
        display_ix: usize,
        transcript_index: usize,
    ) -> f32 {
        let row = {
            let cache = self.cache.borrow();
            cache.projection.rows.get(display_ix).cloned()
        };
        let Some(row) = row else {
            return 0.0;
        };
        estimate_intra_row_offset_for_display_row(&row, thread, transcript_index, |group_key| {
            self.is_tool_group_expanded(&thread.id, group_key)
        })
    }

    fn scroll_to_transcript_item_in_thread(
        &self,
        list_state: &ListState,
        scroll_anchor: &mut ScrollAnchorState,
        thread: &ThreadSummary,
        transcript_index: usize,
        expand_group: bool,
    ) -> Option<usize> {
        self.sync_with_thread(list_state, thread);
        let (display_ix, turn_to_expand, group_to_expand) = {
            let cache = self.cache.borrow();
            cache
                .projection
                .enclosing_groups_for_transcript_index(transcript_index)?
        };
        if expand_group {
            self.expand_enclosing_for_jump(
                list_state,
                &thread.id,
                display_ix,
                turn_to_expand.as_deref(),
                group_to_expand.as_deref(),
            );
        }
        let offset_px = if expand_group {
            self.estimate_intra_row_jump_offset_px(thread, display_ix, transcript_index)
        } else {
            0.0
        };
        if let Some(anchor_id) = thread
            .transcript
            .get(transcript_index)
            .map(TranscriptItem::id)
        {
            scroll_anchor.on_user_scroll(false, Some(anchor_id), offset_px);
        }
        list_state.pause_following_tail();
        list_state.scroll_to(ListOffset {
            item_ix: display_ix,
            offset_in_item: px(offset_px),
        });
        Some(display_ix)
    }

    fn remeasure_transcript_item_in_thread(
        &self,
        list_state: &ListState,
        thread: &ThreadSummary,
        transcript_index: usize,
    ) {
        self.sync_with_thread(list_state, thread);
        let display_ix = self
            .cache
            .borrow()
            .projection
            .display_row_for_transcript_index(transcript_index);
        if let Some(ix) = display_ix {
            list_state.remeasure_items(ix..ix + 1);
        }
    }

    fn reset_for_thread(
        &self,
        list_state: &ListState,
        scroll_anchor: &mut ScrollAnchorState,
        thread: Option<&ThreadSummary>,
        focused_interaction_id: Option<&str>,
    ) {
        let next_tid = thread.map(|t| t.id.clone());
        let projection = thread
            .map(|t| build_transcript_display_projection(&t.transcript))
            .unwrap_or_default();
        let count = projection.rows.len();
        {
            let mut cache = self.cache.borrow_mut();
            cache.thread_id = next_tid;
            cache.projection = projection;
            cache.dirty = false;
            cache.pending_remeasure_transcript_indices.clear();
            cache.pending_scroll_to_transcript_index = None;
            cache.pending_scroll_to_bottom = false;
        }
        list_state.reset(count);

        if let (Some(thread), Some(target_id)) = (thread, focused_interaction_id)
            && let Some(ScrollCommand::RevealItem { index }) =
                scroll_anchor.focus_interaction(&thread.transcript, target_id)
        {
            let resolved = self
                .cache
                .borrow()
                .projection
                .enclosing_groups_for_transcript_index(index);
            if let Some((display_ix, turn_to_expand, group_to_expand)) = resolved {
                self.expand_enclosing_for_jump(
                    list_state,
                    &thread.id,
                    display_ix,
                    turn_to_expand.as_deref(),
                    group_to_expand.as_deref(),
                );
                list_state.set_follow_mode(FollowMode::Normal);
                list_state.scroll_to(ListOffset {
                    item_ix: display_ix,
                    offset_in_item: px(0.),
                });
                return;
            }
        }

        list_state.set_follow_mode(FollowMode::Tail);
        if count > 0 {
            list_state.scroll_to_end();
        }
    }

    fn scroll_to_item(
        &self,
        list_state: &ListState,
        scroll_anchor: &mut ScrollAnchorState,
        index: usize,
    ) {
        let resolved = {
            let cache = self.cache.borrow();
            if !cache.dirty
                && list_state.item_count() == cache.projection.rows.len()
                && let Some((display_ix, turn_key, group_key)) = cache
                    .projection
                    .enclosing_groups_for_transcript_index(index)
            {
                let anchor_key = cache
                    .projection
                    .row_keys
                    .get(display_ix)
                    .map(|k| k.strip_prefix("turn:").unwrap_or(k.as_str()).to_string());
                Some((
                    display_ix,
                    cache.thread_id.clone(),
                    turn_key,
                    group_key,
                    anchor_key,
                ))
            } else {
                None
            }
        };

        if let Some((display_ix, tid, turn_to_expand, group_to_expand, anchor_key)) = resolved {
            if let Some(tid) = tid {
                self.expand_enclosing_for_jump(
                    list_state,
                    &tid,
                    display_ix,
                    turn_to_expand.as_deref(),
                    group_to_expand.as_deref(),
                );
            }
            if let Some(anchor_id) = anchor_key.as_deref() {
                scroll_anchor.on_user_scroll(false, Some(anchor_id), 0.0);
            }
            list_state.pause_following_tail();
            list_state.scroll_to(ListOffset {
                item_ix: display_ix,
                offset_in_item: px(0.),
            });
        } else {
            let mut cache = self.cache.borrow_mut();
            cache.pending_scroll_to_transcript_index = Some(index);
            cache.dirty = true;
        }
    }

    fn focus_interaction_in_active_thread(
        &self,
        list_state: &ListState,
        scroll_anchor: &mut ScrollAnchorState,
        thread: &ThreadSummary,
        interaction_id: &str,
    ) {
        self.sync_with_thread(list_state, thread);
        if let Some(ScrollCommand::RevealItem { index }) =
            scroll_anchor.focus_interaction(&thread.transcript, interaction_id)
        {
            let resolved = self
                .cache
                .borrow()
                .projection
                .enclosing_groups_for_transcript_index(index);
            if let Some((display_ix, turn_to_expand, group_to_expand)) = resolved {
                self.expand_enclosing_for_jump(
                    list_state,
                    &thread.id,
                    display_ix,
                    turn_to_expand.as_deref(),
                    group_to_expand.as_deref(),
                );
                list_state.pause_following_tail();
                list_state.scroll_to(ListOffset {
                    item_ix: display_ix,
                    offset_in_item: px(0.),
                });
            }
        }
    }

    fn remeasure_item(&self, list_state: &ListState, index: usize) {
        let resolved = {
            let cache = self.cache.borrow();
            if !cache.dirty && list_state.item_count() == cache.projection.rows.len() {
                cache.projection.display_row_for_transcript_index(index)
            } else {
                None
            }
        };
        if let Some(display_ix) = resolved {
            list_state.remeasure_items(display_ix..display_ix + 1);
        } else {
            let mut cache = self.cache.borrow_mut();
            cache.pending_remeasure_transcript_indices.push(index);
            cache.dirty = true;
        }
    }

    fn apply_tail_stream_update(
        &self,
        list_state: &ListState,
        scroll_anchor: &ScrollAnchorState,
        result: StreamApplyResult,
    ) {
        let should_follow = scroll_anchor.on_tail_appended() == ScrollCommand::ScrollToBottom;
        match result {
            StreamApplyResult::UpdatedExisting { index } => {
                let resolved = {
                    let cache = self.cache.borrow();
                    if !cache.dirty && list_state.item_count() == cache.projection.rows.len() {
                        cache.projection.display_row_for_transcript_index(index)
                    } else {
                        None
                    }
                };
                if let Some(display_ix) = resolved {
                    list_state.remeasure_items(display_ix..display_ix + 1);
                    if should_follow {
                        list_state.set_follow_mode(FollowMode::Tail);
                        list_state.scroll_to_end();
                    }
                } else {
                    let mut cache = self.cache.borrow_mut();
                    cache.pending_remeasure_transcript_indices.push(index);
                    cache.dirty = true;
                    if should_follow {
                        cache.pending_scroll_to_bottom = true;
                    }
                }
            }
            StreamApplyResult::AppendedNew { index } => {
                let mut cache = self.cache.borrow_mut();
                cache.pending_remeasure_transcript_indices.push(index);
                cache.dirty = true;
                if should_follow {
                    cache.pending_scroll_to_bottom = true;
                }
            }
        }
    }

    fn mark_tail_dirty(&self, remeasure_indices: &[usize], scroll_to_bottom: bool) {
        let mut cache = self.cache.borrow_mut();
        cache
            .pending_remeasure_transcript_indices
            .extend_from_slice(remeasure_indices);
        cache.dirty = true;
        if scroll_to_bottom {
            cache.pending_scroll_to_bottom = true;
        }
    }

    fn top_anchor_snapshot(
        &self,
        list_state: &ListState,
        thread: &ThreadSummary,
    ) -> Option<(String, f32)> {
        self.sync_with_thread(list_state, thread);
        let top = list_state.logical_scroll_top();
        let raw_ix = self
            .cache
            .borrow()
            .projection
            .rows
            .get(top.item_ix)
            .map(TranscriptDisplayRow::first_transcript_index)?;
        let item = thread.transcript.get(raw_ix)?;
        Some((item.id().to_string(), f32::from(top.offset_in_item)))
    }

    fn apply_history_prepend(
        &self,
        list_state: &ListState,
        scroll_anchor: &mut ScrollAnchorState,
        thread: &ThreadSummary,
        prepended_count: usize,
        fallback_top: Option<(String, f32)>,
    ) {
        if prepended_count == 0 {
            return;
        }
        let preview_projection = build_transcript_display_projection(&thread.transcript);
        migrate_expanded_tool_groups_for_prepend(
            &mut self.expanded.borrow_mut(),
            &thread.id,
            &thread.transcript,
            &preview_projection.rows,
        );
        migrate_expanded_turn_processes_for_prepend(
            &mut self.expanded_turns.borrow_mut(),
            &thread.id,
            &thread.transcript,
            &preview_projection.rows,
        );
        self.sync_with_thread(list_state, thread);
        let fallback_ref = fallback_top
            .as_ref()
            .map(|(id, offset)| (id.as_str(), *offset));
        if let ScrollCommand::ScrollToItemOffset { index, offset_px } =
            scroll_anchor.on_history_prepended(&thread.transcript, fallback_ref)
        {
            let display_ix = self
                .cache
                .borrow()
                .projection
                .display_row_for_transcript_index(index);
            if let Some(display_ix) = display_ix {
                list_state.pause_following_tail();
                list_state.scroll_to(ListOffset {
                    item_ix: display_ix,
                    offset_in_item: px(offset_px),
                });
            }
        }
    }

    fn show_load_earlier_banner(
        &self,
        list_state: &ListState,
        active_thread_id: Option<&str>,
        thread: &ThreadSummary,
    ) -> bool {
        // Guard (`P2-3`): only sync when `thread` matches the currently displayed thread so a
        // coexisting local selection never resets an active remote thread's `ListState`.
        let cache_matches = self.cache.borrow().thread_id.as_deref() == Some(thread.id.as_str());
        if active_thread_id == Some(thread.id.as_str()) && cache_matches {
            self.sync_with_thread(list_state, thread);
        }
        if !thread.has_more_history() {
            return false;
        }
        let top = list_state.logical_scroll_top();
        top.item_ix <= 1 || list_state.max_offset_for_scrollbar().y <= px(0.)
    }
}

/// Tracks unseen tail activity while the reader is scrolled off the bottom (`005` / C1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetachedUpdates {
    pub new_message_count: usize,
    pub tail_changed: bool,
    pub last_appended_id: Option<String>,
    pub seen_appended_ids: BTreeSet<String>,
    pub is_remote_unreliable: bool,
}

impl DetachedUpdates {
    pub fn clear(&mut self) {
        self.new_message_count = 0;
        self.tail_changed = false;
        self.last_appended_id = None;
        self.seen_appended_ids.clear();
        self.is_remote_unreliable = false;
    }

    pub fn record_message_appended(&mut self, item_id: &str) {
        if self.seen_appended_ids.insert(item_id.to_string()) {
            self.new_message_count = self.new_message_count.saturating_add(1);
            self.last_appended_id = Some(item_id.to_string());
        }
        self.tail_changed = true;
    }

    pub fn record_tail_changed(&mut self, is_remote_unreliable: bool) {
        self.tail_changed = true;
        if is_remote_unreliable {
            self.is_remote_unreliable = true;
        }
    }

    pub fn format_jump_label(&self, is_running: bool) -> String {
        if self.new_message_count > 0 {
            if is_running {
                format!("{} 条新消息 · 运行中", self.new_message_count)
            } else {
                format!("{} 条新消息", self.new_message_count)
            }
        } else if self.is_remote_unreliable && self.tail_changed {
            "有更新".to_string()
        } else if self.tail_changed && is_running {
            "有新输出 · 运行中".to_string()
        } else if self.tail_changed {
            "有新输出".to_string()
        } else if is_running {
            "回到底部 · 运行中".to_string()
        } else {
            "回到底部".to_string()
        }
    }
}

/// Stateful GPUI controller bridging `workbench_core`'s pure transcript state machines
/// (`ScrollAnchorState`, `StreamDeltaBatcher`) with `gpui::ListState` and `gpui-component`
/// `TextViewState` / window-level `TextSelection` (`V3-11`).
pub struct TranscriptController {
    pub active_thread_id: Option<String>,
    pub list_state: ListState,
    pub scroll_anchor: ScrollAnchorState,
    pub detached_updates: DetachedUpdates,
    pub selection_scope: TextSelectionScopeId,
    pub text_views: TranscriptTextViewCache,
    pub focused_annotation_id: Option<String>,
    pub focus_handle: FocusHandle,
    pub stream_batcher: StreamDeltaBatcher,
    pub stream_started_at: Instant,
    stream_flush_task: Option<Task<()>>,
    copied_feedback_key: Option<String>,
    copied_clear_task: Option<Task<()>>,
    pub(crate) tool_pages: BTreeMap<String, (usize, gpui::UniformListScrollHandle)>,
    grouping: ToolGroupViewState,
}

impl TranscriptController {
    pub fn new(
        initial_thread_id: Option<String>,
        initial_count: usize,
        weak_shell: WeakEntity<WorkbenchShell>,
        cx: &mut Context<WorkbenchShell>,
    ) -> Self {
        let list_state = ListState::new(initial_count, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        list_state.set_follow_mode(FollowMode::Tail);
        if initial_count > 0 {
            list_state.scroll_to_end();
        }
        list_state.set_scroll_handler(move |_, _, cx| {
            let weak = weak_shell.clone();
            // Defer until GPUI releases `ListState`'s internal `RefCell` borrow.
            cx.defer(move |cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.on_transcript_scrolled(cx);
                });
            });
        });

        Self {
            active_thread_id: initial_thread_id.clone(),
            list_state,
            scroll_anchor: ScrollAnchorState::AtBottom,
            detached_updates: DetachedUpdates::default(),
            selection_scope: TextSelectionScopeId::default(),
            text_views: TranscriptTextViewCache::default(),
            focused_annotation_id: None,
            focus_handle: cx.focus_handle(),
            stream_batcher: StreamDeltaBatcher::default(),
            stream_started_at: Instant::now(),
            stream_flush_task: None,
            copied_feedback_key: None,
            copied_clear_task: None,
            tool_pages: BTreeMap::new(),
            grouping: ToolGroupViewState::new(initial_thread_id),
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.stream_started_at.elapsed().as_millis() as u64
    }

    pub fn set_stream_flush_task(&mut self, task: Option<Task<()>>) {
        self.stream_flush_task = task;
    }

    pub fn has_stream_flush_task(&self) -> bool {
        self.stream_flush_task.is_some()
    }

    /// Synchronizes the virtualized `ListState` and cached display projection with `thread`.
    /// Uses minimal prefix/suffix diffing so streaming deltas never reset earlier rows or selection.
    pub fn sync_with_thread(&self, thread: &ThreadSummary) {
        self.grouping.sync_with_thread(&self.list_state, thread);
    }

    /// Reads one display row safely during `gpui::list` item rendering (never mutates `ListState`).
    pub(crate) fn display_row_at(
        &self,
        thread: &ThreadSummary,
        display_ix: usize,
    ) -> Option<(TranscriptDisplayRow, usize)> {
        self.grouping.display_row_at(thread, display_ix)
    }

    pub fn is_tool_group_expanded(&self, thread_id: &str, group_key: &str) -> bool {
        self.grouping.is_tool_group_expanded(thread_id, group_key)
    }

    pub fn is_turn_process_expanded(&self, thread_id: &str, turn_key: &str) -> bool {
        self.grouping.is_turn_process_expanded(thread_id, turn_key)
    }

    pub fn toggle_turn_process(
        &mut self,
        thread_id: &str,
        turn_key: &str,
        active_thread: Option<&ThreadSummary>,
    ) -> bool {
        self.grouping.toggle_turn_process(
            &self.list_state,
            &mut self.scroll_anchor,
            thread_id,
            turn_key,
            active_thread,
        )
    }

    pub fn toggle_tool_group(
        &mut self,
        thread_id: &str,
        group_key: &str,
        active_thread: Option<&ThreadSummary>,
    ) -> bool {
        self.grouping.toggle_tool_group(
            &self.list_state,
            &mut self.scroll_anchor,
            thread_id,
            group_key,
            active_thread,
        )
    }

    /// Scrolls the active thread's virtual list to raw `transcript_index`, automatically expanding
    /// the enclosing turn process section and/or tool-call group when `expand_group` is `true`.
    pub fn scroll_to_transcript_item_in_thread(
        &mut self,
        thread: &ThreadSummary,
        transcript_index: usize,
        expand_group: bool,
    ) -> Option<usize> {
        self.grouping.scroll_to_transcript_item_in_thread(
            &self.list_state,
            &mut self.scroll_anchor,
            thread,
            transcript_index,
            expand_group,
        )
    }

    /// Remeasures the display row owning `transcript_index` after synchronizing with `thread`.
    pub fn remeasure_transcript_item_in_thread(
        &self,
        thread: &ThreadSummary,
        transcript_index: usize,
    ) {
        self.grouping.remeasure_transcript_item_in_thread(
            &self.list_state,
            thread,
            transcript_index,
        );
    }

    /// Resets virtual list bookkeeping and synchronously evicts all cached `Entity<TextViewState>`
    /// instances & highlight caches when switching active thread (or entering empty state).
    pub fn reset_for_thread(
        &mut self,
        thread: Option<&ThreadSummary>,
        focused_interaction_id: Option<&str>,
    ) {
        let next_tid = thread.map(|t| t.id.clone());
        self.active_thread_id = next_tid.clone();
        self.text_views.evict_for_thread_switch(next_tid);
        self.tool_pages.clear();
        self.focused_annotation_id = None;
        self.scroll_anchor = ScrollAnchorState::AtBottom;
        self.detached_updates.clear();
        self.grouping.reset_for_thread(
            &self.list_state,
            &mut self.scroll_anchor,
            thread,
            focused_interaction_id,
        );
    }

    /// Scrolls the virtualized transcript list to raw `index` and pauses tail-following so an
    /// annotation anchor jump (`reveal_range`) or search hit can bring the exact row into view.
    /// If the target falls inside a collapsed turn process or tool group, it is automatically expanded.
    pub fn scroll_to_item(&mut self, index: usize) {
        self.grouping
            .scroll_to_item(&self.list_state, &mut self.scroll_anchor, index);
    }

    /// Scrolls the already-active thread's virtual list to reveal `interaction_id`.
    pub fn focus_interaction_in_active_thread(
        &mut self,
        thread: &ThreadSummary,
        interaction_id: &str,
    ) {
        self.grouping.focus_interaction_in_active_thread(
            &self.list_state,
            &mut self.scroll_anchor,
            thread,
            interaction_id,
        );
    }

    /// Reconciles `ScrollAnchorState` from `ListState` after a user scroll event settles.
    pub fn sync_scroll_anchor(&mut self, thread: Option<&ThreadSummary>) {
        if let Some(thread) = thread {
            self.sync_with_thread(thread);
        }
        let max_scroll_y = self.list_state.max_offset_for_scrollbar().y;
        let at_bottom = max_scroll_y <= px(0.)
            || self.list_state.is_following_tail()
            || self.list_state.is_scrolled_to_end().unwrap_or(false)
            || (-self.list_state.scroll_px_offset_for_scrollbar().y) >= max_scroll_y - px(1.0);
        let top = self.list_state.logical_scroll_top();
        let top_raw_ix = self
            .grouping
            .cache
            .borrow()
            .projection
            .rows
            .get(top.item_ix)
            .map(TranscriptDisplayRow::first_transcript_index);
        let top_item_id = thread
            .and_then(|t| top_raw_ix.and_then(|ix| t.transcript.get(ix)))
            .map(TranscriptItem::id);

        self.scroll_anchor
            .on_user_scroll(at_bottom, top_item_id, f32::from(top.offset_in_item));
        if at_bottom {
            self.detached_updates.clear();
        }
    }

    pub fn record_detached_message_appended(&mut self, item_id: &str) {
        if !self.scroll_anchor.is_at_bottom() {
            self.detached_updates.record_message_appended(item_id);
        }
    }

    pub fn record_detached_tail_changed(&mut self, is_remote_unreliable: bool) {
        if !self.scroll_anchor.is_at_bottom() {
            self.detached_updates
                .record_tail_changed(is_remote_unreliable);
        }
    }

    pub fn jump_to_bottom_label(&self, is_running: bool) -> String {
        self.detached_updates.format_jump_label(is_running)
    }

    /// Restores a previously captured top visible item ID + pixel offset after layout/height
    /// transitions while Detached so reading position never jumps (`005` / C1 + A3 + D2).
    pub fn restore_top_anchor_snapshot(
        &mut self,
        thread: &ThreadSummary,
        snapshot: Option<(String, f32)>,
    ) {
        if self.scroll_anchor.is_at_bottom() {
            return;
        }
        let Some((item_id, offset)) = snapshot else {
            return;
        };
        if let Some(raw_ix) = thread.transcript.iter().position(|it| it.id() == item_id)
            && let Some(row_ix) = self.scroll_to_transcript_item_in_thread(thread, raw_ix, false)
        {
            self.list_state.scroll_to(gpui::ListOffset {
                item_ix: row_ix,
                offset_in_item: px(offset),
            });
            self.scroll_anchor
                .on_user_scroll(false, Some(&item_id), offset);
        }
    }

    /// Remeasures the virtual list row containing raw `index` after height-changing state updates
    /// (e.g. expanding/collapsing a tool card or resolving an inline interaction card).
    pub fn remeasure_item(&mut self, index: usize) {
        self.grouping.remeasure_item(&self.list_state, index);
    }

    /// Remeasures the last rendered virtual list row (e.g. when the tail-mounted Scheme C
    /// watchdog timeline appears, changes phase, expands/collapses, or clears).
    pub fn remeasure_last_display_row(&self) {
        let count = self.list_state.item_count();
        if count > 0 {
            self.list_state.remeasure_items(count - 1..count);
            if self.scroll_anchor.is_at_bottom() {
                self.list_state.set_follow_mode(FollowMode::Tail);
                self.list_state.scroll_to_end();
            }
        }
    }

    /// Applies a batched tail streaming update without disturbing earlier rows or active selection.
    pub fn apply_tail_stream_update(&mut self, result: StreamApplyResult) {
        self.grouping
            .apply_tail_stream_update(&self.list_state, &self.scroll_anchor, result);
    }

    /// Appends a user-submitted turn at the tail and snaps back to bottom.
    pub fn on_user_message_appended(&mut self, _new_index: usize) {
        let _ = self.scroll_anchor.jump_to_bottom();
        self.grouping.mark_tail_dirty(&[], true);
    }

    /// Appends a tail item (assistant message, background Delegation/WatchWake receipt,
    /// queued dispatch, or remote update) while strictly respecting the user's current
    /// scroll anchor (`005` / C1): never hijacks a `Detached` reader back to bottom.
    pub fn on_tail_item_appended_respecting_anchor(
        &mut self,
        item_id: Option<&str>,
        is_remote_unreliable: bool,
    ) {
        let should_follow = self.scroll_anchor.on_tail_appended() == ScrollCommand::ScrollToBottom;
        if !should_follow {
            if let Some(id) = item_id {
                self.record_detached_message_appended(id);
            } else {
                self.record_detached_tail_changed(is_remote_unreliable);
            }
        }
        self.grouping.mark_tail_dirty(&[], should_follow);
    }

    /// Updates virtualized rows after stopping an active turn (remeasures interrupted tools
    /// and synchronizes the stop audit notice on next render sync).
    pub fn on_turn_stopped(&mut self, _notice_index: usize, interrupted_tools: &[usize]) {
        let should_follow = self.scroll_anchor.on_tail_appended() == ScrollCommand::ScrollToBottom;
        self.grouping
            .mark_tail_dirty(interrupted_tools, should_follow);
    }

    /// Snapshots the top visible item ID & pixel offset before prepending older history pages.
    pub fn top_anchor_snapshot(&self, thread: &ThreadSummary) -> Option<(String, f32)> {
        self.grouping.top_anchor_snapshot(&self.list_state, thread)
    }

    /// Splices older display rows at the front and applies anchor compensation so
    /// the reader stays locked on the same message without jumping to top or bottom.
    pub fn apply_history_prepend(
        &mut self,
        thread: &ThreadSummary,
        prepended_count: usize,
        fallback_top: Option<(String, f32)>,
    ) {
        self.grouping.apply_history_prepend(
            &self.list_state,
            &mut self.scroll_anchor,
            thread,
            prepended_count,
            fallback_top,
        );
    }

    /// Appends newer display rows loaded via `LoadNewerTranscriptPage` while strictly
    /// preserving the reader's current viewport position instead of snapping to the tail (`WO-115`).
    pub fn apply_history_append(
        &mut self,
        thread: &ThreadSummary,
        fallback_top: Option<(String, f32)>,
    ) {
        self.list_state.pause_following_tail();
        self.sync_with_thread(thread);
        if let Some((item_id, offset)) = fallback_top
            && let Some(raw_ix) = thread.transcript.iter().position(|it| it.id() == item_id)
            && let Some(row_ix) = self
                .grouping
                .cache
                .borrow()
                .projection
                .display_row_for_transcript_index(raw_ix)
        {
            self.list_state.scroll_to(ListOffset {
                item_ix: row_ix,
                offset_in_item: px(offset),
            });
            self.scroll_anchor
                .on_user_scroll(false, Some(&item_id), offset);
        } else {
            self.sync_scroll_anchor(Some(thread));
        }
    }

    pub fn jump_to_bottom(&mut self) {
        let _ = self.scroll_anchor.jump_to_bottom();
        self.detached_updates.clear();
        self.list_state.set_follow_mode(FollowMode::Tail);
        self.list_state.scroll_to_end();
    }

    pub fn show_jump_to_bottom(&self) -> bool {
        self.scroll_anchor.show_jump_to_bottom()
    }

    /// Returns the raw `thread.transcript` index corresponding to the top visible virtual-list row
    /// (`WO-028`), used by the left Prompt Anchor Rail to keep the active tick synchronized on scroll.
    pub fn top_visible_transcript_index(&self, thread: &ThreadSummary) -> Option<usize> {
        let top = self.list_state.logical_scroll_top();
        let cache = self.grouping.cache.borrow();
        let cache_valid = !cache.dirty
            && cache.thread_id.as_deref() == Some(thread.id.as_str())
            && cache.projection.item_to_row.len() == thread.transcript.len();
        if cache_valid {
            return cache
                .projection
                .rows
                .get(top.item_ix)
                .map(TranscriptDisplayRow::first_transcript_index);
        }
        drop(cache);
        let fallback = build_transcript_display_projection(&thread.transcript);
        fallback
            .rows
            .get(top.item_ix)
            .map(TranscriptDisplayRow::first_transcript_index)
    }

    pub fn show_load_earlier_banner(&self, thread: &ThreadSummary) -> bool {
        self.grouping.show_load_earlier_banner(
            &self.list_state,
            self.active_thread_id.as_deref(),
            thread,
        )
    }

    /// Returns `true` when the transcript list is at the top boundary (`item_ix == 0` with
    /// `offset_in_item <= 1px`) or does not overflow vertically.
    pub fn is_at_top_boundary(&self) -> bool {
        let top = self.list_state.logical_scroll_top();
        (top.item_ix == 0 && top.offset_in_item <= px(1.))
            || self.list_state.max_offset_for_scrollbar().y <= px(0.)
    }

    /// Returns `true` when the transcript list is at or near the bottom boundary (within 24px
    /// of max scroll offset, following tail, or non-overflowing) (`WO-115`).
    pub fn is_at_bottom_boundary(&self) -> bool {
        let max_scroll_y = self.list_state.max_offset_for_scrollbar().y;
        max_scroll_y <= px(0.)
            || self.list_state.is_following_tail()
            || self.list_state.is_scrolled_to_end().unwrap_or(false)
            || (-self.list_state.scroll_px_offset_for_scrollbar().y) >= max_scroll_y - px(24.0)
    }

    pub fn copied_feedback_key(&self) -> Option<&str> {
        self.copied_feedback_key.as_deref()
    }

    pub fn mark_copied(&mut self, key: String, cx: &mut Context<WorkbenchShell>) {
        self.copied_feedback_key = Some(key);
        self.copied_clear_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(COPIED_FEEDBACK_DURATION)
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.clear_copied_feedback(cx);
            });
        }));
    }

    pub fn clear_copied_feedback(&mut self) {
        self.copied_feedback_key = None;
        self.copied_clear_task = None;
    }
}

pub struct ThreadSheetProps<'a> {
    /// A full-width shell supplies its own title bar and one compact context row.
    pub shell_context: Option<AnyElement>,
    pub metrics: &'a LayoutMetrics,
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub chrome_mode: WindowChromeMode,
    pub store: &'a WorkbenchStore,
    pub composer: &'a Entity<TextareaState>,
    pub can_send: bool,
    pub draft_image_thumbnails: &'a BTreeMap<String, Arc<Image>>,
    pub is_submitting: bool,
    pub is_composing: bool,
    pub open_composer_menu: Option<ComposerPopupMenu>,
    pub workspace_quick_menu: Option<WorkspaceQuickMenuTarget>,
    pub header_more_menu_open: bool,
    pub list_state: ListState,
    pub transcript_focus: FocusHandle,
    pub focus_rings: &'a crate::theme::FocusRingRegistry,
    pub show_jump_to_bottom: bool,
    pub jump_to_bottom_label: String,
    pub watchdog_alerts: &'a [workbench_core::command::WatchdogAlertEntry],
    pub watchdog_expanded_alert_ids: &'a HashSet<String>,
    pub watchdog_recovered_notice: Option<&'a watchdog::WatchdogRecoveredNotice>,
    pub show_load_earlier: bool,
    pub archived_pages_remaining: usize,
    // Retained for the legacy `WorkbenchShell` constructor (`layout/view.rs`); the old top-bar
    // `render_agy_plan_strip` was migrated to the collapsible composer plan shelf (`WO-050` AC-3).
    #[allow(dead_code)]
    pub agy_plan_expanded: bool,
    pub core_error: Option<&'a str>,
    pub prompt_anchors: &'a [ThreadPromptAnchor],
    pub active_prompt_anchor_id: Option<&'a str>,
    // Retained for the WO-036 shell constructor. Hover and scrolling are local to the rail.
    #[allow(dead_code)]
    pub hovered_prompt_anchor_index: Option<usize>,
    pub pending_prompt_anchor_jump_item_id: Option<&'a str>,
    #[allow(dead_code)]
    pub prompt_rail_scroll: &'a ScrollHandle,
    pub main_content_resizing_side: Option<MainContentResizeSide>,
    pub shell: WeakEntity<WorkbenchShell>,
}

pub fn render_thread_sheet(
    theme: &GpuiTheme,
    props: ThreadSheetProps<'_>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let metrics = props.metrics;
    let store = props.store;
    let active_remote = store.active_remote_thread();
    let active_remote_draft = store.remote_new_thread_draft.as_ref();
    let active_thread = store.active_display_thread();
    let workspace_name_owned = active_remote
        .map(|r| {
            let ws_name = store
                .remote_host_states
                .get(&r.host_id)
                .and_then(|hs| {
                    hs.shared_workspaces
                        .iter()
                        .find(|sw| sw.shared_workspace_id == r.shared_workspace_id)
                        .map(|sw| sw.name.as_str())
                })
                .unwrap_or(r.shared_workspace_id.as_str());
            format!("@{} · {}", r.host_display_name, ws_name)
        })
        .or_else(|| active_remote_draft.map(|d| d.header_label()))
        .or_else(|| store.active_thread_workspace().map(|w| w.name.clone()))
        .unwrap_or_else(|| "未选择工作区".to_string());
    let workspace_name = workspace_name_owned.as_str();
    let active_harness = store.active_harness();
    let active_models = store.active_available_models();
    let active_selected_model = store.active_selected_model();
    let active_thinking_level = store.active_thinking_level();
    let active_thinking_levels = store.active_thinking_levels();
    let active_agy_bg = store
        .active_thread()
        .filter(|t| t.harness == HarnessKind::Agy)
        .and_then(|t| store.agy_background_status_for(&t.id));
    let active_worktree = if active_remote.is_none() {
        store
            .active_thread()
            .and_then(|t| store.thread_worktree_for(&t.id))
    } else {
        None
    };
    let active_fork_info = if active_remote.is_none() {
        store
            .active_thread()
            .and_then(|t| store.thread_fork_for(&t.id))
    } else {
        None
    };
    let is_agy_bg_listening_only = active_remote.is_none()
        && active_thread.is_some_and(|t| {
            t.harness == HarnessKind::Agy
                && !t.has_pending_interactions()
                && t.state
                    .running_summary()
                    .is_some_and(|s| s.starts_with("后台监听中"))
        });
    // R-009: include NeedsAttention / pending interactions so users can stop & settle from the dock;
    // when agy foreground turn ended and only background listening remains, keep Send available.
    let is_running = if let Some(remote) = active_remote {
        remote.summary.state.is_running()
    } else {
        active_thread.is_some_and(|t| {
            (t.state.is_running() && !is_agy_bg_listening_only)
                || t.state == ThreadRunState::NeedsAttention
                || t.has_pending_interactions()
        })
    };
    let turn_metrics = store.active_turn_metrics();
    let state_label = if let Some(remote) = active_remote {
        Some(match &remote.summary.state {
            ThreadRunState::Running { .. } => "远端运行中",
            ThreadRunState::NeedsAttention => "远端待审批",
            ThreadRunState::Completed => "远端已完成",
            ThreadRunState::Idle => "远端实时订阅中",
        })
    } else if is_agy_bg_listening_only
        || active_agy_bg.is_some_and(AgyBackgroundStatus::is_listening)
    {
        Some("后台监听中")
    } else {
        active_thread.map(|t| t.state.label())
    };
    let remote_host_name = active_remote
        .map(|r| r.host_display_name.as_str())
        .or_else(|| active_remote_draft.map(|d| d.host_display_name.as_str()));
    let (status_left, status_right) = format_composer_status_strip(
        &turn_metrics,
        state_label,
        remote_host_name,
        active_thread.is_none(),
    );
    let status_left = match props.core_error {
        Some(err) => format!("提示：{err}"),
        None => status_left,
    };
    let active_draft_key = store.active_composer_draft_key();
    let file_drop_border = theme.brand;
    let file_drop_bg = theme.accent_soft;

    div()
        .id("workbench-thread-sheet")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .rounded_tl(theme.r_canvas)
        .bg(theme.panel)
        .border_t_1()
        .border_l_1()
        .border_color(theme.line)
        .can_drop(|value, _, _| value.is::<gpui::ExternalPaths>())
        .drag_over::<gpui::ExternalPaths>(move |style, _, _, _| {
            style.border_color(file_drop_border).bg(file_drop_bg)
        })
        .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
            this.drop_external_paths_into_composer(paths.paths(), cx);
        }))
        .overflow_hidden()
        .when_none(&props.shell_context, |sheet| {
            sheet
                // Exact 48 DIP thread header: `项目名 / 会话名 [Harness] [⋯] [◨]`
                .child(render_thread_header(
                    theme,
                    metrics,
                    props.chrome_mode,
                    workspace_name,
                    active_remote,
                    active_thread,
                    active_harness,
                    props.workspace_quick_menu == Some(WorkspaceQuickMenuTarget::Header),
                    props.header_more_menu_open,
                    props.focus_rings,
                    window,
                    cx,
                ))
                // V3-07: Lightweight single-line Worktree branch strip (full path lives in Right Inspector)
                .when_some(active_worktree, |sheet, wt| {
                    sheet.child(render_thread_worktree_strip(theme, wt))
                })
                // V3-19: Fork origin bar with clickable jump-back to source thread & mandatory disk disclaimer
                .when_some(active_fork_info, |sheet, fork| {
                    sheet.child(render_thread_fork_strip(theme, fork, cx))
                })
        })
        .children(props.shell_context)
        // Either centered empty state (M0-05) or virtualized active thread transcript (M0-06/07)
        .when(active_thread.is_none(), |sheet| {
            sheet.child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .child(render_empty_state(
                        theme,
                        store,
                        props.composer,
                        props.can_send,
                        props.draft_image_thumbnails,
                        props.is_submitting,
                        props.is_composing,
                        props.open_composer_menu,
                        &turn_metrics,
                        workspace_name,
                        active_harness,
                        &active_models,
                        &active_thinking_levels,
                        props.workspace_quick_menu == Some(WorkspaceQuickMenuTarget::EmptyState),
                        props.core_error.is_some(),
                        metrics.main_content_width,
                        status_left.clone(),
                        status_right.clone(),
                        props.watchdog_alerts,
                        props.watchdog_expanded_alert_ids,
                        props.watchdog_recovered_notice,
                        props.shell.clone(),
                        window,
                        cx,
                    ))
                    .children(render_main_content_resizers(
                        theme,
                        metrics,
                        props.main_content_resizing_side,
                        props.focus_rings,
                        cx,
                    )),
            )
        })
        .when_some(active_thread, |sheet, thread| {
            let disconnect_banner = if active_remote.is_none() {
                store.disconnect_banner_for(&thread.id).cloned()
            } else {
                None
            };
            let resync_notice = active_remote.and_then(|r| r.resync_notice.clone());
            let active_tid = thread.id.clone();
            sheet
                .when_some(resync_notice, |s, notice| {
                    s.child(
                        div()
                            .px(px(14.))
                            .py(px(5.))
                            .bg(theme.accent_soft)
                            .border_b_1()
                            .border_color(theme.brand.opacity(0.32))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.accent_ink)
                            .child(notice),
                    )
                })
                .child(render_thread_transcript_body(
                    theme,
                    thread,
                    active_fork_info,
                    props.list_state.clone(),
                    props.transcript_focus.clone(),
                    props.show_jump_to_bottom,
                    props.jump_to_bottom_label.clone(),
                    props.watchdog_alerts,
                    props.watchdog_expanded_alert_ids,
                    props.watchdog_recovered_notice,
                    props.show_load_earlier,
                    props.archived_pages_remaining,
                    props.viewport_width,
                    props.viewport_height,
                    metrics,
                    props.main_content_resizing_side,
                    props.focus_rings,
                    props.prompt_anchors,
                    props.active_prompt_anchor_id,
                    window,
                    props.pending_prompt_anchor_jump_item_id,
                    props.shell.clone(),
                    cx,
                ))
                .child(
                    div()
                        .px(px(
                            if metrics.is_drawer_mode || metrics.main_width < 480.0 {
                                10.
                            } else {
                                18.
                            },
                        ))
                        .pb(px(14.))
                        .pt(px(6.))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .w_full()
                                .max_w(px(
                                    metrics.main_content_width + MAIN_CONTENT_COMPOSER_EXTRA,
                                ))
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .when_some(disconnect_banner, |dock, banner| {
                                    dock.child(render_disconnect_recovery_banner(
                                        theme,
                                        &active_tid,
                                        &banner,
                                        cx,
                                    ))
                                })
                                .child(render_composer_card(
                                    &theme.for_composer(),
                                    ComposerCardProps {
                                        placement: ComposerPlacement::BottomDock,
                                        textarea: props.composer,
                                        can_send: props.can_send,
                                        is_running,
                                        is_submitting: props.is_submitting,
                                        is_composing: props.is_composing,
                                        workspace_name,
                                        active_harness,
                                        is_remote: active_remote.is_some(),
                                        selected_model: active_selected_model.as_ref(),
                                        available_models: &active_models,
                                        thinking_level: active_thinking_level,
                                        available_thinking_levels: &active_thinking_levels,
                                        open_menu: props.open_composer_menu,
                                        references: store
                                            .draft_references_for(active_draft_key.as_deref()),
                                        annotations: store
                                            .draft_annotations_for(active_draft_key.as_deref()),
                                        images: store.draft_images_for(active_draft_key.as_deref()),
                                        files: store.draft_files_for(active_draft_key.as_deref()),
                                        image_thumbnails: props.draft_image_thumbnails,
                                        paired_peers: &store.paired_peers,
                                        turn_metrics: &turn_metrics,
                                        status_left: status_left.clone(),
                                        status_right: status_right.clone(),
                                    },
                                    window,
                                    cx,
                                )),
                        ),
                )
        })
}

fn render_disconnect_recovery_banner(
    theme: &GpuiTheme,
    thread_id: &str,
    banner: &DisconnectBannerState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (title, reason, prompt_text, primary_label, is_retry_prompt) = match banner {
        DisconnectBannerState::PendingCheck {
            prompt_text,
            reason,
            ..
        } => (
            "Codex 连接已断开 · 未自动重发",
            reason.as_str(),
            prompt_text.as_str(),
            "核对并恢复",
            false,
        ),
        DisconnectBannerState::RetryPrompt {
            prompt_text,
            reason,
        } => (
            "原生记录未包含本次回合 · 是否重试发送？",
            reason.as_str(),
            prompt_text.as_str(),
            "重试发送",
            true,
        ),
    };

    let preview_line = prompt_text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(prompt_text)
        .trim();
    let mut preview_chars = preview_line.chars();
    let preview: String = preview_chars.by_ref().take(68).collect();
    let preview = if preview_chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    };

    let primary_tid = thread_id.to_string();
    let dismiss_tid = thread_id.to_string();
    let warn_sig = theme.signal(SignalPriority::Pending);

    div()
        .id("disconnect-recovery-banner")
        .w_full()
        .px(px(12.))
        .py(px(10.))
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_2()
        .border_color(theme.signal_error)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::CircleAlert.path())
                                .size(px(14.))
                                .text_color(warn_sig.ink),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(title),
                        ),
                )
                .when(!preview.is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(format!("待确认提问：{preview}")),
                    )
                })
                .when(!reason.trim().is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .text_color(theme.text_faint)
                            .truncate()
                            .child(reason.to_string()),
                    )
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .id("btn-disconnect-recovery-primary")
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.ink)
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if is_retry_prompt {
                                this.confirm_disconnect_retry(primary_tid.clone(), cx);
                            } else {
                                this.check_disconnect_recovery(primary_tid.clone(), cx);
                            }
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.ink_fg)
                                .child(primary_label),
                        ),
                )
                .child(
                    div()
                        .id("btn-disconnect-recovery-dismiss")
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.dismiss_disconnect_retry(dismiss_tid.clone(), cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_muted)
                                .child("放弃"),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_thread_worktree_strip(theme: &GpuiTheme, wt: &ThreadWorktreeInfo) -> impl IntoElement {
    let branch_label = match wt.base_ref.as_deref() {
        Some(base) if !base.trim().is_empty() => format!("Worktree · {} (base: {base})", wt.branch),
        _ => format!("Worktree · {}", wt.branch),
    };
    div()
        .id("thread-worktree-info-strip")
        .px(px(14.))
        .py(px(4.))
        .bg(theme.inset)
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .flex_shrink_0()
        .child(
            div()
                .px(px(6.))
                .h(px(24.))
                .rounded(theme.r_chip)
                .bg(theme.panel)
                .border_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .flex_shrink_0()
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_muted)
                        .child(branch_label),
                ),
        )
}

/// Renders the top fork origin bar (`V3-19`): mode pill (`原生分叉` / `摘录新建`), clickable
/// source thread jump-back link, and the mandatory `FORK_DISK_DISCLAIMER` notice.
fn render_thread_fork_strip(
    theme: &GpuiTheme,
    fork: &ThreadForkInfo,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let is_fallback = fork.fork_mode == ForkMode::ExcerptFallback;
    let (pill_bg, pill_border, pill_fg) = if is_fallback {
        let sig = theme.signal(SignalPriority::Pending);
        (sig.bg, sig.border, sig.ink)
    } else {
        (theme.panel, theme.line, theme.text_muted)
    };
    let origin_summary = format_fork_origin_summary(fork);
    let source_tid = fork.forked_from_thread_id.clone();
    let source_seq = fork.forked_from_item_seq;
    let fallback_reason = fork
        .fallback_reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    div()
        .id("thread-fork-origin-strip")
        .px(px(14.))
        .py(px(5.))
        .bg(theme.inset)
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(3.))
        .flex_shrink_0()
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .id("thread-fork-mode-pill")
                        .px(px(6.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(pill_bg)
                        .border_1()
                        .border_color(pill_border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(IconName::GitCompare.path())
                                .size(px(11.))
                                .text_color(pill_fg),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(pill_fg)
                                .child(fork.fork_mode.label()),
                        ),
                )
                .when_some(source_tid.clone(), |row, tid| {
                    row.child(
                        div()
                            .id("btn-jump-fork-origin")
                            .px(px(7.))
                            .h(px(26.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.jump_to_fork_origin(tid.clone(), source_seq, window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(origin_summary.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child("· 回看原会话"),
                            ),
                    )
                })
                .when(source_tid.is_none(), |row| {
                    row.child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child(format!("{origin_summary}（原会话已删除）")),
                    )
                })
                .child(
                    div()
                        .id("thread-fork-disk-disclaimer")
                        .ml_auto()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.signal_pending_ink)
                        .child(FORK_DISK_DISCLAIMER),
                ),
        )
        .when_some(fallback_reason, |col, reason| {
            col.child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child(reason),
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_thread_header(
    theme: &GpuiTheme,
    metrics: &LayoutMetrics,
    chrome_mode: WindowChromeMode,
    workspace_name: &str,
    active_remote: Option<&ActiveRemoteThreadState>,
    active_thread: Option<&ThreadSummary>,
    active_harness: HarnessKind,
    workspace_menu_open: bool,
    more_menu_open: bool,
    focus_rings: &crate::theme::FocusRingRegistry,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let right_toggle_icon = if metrics.right_panel_visible {
        IconName::PanelRightClose
    } else {
        IconName::PanelRightOpen
    };
    let thread_title = active_thread
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "新会话".to_string());
    let has_pending = active_thread.is_some_and(ThreadSummary::has_pending_interactions);
    let is_running = active_thread.is_some_and(|t| t.state.is_running());
    let has_unread_changes = active_thread.is_some_and(|t| t.has_unread_changes);
    let harness_label = active_harness.label();
    let is_compact_header = metrics.is_drawer_mode || metrics.main_width < 480.0;
    let press_bg = theme.press_bg();
    let fh_reopen = focus_rings.handle("btn-reopen-sidebar", cx);
    let fh_ws = focus_rings.handle("btn-thread-header-workspace", cx);
    let fh_more = focus_rings.handle("btn-thread-header-more", cx);
    let fh_right = focus_rings.handle("btn-toggle-right-panel", cx);

    // Exact 48 DIP header: `项目名 / 会话名 [Harness] [⋯] [◨]`
    div()
        .id("workbench-thread-header")
        .h(px(THREAD_HEADER_HEIGHT))
        .px(px(if metrics.is_drawer_mode { 10. } else { 12. }))
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(if is_compact_header { 6. } else { 8. }))
        .flex_shrink_0()
        // Reopen sidebar button when left sidebar is collapsed
        .when(!metrics.sidebar_visible, |header| {
            header.child(crate::theme::with_neutral_focus(
                div()
                    .id("btn-reopen-sidebar")
                    .w(px(WINDOW_CONTROL_SIZE))
                    .h(px(WINDOW_CONTROL_SIZE))
                    .rounded(theme.r_control)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(theme.hover))
                    .active(move |s| s.bg(press_bg))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_sidebar(window, cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::PanelLeftOpen.path())
                            .size(px(15.))
                            .text_color(theme.text_muted),
                    ),
                &fh_reopen,
                theme,
            ))
        })
        // Clickable `项目名` / `会话名` [@主机名] [Harness] (with R-003 overflow_hidden protection)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .min_w(px(0.))
                .overflow_hidden()
                .child(
                    crate::theme::with_neutral_focus(
                        div()
                            .id("btn-thread-header-workspace")
                            .h(px(26.))
                            .px(px(7.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .when(workspace_menu_open, |el| el.bg(theme.active))
                            .when(!workspace_menu_open, |el| el.hover(|s| s.bg(theme.hover)))
                            .active(move |s| s.bg(press_bg))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_workspace_quick_menu(
                                    WorkspaceQuickMenuTarget::Header,
                                    cx,
                                );
                            })),
                        &fh_ws,
                        theme,
                    )
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .when(is_compact_header, |el| el.max_w(px(120.)))
                    .when(!is_compact_header, |el| el.flex_shrink_0())
                    .child(
                        div()
                            .when(is_compact_header, |el| el.min_w(px(0.)).truncate())
                            .text_size(px(theme.typo.ui_sm_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(if workspace_menu_open {
                                theme.text
                            } else {
                                theme.text_muted
                            })
                            .child(workspace_name.to_string()),
                    )
                    .child(
                        svg()
                            .path(IconName::ChevronDown.path())
                            .size(px(11.))
                            .flex_shrink_0()
                            .text_color(theme.text_faint),
                    ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text_ghost)
                        .flex_shrink_0()
                        .child("/"),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .truncate()
                        .child(thread_title),
                )
                .when_some(active_remote, |row, remote| {
                    let remote_dot = match &remote.summary.state {
                        ThreadRunState::Running { .. } => theme.signal_running,
                        ThreadRunState::NeedsAttention => theme.signal_pending,
                        _ => theme.signal_idle,
                    };
                    row.child(
                        div()
                            .id("thread-header-remote-host-badge")
                            .px(px(7.))
                            .h(px(26.))
                            .max_w(px(136.))
                            .rounded(theme.r_chip)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(remote_dot)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(format!("@{}", remote.host_display_name)),
                            ),
                    )
                })
                .child(
                    div()
                        .id("thread-header-harness-badge")
                        .px(px(7.))
                        .h(px(26.))
                        .rounded(theme.r_chip)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .when(has_pending || is_running, |badge| {
                            badge.child(div().w(px(6.)).h(px(6.)).rounded_full().bg(
                                if has_pending {
                                    theme.signal_pending
                                } else {
                                    theme.signal_running
                                },
                            ))
                        })
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child(harness_label.to_string()),
                        ),
                ),
        )
        .child(drag_spacer(chrome_mode))
        // `[⋯]` session secondary actions menu trigger (fork, reference, copy ID, inspect, close remote)
        .child(crate::theme::with_neutral_focus(
            div()
                .id("btn-thread-header-more")
                .w(px(WINDOW_CONTROL_SIZE))
                .h(px(WINDOW_CONTROL_SIZE))
                .rounded(theme.r_control)
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .when(more_menu_open, |el| el.bg(theme.active))
                .when(!more_menu_open, |el| el.hover(|s| s.bg(theme.hover)))
                .active(move |s| s.bg(press_bg))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_header_more_menu(cx);
                }))
                .child(
                    svg()
                        .path(IconName::Ellipsis.path())
                        .size(px(15.))
                        .text_color(if more_menu_open {
                            theme.text
                        } else {
                            theme.text_muted
                        }),
                ),
            &fh_more,
            theme,
        ))
        // `[◨]` right session inspector toggle with unread-changes indicator dot
        .child(crate::theme::with_neutral_focus(
            div()
                .id("btn-toggle-right-panel")
                .relative()
                .w(px(WINDOW_CONTROL_SIZE))
                .h(px(WINDOW_CONTROL_SIZE))
                .rounded(theme.r_control)
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .hover(|s| s.bg(theme.hover))
                .active(move |s| s.bg(press_bg))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_right_panel(window, cx);
                }))
                .child(
                    svg()
                        .path(right_toggle_icon.path())
                        .size(px(15.))
                        .text_color(if metrics.right_panel_visible {
                            theme.text
                        } else {
                            theme.text_muted
                        }),
                )
                .when(has_unread_changes, |btn| {
                    btn.child(
                        div()
                            .id("thread-header-right-unread-dot")
                            .absolute()
                            .top(px(5.))
                            .right(px(5.))
                            .w(px(7.))
                            .h(px(7.))
                            .rounded_full()
                            .bg(theme.signal_running),
                    )
                }),
            &fh_right,
            theme,
        ))
        // Windows caption controls relocate here when right panel is collapsed
        .when(
            metrics.controls_slot == WindowControlsSlot::ThreadHeader,
            |header| {
                header
                    .child(div().w(px(1.)).h(px(16.)).bg(theme.line).mx(px(2.)))
                    .child(render_window_controls(theme, window))
            },
        )
}

/// Pure empty-state quick-start mode derived from actual workspace, draft, and core error (`005` / D6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickStartMode {
    PickWorkspace,
    Ready,
    ResumeDraft,
    Blocked,
}

pub fn derive_quick_start_mode(
    has_workspace: bool,
    has_any_draft: bool,
    has_core_error: bool,
) -> QuickStartMode {
    if has_core_error {
        QuickStartMode::Blocked
    } else if !has_workspace {
        QuickStartMode::PickWorkspace
    } else if has_any_draft {
        QuickStartMode::ResumeDraft
    } else {
        QuickStartMode::Ready
    }
}

#[allow(clippy::too_many_arguments)]
fn render_empty_state(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    composer: &Entity<TextareaState>,
    can_send: bool,
    draft_image_thumbnails: &BTreeMap<String, Arc<Image>>,
    is_submitting: bool,
    is_composing: bool,
    open_composer_menu: Option<ComposerPopupMenu>,
    turn_metrics: &workbench_core::model::TurnMetrics,
    workspace_name: &str,
    active_harness: HarnessKind,
    active_models: &[workbench_core::model::ModelOption],
    active_thinking_levels: &[workbench_core::model::ThinkingLevel],
    workspace_menu_open: bool,
    has_core_error: bool,
    content_width: f32,
    status_left: String,
    status_right: String,
    watchdog_alerts: &[workbench_core::command::WatchdogAlertEntry],
    watchdog_expanded_alert_ids: &HashSet<String>,
    watchdog_recovered_notice: Option<&watchdog::WatchdogRecoveredNotice>,
    shell: WeakEntity<WorkbenchShell>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let viewport = window.viewport_size();
    let is_short = f32::from(viewport.height) < 560.0;
    let is_narrow = f32::from(viewport.width) < 760.0;
    let motion_snap = cx
        .try_global::<crate::theme::motion::ShellMotionSnapshot>()
        .cloned()
        .unwrap_or_default();
    let emblem_expand = if motion_snap.ignition_active {
        motion_snap.ignition_emblem_expand
    } else {
        1.0
    };
    let title_wipe = if motion_snap.ignition_active {
        motion_snap.ignition_title_wipe
    } else {
        1.0
    };
    let emblem_arm_px = (12.0 * emblem_expand).round();
    let active_remote_draft = store.remote_new_thread_draft.as_ref();
    let is_remote_draft = active_remote_draft.is_some();
    let active_selected_model = store.active_selected_model();
    let active_thinking_level = store.active_thinking_level();
    let active_draft_key = store.active_composer_draft_key();
    let workspace_label = if let Some(draft) = active_remote_draft {
        draft.header_label()
    } else if store.workspaces.is_empty() {
        "选择本地工作区…".to_string()
    } else {
        workspace_name.to_string()
    };
    let emblem_glow = gpui::BoxShadow {
        color: theme.brand.opacity(0.12),
        offset: gpui::point(px(0.), px(3.)),
        blur_radius: px(18.),
        spread_radius: px(-2.),
        inset: false,
    };

    div()
        .id("workbench-empty-state")
        .relative()
        .flex_1()
        .min_h(px(0.))
        .px(px(if is_narrow { 14. } else { 28. }))
        .py(px(if is_short { 12. } else { 24. }))
        .flex()
        .flex_col()
        .items_center()
        .when(!is_short, |el| el.justify_center())
        .overflow_y_scroll()
        .child(
            div()
                .w_full()
                .max_w(px(content_width))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(if is_short { 10. } else { 16. }))
                // Keep the ignition animation on the same surface as the reading canvas.
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("empty-ignition-emblem")
                                .relative()
                                .w(px(44.))
                                .h(px(44.))
                                .rounded(px(10.))
                                .border_1()
                                .border_color(theme.glass_edge)
                                .shadow(vec![emblem_glow])
                                .flex()
                                .items_center()
                                .justify_center()
                                // Architectural 1px hairline expand arms (0..130ms precision ignition)
                                .when(
                                    motion_snap.ignition_active && emblem_arm_px > 0.0,
                                    |box_el| {
                                        let arm_color = theme.brand.opacity(0.65);
                                        box_el
                                            .child(
                                                div()
                                                    .absolute()
                                                    .left(px(-emblem_arm_px - 4.0))
                                                    .top(px(21.5))
                                                    .w(px(emblem_arm_px))
                                                    .h(px(1.))
                                                    .bg(arm_color),
                                            )
                                            .child(
                                                div()
                                                    .absolute()
                                                    .right(px(-emblem_arm_px - 4.0))
                                                    .top(px(21.5))
                                                    .w(px(emblem_arm_px))
                                                    .h(px(1.))
                                                    .bg(arm_color),
                                            )
                                    },
                                )
                                .child(
                                    img(sb_brand_icon_image())
                                        .size(px(42.))
                                        .rounded(px(9.))
                                        .object_fit(ObjectFit::Contain),
                                ),
                        )
                        .child(
                            div()
                                .id("empty-ignition-title-wipe")
                                .relative()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .text_size(px(if is_short { 20. } else { 24. }))
                                        .line_height(px(if is_short { 28. } else { 32. }))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(crate::window::APP_DISPLAY_NAME),
                                )
                                // Crisp horizontal Block Wipe mask (80..230ms), removed once settled
                                .when(motion_snap.ignition_active && title_wipe < 1.0, |el| {
                                    el.child(
                                        div()
                                            .absolute()
                                            .top_0()
                                            .bottom_0()
                                            .right_0()
                                            .w(gpui::relative((1.0 - title_wipe).clamp(0.0, 1.0)))
                                            .bg(theme.panel)
                                            .border_l_2()
                                            .border_color(theme.brand),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(theme.fonts.ui_sm())
                                .line_height(px(22.))
                                .text_color(theme.text_muted)
                                .child(if is_submitting {
                                    "正在提交，请稍候…"
                                } else {
                                    crate::window::APP_SLOGAN
                                }),
                        ),
                )
                .child(
                    div()
                        .id("btn-empty-workspace-picker")
                        .h(px(28.))
                        .px(px(8.))
                        .min_w(px(0.))
                        .max_w(px(300.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .when(workspace_menu_open, |row| row.bg(theme.active))
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if is_remote_draft {
                                this.start_new_thread(None, window, cx);
                            } else {
                                this.toggle_workspace_quick_menu(
                                    WorkspaceQuickMenuTarget::EmptyState,
                                    cx,
                                );
                            }
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(if is_remote_draft {
                                    IconName::Server.path()
                                } else {
                                    IconName::FolderOpen.path()
                                })
                                .size(px(13.))
                                .flex_shrink_0()
                                .text_color(if is_remote_draft {
                                    theme.signal_running_ink
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .min_w(px(0.))
                                .text_size(theme.fonts.caption())
                                .line_height(px(20.))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if is_remote_draft {
                                    theme.signal_running_ink
                                } else {
                                    theme.text_muted
                                })
                                .truncate()
                                .child(workspace_label.clone()),
                        )
                        .child(
                            svg()
                                .path(if is_remote_draft {
                                    IconName::X.path()
                                } else {
                                    IconName::ChevronDown.path()
                                })
                                .size(px(12.))
                                .flex_shrink_0()
                                .text_color(theme.text_faint),
                        ),
                )
                // Centered composer card (same visual language as the bottom floating dock)
                .child(render_composer_card(
                    &theme.for_composer(),
                    ComposerCardProps {
                        placement: ComposerPlacement::CenteredEmpty,
                        textarea: composer,
                        can_send,
                        is_running: false,
                        is_submitting,
                        is_composing,
                        workspace_name,
                        active_harness,
                        is_remote: is_remote_draft,
                        selected_model: active_selected_model.as_ref(),
                        available_models: active_models,
                        thinking_level: active_thinking_level,
                        available_thinking_levels: active_thinking_levels,
                        open_menu: open_composer_menu,
                        references: store.draft_references_for(active_draft_key.as_deref()),
                        annotations: store.draft_annotations_for(active_draft_key.as_deref()),
                        images: store.draft_images_for(active_draft_key.as_deref()),
                        files: store.draft_files_for(active_draft_key.as_deref()),
                        image_thumbnails: draft_image_thumbnails,
                        paired_peers: &store.paired_peers,
                        turn_metrics,
                        status_left,
                        status_right,
                    },
                    window,
                    cx,
                ))
                // D6: Honest empty-state quick starts (0 submit, real actions, hides once draft is non-empty).
                .child({
                    let draft_key = store.active_thread_id.as_deref();
                    let has_any_draft = !store.draft_for(draft_key).trim().is_empty()
                        || !store.draft_images_for(draft_key).is_empty()
                        || !store.draft_files_for(draft_key).is_empty()
                        || !store.draft_references_for(draft_key).is_empty()
                        || !store.draft_annotations_for(draft_key).is_empty()
                        || cx
                            .try_global::<crate::composer::slash::ConfirmedSlashCommandState>()
                            .and_then(|s| s.active.as_ref())
                            .is_some();
                    let qs_mode = derive_quick_start_mode(
                        !store.workspaces.is_empty(),
                        has_any_draft,
                        has_core_error,
                    );
                    let ws_name = workspace_name.to_string();
                    match qs_mode {
                        QuickStartMode::PickWorkspace => div()
                            .id("empty-quickstart-pick-ws")
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .id("btn-empty-open-local-dir")
                                    .h(px(30.))
                                    .px(px(12.))
                                    .rounded(theme.r_control)
                                    .bg(theme.raised)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.prompt_open_local_workspace(window, cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::FolderPlus.path())
                                            .size(px(13.))
                                            .text_color(theme.text_muted),
                                    )
                                    .child("打开本地目录"),
                            )
                            .child(
                                div()
                                    .id("btn-empty-no-workspace")
                                    .h(px(30.))
                                    .px(px(12.))
                                    .rounded(theme.r_control)
                                    .bg(theme.raised)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.select_uncategorized_workspace(window, cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::Inbox.path())
                                            .size(px(13.))
                                            .text_color(theme.text_muted),
                                    )
                                    .child("不使用工作区"),
                            )
                            .into_any_element(),
                        QuickStartMode::Ready if !is_short => div()
                            .id("empty-quickstart-ready")
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .id("btn-qs-explore-project")
                                    .h(px(30.))
                                    .px(px(12.))
                                    .rounded(theme.r_control)
                                    .bg(theme.raised)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                    .flex()
                                    .items_center()
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text_muted)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.insert_quick_start_prompt(
                                            "请梳理项目入口、运行方式和主要模块，先不要修改文件。"
                                                .to_string(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child("了解项目"),
                            )
                            .child(
                                div()
                                    .id("btn-qs-mention-file")
                                    .h(px(30.))
                                    .px(px(12.))
                                    .rounded(theme.r_control)
                                    .bg(theme.raised)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                    .flex()
                                    .items_center()
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text_muted)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_mention_menu_manual(window, cx);
                                    }))
                                    .child("引用文件 (@)"),
                            )
                            .child(
                                div()
                                    .id("btn-qs-slash-command")
                                    .h(px(30.))
                                    .px(px(12.))
                                    .rounded(theme.r_control)
                                    .bg(theme.raised)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                    .flex()
                                    .items_center()
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text_muted)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_slash_menu_manual(window, cx);
                                    }))
                                    .child("选用指令 (/)"),
                            )
                            .into_any_element(),
                        QuickStartMode::ResumeDraft => div()
                            .id("empty-quickstart-resume")
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .child(format!("继续编写 · {ws_name}"))
                            .into_any_element(),
                        _ => div().into_any_element(),
                    }
                })
                .when_some(
                    watchdog::render_watchdog_inline_timeline(
                        theme,
                        watchdog_alerts,
                        watchdog_expanded_alert_ids,
                        watchdog_recovered_notice,
                        None,
                        shell,
                    ),
                    |col, watchdog_el| col.child(div().w_full().pt(px(8.)).child(watchdog_el)),
                ),
        )
}

/// Renders the lightweight floating recent-workspaces switcher triggered by clicking the header
/// workspace name or the empty-state workspace selector.
#[allow(clippy::too_many_arguments)]
pub fn render_workspace_quick_menu(
    theme: &GpuiTheme,
    target: WorkspaceQuickMenuTarget,
    store: &WorkbenchStore,
    metrics: &LayoutMetrics,
    viewport_width: f32,
    viewport_height: f32,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pulse_gen = cx
        .try_global::<crate::theme::motion::ShellMotionSnapshot>()
        .map_or(0, |s| s.workspace_quick_menu_gen);
    let pulse =
        crate::theme::motion::sample_popover_pulse("popover-pulse-ws-quick", pulse_gen, window, cx);
    const MENU_W: f32 = 256.0;
    let row_count = store.workspaces.len().clamp(1, 7) + 3;
    let menu_h = 46.0 + row_count as f32 * 34.0;
    let sidebar_offset = if metrics.sidebar_visible && !metrics.sidebar_is_drawer {
        metrics.sidebar_width + metrics.outer_gap
    } else {
        0.0
    };
    let (raw_x, raw_y) = match target {
        WorkspaceQuickMenuTarget::Header => {
            let reopen_offset = if !metrics.sidebar_visible { 44.0 } else { 12.0 };
            (
                metrics.outer_gap + sidebar_offset + reopen_offset,
                metrics.outer_gap + THREAD_HEADER_HEIGHT + 4.0,
            )
        }
        WorkspaceQuickMenuTarget::EmptyState => {
            let main_left = metrics.outer_gap + sidebar_offset;
            (
                main_left + (metrics.main_width - MENU_W) * 0.5,
                (viewport_height * 0.40).max(metrics.outer_gap + THREAD_HEADER_HEIGHT + 12.0),
            )
        }
    };
    let clamped_x = raw_x.clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
    let clamped_y = raw_y.clamp(8.0, (viewport_height - menu_h - 8.0).max(8.0));

    let active_ws_id = if store.active_remote_thread.is_none() {
        store
            .active_thread_workspace()
            .map(|w| w.id.as_str())
            .unwrap_or(store.active_workspace_id.as_str())
    } else {
        ""
    };

    div()
        .id("workspace-quick-menu-backdrop")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_workspace_quick_menu(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, _, cx| {
                this.dismiss_workspace_quick_menu(cx);
            }),
        )
        .child(
            div()
                .id("workspace-quick-menu-card")
                .absolute()
                .left(px(clamped_x))
                .top(px(clamped_y - 4.0 * (1.0 - pulse)))
                .opacity(0.88 + 0.12 * pulse)
                .w(px(MENU_W))
                .p(px(5.))
                .rounded(theme.r_shell)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_floating.clone())
                .flex()
                .flex_col()
                .gap(px(2.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                    cx.stop_propagation();
                })
                .when(store.active_remote_thread.is_none() && store.active_thread_workspace().is_some(), |card| {
                    card.child(
                        div()
                            .px(px(4.))
                            .py(px(3.))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .id("btn-quick-ws-open-terminal")
                                    .flex_1()
                                    .h(px(28.))
                                    .px(px(8.))
                                    .rounded(theme.r_control)
                                    .bg(theme.inset)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                    .active(|s| s.bg(theme.active))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(5.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dismiss_workspace_quick_menu(cx);
                                        this.open_active_session_terminal(cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::Terminal.path())
                                            .size(px(13.))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.fonts.caption())
                                            .text_color(theme.text)
                                            .child("打开终端"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-quick-ws-open-folder")
                                    .flex_1()
                                    .h(px(28.))
                                    .px(px(8.))
                                    .rounded(theme.r_control)
                                    .bg(theme.inset)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                    .active(|s| s.bg(theme.active))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(5.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dismiss_workspace_quick_menu(cx);
                                        this.open_active_session_folder(cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::FolderOpen.path())
                                            .size(px(13.))
                                            .text_color(theme.text_muted),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.fonts.caption())
                                            .text_color(theme.text)
                                            .child("打开文件夹"),
                                    ),
                            ),
                    )
                    .child(div().my(px(2.)).h(px(1.)).bg(theme.line))
                })
                .child(
                    div()
                        .px(px(8.))
                        .py(px(4.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .child("最近工作区"),
                )
                .when(store.workspaces.is_empty(), |card| {
                    card.child(
                        div()
                            .px(px(8.))
                            .py(px(6.))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child("暂无已打开的本地工作区"),
                    )
                })
                .child(
                    div()
                        .id("workspace-quick-menu-list")
                        .max_h(px(240.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(store.workspaces.iter().map(|ws| {
                            let ws_id = ws.id.clone();
                            let is_selected = ws.id == active_ws_id;
                            let is_uncategorized =
                                workbench_core::model::is_uncategorized_workspace_id(&ws.id);
                            let ws_display_name = if is_uncategorized {
                                workbench_core::model::UNCATEGORIZED_WORKSPACE_NAME.to_string()
                            } else {
                                ws.name.clone()
                            };
                            div()
                                .id(SharedString::from(format!("btn-quick-ws-{}", ws.id)))
                                .h(px(32.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .when(is_selected, |row| row.bg(theme.active))
                                .when(!is_selected, |row| row.hover(|s| s.bg(theme.hover)))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.switch_workspace_from_quick_menu(
                                        ws_id.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            svg()
                                                .path(if is_uncategorized {
                                                    IconName::Inbox.path()
                                                } else if is_selected {
                                                    IconName::FolderOpen.path()
                                                } else {
                                                    IconName::Folder.path()
                                                })
                                                .size(px(13.))
                                                .flex_shrink_0()
                                                .text_color(if is_selected {
                                                    theme.text
                                                } else {
                                                    theme.text_muted
                                                }),
                                        )
                                        .child(
                                            div()
                                                .min_w(px(0.))
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .font_weight(if is_selected {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::MEDIUM
                                                })
                                                .text_color(theme.text)
                                                .truncate()
                                                .child(ws_display_name),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.))
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_faint)
                                                .child(ws.last_active_label.clone()),
                                        )
                                        .when(is_selected, |right| {
                                            right.child(
                                                svg()
                                                    .path(IconName::Check.path())
                                                    .size(px(12.))
                                                    .text_color(theme.text),
                                            )
                                        }),
                                )
                        })),
                )
                .child(div().my(px(2.)).h(px(1.)).bg(theme.line))
                .child(
                    div()
                        .id("btn-quick-ws-open-local")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss_workspace_quick_menu(cx);
                            this.prompt_open_local_workspace(window, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::FolderPlus.path())
                                .size(px(13.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("打开本地目录…"),
                        ),
                )
                .child(
                    div()
                        .id("btn-quick-ws-uncategorized")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.select_uncategorized_workspace(window, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    svg()
                                        .path(IconName::Inbox.path())
                                        .size(px(13.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("不使用工作区"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("归入未分类"),
                        ),
                )
                .child(
                    div()
                        .id("btn-quick-ws-manual-path")
                        .h(px(28.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss_workspace_quick_menu(cx);
                            this.open_projects_panel(window, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child("手动输入目录路径…"),
                        ),
                ),
        )
}

/// Renders the `[⋯]` session secondary-operations popover anchored beneath the thread header (`V4-19`).
#[allow(clippy::too_many_arguments)]
pub fn render_header_more_menu(
    theme: &GpuiTheme,
    active_remote: Option<&ActiveRemoteThreadState>,
    active_thread: Option<&ThreadSummary>,
    metrics: &LayoutMetrics,
    viewport_width: f32,
    viewport_height: f32,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pulse_gen = cx
        .try_global::<crate::theme::motion::ShellMotionSnapshot>()
        .map_or(0, |s| s.header_more_menu_gen);
    let pulse = crate::theme::motion::sample_popover_pulse(
        "popover-pulse-header-more",
        pulse_gen,
        window,
        cx,
    );
    const MENU_W: f32 = 224.0;
    const MENU_H: f32 = 196.0;
    let sidebar_offset = if metrics.sidebar_visible && !metrics.sidebar_is_drawer {
        metrics.sidebar_width + metrics.outer_gap
    } else {
        0.0
    };
    let main_right = metrics.outer_gap + sidebar_offset + metrics.main_width;
    let right_reserve = 44.0
        + if metrics.controls_slot == WindowControlsSlot::ThreadHeader {
            112.0
        } else {
            0.0
        };
    let clamped_x =
        (main_right - right_reserve - MENU_W).clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
    let clamped_y = (metrics.outer_gap + THREAD_HEADER_HEIGHT + 4.0)
        .clamp(8.0, (viewport_height - MENU_H - 8.0).max(8.0));

    div()
        .id("header-more-menu-backdrop")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_header_more_menu(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, _, cx| {
                this.dismiss_header_more_menu(cx);
            }),
        )
        .child(
            div()
                .id("header-more-menu-card")
                .absolute()
                .left(px(clamped_x))
                .top(px(clamped_y - 4.0 * (1.0 - pulse)))
                .opacity(0.88 + 0.12 * pulse)
                .w(px(MENU_W))
                .p(px(5.))
                .rounded(theme.r_shell)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_floating.clone())
                .flex()
                .flex_col()
                .gap(px(2.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .px(px(8.))
                        .py(px(4.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .child(if active_thread.is_some() {
                            "会话操作"
                        } else {
                            "草稿操作"
                        }),
                )
                .when_some(active_thread, |card, thread| {
                    let fork_tid = thread.id.clone();
                    let remote_host = active_remote.map(|r| r.host_id.clone());
                    let attach_ref = match active_remote {
                        Some(remote) => ThreadReference::remote(
                            remote.host_id.clone(),
                            remote.summary.thread_id.clone(),
                            remote.summary.title.clone(),
                            remote.summary.harness,
                        ),
                        None => thread.to_reference(),
                    };
                    let copy_sid = thread.id.clone();
                    card.child(
                        div()
                            .id("btn-header-more-fork")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.dismiss_header_more_menu(cx);
                                this.fork_thread(
                                    fork_tid.clone(),
                                    None,
                                    remote_host.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(IconName::GitCompare.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("从此会话分叉"),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-header-more-reference")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dismiss_header_more_menu(cx);
                                this.attach_reference_to_active_composer(attach_ref.clone(), cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(IconName::Plus.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("引用到当前输入坞"),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-header-more-copy-id")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dismiss_header_more_menu(cx);
                                this.copy_text_to_clipboard(
                                    "header-session-id".to_string(),
                                    copy_sid.clone(),
                                    cx,
                                );
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(IconName::Copy.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("复制会话 ID"),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-header-more-inspect")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_header_more_menu(cx);
                                this.open_right_panel_session_tab(window, cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(IconName::PanelRightOpen.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("在右栏查看上下文"),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-header-more-open-changes")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dismiss_header_more_menu(cx);
                                this.open_right_panel_changes(&[], cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(IconName::GitCompare.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("查看改动 / Git"),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-header-more-open-monitor")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_header_more_menu(cx);
                                this.open_runtime_monitor(window, cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(IconName::Activity.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("运行监控与内存"),
                            ),
                    )
                    .when(active_remote.is_some(), |c| {
                        c.child(div().my(px(2.)).h(px(1.)).bg(theme.line)).child(
                            div()
                                .id("btn-header-more-close-remote")
                                .h(px(30.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dismiss_header_more_menu(cx);
                                    this.close_remote_thread_view(window, cx);
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(13.))
                                        .text_color(theme.signal_error_ink),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.signal_error_ink)
                                        .child("退出远程视图"),
                                ),
                        )
                    })
                })
                .when(active_thread.is_none(), |card| {
                    card.child(
                        div()
                            .id("btn-header-more-new-thread")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_header_more_menu(cx);
                                this.start_new_thread(None, window, cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(IconName::Plus.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("重置新会话草稿"),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-header-more-inspect-empty")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_header_more_menu(cx);
                                this.open_right_panel_session_tab(window, cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(IconName::PanelRightOpen.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("打开右栏检查器"),
                            ),
                    )
                }),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_thread_transcript_body(
    theme: &GpuiTheme,
    thread: &ThreadSummary,
    active_fork_info: Option<&ThreadForkInfo>,
    list_state: ListState,
    transcript_focus: FocusHandle,
    show_jump_to_bottom: bool,
    jump_to_bottom_label: String,
    watchdog_alerts: &[workbench_core::command::WatchdogAlertEntry],
    watchdog_expanded_alert_ids: &HashSet<String>,
    watchdog_recovered_notice: Option<&watchdog::WatchdogRecoveredNotice>,
    show_load_earlier: bool,
    archived_pages_remaining: usize,
    viewport_width: f32,
    viewport_height: f32,
    metrics: &LayoutMetrics,
    main_content_resizing_side: Option<MainContentResizeSide>,
    focus_rings: &crate::theme::FocusRingRegistry,
    prompt_anchors: &[ThreadPromptAnchor],
    active_prompt_anchor_id: Option<&str>,
    window: &mut Window,
    pending_prompt_anchor_jump_item_id: Option<&str>,
    shell_weak: WeakEntity<WorkbenchShell>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let main_width = metrics.main_width;
    let content_width = metrics.main_content_width;
    let list_shell = shell_weak.clone();
    let viewer = window.use_keyed_state(
        SharedString::from(format!("image-viewer-{}", thread.id)),
        cx,
        |_, cx| {
            cx.new(|cx| {
                cx.on_release(|view: &mut Lightbox, cx| {
                    if let Some(image) = view.image.take() {
                        image.remove_asset(cx);
                    }
                })
                .detach();
                Lightbox::default()
            })
        },
    );
    let viewer = viewer.read(cx).clone();
    let image_view = viewer.clone();
    let running_footer_state = resolve_running_footer_state(thread);
    let last_active_user_msg_id: Option<String> =
        resolve_last_active_user_message_id(thread.state.is_running(), &thread.transcript)
            .map(str::to_string);
    let completed_label = (running_footer_state.is_none()
        && matches!(thread.state, ThreadRunState::Completed))
    .then(|| format!("回合已完成 · {}", thread.updated_label));
    let show_fork_empty_banner = thread.transcript.is_empty() && active_fork_info.is_some();
    let list_viewport_h = f32::from(list_state.viewport_bounds().size.height);
    let transcript_viewport_height = if list_viewport_h > 80.0 {
        list_viewport_h
    } else {
        (viewport_height - 190.0).max(240.0)
    };
    let prompt_rail_overlay = prompt_rail::render_prompt_anchor_rail(
        prompt_rail::PromptAnchorRailProps {
            thread,
            anchors: prompt_anchors,
            active_anchor_id: active_prompt_anchor_id,
            pending_jump_item_id: pending_prompt_anchor_jump_item_id,
            viewport_width,
            main_width,
            content_width,
            transcript_viewport_height,
        },
        window,
        cx,
    );
    let main_content_resizers = render_main_content_resizers(
        theme,
        metrics,
        main_content_resizing_side,
        focus_rings,
        cx,
    );

    div()
        .id("workbench-thread-transcript-shell")
        .relative()
        .flex_1()
        .min_h(px(0.))
        .flex()
        .flex_col()
        .track_focus(&transcript_focus)
        .on_scroll(cx.listener(|this, event, _, cx| {
            this.maybe_auto_load_earlier_on_scroll(event, cx);
        }))
        .when(show_fork_empty_banner, |shell_div| {
            let fork = active_fork_info.expect("checked is_some");
            let mode_desc = match fork.fork_mode {
                ForkMode::Native => {
                    "已通过底层原生协议创建独立分叉分支，此处仅保存分叉后的新消息，不会重复复制原会话历史。"
                }
                ForkMode::ExcerptFallback => {
                    "当前运行时不支持原生分叉，已降级为「摘录新建」并预填分叉点上下文摘录，你可以编辑后直接发送。"
                }
            };
            shell_div.child(
                div()
                    .w_full()
                    .px(px(32.))
                    .pt(px(28.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("fork-empty-origin-card")
                            .px(px(16.))
                            .py(px(12.))
                            .w_full()
                            .max_w(px(content_width))
                            .rounded(theme.r_shell)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_col()
                            .gap(px(5.))
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(format!(
                                        "{} · {}",
                                        fork.fork_mode.label(),
                                        format_fork_origin_summary(fork)
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child(mode_desc),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.signal_pending_ink)
                                    .child(format!("注意：{FORK_DISK_DISCLAIMER}。")),
                            ),
                    ),
            )
        })
        .when(thread.transcript.is_empty(), |shell_div| {
            let empty_watchdog = watchdog::render_watchdog_inline_timeline(
                theme,
                watchdog_alerts,
                watchdog_expanded_alert_ids,
                watchdog_recovered_notice,
                Some(thread.id.as_str()),
                shell_weak.clone(),
            );
            shell_div.when_some(empty_watchdog, |el, watchdog_el| {
                el.child(
                    div()
                        .w_full()
                        .px(px(32.))
                        .pt(px(16.))
                        .pb(px(12.))
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .w_full()
                                .max_w(px(content_width))
                                .child(watchdog_el),
                        ),
                )
            })
        })
        // Virtualized variable-height list: only builds elements around the visible viewport
        .child(
            list(list_state, move |ix, _window, cx| {
                let Some(shell_entity) = list_shell.upgrade() else {
                    return div().into_any_element();
                };
                let theme = cx.global::<GpuiTheme>().clone();

                fn snapshot(item: &TranscriptItem) -> Box<TranscriptItem> {
                    Box::new(match item {
                        TranscriptItem::ToolCall(r) => TranscriptItem::ToolCall(crate::cards::tool_header(r)),
                        other => other.clone(),
                    })
                }

                enum ProcessChildSnapshot {
                    ToolGroup {
                        group_key: String,
                        records: Vec<ToolCallRecord>,
                        turn_is_live: bool,
                        waiting_user: bool,
                        expanded: bool,
                        search_target_item_id: Option<String>,
                    },
                    Single {
                        item: Box<TranscriptItem>,
                        waiting_user: bool,
                        focused_interaction_id: Option<String>,
                        is_search_target: bool,
                        remote_host_label: Option<String>,
                        copied_key: Option<String>,
                        anchor_annotations: Vec<DraftAnnotation>,
                        question_input: Option<Entity<InputState>>,
                        question_textarea: Option<Entity<TextareaState>>,
                    },
                }

                enum RowRenderSnapshot {
                    Single {
                        thread_id: String,
                        harness: HarnessKind,
                        model_label: String,
                        item: Box<TranscriptItem>,
                        waiting_user: bool,
                        paired_peers: Vec<PairedPeerRecord>,
                        focused_interaction_id: Option<String>,
                        is_search_target: bool,
                        is_anchor_jump_target: bool,
                        remote_host_label: Option<String>,
                        copied_key: Option<String>,
                        anchor_annotations: Vec<DraftAnnotation>,
                        question_input: Option<Entity<InputState>>,
                        question_textarea: Option<Entity<TextareaState>>,
                        user_edit_state: UserMessageEditRenderState,
                        user_lifecycle: UserMessageLifecycle,
                        user_msg_expanded: bool,
                        expanded_ann_quotes: BTreeSet<String>,
                        watch_notice: Option<WatchNoticeRenderState>,
                        next_row_kind: Option<TranscriptRowKind>,
                        is_first: bool,
                        is_last: bool,
                    },
                    ToolGroup {
                        thread_id: String,
                        group_key: String,
                        records: Vec<ToolCallRecord>,
                        turn_is_live: bool,
                        waiting_user: bool,
                        expanded: bool,
                        search_target_item_id: Option<String>,
                        next_row_kind: Option<TranscriptRowKind>,
                        is_first: bool,
                        is_last: bool,
                    },
                    TurnProcess {
                        thread_id: String,
                        harness: HarnessKind,
                        turn_key: String,
                        summary: Box<TurnProcessSummary>,
                        turn_is_live: bool,
                        waiting_user: bool,
                        expanded: bool,
                        has_search_hit: bool,
                        children: Vec<ProcessChildSnapshot>,
                        next_row_kind: Option<TranscriptRowKind>,
                        is_first: bool,
                        is_last: bool,
                    },
                }

                // Read lightweight snapshot data first so we never nest `read` + `update` on `shell_entity`.
                let mut live_branches = Vec::new();
                let mut tail_watchdog: Option<(
                    Vec<workbench_core::command::WatchdogAlertEntry>,
                    HashSet<String>,
                    Option<watchdog::WatchdogRecoveredNotice>,
                    String,
                )> = None;
                let row_snapshot = {
                    let shell_ref = shell_entity.read(cx);
                    let Some(active_thread) = shell_ref.store().active_display_thread() else {
                        return div().into_any_element();
                    };
                    let Some((display_row, total_rows)) =
                        shell_ref.transcript_display_row_at(active_thread, ix)
                    else {
                        return div().into_any_element();
                    };
                    let next_row_kind = shell_ref
                        .transcript_display_row_at(active_thread, ix + 1)
                        .map(|(next_row, _)| {
                            classify_display_row(&next_row, &active_thread.transcript)
                        });
                    let is_first = ix == 0;
                    let is_last = ix + 1 == total_rows;
                    let thread_is_active = is_thread_turn_active(active_thread);
                    let thread_waiting_user = is_thread_waiting_user(active_thread);
                    // Only inspect the current turn for the tail or a wake row.
                    let current_wake = || active_thread.transcript.iter().rev().find_map(|item| {
                        if let TranscriptItem::UserMessage { id, content, .. } = item {
                            Some(is_watch_wake_user_message(content).then_some(id.as_str()))
                        } else { None }
                    }).flatten();
                    if is_last && current_wake().is_none() {
                        watch_notice::append_live_branches(shell_ref.store(), &active_thread.id, &mut live_branches);
                    }
                    if is_last {
                        tail_watchdog = Some((
                            shell_ref.visible_watchdog_alerts(),
                            shell_ref.watchdog_expanded_alert_ids().clone(),
                            shell_ref.active_watchdog_recovered_notice(),
                            active_thread.id.clone(),
                        ));
                    }
                    match display_row {
                        TranscriptDisplayRow::Single { transcript_index } => {
                            let Some(item) = active_thread.transcript.get(transcript_index) else {
                                return div().into_any_element();
                            };
                            let anchor_annotations: Vec<DraftAnnotation> = match item {
                                TranscriptItem::AssistantMessage {
                                    id,
                                    is_streaming: false,
                                    ..
                                } => resolve_numbered_assistant_annotations(
                                    &active_thread.transcript,
                                    id,
                                ),
                                _ => Vec::new(),
                            };
                            let question_input = item
                                .interaction_id()
                                .and_then(|id| shell_ref.question_input_for(id));
                            let question_textarea = item
                                .interaction_id()
                                .and_then(|id| shell_ref.question_textarea_for(id));
                            let remote_host_label = shell_ref
                                .store()
                                .active_remote_thread()
                                .map(|r| r.host_display_name.clone());
                            let is_search_target = shell_ref
                                .store()
                                .active_search_jump
                                .as_ref()
                                .is_some_and(|jump| {
                                    jump.thread_id == active_thread.id && jump.item_id == item.id()
                                });
                            let is_anchor_jump_target =
                                shell_ref.is_anchor_jump_highlighted(&active_thread.id, item.id());
                            let user_edit_state = match item {
                                TranscriptItem::UserMessage { id, content, .. } => {
                                    let is_remote = remote_host_label.is_some();
                                    let is_archived = shell_ref.store().is_viewing_archived_thread()
                                        || shell_ref.store().is_thread_archived(&active_thread.id);
                                    let is_idle = matches!(
                                        active_thread.state,
                                        ThreadRunState::Idle | ThreadRunState::Completed
                                    ) && !active_thread.has_pending_interactions();
                                    if shell_ref.editing_user_message()
                                        == Some((active_thread.id.as_str(), id.as_str()))
                                    {
                                        let textarea = shell_ref.user_message_edit_textarea();
                                        let can_submit =
                                            !textarea.read(cx).value().trim().is_empty();
                                        let submitting =
                                            shell_ref.is_editing_user_message_submitting();
                                        UserMessageEditRenderState::InlineEditing {
                                            textarea,
                                            can_submit,
                                            submitting,
                                        }
                                    } else if can_show_user_message_edit_button(
                                        &active_thread.id,
                                        active_thread.harness,
                                        is_remote,
                                        is_archived,
                                        is_idle,
                                        content,
                                    ) {
                                        UserMessageEditRenderState::EditableButton
                                    } else {
                                        UserMessageEditRenderState::Hidden
                                    }
                                }
                                _ => UserMessageEditRenderState::Hidden,
                            };
                            let (user_lifecycle, user_msg_expanded, expanded_ann_quotes) = match item {
                                TranscriptItem::UserMessage { id, .. } => (
                                    resolve_user_message_lifecycle(
                                        &active_thread.id,
                                        id,
                                        last_active_user_msg_id.as_deref(),
                                    ),
                                    shell_ref.is_user_message_expanded(id),
                                    shell_ref.expanded_sent_annotation_quotes_for(id),
                                ),
                                _ => (UserMessageLifecycle::Settled, false, BTreeSet::new()),
                            };
                            let watch_notice = match item {
                                TranscriptItem::UserMessage { id, content, .. } => {
                                    parse_watch_wake_notice(content).map(|notice| {
                                        let mut branches = watch_notice::project_branches(shell_ref.store(), &active_thread.id, &notice);
                                        if current_wake() == Some(id.as_str()) {
                                            watch_notice::append_live_branches(shell_ref.store(), &active_thread.id, &mut branches);
                                        }
                                        WatchNoticeRenderState {
                                            branches,
                                            raw_expanded: shell_ref
                                                .is_watch_notice_raw_expanded(id),
                                            entries_collapsed: shell_ref
                                                .is_watch_notice_collapsed(id),
                                        }
                                    })
                                }
                                _ => None,
                            };
                            let model_label = active_thread
                                .model_id
                                .as_deref()
                                .and_then(|mid| {
                                    shell_ref
                                        .store()
                                        .available_models
                                        .iter()
                                        .find(|m| m.harness == active_thread.harness && m.id == mid)
                                        .or_else(|| {
                                            shell_ref
                                                .store()
                                                .available_models
                                                .iter()
                                                .find(|m| m.id == mid)
                                        })
                                        .map(|m| m.label.clone())
                                        .or_else(|| {
                                            let trimmed = mid.trim();
                                            (!trimmed.is_empty()).then(|| trimmed.to_string())
                                        })
                                })
                                .or_else(|| {
                                    shell_ref
                                        .store()
                                        .selected_model()
                                        .filter(|m| m.harness == active_thread.harness)
                                        .map(|m| m.label.clone())
                                })
                                .unwrap_or_else(|| active_thread.harness.label().to_string());
                            let waiting_user = thread_waiting_user
                                && is_process_range_in_live_turn(
                                    thread_is_active,
                                    &active_thread.transcript,
                                    transcript_index + 1,
                                );
                            RowRenderSnapshot::Single {
                                thread_id: active_thread.id.clone(),
                                harness: active_thread.harness,
                                model_label,
                                item: snapshot(item),
                                waiting_user,
                                paired_peers: shell_ref.store().paired_peers.clone(),
                                focused_interaction_id: shell_ref
                                    .store()
                                    .focused_interaction_id
                                    .clone(),
                                is_search_target,
                                is_anchor_jump_target,
                                remote_host_label,
                                copied_key: shell_ref.copied_feedback_key().map(str::to_string),
                                anchor_annotations,
                                question_input,
                                question_textarea,
                                user_edit_state,
                                user_lifecycle,
                                user_msg_expanded,
                                expanded_ann_quotes,
                                watch_notice,
                                next_row_kind,
                                is_first,
                                is_last,
                            }
                        }
                        TranscriptDisplayRow::ToolGroup { group_key, range } => {
                            let range_end = range.end;
                            let Some(slice) = active_thread.transcript.get(range) else {
                                return div().into_any_element();
                            };
                            let records: Vec<ToolCallRecord> = slice
                                .iter()
                                .filter_map(|item| match item {
                                    TranscriptItem::ToolCall(rec) => Some(crate::cards::tool_header(rec)),
                                    _ => None,
                                })
                                .collect();
                            if records.is_empty() {
                                return div().into_any_element();
                            }
                            let turn_is_live = is_process_range_in_live_turn(
                                thread_is_active,
                                &active_thread.transcript,
                                range_end,
                            );
                            let waiting_user = turn_is_live && thread_waiting_user;
                            let expanded =
                                shell_ref.is_tool_group_expanded(&active_thread.id, &group_key);
                            let search_target_item_id = shell_ref
                                .store()
                                .active_search_jump
                                .as_ref()
                                .filter(|jump| jump.thread_id == active_thread.id)
                                .and_then(|jump| {
                                    records
                                        .iter()
                                        .any(|rec| rec.id == jump.item_id)
                                        .then(|| jump.item_id.clone())
                                });
                            RowRenderSnapshot::ToolGroup {
                                thread_id: active_thread.id.clone(),
                                group_key,
                                records,
                                turn_is_live,
                                waiting_user,
                                expanded,
                                search_target_item_id,
                                next_row_kind,
                                is_first,
                                is_last,
                            }
                        }
                        TranscriptDisplayRow::TurnProcess {
                            turn_key,
                            range,
                            items,
                        } => {
                            let range_end = range.end;
                            let Some(slice) = active_thread.transcript.get(range) else {
                                return div().into_any_element();
                            };
                            if slice.is_empty() {
                                return div().into_any_element();
                            }
                            let turn_is_live = is_process_range_in_live_turn(
                                thread_is_active,
                                &active_thread.transcript,
                                range_end,
                            );
                            let waiting_user = turn_is_live && thread_waiting_user;
                            let summary = if slice
                                .iter()
                                .any(is_hidden_background_task_settlement_notice)
                            {
                                let visible: Vec<TranscriptItem> = slice
                                    .iter()
                                    .filter(|item| {
                                        !is_hidden_background_task_settlement_notice(item)
                                    })
                                    .cloned()
                                    .collect();
                                summarize_turn_process(&visible)
                            } else {
                                summarize_turn_process(slice)
                            };
                            let expanded =
                                shell_ref.is_turn_process_expanded(&active_thread.id, &turn_key);
                            let active_search_id = shell_ref
                                .store()
                                .active_search_jump
                                .as_ref()
                                .filter(|jump| jump.thread_id == active_thread.id)
                                .map(|jump| jump.item_id.as_str());
                            let has_search_hit = active_search_id
                                .is_some_and(|jid| slice.iter().any(|it| it.id() == jid));
                            let mut children = Vec::new();
                            if expanded {
                                let focused_interaction_id =
                                    shell_ref.store().focused_interaction_id.clone();
                                let remote_host_label = shell_ref
                                    .store()
                                    .active_remote_thread()
                                    .map(|r| r.host_display_name.clone());
                                let copied_key =
                                    shell_ref.copied_feedback_key().map(str::to_string);
                                for sub in items {
                                    match sub {
                                        ProcessDisplayItem::ToolGroup { group_key, range } => {
                                            let child_range_end = range.end;
                                            let Some(group_slice) =
                                                active_thread.transcript.get(range)
                                            else {
                                                continue;
                                            };
                                            let records: Vec<ToolCallRecord> = group_slice
                                                .iter()
                                                .filter_map(|item| match item {
                                                    TranscriptItem::ToolCall(rec) => {
                                                        Some(crate::cards::tool_header(rec))
                                                    }
                                                    _ => None,
                                                })
                                                .collect();
                                            if records.is_empty() {
                                                continue;
                                            }
                                            let child_turn_is_live = is_process_range_in_live_turn(
                                                thread_is_active,
                                                &active_thread.transcript,
                                                child_range_end,
                                            );
                                            let child_waiting_user =
                                                child_turn_is_live && thread_waiting_user;
                                            let group_expanded = shell_ref
                                                .is_tool_group_expanded(
                                                    &active_thread.id,
                                                    &group_key,
                                                );
                                            let search_target_item_id = active_search_id
                                                .filter(|jid| {
                                                    records.iter().any(|rec| rec.id == *jid)
                                                })
                                                .map(str::to_string);
                                            children.push(ProcessChildSnapshot::ToolGroup {
                                                group_key,
                                                records,
                                                turn_is_live: child_turn_is_live,
                                                waiting_user: child_waiting_user,
                                                expanded: group_expanded,
                                                search_target_item_id,
                                            });
                                        }
                                        ProcessDisplayItem::Single { transcript_index } => {
                                            let Some(item) =
                                                active_thread.transcript.get(transcript_index)
                                            else {
                                                continue;
                                            };
                                            let anchor_annotations: Vec<DraftAnnotation> =
                                                match item {
                                                    TranscriptItem::AssistantMessage {
                                                        id,
                                                        is_streaming: false,
                                                        ..
                                                    } => resolve_numbered_assistant_annotations(
                                                        &active_thread.transcript,
                                                        id,
                                                    ),
                                                    _ => Vec::new(),
                                                };
                                            let question_input = item
                                                .interaction_id()
                                                .and_then(|id| shell_ref.question_input_for(id));
                                            let question_textarea = item
                                                .interaction_id()
                                                .and_then(|id| shell_ref.question_textarea_for(id));
                                            let is_search_target =
                                                active_search_id == Some(item.id());
                                            let child_waiting_user = thread_waiting_user
                                                && is_process_range_in_live_turn(
                                                    thread_is_active,
                                                    &active_thread.transcript,
                                                    transcript_index + 1,
                                                );
                                            children.push(ProcessChildSnapshot::Single {
                                                item: snapshot(item),
                                                waiting_user: child_waiting_user,
                                                focused_interaction_id: focused_interaction_id
                                                    .clone(),
                                                is_search_target,
                                                remote_host_label: remote_host_label.clone(),
                                                copied_key: copied_key.clone(),
                                                anchor_annotations,
                                                question_input,
                                                question_textarea,
                                            });
                                        }
                                    }
                                }
                            }
                            RowRenderSnapshot::TurnProcess {
                                thread_id: active_thread.id.clone(),
                                harness: active_thread.harness,
                                turn_key,
                                summary: Box::new(summary),
                                turn_is_live,
                                waiting_user,
                                expanded,
                                has_search_hit,
                                children,
                                next_row_kind,
                                is_first,
                                is_last,
                            }
                        }
                    }
                };

                let row = match row_snapshot {
                    RowRenderSnapshot::TurnProcess {
                        thread_id,
                        harness,
                        turn_key,
                        summary,
                        turn_is_live,
                        waiting_user,
                        expanded,
                        has_search_hit,
                        children,
                        next_row_kind,
                        is_first,
                        is_last,
                    } => {
                        let mut rendered_children: Vec<AnyElement> =
                            Vec::with_capacity(children.len());
                        for child in children {
                            match child {
                                ProcessChildSnapshot::ToolGroup {
                                    group_key,
                                    records,
                                    turn_is_live: child_turn_is_live,
                                    waiting_user: child_waiting_user,
                                    expanded: group_expanded,
                                    search_target_item_id,
                                } => {
                                    rendered_children.push(render_tool_call_group_card(
                                        &theme,
                                        &thread_id,
                                        &group_key,
                                        &records,
                                        child_turn_is_live,
                                        child_waiting_user,
                                        group_expanded,
                                        search_target_item_id.as_deref(),
                                        list_shell.clone(),
                                    ));
                                }
                                ProcessChildSnapshot::Single {
                                    item,
                                    waiting_user: child_waiting_user,
                                    focused_interaction_id,
                                    is_search_target,
                                    remote_host_label,
                                    copied_key,
                                    anchor_annotations,
                                    question_input,
                                    question_textarea,
                                } => match item.as_ref() {
                                    TranscriptItem::ToolCall(record) => {
                                        let card = render_tool_call_card(
                                            &theme,
                                            &thread_id,
                                            record,
                                            child_waiting_user,
                                            list_shell.clone(),
                                        );
                                        if is_search_target {
                                            rendered_children.push(
                                                div()
                                                    .w_full()
                                                    .rounded(theme.r_shell)
                                                    .border_1()
                                                    .border_color(theme.search_match_border())
                                                    .child(card)
                                                    .into_any_element(),
                                            );
                                        } else {
                                            rendered_children.push(card.into_any_element());
                                        }
                                    }
                                    TranscriptItem::AssistantMessage {
                                        id,
                                        content,
                                        timestamp,
                                        is_streaming,
                                        ..
                                    } => {
                                        let max_idx = anchor_annotations.len();
                                        let (tv, refs) = shell_entity.update(cx, |this, cx| {
                                            let tv = this.ensure_message_text_view(
                                                &thread_id,
                                                id,
                                                content,
                                                *is_streaming,
                                                max_idx,
                                                cx,
                                            );
                                            let refs = this.referenced_anchor_indices_for(id);
                                            (tv, refs)
                                        });
                                        rendered_children.push(
                                            render_process_assistant_note(
                                                &theme,
                                                id,
                                                content,
                                                timestamp,
                                                *is_streaming,
                                                Some(tv),
                                                &anchor_annotations,
                                                &refs,
                                                is_search_target,
                                                copied_key.as_deref(),
                                                list_shell.clone(),
                                            )
                                            .into_any_element(),
                                        );
                                    }
                                    TranscriptItem::Interaction { card, .. } => {
                                        let is_focused =
                                            focused_interaction_id.as_deref() == Some(card.id.as_str());
                                        let approve_sweep = cx
                                            .try_global::<crate::theme::motion::ShellMotionSnapshot>()
                                            .and_then(|s| s.approve_card_sweep.as_ref())
                                            .filter(|(cid, _)| cid == &card.id)
                                            .map(|(_, p)| *p);
                                        let el = render_interaction_card(
                                            &theme,
                                            &thread_id,
                                            harness,
                                            card,
                                            is_focused,
                                            remote_host_label.as_deref(),
                                            question_input,
                                            question_textarea,
                                            approve_sweep,
                                            list_shell.clone(),
                                        );
                                        if is_search_target {
                                            rendered_children.push(
                                                div()
                                                    .w_full()
                                                    .rounded(theme.r_shell)
                                                    .border_1()
                                                    .border_color(theme.search_match_border())
                                                    .child(el)
                                                    .into_any_element(),
                                            );
                                        } else {
                                            rendered_children.push(el.into_any_element());
                                        }
                                    }
                                    TranscriptItem::SystemNotice {
                                        id,
                                        content,
                                        timestamp,
                                    } => {
                                        let notice = render_system_notice(
                                            &theme,
                                            id,
                                            content,
                                            timestamp,
                                            list_shell.clone(),
                                        );
                                        if is_search_target {
                                            rendered_children.push(
                                                div()
                                                    .w_full()
                                                    .rounded(theme.r_control)
                                                    .border_1()
                                                    .border_color(theme.search_match_border())
                                                    .child(notice)
                                                    .into_any_element(),
                                            );
                                        } else {
                                            rendered_children.push(notice.into_any_element());
                                        }
                                    }
                                    TranscriptItem::UserMessage { .. } => {}
                                },
                            }
                        }

                        let (top_pad, bottom_pad) = transcript_row_vertical_padding(
                            TranscriptRowKind::Process,
                            next_row_kind,
                            is_first,
                            is_last,
                        );
                        div()
                            .w_full()
                            .px(px(32.))
                            .pt(px(top_pad))
                            .pb(px(bottom_pad))
                            .flex()
                            .justify_center()
                            .child(
                                reading_lane(content_width, TRANSCRIPT_STATUS_RAIL_LEADING_PX,
                                    render_turn_process_card(
                                        &theme,
                                        &thread_id,
                                        &turn_key,
                                        &summary,
                                        turn_is_live,
                                        waiting_user,
                                        expanded,
                                        has_search_hit,
                                        rendered_children,
                                        list_shell.clone(),
                                    ),
                                ),
                            )
                            .into_any_element()
                    }
                    RowRenderSnapshot::ToolGroup {
                        thread_id,
                        group_key,
                        records,
                        turn_is_live,
                        waiting_user,
                        expanded,
                        search_target_item_id,
                        next_row_kind,
                        is_first,
                        is_last,
                    } => {
                        let (top_pad, bottom_pad) = transcript_row_vertical_padding(
                            TranscriptRowKind::Process,
                            next_row_kind,
                            is_first,
                            is_last,
                        );
                        div()
                            .w_full()
                            .px(px(32.))
                            .pt(px(top_pad))
                            .pb(px(bottom_pad))
                            .flex()
                            .justify_center()
                            .child(
                                reading_lane(content_width, TRANSCRIPT_STATUS_RAIL_LEADING_PX,
                                    render_tool_call_group_card(
                                        &theme,
                                        &thread_id,
                                        &group_key,
                                        &records,
                                        turn_is_live,
                                        waiting_user,
                                        expanded,
                                        search_target_item_id.as_deref(),
                                        list_shell.clone(),
                                    ),
                                ),
                            )
                            .into_any_element()
                    }
                    RowRenderSnapshot::Single {
                        thread_id,
                        harness,
                        model_label,
                        item,
                        waiting_user,
                        paired_peers,
                        focused_interaction_id,
                        is_search_target,
                        is_anchor_jump_target,
                        remote_host_label,
                        copied_key,
                        anchor_annotations,
                        question_input,
                        question_textarea,
                        user_edit_state,
                        user_lifecycle,
                        user_msg_expanded,
                        expanded_ann_quotes,
                        watch_notice,
                        next_row_kind,
                        is_first,
                        is_last,
                    } => {
                        // Lazily obtain / sync `Entity<TextViewState>` and bounded thumbnails for User messages.
                        let (text_view_state, referenced_anchor_indices, user_image_thumbs) =
                            match item.as_ref() {
                                TranscriptItem::UserMessage { content, .. }
                                    if watch_notice.is_some() || is_child_stall_check_user_message(content) =>
                                {
                                    (None, Vec::new(), Vec::new())
                                }
                                TranscriptItem::UserMessage {
                                    id,
                                    content,
                                    annotations,
                                    images,
                                    ..
                                } => {
                                    let (display_content, _) =
                                        resolve_display_user_message_annotations(
                                            content,
                                            annotations,
                                        );
                                    let (body, _) = split_trailing_file_paths(&display_content);
                                    let (tv, thumbs) = shell_entity.update(cx, |this, cx| {
                                        let tv = if !body.trim().is_empty() {
                                            Some(this.ensure_user_message_text_view(
                                                &thread_id, id, body, cx,
                                            ))
                                        } else {
                                            None
                                        };
                                        let thumbs: Vec<Option<Arc<Image>>> =
                                            if remote_host_label.is_some() {
                                                vec![None; images.len()]
                                            } else {
                                                images
                                                    .iter()
                                                    .map(|att| this.ensure_thread_thumbnail(att))
                                                    .collect()
                                            };
                                        (tv, thumbs)
                                    });
                                    (tv, Vec::new(), thumbs)
                                }
                                TranscriptItem::AssistantMessage {
                                    id,
                                    content,
                                    is_streaming,
                                    ..
                                } => {
                                    let max_idx = anchor_annotations.len();
                                    let (tv, refs) = shell_entity.update(cx, |this, cx| {
                                        let tv = this.ensure_message_text_view(
                                            &thread_id,
                                            id,
                                            content,
                                            *is_streaming,
                                            max_idx,
                                            cx,
                                        );
                                        let refs = this.referenced_anchor_indices_for(id);
                                        (tv, refs)
                                    });
                                    (Some(tv), refs, Vec::new())
                                }
                                _ => (None, Vec::new(), Vec::new()),
                            };
                        let approve_sweep = match item.as_ref() {
                            TranscriptItem::Interaction { card, .. } => cx
                                .try_global::<crate::theme::motion::ShellMotionSnapshot>()
                                .and_then(|s| s.approve_card_sweep.as_ref())
                                .filter(|(cid, _)| cid == &card.id)
                                .map(|(_, p)| *p),
                            _ => None,
                        };

                        render_virtual_transcript_row(
                            &theme,
                            &thread_id,
                            harness,
                            &model_label,
                            &item,
                            waiting_user,
                            &paired_peers,
                            focused_interaction_id.as_deref(),
                            is_search_target,
                            is_anchor_jump_target,
                            remote_host_label.as_deref(),
                            copied_key.as_deref(),
                            text_view_state,
                            &user_image_thumbs,
                            &image_view,
                            &anchor_annotations,
                            &referenced_anchor_indices,
                            question_input,
                            question_textarea,
                            user_edit_state,
                            user_lifecycle,
                            user_msg_expanded,
                            &expanded_ann_quotes,
                            watch_notice,
                            approve_sweep,
                            content_width,
                            next_row_kind,
                            is_first,
                            is_last,
                            list_shell.clone(),
                        )
                    }
                };
                let watchdog_tail = tail_watchdog.as_ref().and_then(
                    |(alerts, expanded, recovered, active_tid)| {
                        watchdog::render_watchdog_inline_timeline(
                            &theme,
                            alerts,
                            expanded,
                            recovered.as_ref(),
                            Some(active_tid.as_str()),
                            list_shell.clone(),
                        )
                    },
                );
                if live_branches.is_empty() && watchdog_tail.is_none() {
                    return row;
                }
                let mut col = div().w_full().flex().flex_col().child(row);
                if !live_branches.is_empty() {
                    let live = WatchNoticeRenderState {
                        branches: live_branches,
                        raw_expanded: false,
                        entries_collapsed: false,
                    };
                    let deck = render_watch_wake_notice(
                        &theme, "", "live-watch", "", "", &live, false, None, list_shell.clone(),
                    );
                    col = col.child(
                        div()
                            .w_full()
                            .px(px(32.))
                            .pb(px(12.))
                            .flex()
                            .justify_center()
                            .child(reading_lane(
                                content_width,
                                TRANSCRIPT_STATUS_RAIL_LEADING_PX,
                                deck,
                            )),
                    );
                }
                if let Some(watchdog_el) = watchdog_tail {
                    col = col.child(
                        div()
                            .w_full()
                            .px(px(32.))
                            .pb(px(12.))
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .w_full()
                                    .max_w(px(content_width))
                                    .child(watchdog_el),
                            ),
                    );
                }
                col.into_any_element()
            })
            .flex_1()
            .min_h(px(0.))
            .w_full(),
        )
        // Completed-turn caption strip above the composer dock. Active running/waiting states
        // are rendered inside the Scheme A Unified Dock top cap (`WO-104`) to avoid duplication.
        .when_some(completed_label.clone(), |col, label| {
            col.child(
                div()
                    .px(px(32.))
                    .pt(px(4.))
                    .pb(px(2.))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(content_width))
                            .child(render_completed_footer(theme, &label)),
                    ),
            )
        })
        // Top overlay pill for upward history pagination (preserves scroll anchor on prepend)
        .when(show_load_earlier, |container| {
            container.child(
                div()
                    .absolute()
                    .top(px(10.))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("btn-load-earlier-history")
                            .h(px(30.))
                            .px(px(12.))
                            .rounded(theme.r_control)
                            .bg(theme.floating)
                            .border_1()
                            .border_color(theme.line_strong)
                            .shadow(theme.sh_floating.clone())
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.load_earlier_history(cx);
                            }))
                            .child(
                                svg()
                                    .path(IconName::RotateCcw.path())
                                    .size(px(12.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .font_features(theme.tabular_nums())
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(format!(
                                        "加载更早历史（还有 {archived_pages_remaining} 页）"
                                    )),
                            ),
                    ),
            )
        })
        // Bottom-center floating tail bubble: watchdog alert strictly supersedes "回到底部" when scrolled away (`WO-121`).
        .when_some(
            match watchdog::resolve_floating_tail_bubble(
                watchdog_alerts,
                show_jump_to_bottom,
                &jump_to_bottom_label,
            ) {
                watchdog::FloatingTailBubble::None => None,
                watchdog::FloatingTailBubble::WatchdogAlert { tone, label, count } => Some(
                    watchdog::render_floating_watchdog_bubble(
                        theme,
                        tone,
                        label,
                        count,
                        shell_weak.clone(),
                    ),
                ),
                watchdog::FloatingTailBubble::JumpToBottom { label } => Some(
                    div()
                        .absolute()
                        .bottom(px(12.))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .id("btn-jump-to-bottom")
                                .h(px(32.))
                                .px(px(13.))
                                .rounded(theme.r_control)
                                .bg(theme.floating)
                                .border_1()
                                .border_color(theme.line_strong)
                                .shadow(theme.sh_floating.clone())
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.jump_transcript_to_bottom(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::ArrowDown.path())
                                        .size(px(13.))
                                        .text_color(theme.text),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(label),
                                ),
                        )
                        .into_any_element(),
                ),
            },
            |container, bubble| container.child(bubble),
        )
        .children(main_content_resizers)
        .when_some(prompt_rail_overlay, |container, rail| container.child(rail))
        .child(viewer)
}

/// Main-content width resizer hit-zone width (DIP, `WO-063` / `WO-056`).
pub(crate) const MAIN_CONTENT_RESIZER_HIT_WIDTH: f32 = 10.0;
/// Target distance from prose edge to the center of each resizer hit-zone (DIP).
pub(crate) const MAIN_CONTENT_RESIZER_CENTER_OUTSET: f32 = 28.0;
/// Target non-interactive safe buffer between prose edge and resizer inner edge (`28 - 5 = 23` DIP).
pub(crate) const MAIN_CONTENT_RESIZER_SAFE_BUFFER: f32 =
    MAIN_CONTENT_RESIZER_CENTER_OUTSET - MAIN_CONTENT_RESIZER_HIT_WIDTH * 0.5;
/// Minimum guaranteed non-interactive safe buffer between prose edge and resizer inner edge (DIP).
pub(crate) const MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER: f32 = 20.0;
/// Target outer-edge offset from prose edge (`23 + 10 = 33` DIP).
pub(crate) const MAIN_CONTENT_RESIZER_OUTER_OUTSET: f32 =
    MAIN_CONTENT_RESIZER_SAFE_BUFFER + MAIN_CONTENT_RESIZER_HIT_WIDTH;

/// Computes `(left_offset, right_offset)` (DIP from pane left/right edge) for the `10 DIP`
/// symmetric main-content resize handles (`WO-063` / `WO-056`).
///
/// Each handle's center sits `28 DIP` outside the prose edge (`side_gutter - 33`), reserving a
/// `23 DIP` (`>= 20 DIP` minimum) non-interactive blank safe buffer next to prose so drag-selecting
/// from the very first character of any line is never intercepted by the resize hit-zone.
///
/// The right handle always stays clear of the `24 DIP` Prompt Anchor Rail (`rail_right + 24`);
/// when the right gutter is too narrow to fit both the rail and a `10 DIP` handle with a `>= 20 DIP`
/// safe buffer, the right handle yields (`None`) while the left handle stays active for symmetric resizing.
pub(crate) fn main_content_resizer_offsets(
    main_width: f32,
    content_width: f32,
) -> (Option<f32>, Option<f32>) {
    let side_gutter = ((main_width - content_width) * 0.5).max(0.0);
    let max_offset_for_safe_buffer =
        side_gutter - MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER - MAIN_CONTENT_RESIZER_HIT_WIDTH;
    if max_offset_for_safe_buffer < 0.0 {
        return (None, None);
    }

    let ideal = (side_gutter - MAIN_CONTENT_RESIZER_OUTER_OUTSET).max(0.0);
    let left = Some(ideal.min(max_offset_for_safe_buffer));

    let rail_left_from_right = prompt_rail::rail_right(main_width, content_width) + 24.0;
    let right_candidate = ideal.max(rail_left_from_right);
    let right = (right_candidate <= max_offset_for_safe_buffer).then_some(right_candidate);

    (left, right)
}

fn render_main_content_resizers(
    theme: &GpuiTheme,
    metrics: &LayoutMetrics,
    resizing_side: Option<MainContentResizeSide>,
    focus_rings: &crate::theme::FocusRingRegistry,
    cx: &mut Context<WorkbenchShell>,
) -> Vec<AnyElement> {
    if !metrics.main_content_resizable {
        return Vec::new();
    }
    let (left_offset, right_offset) =
        main_content_resizer_offsets(metrics.main_width, metrics.main_content_width);
    let live_width = metrics.main_content_width.round() as i32;
    let is_dragging = resizing_side.is_some();
    let mirror_pill_on_left =
        resizing_side == Some(MainContentResizeSide::Right) && right_offset.is_none();

    let build_handle = |side: MainContentResizeSide,
                        id: &'static str,
                        group_name: &'static str,
                        offset: f32,
                        show_active_pill: bool,
                        cx: &mut Context<WorkbenchShell>| {
        let fh = focus_rings.handle(id, cx);
        let is_active = resizing_side == Some(side);
        let place_pill_outward = offset >= 68.0;
        let handle = div()
            .id(id)
            .absolute()
            .top_0()
            .bottom_0()
            .w(px(MAIN_CONTENT_RESIZER_HIT_WIDTH))
            .when(side == MainContentResizeSide::Left, |el| {
                el.left(px(offset))
            })
            .when(side == MainContentResizeSide::Right, |el| {
                el.right(px(offset))
            })
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::ResizeLeftRight)
            .group(group_name)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event, window, cx| {
                    this.on_main_content_resizer_mouse_down(side, event, window, cx);
                }),
            )
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                match (side, event.keystroke.key.as_str()) {
                    (MainContentResizeSide::Left, "left")
                    | (MainContentResizeSide::Right, "right") => {
                        this.nudge_main_content_width(24.0, window, cx);
                        cx.stop_propagation();
                    }
                    (MainContentResizeSide::Left, "right")
                    | (MainContentResizeSide::Right, "left") => {
                        this.nudge_main_content_width(-24.0, window, cx);
                        cx.stop_propagation();
                    }
                    (_, "home") => {
                        this.reset_main_content_width(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .child(
                div()
                    .absolute()
                    .left(px(4.5))
                    .top_0()
                    .bottom_0()
                    .w(px(1.))
                    .bg(if is_active {
                        theme.brand
                    } else if is_dragging {
                        theme.brand.opacity(0.45)
                    } else {
                        theme.line_strong
                    })
                    .opacity(if is_dragging { 1.0 } else { 0.0 })
                    .group_hover(group_name, |s| s.opacity(1.0)),
            )
            .child(
                div()
                    .w(px(2.))
                    .h(px(if is_active { 48. } else { 36. }))
                    .rounded_full()
                    .bg(if is_active {
                        theme.brand
                    } else if is_dragging {
                        theme.brand.opacity(0.55)
                    } else {
                        theme.line_strong
                    })
                    .opacity(if is_dragging { 1.0 } else { 0.0 })
                    .group_hover(group_name, |s| s.opacity(1.0)),
            )
            .child(
                div()
                    .absolute()
                    .top(px(16.))
                    .when(
                        (side == MainContentResizeSide::Left && place_pill_outward)
                            || (side == MainContentResizeSide::Right && !place_pill_outward),
                        |p| p.right(px(12.)),
                    )
                    .when(
                        (side == MainContentResizeSide::Left && !place_pill_outward)
                            || (side == MainContentResizeSide::Right && place_pill_outward),
                        |p| p.left(px(12.)),
                    )
                    .px(px(6.))
                    .h(px(20.))
                    .rounded(theme.r_chip)
                    .bg(theme.raised)
                    .border_1()
                    .border_color(if is_active || show_active_pill {
                        theme.brand
                    } else {
                        theme.line_strong
                    })
                    .shadow(theme.sh_floating.clone())
                    .flex()
                    .items_center()
                    .font(theme.fonts.mono_font.clone())
                    .font_features(theme.tabular_nums())
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text)
                    .whitespace_nowrap()
                    .opacity(if is_active || show_active_pill {
                        1.0
                    } else {
                        0.0
                    })
                    .group_hover(group_name, |s| s.opacity(1.0))
                    .child(format!("{live_width}px")),
            );
        crate::theme::with_neutral_focus(handle, &fh, theme).into_any_element()
    };

    let mut handles = Vec::with_capacity(2);
    if let Some(offset) = left_offset {
        handles.push(build_handle(
            MainContentResizeSide::Left,
            "main-content-resizer-left",
            "main-resizer-left",
            offset,
            mirror_pill_on_left,
            cx,
        ));
    }
    if let Some(offset) = right_offset {
        handles.push(build_handle(
            MainContentResizeSide::Right,
            "main-content-resizer-right",
            "main-resizer-right",
            offset,
            false,
            cx,
        ));
    }
    handles
}

/// High-level visual role of a virtual transcript display row for three-tier vertical rhythm (`WO-063`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TranscriptRowKind {
    /// Human user prompt bubble (Wish Slip).
    UserPrompt,
    /// Subordinated execution / collaboration trajectory row (process summary, tool group/card,
    /// watch notice, or system notice).
    Process,
    /// Inline approval or structured question card.
    Interaction,
    /// Hero AI assistant response.
    AssistantProse,
}

fn classify_display_row(
    row: &TranscriptDisplayRow,
    transcript: &[TranscriptItem],
) -> TranscriptRowKind {
    match row {
        TranscriptDisplayRow::ToolGroup { .. } | TranscriptDisplayRow::TurnProcess { .. } => {
            TranscriptRowKind::Process
        }
        TranscriptDisplayRow::Single { transcript_index } => {
            match transcript.get(*transcript_index) {
                Some(TranscriptItem::UserMessage { content, .. }) => {
                    if is_child_stall_check_user_message(content)
                        || parse_watch_wake_notice(content).is_some()
                    {
                        TranscriptRowKind::Process
                    } else {
                        TranscriptRowKind::UserPrompt
                    }
                }
                Some(TranscriptItem::AssistantMessage { .. }) => TranscriptRowKind::AssistantProse,
                Some(TranscriptItem::Interaction { .. }) => TranscriptRowKind::Interaction,
                Some(TranscriptItem::ToolCall(_))
                | Some(TranscriptItem::SystemNotice { .. })
                | None => TranscriptRowKind::Process,
            }
        }
    }
}

/// Computes `(top_padding_dip, bottom_padding_dip)` for a virtualized transcript row, establishing
/// three clear vertical rhythm tiers (`WO-063` / `WO-056`):
/// 1. Tight (`3 DIP`) between adjacent process / sub-session rows within the same turn
/// 2. Transitional (`14 DIP`) from process rows into the final AI prose response
/// 3. Generous (`28–32 DIP`) between adjacent turns to prevent multi-turn visual sticking
pub(crate) fn transcript_row_vertical_padding(
    current: TranscriptRowKind,
    next: Option<TranscriptRowKind>,
    is_first: bool,
    is_last: bool,
) -> (f32, f32) {
    let top = if is_first { 18.0 } else { 0.0 };
    let bottom = if is_last {
        24.0
    } else {
        match (current, next) {
            (TranscriptRowKind::Process, Some(TranscriptRowKind::Process)) => 3.0,
            (TranscriptRowKind::Process, Some(TranscriptRowKind::AssistantProse)) => 14.0,
            (TranscriptRowKind::Process, Some(TranscriptRowKind::Interaction)) => 10.0,
            (TranscriptRowKind::Process, Some(TranscriptRowKind::UserPrompt)) => 28.0,
            (TranscriptRowKind::AssistantProse, Some(_)) => 32.0,
            (TranscriptRowKind::UserPrompt, Some(_)) => 18.0,
            (TranscriptRowKind::Interaction, Some(TranscriptRowKind::UserPrompt)) => 28.0,
            (TranscriptRowKind::Interaction, Some(_)) => 12.0,
            (_, None) => 24.0,
        }
    };
    (top, bottom)
}

/// Shared left rail gutter width (`32 DIP`) aligning process/watch status icons and assistant
/// message header icons along the same vertical icon column (`WO-108`).
const TRANSCRIPT_STATUS_RAIL_LEADING_PX: f32 = crate::cards::CARD_RAIL_GUTTER_WIDTH;

/// Horizontal rail metrics (in DIP, relative to the centered `reading_lane` origin `0.0`)
/// for `TranscriptItem::AssistantMessage` (`WO-108`):
/// - `header_leading_px`: overhangs left into the 32 DIP rail gutter so the assistant header
///   icon column aligns strictly with the status icon column (`●` / `✔`) above.
/// - `body_left_inset_px`: restores Markdown prose, anchor pills, and bottom quick actions
///   back to `0.0` so body indentation stays unchanged.
#[derive(Debug, Clone, Copy, PartialEq)]
struct AssistantRowRailMetrics {
    header_leading_px: f32,
    body_left_inset_px: f32,
}

impl AssistantRowRailMetrics {
    const DEFAULT: Self = Self {
        header_leading_px: TRANSCRIPT_STATUS_RAIL_LEADING_PX,
        body_left_inset_px: TRANSCRIPT_STATUS_RAIL_LEADING_PX,
    };
}

fn transcript_item_rail_leading_px(item: &TranscriptItem, system_row: bool) -> f32 {
    match item {
        TranscriptItem::ToolCall(_) | TranscriptItem::Interaction { .. } => {
            TRANSCRIPT_STATUS_RAIL_LEADING_PX
        }
        TranscriptItem::AssistantMessage { .. } => {
            AssistantRowRailMetrics::DEFAULT.header_leading_px
        }
        _ if system_row => TRANSCRIPT_STATUS_RAIL_LEADING_PX,
        TranscriptItem::UserMessage { .. } => 0.0,
        _ => 0.0,
    }
}

// Keep the centered prose track aligned with the effective main content width. Card borders,
// branch lines and tool glyphs hang into the reserved 32 DIP left gutter, never into the rail.
fn reading_lane(content_width: f32, leading: f32, body: impl IntoElement) -> gpui::Div {
    div()
        .w_full()
        .max_w(px(content_width))
        .flex()
        .flex_col()
        .items_stretch()
        .child(div().ml(px(-leading)).child(body))
}

#[allow(clippy::too_many_arguments)]
fn render_virtual_transcript_row(
    theme: &GpuiTheme,
    thread_id: &str,
    harness: HarnessKind,
    model_label: &str,
    item: &TranscriptItem,
    waiting_user: bool,
    paired_peers: &[PairedPeerRecord],
    focused_interaction_id: Option<&str>,
    is_search_target: bool,
    is_anchor_jump_target: bool,
    remote_host_label: Option<&str>,
    copied_key: Option<&str>,
    text_view_state: Option<Entity<TextViewState>>,
    user_image_thumbs: &[Option<Arc<Image>>],
    viewer: &Entity<Lightbox>,
    anchor_annotations: &[DraftAnnotation],
    referenced_anchor_indices: &[usize],
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    user_edit_state: UserMessageEditRenderState,
    user_lifecycle: UserMessageLifecycle,
    user_msg_expanded: bool,
    expanded_ann_quotes: &BTreeSet<String>,
    watch_notice: Option<WatchNoticeRenderState>,
    approve_sweep: Option<f32>,
    content_width: f32,
    next_row_kind: Option<TranscriptRowKind>,
    is_first: bool,
    is_last: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    let system_row = watch_notice.is_some()
        || matches!(
            item,
            TranscriptItem::UserMessage { content, .. }
                | TranscriptItem::SystemNotice { content, .. }
                if is_child_stall_check_user_message(content)
        );
    let leading = transcript_item_rail_leading_px(item, system_row);
    let current_kind = match item {
        TranscriptItem::UserMessage { .. } if system_row => TranscriptRowKind::Process,
        TranscriptItem::UserMessage { .. } => TranscriptRowKind::UserPrompt,
        TranscriptItem::AssistantMessage { .. } => TranscriptRowKind::AssistantProse,
        TranscriptItem::Interaction { .. } => TranscriptRowKind::Interaction,
        TranscriptItem::ToolCall(_) | TranscriptItem::SystemNotice { .. } => {
            TranscriptRowKind::Process
        }
    };
    let (top_pad, bottom_pad) =
        transcript_row_vertical_padding(current_kind, next_row_kind, is_first, is_last);

    div()
        .w_full()
        .px(px(32.))
        .pt(px(top_pad))
        .pb(px(bottom_pad))
        .flex()
        .justify_center()
        .child(reading_lane(
            content_width,
            leading,
            render_transcript_item(
                theme,
                thread_id,
                harness,
                model_label,
                item,
                waiting_user,
                paired_peers,
                focused_interaction_id,
                is_search_target,
                is_anchor_jump_target,
                remote_host_label,
                copied_key,
                text_view_state,
                user_image_thumbs,
                viewer,
                anchor_annotations,
                referenced_anchor_indices,
                question_input,
                question_textarea,
                user_edit_state,
                user_lifecycle,
                user_msg_expanded,
                expanded_ann_quotes,
                watch_notice,
                approve_sweep,
                shell,
            ),
        ))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_transcript_item(
    theme: &GpuiTheme,
    thread_id: &str,
    harness: HarnessKind,
    model_label: &str,
    item: &TranscriptItem,
    waiting_user: bool,
    paired_peers: &[PairedPeerRecord],
    focused_interaction_id: Option<&str>,
    is_search_target: bool,
    is_anchor_jump_target: bool,
    remote_host_label: Option<&str>,
    copied_key: Option<&str>,
    text_view_state: Option<Entity<TextViewState>>,
    user_image_thumbs: &[Option<Arc<Image>>],
    viewer: &Entity<Lightbox>,
    anchor_annotations: &[DraftAnnotation],
    referenced_anchor_indices: &[usize],
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    user_edit_state: UserMessageEditRenderState,
    user_lifecycle: UserMessageLifecycle,
    user_msg_expanded: bool,
    expanded_ann_quotes: &BTreeSet<String>,
    watch_notice: Option<WatchNoticeRenderState>,
    approve_sweep: Option<f32>,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    match item {
        TranscriptItem::UserMessage { id, content, .. }
        | TranscriptItem::SystemNotice { id, content, .. }
            if is_child_stall_check_user_message(content) =>
        {
            watch_notice::render_child_stall_check(theme, id, content, shell).into_any_element()
        }
        TranscriptItem::UserMessage {
            id,
            content,
            timestamp,
            references,
            annotations,
            images,
        } => {
            if let Some(watch_state) = watch_notice {
                render_watch_wake_notice(
                    theme,
                    thread_id,
                    id,
                    content,
                    timestamp,
                    &watch_state,
                    is_search_target,
                    copied_key,
                    shell,
                )
                .into_any_element()
            } else {
                render_user_message(
                    theme,
                    thread_id,
                    id,
                    content,
                    timestamp,
                    references,
                    annotations,
                    images,
                    user_image_thumbs,
                    viewer,
                    paired_peers,
                    text_view_state,
                    is_search_target,
                    is_anchor_jump_target,
                    copied_key,
                    user_edit_state,
                    user_lifecycle,
                    user_msg_expanded,
                    expanded_ann_quotes,
                    shell,
                )
                .into_any_element()
            }
        }
        TranscriptItem::AssistantMessage {
            id,
            content,
            timestamp,
            is_streaming,
            ..
        } => render_assistant_message(
            theme,
            thread_id,
            harness,
            model_label,
            remote_host_label,
            id,
            content,
            timestamp,
            *is_streaming,
            text_view_state,
            anchor_annotations,
            referenced_anchor_indices,
            is_search_target,
            remote_host_label.is_none(),
            copied_key,
            shell,
        )
        .into_any_element(),
        TranscriptItem::ToolCall(record) => {
            let card = render_tool_call_card(theme, thread_id, record, waiting_user, shell);
            if is_search_target {
                div()
                    .w_full()
                    .rounded(theme.r_shell)
                    .border_1()
                    .border_color(theme.search_match_border())
                    .child(card)
                    .into_any_element()
            } else {
                card.into_any_element()
            }
        }
        TranscriptItem::Interaction { card, .. } => {
            let is_focused = focused_interaction_id == Some(card.id.as_str());
            render_interaction_card(
                theme,
                thread_id,
                harness,
                card,
                is_focused,
                remote_host_label,
                question_input,
                question_textarea,
                approve_sweep,
                shell,
            )
            .into_any_element()
        }
        TranscriptItem::SystemNotice {
            id,
            content,
            timestamp,
        } => render_system_notice(theme, id, content, timestamp, shell).into_any_element(),
    }
}

/// Detects WO-090's `[pi-not-signed-in]` diagnostic marker inside a `SystemNotice` and returns
/// the cleaned human-readable message with the raw protocol prefix stripped (`WO-091` / `P-04`).
pub fn parse_pi_not_signed_in_notice(content: &str) -> Option<String> {
    let marker_pos = content.find(PI_NOT_SIGNED_IN_PREFIX)?;
    let before = content[..marker_pos].trim_end();
    let after = content[marker_pos + PI_NOT_SIGNED_IN_PREFIX.len()..].trim_start();
    let cleaned = match (before.is_empty(), after.is_empty()) {
        (true, true) => {
            "Pi 尚未登录或未配置可用模型提供方，请点击右侧按钮打开终端运行 pi 完成登录。"
                .to_string()
        }
        (true, false) => after.to_string(),
        (false, true) => before.to_string(),
        (false, false) => {
            if before.ends_with('：') || before.ends_with(':') {
                format!("{before}{after}")
            } else {
                format!("{before} {after}")
            }
        }
    };
    Some(cleaned)
}

fn render_system_notice(
    theme: &GpuiTheme,
    item_id: &str,
    content: &str,
    timestamp: &str,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let pi_login_text = parse_pi_not_signed_in_notice(content);
    let is_pi_not_signed_in = pi_login_text.is_some();
    let display_text = pi_login_text.unwrap_or_else(|| content.to_string());
    let pending_sig = theme.signal(SignalPriority::Pending);
    let btn_id = SharedString::from(format!("btn-pi-login-terminal-{item_id}"));

    div()
        .w_full()
        .px(px(12.))
        .py(px(8.))
        .rounded(theme.r_control)
        .bg(if is_pi_not_signed_in {
            pending_sig.bg
        } else {
            theme.inset
        })
        .border_1()
        .border_color(if is_pi_not_signed_in {
            pending_sig.border
        } else {
            theme.line
        })
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .child(
                    svg()
                        .path(IconName::CircleAlert.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(if is_pi_not_signed_in {
                            pending_sig.dot
                        } else {
                            theme.text_faint
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(if is_pi_not_signed_in {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .child(display_text),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .when(is_pi_not_signed_in, |right| {
                    right.child(
                        div()
                            .id(btn_id)
                            .h(px(30.))
                            .px(px(12.))
                            .rounded(theme.r_control)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .on_click(move |_, _window, cx| {
                                cx.stop_propagation();
                                let _ = shell.update(cx, |this, cx| {
                                    this.open_pi_login_terminal(cx);
                                });
                            })
                            .child(
                                svg()
                                    .path(IconName::Terminal.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(theme.text),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .whitespace_nowrap()
                                    .child("打开终端登录 Pi"),
                            ),
                    )
                })
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .flex_shrink_0()
                        .child(timestamp.to_string()),
                ),
        )
}

#[derive(Clone)]
enum UserMessageEditRenderState {
    Hidden,
    EditableButton,
    InlineEditing {
        textarea: Entity<TextareaState>,
        can_submit: bool,
        submitting: bool,
    },
}

/// Lifecycle state of a Wish Slip user message card (`WO-027`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserMessageLifecycle {
    Settled,
    Sending,
    Active,
}

const USER_MSG_FOLD_MAX_LINES: usize = 16;
const USER_MSG_FOLD_MAX_CHARS: usize = 1200;
const USER_MSG_FOLD_VISIBLE_LINES: usize = 10;

fn is_thread_turn_active(thread: &ThreadSummary) -> bool {
    let is_agy_bg_listening_only = thread.harness == HarnessKind::Agy
        && !thread.has_pending_interactions()
        && thread
            .state
            .running_summary()
            .is_some_and(|s| s.starts_with("后台监听中"));
    (thread.state.is_running() && !is_agy_bg_listening_only)
        || thread.state == ThreadRunState::NeedsAttention
        || thread.has_pending_interactions()
}

fn is_thread_waiting_user(thread: &ThreadSummary) -> bool {
    thread.has_pending_interactions() || thread.state == ThreadRunState::NeedsAttention
}

fn is_process_range_in_live_turn(
    thread_active: bool,
    transcript: &[TranscriptItem],
    range_end: usize,
) -> bool {
    if !thread_active {
        return false;
    }
    let tail = transcript.get(range_end..).unwrap_or(&[]);
    !tail.iter().any(|item| {
        matches!(
            item,
            TranscriptItem::UserMessage { .. }
                | TranscriptItem::AssistantMessage {
                    is_streaming: false,
                    ..
                }
                | TranscriptItem::ToolCall(_)
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunningFooterState {
    elapsed_secs: u64,
    waiting_user: bool,
    has_active_tools: bool,
}

fn active_turn_has_non_reasoning_tool(transcript: &[TranscriptItem]) -> bool {
    let start = transcript
        .iter()
        .rposition(|item| matches!(item, TranscriptItem::UserMessage { .. }))
        .map_or(0, |idx| idx + 1);
    transcript[start..].iter().any(|item| match item {
        TranscriptItem::ToolCall(rec) => {
            crate::cards::ToolGroupKind::from_record(rec) != crate::cards::ToolGroupKind::Reasoning
        }
        _ => false,
    })
}

fn resolve_running_footer_state(thread: &ThreadSummary) -> Option<RunningFooterState> {
    let show = thread.state.is_running()
        || thread.state == ThreadRunState::NeedsAttention
        || thread.has_pending_interactions();
    if !show {
        return None;
    }
    Some(RunningFooterState {
        elapsed_secs: thread.turn_metrics.elapsed_secs.unwrap_or(0),
        waiting_user: is_thread_waiting_user(thread),
        has_active_tools: active_turn_has_non_reasoning_tool(&thread.transcript),
    })
}

/// Builds the per-render active-turn status snapshot for the Scheme A Unified Dock top cap
/// (`WO-104`), sharing `WO-095`'s exact `Running` / `Thinking` / `WaitingUser` routing.
pub(crate) fn build_composer_dock_status_state(
    thread: &ThreadSummary,
) -> crate::composer::ComposerDockStatusState {
    let Some(footer) = resolve_running_footer_state(thread) else {
        return crate::composer::ComposerDockStatusState {
            thread_id: thread.id.clone(),
            ..Default::default()
        };
    };
    let turn_id = resolve_last_active_user_message_id(true, &thread.transcript);
    let footer_key = format!("running-footer:{}:{}", thread.id, turn_id.unwrap_or("initial"));
    let pending_summary = thread
        .first_pending_interaction()
        .map(|pending| pending.summary.trim().to_string())
        .filter(|summary| !summary.is_empty());
    crate::composer::ComposerDockStatusState {
        thread_id: thread.id.clone(),
        active: true,
        elapsed_secs: footer.elapsed_secs,
        waiting_user: footer.waiting_user,
        has_active_tools: footer.has_active_tools,
        footer_key,
        pending_summary,
    }
}

fn resolve_last_active_user_message_id(
    is_running: bool,
    transcript: &[TranscriptItem],
) -> Option<&str> {
    if !is_running {
        return None;
    }
    for item in transcript.iter().rev() {
        if let TranscriptItem::UserMessage { id, content, .. } = item {
            if is_system_watch_wake_message(content) {
                return None;
            }
            return Some(id.as_str());
        }
    }
    None
}

fn resolve_user_message_lifecycle(
    thread_id: &str,
    item_id: &str,
    last_active_user_msg_id: Option<&str>,
) -> UserMessageLifecycle {
    if WorkbenchStore::is_optimistic_thread_id(thread_id) {
        UserMessageLifecycle::Sending
    } else if last_active_user_msg_id == Some(item_id) {
        UserMessageLifecycle::Active
    } else {
        UserMessageLifecycle::Settled
    }
}

/// Returns `Some((line_count, char_count))` when user message body exceeds the 027 fold threshold
/// (`> 16` lines OR `> 1200` chars).
fn user_message_fold_stats(body: &str) -> Option<(usize, usize)> {
    if body.is_empty() {
        return None;
    }
    let line_count = body.lines().count();
    let char_count = body.chars().count();
    if line_count > USER_MSG_FOLD_MAX_LINES || char_count > USER_MSG_FOLD_MAX_CHARS {
        Some((line_count, char_count))
    } else {
        None
    }
}

fn format_user_message_expand_label(line_count: usize, char_count: usize) -> String {
    if line_count > USER_MSG_FOLD_MAX_LINES {
        format!("展开全部 · 共 {line_count} 行")
    } else {
        format!("展开全部 · 共 {char_count} 字")
    }
}

/// Returns `true` when the「编辑重跑」action button should be rendered on a user message card (`WO-029`).
///
/// Strictly limited to local, non-archived, idle `agy` threads and non-`[workbench thread watch]`
/// user messages (never shown on Codex, Pi, remote, archived, optimistic, busy, or watch-wake messages).
pub(crate) fn can_show_user_message_edit_button(
    thread_id: &str,
    harness: HarnessKind,
    is_remote: bool,
    is_archived: bool,
    is_idle: bool,
    content: &str,
) -> bool {
    harness == HarnessKind::Agy
        && !is_remote
        && !is_archived
        && is_idle
        && !WorkbenchStore::is_optimistic_thread_id(thread_id)
        && !is_system_watch_wake_message(content)
}

/// Computes the v7.2 harness signature accent color for the left-aligned AI byline & reference chips.
fn assistant_harness_accent(theme: &GpuiTheme, harness: HarnessKind) -> Hsla {
    match (theme.mode, harness) {
        (ThemeMode::Dark, HarnessKind::Codex) => gpui::Hsla::from(gpui::rgb(0x90b5ff)),
        (ThemeMode::Dark, HarnessKind::Agy) => gpui::Hsla::from(gpui::rgb(0xaaa7f4)),
        (ThemeMode::Dark, HarnessKind::Pi) => gpui::Hsla::from(gpui::rgb(0x77cbb9)),
        (ThemeMode::Light, HarnessKind::Codex) => gpui::Hsla::from(gpui::rgb(0x33598d)),
        (ThemeMode::Light, HarnessKind::Agy) => gpui::Hsla::from(gpui::rgb(0x564993)),
        (ThemeMode::Light, HarnessKind::Pi) => gpui::Hsla::from(gpui::rgb(0x186153)),
    }
}

fn harness_icon(harness: HarnessKind) -> IconName {
    match harness {
        HarnessKind::Codex => IconName::Terminal,
        HarnessKind::Agy => IconName::Sparkles,
        HarnessKind::Pi => IconName::Cpu,
    }
}

fn render_assistant_harness_icon(theme: &GpuiTheme, harness: HarnessKind) -> impl IntoElement {
    let accent = assistant_harness_accent(theme, harness);
    let icon = harness_icon(harness);
    div()
        .size(px(20.))
        .flex_shrink_0()
        .rounded(px(5.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .justify_center()
        .child(svg().path(icon.path()).size(px(12.)).text_color(accent))
}

fn render_wish_slip_edge_highlight(theme: &GpuiTheme) -> impl IntoElement {
    div()
        .absolute()
        .top_0()
        .left(px(12.))
        .right(px(12.))
        .h(px(1.))
        .bg(theme.glass_edge)
}

fn render_wish_slip_ribbon(
    theme: &GpuiTheme,
    slip: WishSlipColors,
    item_id: &str,
    lit: bool,
    ignite: bool,
) -> AnyElement {
    let ribbon_color = if lit { slip.ribbon_lit } else { slip.ribbon };
    let base = div()
        .absolute()
        .right(px(-1.))
        .top(px(12.))
        .bottom(px(12.))
        .w(px(2.))
        .rounded_full()
        .bg(ribbon_color);
    if ignite && !theme.reduce_motion {
        base.with_animation(
            SharedString::from(format!("wish-ignite-{item_id}")),
            Animation::new(Duration::from_millis(240))
                .with_easing(gpui_base::animation::ease_out_cubic),
            |el, t| el.opacity(0.5 + 0.5 * t),
        )
        .into_any_element()
    } else {
        base.into_any_element()
    }
}

#[allow(clippy::too_many_arguments)]
fn render_user_message(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    content: &str,
    timestamp: &str,
    references: &[ThreadReference],
    annotations: &[DraftAnnotation],
    images: &[workbench_core::model::ImageAttachment],
    image_thumbs: &[Option<Arc<Image>>],
    viewer: &Entity<Lightbox>,
    paired_peers: &[PairedPeerRecord],
    text_view_state: Option<Entity<TextViewState>>,
    is_search_target: bool,
    is_anchor_jump_target: bool,
    copied_key: Option<&str>,
    edit_state: UserMessageEditRenderState,
    lifecycle: UserMessageLifecycle,
    user_msg_expanded: bool,
    expanded_ann_quotes: &BTreeSet<String>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let feedback_key = format!("msg:{item_id}");
    let copied = copied_key == Some(feedback_key.as_str());
    let slip = theme.wish_slip_colors();
    let (display_content, effective_annotations) =
        resolve_display_user_message_annotations(content, annotations);
    let (body, trailing_files) = split_trailing_file_paths(&display_content);
    let has_attachments = !references.is_empty()
        || !effective_annotations.is_empty()
        || !images.is_empty()
        || !trailing_files.is_empty();

    let show_edit_btn = match edit_state {
        UserMessageEditRenderState::InlineEditing {
            textarea,
            can_submit,
            submitting,
        } => {
            let cancel_shell = shell.clone();
            let submit_shell = shell.clone();
            let submit_enabled = can_submit && !submitting;

            return div()
                .w_full()
                .flex()
                .flex_col()
                .items_end()
                .child(
                    div()
                        .relative()
                        .w_full()
                        .min_w(px(280.))
                        .px(px(16.))
                        .py(px(12.))
                        .rounded_tl(px(12.))
                        .rounded_tr(px(12.))
                        .rounded_br(px(4.))
                        .rounded_bl(px(12.))
                        .bg(slip.bg)
                        .border_1()
                        .border_color(slip.border_focus)
                        .shadow(theme.sh_xs.clone())
                        .child(render_wish_slip_edge_highlight(theme))
                        .child(render_wish_slip_ribbon(theme, slip, item_id, true, false))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .w_full()
                                .min_h(px(78.))
                                .text_size(px(theme.typo.prose_size))
                                .line_height(px(theme.typo.prose_line_height_dip()))
                                .text_color(theme.text)
                                .child(
                                    Textarea::new(&textarea)
                                        .appearance(false)
                                        .bordered(false)
                                        .text_size(px(theme.typo.ui_size)),
                                ),
                        )
                        .child(div().w_full().h(px(1.)).my(px(10.)).bg(slip.divider))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(10.))
                                        .when(has_attachments, |row| {
                                            row.child(
                                                div()
                                                    .text_size(theme.fonts.caption())
                                                    .text_color(theme.text_faint)
                                                    .child("只改文字 · 引用与附件不在此处修改"),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_size(theme.fonts.caption())
                                                .text_color(theme.text_faint)
                                                .child("Esc 取消 · Ctrl+Enter 回退并重跑"),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-cancel-edit-msg-{item_id}"
                                                )))
                                                .h(px(30.))
                                                .px(px(11.))
                                                .rounded(theme.r_control)
                                                .border_1()
                                                .border_color(theme.line)
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .hover(|s| s.bg(theme.hover))
                                                .active(|s| s.bg(theme.active))
                                                .on_click(move |_, _window, cx| {
                                                    cx.stop_propagation();
                                                    let _ = cancel_shell.update(cx, |this, cx| {
                                                        this.cancel_edit_user_message(cx);
                                                    });
                                                })
                                                .child(
                                                    div()
                                                        .text_size(theme.fonts.caption())
                                                        .text_color(theme.text_muted)
                                                        .child("取消"),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-submit-edit-msg-{item_id}"
                                                )))
                                                .h(px(30.))
                                                .px(px(12.))
                                                .rounded(theme.r_control)
                                                .bg(if submit_enabled {
                                                    theme.brand
                                                } else {
                                                    theme.inset
                                                })
                                                .border_1()
                                                .border_color(if submit_enabled {
                                                    theme.brand
                                                } else {
                                                    theme.line
                                                })
                                                .when(submit_enabled, |el| {
                                                    el.cursor_pointer()
                                                        .hover(|s| {
                                                            s.bg(theme.brand_hover)
                                                                .border_color(theme.brand_hover)
                                                        })
                                                        .active(|s| {
                                                            s.bg(theme.brand_press)
                                                                .border_color(theme.brand_press)
                                                        })
                                                        .on_click(move |_, window, cx| {
                                                            cx.stop_propagation();
                                                            let _ =
                                                                submit_shell.update(cx, |this, cx| {
                                                                    this.submit_edit_and_rerun_user_message(
                                                                        window, cx,
                                                                    );
                                                                });
                                                        })
                                                })
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .child(
                                                    svg()
                                                        .path(IconName::RotateCcw.path())
                                                        .size(px(13.))
                                                        .flex_shrink_0()
                                                        .text_color(if submit_enabled {
                                                            theme.brand_fg
                                                        } else {
                                                            theme.text_faint
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(theme.fonts.caption())
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(if submit_enabled {
                                                            theme.brand_fg
                                                        } else {
                                                            theme.text_faint
                                                        })
                                                        .child(if submitting {
                                                            "回退重跑中…"
                                                        } else {
                                                            "回退并重跑"
                                                        }),
                                                ),
                                        ),
                                ),
                        ),
                );
        }
        UserMessageEditRenderState::EditableButton => true,
        UserMessageEditRenderState::Hidden => false,
    };

    let wide = body.contains("```") || !images.is_empty();
    let has_body = text_view_state.is_some();
    let has_chips = !references.is_empty() || !trailing_files.is_empty();
    let has_evidence = !effective_annotations.is_empty() || !images.is_empty() || has_chips;
    let fold_stats = if has_body {
        user_message_fold_stats(body)
    } else {
        None
    };
    let effectively_expanded = user_msg_expanded || is_search_target || is_anchor_jump_target;
    let border = if is_anchor_jump_target {
        slip.border_focus
    } else if is_search_target {
        theme.search_match_border()
    } else {
        slip.border
    };
    let ribbon_lit = lifecycle == UserMessageLifecycle::Active || is_anchor_jump_target;
    let ribbon_ignite = lifecycle == UserMessageLifecycle::Active;

    div()
        .w_full()
        .flex()
        .flex_col()
        .items_end()
        .group("message")
        .child(
            div()
                .relative()
                .max_w(gpui::relative(if wide { 1.0 } else { 0.74 }))
                .min_w(px(0.))
                .px(px(16.))
                .py(px(12.))
                .rounded_tl(px(12.))
                .rounded_tr(px(12.))
                .rounded_br(px(4.))
                .rounded_bl(px(12.))
                .bg(slip.bg)
                .border_1()
                .border_color(border)
                .shadow(theme.sh_xs.clone())
                .when(!is_anchor_jump_target && !is_search_target, |card| {
                    card.hover(|s| s.border_color(slip.border_hover))
                })
                .child(render_wish_slip_edge_highlight(theme))
                .child(render_wish_slip_ribbon(
                    theme,
                    slip,
                    item_id,
                    ribbon_lit,
                    ribbon_ignite,
                ))
                .flex()
                .flex_col()
                .when_some(text_view_state, |card, tv_state| {
                    let mut tv = TextView::new(&tv_state)
                        .selectable(true)
                        .scrollable(false)
                        .style(theme.markdown_text_view_style())
                        .inline_code_style(theme.inline_code_text_view_style())
                        .on_link_click(transcript_link_handler(shell.clone(), false));
                    if table::text_may_contain_table(body) {
                        tv = tv.markdown_extensions(table::transcript_table_markdown_extensions(
                            item_id.to_string(),
                            false,
                            shell.clone(),
                        ));
                    }
                    let is_folded = fold_stats.is_some() && !effectively_expanded;
                    let body_block = div()
                        .w_full()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.prose_size))
                        .line_height(px(theme.typo.prose_line_height_dip()))
                        .text_color(theme.text)
                        .when(is_folded, |el| {
                            el.relative()
                                .max_h(px(
                                    USER_MSG_FOLD_VISIBLE_LINES as f32
                                        * theme.typo.prose_line_height_dip(),
                                ))
                                .overflow_hidden()
                        })
                        .child(tv)
                        .when(is_folded, |el| {
                            el.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .h(px(48.))
                                    .bg(gpui::linear_gradient(
                                        180.,
                                        gpui::linear_color_stop(slip.bg.opacity(0.), 0.),
                                        gpui::linear_color_stop(slip.bg, 1.),
                                    )),
                            )
                        });
                    let card = card.child(body_block);
                    if let Some((line_count, char_count)) = fold_stats {
                        let tid = thread_id.to_string();
                        let mid = item_id.to_string();
                        let fold_shell = shell.clone();
                        let (icon, label) = if effectively_expanded {
                            (IconName::ChevronUp, "收起".to_string())
                        } else {
                            (
                                IconName::ChevronDown,
                                format_user_message_expand_label(line_count, char_count),
                            )
                        };
                        card.child(
                            div()
                                .id(SharedString::from(format!("btn-fold-user-msg-{item_id}")))
                                .focusable()
                                .tab_stop(true)
                                .focus_visible(|s| s.bg(theme.active))
                                .w_full()
                                .h(px(26.))
                                .mt(px(4.))
                                .px(px(6.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(slip.chip_hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    GlobalState::suppress_text_selection(cx);
                                    cx.stop_propagation();
                                })
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = fold_shell.update(cx, |this, cx| {
                                        this.toggle_user_message_fold(
                                            tid.clone(),
                                            mid.clone(),
                                            cx,
                                        );
                                    });
                                })
                                .child(
                                    svg()
                                        .path(icon.path())
                                        .size(px(13.))
                                        .flex_shrink_0()
                                        .text_color(theme.accent_ink),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.accent_ink)
                                        .child(label),
                                ),
                        )
                    } else {
                        card
                    }
                })
                .when(has_body && has_evidence, |card| {
                    card.child(div().w_full().h(px(1.)).my(px(10.)).bg(slip.divider))
                })
                .when(has_evidence, |card| {
                    card.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .when(!effective_annotations.is_empty(), |stack| {
                                stack.child(render_readonly_user_annotations(
                                    theme,
                                    slip,
                                    item_id,
                                    &effective_annotations,
                                    expanded_ann_quotes,
                                    shell.clone(),
                                ))
                            })
                            .when(!images.is_empty(), |stack| {
                                stack.child(render_user_message_images(
                                    theme,
                                    slip,
                                    item_id,
                                    images,
                                    image_thumbs,
                                    viewer,
                                    shell.clone(),
                                ))
                            })
                            .when(has_chips, |stack| {
                                stack.child(render_evidence_chips(
                                    theme,
                                    slip,
                                    item_id,
                                    references,
                                    &trailing_files,
                                    paired_peers,
                                ))
                            }),
                    )
                }),
        )
        // External footer meta row below the Wish Slip: hover actions + lifecycle status + always-visible timestamp
        .child(
            div()
                .w_full()
                .h(px(24.))
                .mt(px(2.))
                .pr(px(2.))
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(6.))
                .when(lifecycle == UserMessageLifecycle::Sending, |row| {
                    row.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .flex_shrink_0()
                            .child(
                                svg()
                                    .path(IconName::CircleDashed.path())
                                    .size(px(12.))
                                    .flex_shrink_0()
                                    .text_color(theme.text_faint),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text_faint)
                                    .child("投递中…"),
                            ),
                    )
                })
                .when(lifecycle != UserMessageLifecycle::Sending, |row| {
                    row.child(
                        message_actions(item_id)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .child(render_message_copy_button(
                                theme,
                                item_id,
                                feedback_key,
                                content.to_string(),
                                copied,
                                true,
                                shell.clone(),
                            ))
                            .when(show_edit_btn, |actions| {
                                actions.child(render_user_message_edit_button(
                                    theme,
                                    thread_id,
                                    item_id,
                                    content.to_string(),
                                    shell.clone(),
                                ))
                            }),
                    )
                    .when(lifecycle == UserMessageLifecycle::Active, |row| {
                        row.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(theme.brand)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .text_color(theme.accent_ink)
                                        .child("处理中"),
                                ),
                        )
                    })
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_faint)
                            .flex_shrink_0()
                            .child(timestamp.to_string()),
                    )
                }),
        )
}

fn message_actions(id: &str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("message-actions-{id}")))
        .focusable()
        .tab_stop(false)
        .opacity(0.)
        .group_hover("message", |s| s.opacity(1.))
        .in_focus(|s| s.opacity(1.))
}

fn render_user_message_edit_button(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    original_content: String,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let tid = thread_id.to_string();
    let mid = item_id.to_string();
    div()
        .id(SharedString::from(format!("btn-edit-msg-{item_id}")))
        .focusable()
        .tab_stop(true)
        .focus_visible(|s| s.bg(theme.active))
        .h(px(24.))
        .px(px(6.))
        .rounded(theme.r_sm)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let _ = shell.update(cx, |this, cx| {
                this.begin_edit_user_message(
                    tid.clone(),
                    mid.clone(),
                    original_content.clone(),
                    window,
                    cx,
                );
            });
        })
        .child(
            svg()
                .path(IconName::Pencil.path())
                .size(px(12.))
                .text_color(theme.text_faint),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("编辑重跑"),
        )
}

#[derive(Default)]
struct Lightbox {
    focus: Option<FocusHandle>,
    restore: Option<FocusHandle>,
    attachment: Option<workbench_core::model::ImageAttachment>,
    image: Option<Arc<Image>>,
    load: Option<Task<()>>,
    zoom: usize,
    pan: gpui::Point<gpui::Pixels>,
    drag: Option<gpui::Point<gpui::Pixels>>,
}

impl Lightbox {
    fn open(
        &mut self,
        attachment: workbench_core::model::ImageAttachment,
        path: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore = window.focused(cx);
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle());
        window.focus(focus, cx);
        self.attachment = Some(attachment.clone());
        self.zoom = 0;
        self.pan = Default::default();
        let read = cx.background_spawn(async move {
            let path = path?;
            let size = path.metadata().ok()?.len();
            if size != attachment.byte_len
                || size > workbench_core::model::MAX_IMAGE_ATTACHMENT_BYTES as u64
            {
                return None;
            }
            let bytes = std::fs::read(path).ok()?;
            if workbench_core::model::sha256_hex(&bytes) != attachment.sha256 {
                return None;
            }
            let format = match attachment.mime_type.as_str() {
                "image/png" => gpui::ImageFormat::Png,
                "image/jpeg" => gpui::ImageFormat::Jpeg,
                "image/webp" => gpui::ImageFormat::Webp,
                "image/gif" => gpui::ImageFormat::Gif,
                _ => return None,
            };
            Some(Arc::new(Image::from_bytes(format, bytes)))
        });
        self.load = Some(cx.spawn(async move |weak, cx| {
            let image = read.await;
            let _ = weak.update(cx, |view, cx| {
                view.image = image;
                view.load = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.attachment = None;
        self.load = None;
        self.drag = None;
        if let Some(image) = self.image.take() {
            image.remove_asset(cx);
        }
        if let Some(focus) = self.restore.take() {
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    fn set_zoom(&mut self, zoom: usize, cx: &mut Context<Self>) {
        if self.zoom != zoom || self.pan != Default::default() {
            self.zoom = zoom;
            self.pan = Default::default();
            cx.notify();
        }
    }
}

impl gpui::Render for Lightbox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (Some(att), Some(focus)) = (&self.attachment, &self.focus) else {
            return div().absolute().into_any_element();
        };
        let theme = cx.global::<GpuiTheme>().clone();
        let viewport = window.viewport_size();
        let w = f32::from(viewport.width);
        let h = f32::from(viewport.height);
        let native = 1. / window.scale_factor();
        let fit = ((w - 48.).max(1.) / att.width.max(1) as f32)
            .min((h - 112.).max(1.) / att.height.max(1) as f32);
        let scale = [fit, native, 1.5 * native, 2. * native][self.zoom];
        let iw = att.width as f32 * scale;
        let ih = att.height as f32 * scale;
        let overlay = div()
            .id("transcript-lightbox")
            .track_focus(focus)
            .occlude()
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .overflow_hidden()
            .bg(gpui::rgba(0x08090ce6))
            .on_key_down(cx.listener(|view, ev: &gpui::KeyDownEvent, window, cx| {
                cx.stop_propagation();
                match ev.keystroke.key.as_str() {
                    "escape" => view.close(window, cx),
                    "0" => view.set_zoom(0, cx),
                    "+" | "=" => view.set_zoom((view.zoom + 1).min(3), cx),
                    "-" => view.set_zoom(view.zoom.saturating_sub(1), cx),
                    _ => {}
                }
            }))
            .on_scroll(cx.listener(|view, ev: &gpui::ScrollEvent, _, cx| {
                cx.stop_propagation();
                let dy = ev.delta.pixel_delta(px(20.)).y;
                if dy > px(0.) {
                    view.set_zoom((view.zoom + 1).min(3), cx);
                }
                if dy < px(0.) {
                    view.set_zoom(view.zoom.saturating_sub(1), cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, e: &gpui::MouseDownEvent, _, cx| {
                    view.drag = Some(e.position - view.pan);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, _| view.drag = None),
            )
            .on_mouse_move(cx.listener(move |view, e: &gpui::MouseMoveEvent, _, cx| {
                if e.pressed_button != Some(MouseButton::Left) {
                    view.drag = None;
                    return;
                }
                if let Some(from) = view.drag {
                    let mut pan = e.position - from;
                    let dx = px(((iw - w) / 2. + 24.).max(0.));
                    let dy = px(((ih - h) / 2. + 56.).max(0.));
                    pan.x = pan.x.clamp(-dx, dx);
                    pan.y = pan.y.clamp(-dy, dy);
                    if pan != view.pan {
                        view.pan = pan;
                        cx.notify();
                    }
                }
            }))
            .when_some(self.image.clone(), |el, image| {
                el.child(
                    img(image)
                        .absolute()
                        .left(px((w - iw) / 2.) + self.pan.x)
                        .top(px((h - ih) / 2. + 20.) + self.pan.y)
                        .w(px(iw))
                        .h(px(ih))
                        .object_fit(ObjectFit::Contain),
                )
            })
            .when(self.image.is_none(), |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(h / 2.))
                        .w_full()
                        .flex()
                        .justify_center()
                        .text_color(gpui::rgb(0xffffff))
                        .child(if self.load.is_some() {
                            "正在读取原图…"
                        } else {
                            "原图缺失或校验失败"
                        }),
                )
            })
            .child(
                div()
                    .absolute()
                    .top(px(16.))
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .flex()
                            .gap(px(4.))
                            .bg(theme.raised)
                            .rounded(px(12.))
                            .p(px(5.))
                            .shadow(theme.sh_floating.clone())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text)
                            .children(
                                ["适配", "100%", "150%", "200%", "关闭 · Esc"]
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, label)| {
                                        div()
                                            .id(("lightbox-control", i))
                                            .cursor_pointer()
                                            .rounded(px(6.))
                                            .px(px(10.))
                                            .py(px(6.))
                                            .when(i == self.zoom, |el| el.bg(theme.active))
                                            .hover(|s| s.bg(theme.hover))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                            .on_click(cx.listener(move |view, _, window, cx| {
                                                cx.stop_propagation();
                                                if i == 4 {
                                                    view.close(window, cx)
                                                } else {
                                                    view.set_zoom(i, cx)
                                                }
                                            }))
                                            .child(label)
                                    }),
                            ),
                    ),
            );
        gpui::deferred(
            gpui::anchored()
                .position(gpui::point(px(0.), px(0.)))
                .child(overlay),
        )
        .with_priority(5)
        .into_any_element()
    }
}

fn render_user_message_images(
    theme: &GpuiTheme,
    slip: WishSlipColors,
    item_id: &str,
    images: &[workbench_core::model::ImageAttachment],
    image_thumbs: &[Option<Arc<Image>>],
    viewer: &Entity<Lightbox>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let (thumb_w, thumb_h) = match images.len() {
        1 => (240., 150.),
        2..=4 => (112., 84.),
        _ => (88., 66.),
    };
    div()
        .id(SharedString::from(format!("user-msg-images-{item_id}")))
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(6.))
        .children(images.iter().enumerate().map(|(idx, att)| {
            let thumb = image_thumbs.get(idx).and_then(|o| o.clone());
            let name = att.display_name();
            let tooltip_text = if thumb.is_some() {
                format!("{name} · {}×{} · {}", att.width, att.height, att.format_size())
            } else {
                format!("图片缺失 · {name}")
            };
            let viewer = viewer.clone();
            let attachment = att.clone();
            let shell = shell.clone();

            div()
                .id(SharedString::from(format!("user-msg-img-{item_id}-{idx}")))
                .focusable()
                .tab_stop(true)
                .focus_visible(|s| s.border_color(theme.brand))
                .cursor_pointer()
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    let Some(shell) = shell.upgrade() else { return };
                    let path = shell.read(cx).original_image_path(&attachment.rel_path);
                    viewer.update(cx, |view, cx| {
                        view.open(attachment.clone(), path, window, cx)
                    });
                })
                .rounded(theme.r_md)
                .bg(theme.inset)
                .border_1()
                .border_color(slip.chip_border)
                .hover(|s| s.border_color(theme.brand.opacity(0.40)))
                .overflow_hidden()
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                .child(match thumb {
                    Some(thumb_img) => div()
                        .w(px(thumb_w))
                        .h(px(thumb_h))
                        .bg(theme.bg)
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(thumb_img)
                                .w(px(thumb_w))
                                .h(px(thumb_h))
                                .object_fit(ObjectFit::Cover),
                        ),
                    None => div()
                        .w(px(thumb_w))
                        .h(px(thumb_h))
                        .px(px(6.))
                        .bg(theme.inset)
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(4.))
                        .child(
                            svg()
                                .path(IconName::CircleAlert.path())
                                .size(px(13.))
                                .flex_shrink_0()
                                .text_color(theme.text_faint),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("图片缺失"),
                        ),
                })
        }))
}

fn render_readonly_user_annotations(
    theme: &GpuiTheme,
    slip: WishSlipColors,
    item_id: &str,
    annotations: &[DraftAnnotation],
    expanded_ann_quotes: &BTreeSet<String>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let (quote_refs, noted_anns) = partition_quotes_and_noted_annotations(annotations);
    let amber = theme.annotation_amber();
    let amber_ink = theme.annotation_amber_ink();
    let amber_soft = theme.annotation_amber_soft();
    let amber_line = theme.annotation_amber_line();

    div()
        .id(SharedString::from(format!("user-msg-anns-{item_id}")))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.))
        // 1. Pure excerpt quote references ("添加到会话", no note)
        .children(quote_refs.into_iter().enumerate().map(|(q_idx, ann)| {
            let quote = ann.compact_quote(110);
            let ann_clone = ann.clone();
            let jump_shell = shell.clone();
            let can_jump = !ann.target_item_id.starts_with("legacy-");
            div()
                .id(SharedString::from(format!(
                    "user-msg-quote-ref-{item_id}-{q_idx}"
                )))
                .w_full()
                .pl(px(9.))
                .pr(px(8.))
                .py(px(4.))
                .rounded_r(px(6.))
                .border_l_2()
                .border_color(theme.line_strong)
                .when(can_jump, |row| {
                    row.cursor_pointer()
                        .hover(|s| s.bg(slip.chip_hover))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            GlobalState::suppress_text_selection(cx);
                            cx.stop_propagation();
                        })
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let _ = jump_shell.update(cx, |this, cx| {
                                this.jump_to_annotation_target(&ann_clone, cx);
                            });
                        })
                })
                .flex()
                .flex_row()
                .items_start()
                .gap(px(8.))
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .pt(px(1.))
                        .flex_shrink_0()
                        .child("引用"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(theme.fonts.caption())
                        .text_color(theme.text_muted)
                        .line_clamp(2)
                        .child(quote),
                )
        }))
        // 2. Structured noted annotation cards with 2px amber left border, #n jump badge & collapsible excerpt
        .children(noted_anns.into_iter().map(|(num, ann)| {
            let idx = num - 1;
            let expand_key = format!("{item_id}:{idx}");
            let is_expanded = expanded_ann_quotes.contains(&expand_key);
            let can_jump = !ann.target_item_id.starts_with("legacy-");
            let full_quote = ann.quote.trim().to_string();
            let compact_quote = ann.compact_quote(76);
            let show_toggle = full_quote.chars().count() > 42 || full_quote.contains('\n');
            let note_text = ann.note.trim().to_string();
            let source_label = workbench_core::model::parse_file_preview_annotation_target(
                &ann.target_item_id,
            )
            .and_then(|p| p.rsplit(['/', '\\']).next())
            .map(|name| format!("批注 · {name}"))
            .unwrap_or_else(|| "批注".to_string());
            let ann_clone = ann.clone();
            let jump_shell = shell.clone();
            let toggle_shell = shell.clone();

            div()
                .id(SharedString::from(format!(
                    "user-msg-ann-card-{item_id}-{idx}"
                )))
                .w_full()
                .pl(px(10.))
                .pr(px(10.))
                .py(px(7.))
                .rounded_r(px(8.))
                .border_l_2()
                .border_color(amber)
                .bg(gpui::linear_gradient(
                    90.,
                    gpui::linear_color_stop(amber.opacity(0.08), 0.),
                    gpui::linear_color_stop(amber.opacity(0.0), 0.72),
                ))
                .flex()
                .flex_col()
                .gap(px(4.))
                // Card header: clickable #n jump badge + source label + quote expand toggle
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "btn-user-msg-ann-jump-{item_id}-{idx}"
                                )))
                                .h(px(18.))
                                .px(px(5.))
                                .rounded(px(4.))
                                .bg(amber_soft)
                                .border_1()
                                .border_color(amber_line)
                                .when(can_jump, |badge| {
                                    badge
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(amber.opacity(0.24)))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("跳回并高亮原消息").build(window, cx)
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            GlobalState::suppress_text_selection(cx);
                                            cx.stop_propagation();
                                        })
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            let _ = jump_shell.update(cx, |this, cx| {
                                                this.jump_to_annotation_target(&ann_clone, cx);
                                            });
                                        })
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(3.))
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .font_features(theme.tabular_nums())
                                        .text_size(theme.fonts.meta())
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(amber_ink)
                                        .child(if can_jump {
                                            format!("#{num} ↗")
                                        } else {
                                            format!("#{num}")
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(source_label),
                        )
                        .when(show_toggle, |row| {
                            let toggle_key = expand_key.clone();
                            row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "btn-user-msg-ann-toggle-{item_id}-{idx}"
                                    )))
                                    .h(px(20.))
                                    .px(px(5.))
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(slip.chip_hover))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(3.))
                                    .flex_shrink_0()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        GlobalState::suppress_text_selection(cx);
                                        cx.stop_propagation();
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = toggle_shell.update(cx, |this, cx| {
                                            this.toggle_sent_annotation_quote_expanded(
                                                toggle_key.clone(),
                                                cx,
                                            );
                                        });
                                    })
                                    .child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text_faint)
                                            .child(if is_expanded {
                                                "收起摘录"
                                            } else {
                                                "展开摘录"
                                            }),
                                    )
                                    .child(
                                        svg()
                                            .path(if is_expanded {
                                                IconName::ChevronUp.path()
                                            } else {
                                                IconName::ChevronDown.path()
                                            })
                                            .size(px(11.))
                                            .text_color(theme.text_faint),
                                    ),
                            )
                        }),
                )
                // Collapsible quoted excerpt
                .when(!compact_quote.is_empty(), |card| {
                    if is_expanded {
                        card.child(
                            div()
                                .w_full()
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text_muted)
                                .child(full_quote),
                        )
                    } else {
                        card.child(
                            div()
                                .w_full()
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(compact_quote),
                        )
                    }
                })
                // Clear user annotation note body
                .when(!note_text.is_empty(), |card| {
                    card.child(
                        div()
                            .w_full()
                            .text_size(px(theme.typo.ui_sm_size))
                            .text_color(theme.text)
                            .child(note_text),
                    )
                })
        }))
}

fn render_evidence_chips(
    theme: &GpuiTheme,
    slip: WishSlipColors,
    item_id: &str,
    references: &[ThreadReference],
    files: &[FilePathAttachment],
    paired_peers: &[PairedPeerRecord],
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("user-msg-refs-{item_id}")))
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .children(references.iter().enumerate().map(|(idx, reference)| {
            let short_title = format_reference_chip_title(&reference.title);
            let remote_host_tag = format_reference_host_tag(reference, paired_peers);
            let accent = assistant_harness_accent(theme, reference.harness);
            let icon = harness_icon(reference.harness);
            let host_summary = remote_host_tag.as_deref().unwrap_or("本机");
            let tooltip_text = format!(
                "{} · {} · {}",
                reference.title,
                host_summary,
                reference.harness.label()
            );

            div()
                .id(SharedString::from(format!(
                    "user-msg-ref-chip-{item_id}-{idx}"
                )))
                .h(px(26.))
                .px(px(8.))
                .rounded(theme.r_control)
                .bg(slip.chip_bg)
                .border_1()
                .border_color(slip.chip_border)
                .hover(|s| s.bg(slip.chip_hover))
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(accent),
                )
                .child(
                    div()
                        .max_w(px(260.))
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(short_title),
                )
                .when_some(remote_host_tag, |chip, host_tag| {
                    chip.child(
                        div()
                            .h(px(18.))
                            .px(px(5.))
                            .rounded(theme.r_chip)
                            .bg(theme.accent_soft)
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.))
                            .child(
                                svg()
                                    .path(IconName::Server.path())
                                    .size(px(11.))
                                    .flex_shrink_0()
                                    .text_color(theme.accent_ink),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.accent_ink)
                                    .child(host_tag),
                            ),
                    )
                })
        }))
        .children(files.iter().enumerate().map(|(idx, file)| {
            let icon = if file.is_dir {
                IconName::Folder
            } else {
                IconName::FileText
            };
            let display_name = file.display_name();
            let full_path = file.path.clone();

            div()
                .id(SharedString::from(format!(
                    "user-msg-file-chip-{item_id}-{idx}"
                )))
                .h(px(26.))
                .px(px(8.))
                .rounded(theme.r_control)
                .bg(slip.chip_bg)
                .border_1()
                .border_color(slip.chip_border)
                .hover(|s| s.bg(slip.chip_hover))
                .tooltip(move |window, cx| Tooltip::new(full_path.clone()).build(window, cx))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .max_w(px(260.))
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text)
                        .truncate()
                        .child(display_name),
                )
        }))
}

fn transcript_link_handler(
    shell: WeakEntity<WorkbenchShell>,
    allow_anchor_links: bool,
) -> impl Fn(&SharedString, &gpui::ClickEvent, &mut Window, &mut gpui::App) + Send + Sync + 'static
{
    move |url, _event, window, cx| {
        let _ = shell.update(cx, |this, cx| {
            this.open_transcript_link(url.as_ref(), allow_anchor_links, window, cx);
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn render_assistant_message(
    theme: &GpuiTheme,
    thread_id: &str,
    harness: HarnessKind,
    model_label: &str,
    remote_host_label: Option<&str>,
    item_id: &str,
    raw_content: &str,
    timestamp: &str,
    is_streaming: bool,
    text_view_state: Option<Entity<TextViewState>>,
    anchor_annotations: &[DraftAnnotation],
    referenced_anchor_indices: &[usize],
    is_search_target: bool,
    allow_fork: bool,
    copied_key: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let feedback_key = format!("msg:{item_id}");
    let copied = copied_key == Some(feedback_key.as_str());
    let link_shell = shell.clone();
    let code_shell = shell.clone();
    let actions_shell = shell.clone();
    let code_item_id = item_id.to_string();
    let rail = AssistantRowRailMetrics::DEFAULT;

    div()
        .group("message")
        .relative()
        .w_full()
        .when(is_search_target, |el| {
            el.pr(px(10.))
                .py(px(8.))
                .rounded(theme.r_md)
                .bg(theme.caution.opacity(0.08))
                .border_1()
                .border_color(theme.search_match_border())
        })
        .flex()
        .flex_col()
        .gap(px(8.))
        // Left-aligned AI agent header (`WO-108`): 32 DIP left icon rail aligned with the
        // process/watch status rail above, followed by Model name + Timestamp on the prose track.
        .child(
            div()
                .w_full()
                .h(px(24.))
                .flex()
                .flex_row()
                .items_center()
                .child(
                    div()
                        .w(px(rail.header_leading_px))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(render_assistant_harness_icon(theme, harness)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            div()
                                .text_size(theme.fonts.ui_sm())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(model_label.to_string()),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_ghost)
                                .flex_shrink_0()
                                .child(timestamp.to_string()),
                        )
                        .when_some(remote_host_label, |row, host| {
                            row.child(
                                div()
                                    .px(px(6.))
                                    .h(px(20.))
                                    .rounded(theme.r_chip)
                                    .bg(theme.accent_soft)
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.accent_ink)
                                            .child(host.to_string()),
                                    ),
                            )
                        })
                        .when(is_streaming, |row| {
                            row.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .rounded_full()
                                            .bg(theme.signal_running),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.signal_running_ink)
                                            .child("流式输出中"),
                                    ),
                            )
                        }),
                ),
        )
        // Prose track container (`WO-108`): restores body indentation (`+32 DIP`) so Markdown,
        // anchor pills, and bottom quick actions remain unchanged on the centered reading lane.
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .pl(px(rail.body_left_inset_px))
                .flex()
                .flex_col()
                .gap(px(8.))
                // Continuous frameless Markdown rendered via `gpui-component` `TextView` (`V3-11`):
                // supports arbitrary cross-paragraph, cross-list, cross-code-block, and cross-message selection.
                .when_some(text_view_state, |col, tv_state| {
                    let table_shell = shell.clone();
                    let mut tv = TextView::new(&tv_state)
                        .selectable(true)
                        .scrollable(false)
                        .style(theme.markdown_text_view_style())
                        .inline_code_style(theme.inline_code_text_view_style())
                        .code_block_actions(move |block, _window, cx| {
                            let theme = cx.global::<GpuiTheme>();
                            let code_text = block.code().to_string();
                            let fb_key = format!("code:{code_item_id}:{}", code_text.len());
                            let is_copied = code_shell.upgrade().is_some_and(|sh| {
                                sh.read(cx).copied_feedback_key() == Some(fb_key.as_str())
                            });
                            let click_shell = code_shell.clone();
                            div()
                                .id("btn-tv-copy-code")
                                .h(px(26.))
                                .px(px(7.))
                                .rounded(theme.r_control)
                                .bg(if is_copied {
                                    theme.signal_success.opacity(0.12)
                                } else {
                                    theme.panel.opacity(0.92)
                                })
                                .border_1()
                                .border_color(if is_copied {
                                    theme.signal_success.opacity(0.42)
                                } else {
                                    theme.line
                                })
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    GlobalState::suppress_text_selection(cx);
                                    cx.stop_propagation();
                                })
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = click_shell.update(cx, |this, cx| {
                                        this.copy_text_to_clipboard(
                                            fb_key.clone(),
                                            code_text.clone(),
                                            cx,
                                        );
                                    });
                                })
                                .child(
                                    svg()
                                        .path(if is_copied {
                                            IconName::Check.path()
                                        } else {
                                            IconName::Copy.path()
                                        })
                                        .size(px(11.))
                                        .text_color(if is_copied {
                                            theme.good_ink
                                        } else {
                                            theme.text_muted
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .text_color(if is_copied {
                                            theme.good_ink
                                        } else {
                                            theme.text_muted
                                        })
                                        .child(if is_copied {
                                            "已复制"
                                        } else {
                                            "复制代码"
                                        }),
                                )
                        })
                        .on_link_click(transcript_link_handler(link_shell, true));
                    if table::text_may_contain_table(raw_content) {
                        tv = tv.markdown_extensions(table::transcript_table_markdown_extensions(
                            item_id.to_string(),
                            true,
                            table_shell,
                        ));
                    }
                    col.child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .text_size(px(theme.typo.prose_size))
                            .line_height(px(theme.typo.prose_line_height_dip()))
                            .text_color(theme.text)
                            .child(tv),
                    )
                })
                .when(
                    !is_streaming
                        && !referenced_anchor_indices.is_empty()
                        && !anchor_annotations.is_empty(),
                    |col| {
                        col.child(render_anchor_jump_pills(
                            theme,
                            item_id,
                            referenced_anchor_indices,
                            anchor_annotations,
                            shell,
                        ))
                    },
                )
                // Bottom-left quick actions (Copy / Fork from here) below the rendered answer (`WO-057`)
                .child(
                    div()
                        .w_full()
                        .mt(px(2.))
                        .pt(px(4.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_start()
                        .child(
                            message_actions(item_id)
                                .when(copied, |el| el.opacity(1.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .child(render_message_copy_button(
                                    theme,
                                    item_id,
                                    feedback_key,
                                    raw_content.to_string(),
                                    copied,
                                    false,
                                    actions_shell.clone(),
                                ))
                                .when(!is_streaming && allow_fork, |row| {
                                    row.child(render_message_fork_button(
                                        theme,
                                        thread_id,
                                        item_id,
                                        actions_shell,
                                    ))
                                }),
                        ),
                ),
        )
}

/// Renders an intermediate assistant progress note archived inside an expanded turn process
/// container (`WO-006`). Visually subordinate to the final reply below while retaining full
/// selectable Markdown, copy, link/annotation jump, and search highlight support.
#[allow(clippy::too_many_arguments)]
fn render_process_assistant_note(
    theme: &GpuiTheme,
    item_id: &str,
    raw_content: &str,
    timestamp: &str,
    is_streaming: bool,
    text_view_state: Option<Entity<TextViewState>>,
    anchor_annotations: &[DraftAnnotation],
    referenced_anchor_indices: &[usize],
    is_search_target: bool,
    copied_key: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let feedback_key = format!("msg:{item_id}");
    let copied = copied_key == Some(feedback_key.as_str());
    let link_shell = shell.clone();

    div()
        .id(SharedString::from(format!("turn-process-msg-{item_id}")))
        .w_full()
        .px(px(12.))
        .py(px(9.))
        .rounded(theme.r_control)
        .bg(if is_search_target {
            theme.caution.opacity(0.08)
        } else {
            theme.panel.opacity(0.82)
        })
        .border_1()
        .border_color(if is_search_target {
            theme.search_match_border()
        } else {
            theme.line
        })
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("过程说明"),
                                ),
                        )
                        .child(
                            div()
                                .font_features(theme.tabular_nums())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(timestamp.to_string()),
                        ),
                )
                .child(render_message_copy_button(
                    theme,
                    item_id,
                    feedback_key,
                    raw_content.to_string(),
                    copied,
                    false,
                    shell.clone(),
                )),
        )
        .when_some(text_view_state, |col, tv_state| {
            let table_shell = shell.clone();
            let mut tv = TextView::new(&tv_state)
                .selectable(true)
                .scrollable(false)
                .style(theme.markdown_text_view_style())
                .inline_code_style(theme.inline_code_text_view_style())
                .on_link_click(transcript_link_handler(link_shell, true));
            if table::text_may_contain_table(raw_content) {
                tv = tv.markdown_extensions(table::transcript_table_markdown_extensions(
                    item_id.to_string(),
                    true,
                    table_shell,
                ));
            }
            col.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(px(theme.typo.ui_size))
                    .line_height(px(theme.typo.ui_line_height))
                    .text_color(theme.text_muted)
                    .child(tv),
            )
        })
        .when(
            !is_streaming
                && !referenced_anchor_indices.is_empty()
                && !anchor_annotations.is_empty(),
            |col| {
                col.child(render_anchor_jump_pills(
                    theme,
                    item_id,
                    referenced_anchor_indices,
                    anchor_annotations,
                    shell,
                ))
            },
        )
}

fn render_message_copy_button(
    theme: &GpuiTheme,
    item_id: &str,
    feedback_key: String,
    payload: String,
    copied: bool,
    compact: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let btn_h = if compact { 24. } else { 26. };
    let btn_px = if compact { 6. } else { 7. };
    let icon_sz = if compact { 12. } else { 11. };
    div()
        .id(SharedString::from(format!("btn-copy-msg-{item_id}")))
        .focusable()
        .tab_stop(true)
        .focus_visible(|s| s.bg(theme.active))
        .h(px(btn_h))
        .px(px(btn_px))
        .rounded(theme.r_sm)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .when(copied, |el| el.bg(theme.good.opacity(0.12)))
        .when(!copied, |el| el.hover(|s| s.bg(theme.hover)))
        .active(|s| s.bg(theme.active))
        .on_click(move |_, _window, cx| {
            cx.stop_propagation();
            let _ = shell.update(cx, |this, cx| {
                this.copy_text_to_clipboard(feedback_key.clone(), payload.clone(), cx);
            });
        })
        .child(
            svg()
                .path(if copied {
                    IconName::Check.path()
                } else {
                    IconName::Copy.path()
                })
                .size(px(icon_sz))
                .text_color(if copied {
                    theme.good_ink
                } else {
                    theme.text_faint
                }),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(if copied {
                    theme.good_ink
                } else {
                    theme.text_faint
                })
                .child(if copied { "已复制" } else { "复制" }),
        )
}

fn render_message_fork_button(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let tid = thread_id.to_string();
    let mid = item_id.to_string();
    div()
        .id(SharedString::from(format!("btn-fork-from-msg-{item_id}")))
        .focusable()
        .tab_stop(true)
        .focus_visible(|s| s.bg(theme.active))
        .h(px(26.))
        .px(px(7.))
        .rounded(theme.r_xs)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .on_click(move |_, window, cx| {
            let _ = shell.update(cx, |this, cx| {
                this.fork_thread(tid.clone(), Some(mid.clone()), None, window, cx);
            });
        })
        .child(
            svg()
                .path(IconName::GitCompare.path())
                .size(px(11.))
                .text_color(theme.text_faint),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("从此分叉"),
        )
}

/// Formats running elapsed seconds into `[hh时][mm分]ss秒` (`WO-030`), omitting hours/minutes
/// whenever their respective component is zero.
pub(crate) fn format_running_footer_elapsed(elapsed_secs: u64) -> String {
    let hours = elapsed_secs / 3600;
    let minutes = (elapsed_secs % 3600) / 60;
    let seconds = elapsed_secs % 60;

    match (hours > 0, minutes > 0) {
        (true, true) => format!("{hours}时{minutes}分{seconds}秒"),
        (true, false) => format!("{hours}时{seconds}秒"),
        (false, true) => format!("{minutes}分{seconds}秒"),
        (false, false) => format!("{seconds}秒"),
    }
}

pub(crate) fn format_running_footer_text(elapsed_secs: u64) -> String {
    let elapsed = format_running_footer_elapsed(elapsed_secs);
    format!("工作中… {elapsed}")
}

fn render_completed_footer(theme: &GpuiTheme, label: &str) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .child(
            svg()
                .path(IconName::CircleCheck.path())
                .size(px(13.))
                .text_color(theme.signal_success),
        )
        .child(
            div()
                .font_features(theme.tabular_nums())
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child(label.to_string()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{
        ApprovalDetail, ApprovalTargetKind, InteractionCard, InteractionPayload,
        InteractionResolution, ToolPayload, ToolStatus, TurnMetrics,
    };
    use workbench_core::theme::ToolCategory;

    fn make_tool(id: &str, category: ToolCategory, tool_name: &str) -> TranscriptItem {
        TranscriptItem::tool_call(ToolCallRecord {
            id: id.to_string(),
            category,
            tool_name: tool_name.to_string(),
            summary: format!("{tool_name} summary"),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: Some(120),
            payload: ToolPayload::Text {
                detail: String::new(),
            },
            expanded: false,
        })
    }

    fn make_approval(id: &str, resolved: bool) -> TranscriptItem {
        TranscriptItem::interaction(
            id,
            InteractionCard {
                id: id.to_string(),
                related_tool_id: None,
                title: "执行命令审批".to_string(),
                summary: "确认执行命令".to_string(),
                payload: InteractionPayload::Approval(ApprovalDetail {
                    target: ApprovalTargetKind::Command,
                    command: Some("git status".to_string()),
                    cwd: None,
                    diff_files: Vec::new(),
                    reason: None,
                }),
                resolution: resolved.then_some(InteractionResolution::Approved { note: None }),
            },
        )
    }

    fn make_thread(id: &str, items: Vec<TranscriptItem>) -> ThreadSummary {
        let total = items.len();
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
            total_transcript_items: total,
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
    fn wo037_remeasuring_a_tool_retains_intra_row_offset() {
        let thread = make_thread(
            "parent",
            vec![
                TranscriptItem::user("user", "运行", "12:00"),
                make_tool("cmd", ToolCategory::Exec, "run"),
            ],
        );
        let state = ToolGroupViewState::new(Some(thread.id.clone()));
        let list = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        state.sync_with_thread(&list, &thread);
        list.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(11.),
        });
        let before = state.top_anchor_snapshot(&list, &thread);
        assert_eq!(before, Some(("user".into(), 11.)));
        state.remeasure_transcript_item_in_thread(&list, &thread, 1);
        assert_eq!(state.top_anchor_snapshot(&list, &thread), before);
    }

    #[test]
    fn empty_transcript_projection_and_sync_are_safe() {
        let proj = build_transcript_display_projection(&[]);
        assert!(proj.rows.is_empty());
        assert!(proj.row_keys.is_empty());
        assert!(proj.item_to_row.is_empty());

        let empty_thread = make_thread("thr-empty", Vec::new());
        let state = ToolGroupViewState::new(Some("thr-empty".into()));
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));

        state.sync_with_thread(&list_state, &empty_thread);
        assert_eq!(list_state.item_count(), 0);
        assert!(state.display_row_at(&empty_thread, 0).is_none());
    }

    #[test]
    fn projection_keeps_isolated_tool_call_as_single_and_groups_adjacent_runs() {
        let items = vec![
            TranscriptItem::user("u1", "请检查并修改", "10:00"),
            make_tool("t-single", ToolCategory::Read, "read_file"),
            TranscriptItem::assistant("a1", "先汇报一下", "10:01", false),
            make_tool("t-g1-a", ToolCategory::Agent, "reasoning"),
            make_tool("t-g1-b", ToolCategory::Exec, "run_command"),
            make_tool("t-g1-c", ToolCategory::Edit, "edit_file"),
            TranscriptItem::system_notice("n1", "已暂停", "10:02"),
            make_tool("t-g2-a", ToolCategory::Read, "read_file"),
            make_tool("t-g2-b", ToolCategory::Web, "search_web"),
        ];

        let proj = build_transcript_display_projection(&items);
        assert_eq!(
            proj.rows,
            vec![
                TranscriptDisplayRow::Single {
                    transcript_index: 0,
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 1,
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 2,
                },
                TranscriptDisplayRow::ToolGroup {
                    group_key: "t-g1-a".to_string(),
                    range: 3..6,
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 6,
                },
                TranscriptDisplayRow::ToolGroup {
                    group_key: "t-g2-a".to_string(),
                    range: 7..9,
                },
            ]
        );
        assert_eq!(proj.item_to_row, vec![0, 1, 2, 3, 3, 3, 4, 5, 5]);
        assert!(projection_matches_transcript(&proj, &items));
        assert_eq!(proj.display_row_for_group_key("t-g1-a"), Some(3));
        assert_eq!(proj.display_row_for_group_key("t-g2-a"), Some(5));
        assert_eq!(proj.display_row_for_group_key("t-single"), None);
    }

    #[test]
    fn streaming_append_into_tail_group_keeps_group_key_and_uses_remeasure_patch() {
        let mut thread = make_thread(
            "thr-1",
            vec![
                TranscriptItem::user("u1", "执行测试", "10:00"),
                make_tool("t1", ToolCategory::Read, "read_file"),
            ],
        );
        let state = ToolGroupViewState::new(Some("thr-1".into()));
        let list_state = ListState::new(2, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.sync_with_thread(&list_state, &thread);
        assert_eq!(list_state.item_count(), 2);

        let proj1 = build_transcript_display_projection(&thread.transcript);
        // Append second adjacent tool -> row 1 upgrades from Single to ToolGroup("t1", 1..3).
        thread
            .transcript
            .push(make_tool("t2", ToolCategory::Exec, "run_command"));
        state.apply_tail_stream_update(
            &list_state,
            &anchor,
            StreamApplyResult::AppendedNew { index: 2 },
        );
        assert!(state.cache.borrow().dirty);
        state.sync_with_thread(&list_state, &thread);
        assert!(!state.cache.borrow().dirty);
        assert_eq!(list_state.item_count(), 2);

        let proj2 = build_transcript_display_projection(&thread.transcript);
        assert_eq!(
            compute_display_list_patch(
                &proj1.rows,
                &proj1.row_keys,
                proj1.rows.len(),
                &proj2.rows,
                &proj2.row_keys,
                true,
            ),
            DisplayListPatch::Remeasure(1..2)
        );

        // User expands group "t1", then a third tool streams in -> group_key & expanded state stay stable.
        assert!(state.toggle_tool_group(&list_state, &mut anchor, "thr-1", "t1", Some(&thread)));
        assert!(state.is_tool_group_expanded("thr-1", "t1"));

        thread
            .transcript
            .push(make_tool("t3", ToolCategory::Edit, "write_file"));
        state.apply_tail_stream_update(
            &list_state,
            &anchor,
            StreamApplyResult::AppendedNew { index: 3 },
        );
        state.sync_with_thread(&list_state, &thread);
        assert_eq!(list_state.item_count(), 2);
        assert!(state.is_tool_group_expanded("thr-1", "t1"));
        assert_eq!(
            state.display_row_at(&thread, 1),
            Some((
                TranscriptDisplayRow::ToolGroup {
                    group_key: "t1".to_string(),
                    range: 1..4,
                },
                2
            ))
        );

        let proj3 = build_transcript_display_projection(&thread.transcript);
        assert_eq!(
            compute_display_list_patch(
                &proj2.rows,
                &proj2.row_keys,
                proj2.rows.len(),
                &proj3.rows,
                &proj3.row_keys,
                true,
            ),
            DisplayListPatch::Remeasure(1..2)
        );

        // Appending the final assistant reply folds the preceding process into TurnProcess("turn:u1")
        // and places the final reply cleanly below it without disturbing row 0 (UserMessage).
        thread
            .transcript
            .push(TranscriptItem::assistant("a1", "已完成", "10:02", false));
        state.apply_tail_stream_update(
            &list_state,
            &anchor,
            StreamApplyResult::AppendedNew { index: 4 },
        );
        state.sync_with_thread(&list_state, &thread);
        assert_eq!(list_state.item_count(), 3);

        let proj4 = build_transcript_display_projection(&thread.transcript);
        assert_eq!(
            proj4.rows[1],
            TranscriptDisplayRow::TurnProcess {
                turn_key: "turn:u1".to_string(),
                range: 1..4,
                items: vec![ProcessDisplayItem::ToolGroup {
                    group_key: "t1".to_string(),
                    range: 1..4,
                }],
            }
        );
        assert_eq!(
            compute_display_list_patch(
                &proj3.rows,
                &proj3.row_keys,
                proj3.rows.len(),
                &proj4.rows,
                &proj4.row_keys,
                true,
            ),
            DisplayListPatch::Splice {
                old_range: 1..2,
                new_count: 2,
            }
        );
    }

    #[test]
    fn toggle_tool_group_while_following_tail_pauses_tail_and_reveals_group_header() {
        let thread = make_thread(
            "thr-tail",
            vec![
                TranscriptItem::user("u1", "开始执行", "10:00"),
                make_tool("t1", ToolCategory::Read, "read_file"),
                make_tool("t2", ToolCategory::Exec, "run_command"),
                make_tool("t3", ToolCategory::Edit, "edit_file"),
            ],
        );
        let state = ToolGroupViewState::new(Some("thr-tail".into()));
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.reset_for_thread(&list_state, &mut anchor, Some(&thread), None);

        assert_eq!(list_state.item_count(), 2);
        assert!(list_state.is_following_tail());
        assert!(anchor.is_at_bottom());

        // Expanding the tail group must stop tail-following, detach anchor, and reveal header (`P1-2` / `WO-006`).
        assert!(state.toggle_tool_group(&list_state, &mut anchor, "thr-tail", "t1", Some(&thread)));
        assert!(state.is_tool_group_expanded("thr-tail", "t1"));
        assert!(!list_state.is_following_tail());
        assert!(!anchor.is_at_bottom());
        assert_eq!(list_state.logical_scroll_top().item_ix, 1);

        // Collapsing toggles back to folded state cleanly.
        assert!(!state.toggle_tool_group(
            &list_state,
            &mut anchor,
            "thr-tail",
            "t1",
            Some(&thread)
        ));
        assert!(!state.is_tool_group_expanded("thr-tail", "t1"));
    }

    #[test]
    fn remote_thread_programmatic_jump_expands_group_and_survives_subsequent_render_sync() {
        let remote_thread = make_thread(
            "remote-thr-1",
            vec![
                TranscriptItem::user("u1", "远端检查日志", "10:00"),
                make_tool("t1", ToolCategory::Read, "read_file"),
                make_tool("t2", ToolCategory::Exec, "run_command"),
                make_tool("t3", ToolCategory::Edit, "edit_file"),
                TranscriptItem::assistant("a1", "结果如下", "10:01", false),
            ],
        );
        let state = ToolGroupViewState::new(None);
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.reset_for_thread(&list_state, &mut anchor, Some(&remote_thread), None);
        assert_eq!(list_state.item_count(), 3);
        assert!(list_state.is_following_tail());

        // Jump to raw index 2 ("t2") inside folded TurnProcess("turn:u1") -> ToolGroup("t1", 1..4).
        let landed = state.scroll_to_transcript_item_in_thread(
            &list_state,
            &mut anchor,
            &remote_thread,
            2,
            true,
        );
        assert_eq!(landed, Some(1));
        assert!(state.is_turn_process_expanded("remote-thr-1", "turn:u1"));
        assert!(state.is_tool_group_expanded("remote-thr-1", "t1"));
        assert!(!state.is_turn_process_expanded("other-thr", "turn:u1"));
        assert!(!state.is_tool_group_expanded("other-thr", "t1"));
        assert!(!list_state.is_following_tail());
        assert!(!anchor.is_at_bottom());
        assert_eq!(list_state.logical_scroll_top().item_ix, 1);

        // Subsequent pre-render `sync_with_thread` must NOT snap back to bottom (`P1-1`).
        state.sync_with_thread(&list_state, &remote_thread);
        assert!(!list_state.is_following_tail());
        assert_eq!(list_state.logical_scroll_top().item_ix, 1);
    }

    #[test]
    fn display_row_at_is_read_only_and_preserves_cache_mirror_invariant() {
        let mut thread = make_thread(
            "thr-ro",
            vec![
                TranscriptItem::user("u1", "hi", "10:00"),
                make_tool("t1", ToolCategory::Read, "read_file"),
                TranscriptItem::assistant("a1", "done", "10:01", false),
            ],
        );
        let state = ToolGroupViewState::new(Some("thr-ro".into()));
        let list_state = ListState::new(3, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        state.sync_with_thread(&list_state, &thread);
        assert_eq!(list_state.item_count(), 3);

        // Insert a second tool in the middle (same total display row count = 3; TurnProcess now wraps ToolGroup).
        thread
            .transcript
            .insert(2, make_tool("t2", ToolCategory::Exec, "run_command"));
        state.mark_tail_dirty(&[2], false);

        // `display_row_at` returns the latest view row without mutating `cache.projection` (`P2-1`).
        let (row, total) = state.display_row_at(&thread, 1).expect("fallback row");
        assert_eq!(total, 3);
        assert_eq!(
            row,
            TranscriptDisplayRow::TurnProcess {
                turn_key: "turn:u1".to_string(),
                range: 1..3,
                items: vec![ProcessDisplayItem::ToolGroup {
                    group_key: "t1".to_string(),
                    range: 1..3,
                }],
            }
        );
        assert!(state.cache.borrow().dirty);
        assert_eq!(
            state.cache.borrow().projection.rows[1],
            TranscriptDisplayRow::TurnProcess {
                turn_key: "turn:u1".to_string(),
                range: 1..2,
                items: vec![ProcessDisplayItem::Single {
                    transcript_index: 1,
                }],
            }
        );

        // Subsequent `sync_with_thread` still sees the old mirror and updates cache cleanly.
        state.sync_with_thread(&list_state, &thread);
        assert!(!state.cache.borrow().dirty);
        assert_eq!(list_state.item_count(), 3);
        assert_eq!(
            state.cache.borrow().projection.rows[1],
            TranscriptDisplayRow::TurnProcess {
                turn_key: "turn:u1".to_string(),
                range: 1..3,
                items: vec![ProcessDisplayItem::ToolGroup {
                    group_key: "t1".to_string(),
                    range: 1..3,
                }],
            }
        );
    }

    #[test]
    fn history_prepend_migrates_expanded_group_and_collapsing_does_not_resurrect_on_next_prepend() {
        let mut thread = make_thread(
            "thr-hist",
            vec![
                make_tool("t2", ToolCategory::Read, "read_file"),
                make_tool("t3", ToolCategory::Exec, "run_command"),
                TranscriptItem::assistant("a1", "正文回复", "10:05", false),
            ],
        );
        let state = ToolGroupViewState::new(Some("thr-hist".into()));
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.reset_for_thread(&list_state, &mut anchor, Some(&thread), None);
        assert_eq!(list_state.item_count(), 2);

        // Expand initial nested group ("t2").
        assert!(state.toggle_tool_group(&list_state, &mut anchor, "thr-hist", "t2", Some(&thread)));
        assert!(state.is_tool_group_expanded("thr-hist", "t2"));

        // First prepend: [u0, t1] merges with [t2, t3] -> TurnProcess("turn:u0") with ToolGroup("t1", 1..4).
        let mut page1 = vec![
            TranscriptItem::user("u0", "历史消息", "09:50"),
            make_tool("t1", ToolCategory::Agent, "reasoning"),
        ];
        page1.append(&mut thread.transcript);
        thread.transcript = page1;
        state.apply_history_prepend(
            &list_state,
            &mut anchor,
            &thread,
            2,
            Some(("a1".into(), 0.0)),
        );
        assert_eq!(list_state.item_count(), 3);
        assert!(state.is_tool_group_expanded("thr-hist", "t1"));
        assert!(!state.is_tool_group_expanded("thr-hist", "t2"));

        // User collapses the migrated group ("t1").
        assert!(!state.toggle_tool_group(
            &list_state,
            &mut anchor,
            "thr-hist",
            "t1",
            Some(&thread)
        ));
        assert!(!state.is_tool_group_expanded("thr-hist", "t1"));

        // Second prepend: [t0] merges at front -> ToolGroup("t0", 1..5); must STAY collapsed (`P2-2`).
        thread
            .transcript
            .insert(1, make_tool("t0", ToolCategory::Read, "read_file"));
        state.apply_history_prepend(
            &list_state,
            &mut anchor,
            &thread,
            1,
            Some(("a1".into(), 0.0)),
        );
        assert_eq!(list_state.item_count(), 3);
        assert!(!state.is_tool_group_expanded("thr-hist", "t0"));
        assert!(!state.is_tool_group_expanded("thr-hist", "t1"));
        assert!(!state.is_tool_group_expanded("thr-hist", "t2"));
    }

    #[test]
    fn show_load_earlier_banner_skips_sync_when_active_thread_differs() {
        let remote = make_thread(
            "remote-thr",
            vec![
                TranscriptItem::user("u1", "远端消息", "10:00"),
                make_tool("t1", ToolCategory::Read, "read_file"),
                make_tool("t2", ToolCategory::Exec, "run_command"),
                TranscriptItem::assistant("a1", "远端回复", "10:01", false),
            ],
        );
        let local = make_thread(
            "local-thr",
            vec![TranscriptItem::user("lu1", "本地消息", "09:00")],
        );

        let state = ToolGroupViewState::new(None);
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.reset_for_thread(&list_state, &mut anchor, Some(&remote), None);
        assert_eq!(list_state.item_count(), 3);

        // Coexisting local thread query must NOT reset the active remote thread's ListState (`P2-3`).
        assert!(!state.show_load_earlier_banner(&list_state, Some("remote-thr"), &local));
        assert_eq!(list_state.item_count(), 3);
        assert_eq!(
            state.cache.borrow().thread_id.as_deref(),
            Some("remote-thr")
        );
    }

    #[test]
    fn reset_for_thread_and_patch_edge_cases_handle_mismatched_counts_and_middle_upgrades() {
        let thread_a = make_thread(
            "thr-a",
            vec![
                TranscriptItem::user("u1", "hi", "10:00"),
                make_tool("t1", ToolCategory::Read, "read_file"),
                make_tool("t2", ToolCategory::Exec, "run_command"),
            ],
        );
        let thread_b = make_thread("thr-b", vec![TranscriptItem::user("u2", "other", "10:05")]);

        let state = ToolGroupViewState::new(None);
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.reset_for_thread(&list_state, &mut anchor, Some(&thread_a), None);
        assert_eq!(list_state.item_count(), 2);

        state.reset_for_thread(&list_state, &mut anchor, Some(&thread_b), None);
        assert_eq!(list_state.item_count(), 1);
        assert_eq!(state.cache.borrow().thread_id.as_deref(), Some("thr-b"));

        // `old_list_count != old_rows.len()` must fall back to Reset.
        let proj_a = build_transcript_display_projection(&thread_a.transcript);
        assert_eq!(
            compute_display_list_patch(
                &proj_a.rows,
                &proj_a.row_keys,
                99,
                &proj_a.rows,
                &proj_a.row_keys,
                true,
            ),
            DisplayListPatch::Reset(proj_a.rows.len())
        );

        // Same-length middle row upgrade (TurnProcess item_count 1 -> 2) produces targeted Remeasure.
        let before_mid = vec![
            TranscriptItem::user("u1", "hi", "10:00"),
            make_tool("t1", ToolCategory::Read, "read_file"),
            TranscriptItem::assistant("a1", "reply", "10:01", false),
        ];
        let after_mid = vec![
            TranscriptItem::user("u1", "hi", "10:00"),
            make_tool("t1", ToolCategory::Read, "read_file"),
            make_tool("t2", ToolCategory::Exec, "run_command"),
            TranscriptItem::assistant("a1", "reply", "10:01", false),
        ];
        let proj_before = build_transcript_display_projection(&before_mid);
        let proj_after = build_transcript_display_projection(&after_mid);
        assert_eq!(
            compute_display_list_patch(
                &proj_before.rows,
                &proj_before.row_keys,
                proj_before.rows.len(),
                &proj_after.rows,
                &proj_after.row_keys,
                true,
            ),
            DisplayListPatch::Remeasure(1..2)
        );
    }

    #[test]
    fn turn_process_stays_live_while_executing_and_auto_folds_once_final_reply_streams() {
        let mut thread = make_thread(
            "thr-live",
            vec![
                TranscriptItem::user("u1", "实现思考过程隔离", "10:00"),
                make_tool("r1", ToolCategory::Agent, "reasoning"),
                make_tool("t1", ToolCategory::Read, "read_file"),
                TranscriptItem::assistant("mid-1", "已读完源码，开始修改。", "10:01", false),
                make_tool("t2", ToolCategory::Edit, "edit_file"),
                make_tool("t3", ToolCategory::Exec, "run_command"),
            ],
        );

        // Phase 1: turn is still executing (trailing tool calls, no final reply yet) -> live rows.
        let proj_live = build_transcript_display_projection(&thread.transcript);
        assert_eq!(
            proj_live.rows,
            vec![
                TranscriptDisplayRow::Single {
                    transcript_index: 0,
                },
                TranscriptDisplayRow::ToolGroup {
                    group_key: "r1".to_string(),
                    range: 1..3,
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 3,
                },
                TranscriptDisplayRow::ToolGroup {
                    group_key: "t2".to_string(),
                    range: 4..6,
                },
            ]
        );
        assert!(projection_matches_transcript(
            &proj_live,
            &thread.transcript
        ));

        let state = ToolGroupViewState::new(Some("thr-live".into()));
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let anchor = ScrollAnchorState::AtBottom;
        state.sync_with_thread(&list_state, &thread);
        assert_eq!(list_state.item_count(), 4);

        // Phase 2: final assistant reply starts streaming -> everything above folds into TurnProcess("turn:u1").
        thread.transcript.push(TranscriptItem::assistant(
            "final-1",
            "已完成全部改动：",
            "10:02",
            true,
        ));
        state.apply_tail_stream_update(
            &list_state,
            &anchor,
            StreamApplyResult::AppendedNew { index: 6 },
        );
        state.sync_with_thread(&list_state, &thread);

        let proj_folded = build_transcript_display_projection(&thread.transcript);
        assert_eq!(
            proj_folded.rows,
            vec![
                TranscriptDisplayRow::Single {
                    transcript_index: 0,
                },
                TranscriptDisplayRow::TurnProcess {
                    turn_key: "turn:u1".to_string(),
                    range: 1..6,
                    items: vec![
                        ProcessDisplayItem::ToolGroup {
                            group_key: "r1".to_string(),
                            range: 1..3,
                        },
                        ProcessDisplayItem::Single {
                            transcript_index: 3,
                        },
                        ProcessDisplayItem::ToolGroup {
                            group_key: "t2".to_string(),
                            range: 4..6,
                        },
                    ],
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 6,
                },
            ]
        );
        assert_eq!(proj_folded.item_to_row, vec![0, 1, 1, 1, 1, 1, 2]);
        assert!(projection_matches_transcript(
            &proj_folded,
            &thread.transcript
        ));
        assert_eq!(list_state.item_count(), 3);
        // Collapsed by default once final reply starts streaming.
        assert!(!state.is_turn_process_expanded("thr-live", "turn:u1"));
    }

    #[test]
    fn manual_expand_turn_process_survives_streaming_deltas_and_detaches_scroll_anchor() {
        let mut thread = make_thread(
            "thr-stream",
            vec![
                TranscriptItem::user("u1", "帮我重构投影逻辑", "10:00"),
                make_tool("r1", ToolCategory::Agent, "reasoning"),
                make_tool("t1", ToolCategory::Read, "read_file"),
                make_tool("t2", ToolCategory::Edit, "edit_file"),
                TranscriptItem::assistant("final-1", "第一段流式回复", "10:01", true),
            ],
        );
        let state = ToolGroupViewState::new(Some("thr-stream".into()));
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.reset_for_thread(&list_state, &mut anchor, Some(&thread), None);
        assert_eq!(list_state.item_count(), 3);
        assert!(anchor.is_at_bottom());
        assert!(list_state.is_following_tail());
        assert!(!state.is_turn_process_expanded("thr-stream", "turn:u1"));

        // User manually expands the folded turn process while final reply is still streaming.
        assert!(state.toggle_turn_process(
            &list_state,
            &mut anchor,
            "thr-stream",
            "turn:u1",
            Some(&thread)
        ));
        assert!(state.is_turn_process_expanded("thr-stream", "turn:u1"));
        assert!(!list_state.is_following_tail());
        assert!(!anchor.is_at_bottom());
        assert_eq!(list_state.logical_scroll_top().item_ix, 1);

        // Subsequent streaming deltas arrive on `final-1`: manual expansion must stay open and
        // viewport must NOT be yanked back to bottom.
        thread.transcript[4].append_assistant_delta("\n第二段流式回复继续输出...");
        state.apply_tail_stream_update(
            &list_state,
            &anchor,
            StreamApplyResult::UpdatedExisting { index: 4 },
        );
        state.sync_with_thread(&list_state, &thread);
        assert!(state.is_turn_process_expanded("thr-stream", "turn:u1"));
        assert!(!list_state.is_following_tail());
        assert!(!anchor.is_at_bottom());

        // Expanding a nested ToolGroup inside the open TurnProcess works seamlessly.
        assert!(state.toggle_tool_group(
            &list_state,
            &mut anchor,
            "thr-stream",
            "r1",
            Some(&thread)
        ));
        assert!(state.is_tool_group_expanded("thr-stream", "r1"));
        assert_eq!(
            state
                .cache
                .borrow()
                .projection
                .display_row_for_group_key("r1"),
            Some(1)
        );
    }

    #[test]
    fn multiple_turns_fold_independently_and_pure_text_turn_has_no_empty_process_section() {
        let items = vec![
            // Turn 1: tools + final reply -> folded TurnProcess("turn:u1") + Single(a1)
            TranscriptItem::user("u1", "第一轮提问", "10:00"),
            make_tool("t1a", ToolCategory::Agent, "reasoning"),
            make_tool("t1b", ToolCategory::Read, "read_file"),
            TranscriptItem::assistant("a1", "第一轮最终回复", "10:01", false),
            // Turn 2: pure text Q&A -> NO empty process row
            TranscriptItem::user("u2", "纯文本闲聊", "10:02"),
            TranscriptItem::assistant("a2", "好的，没问题。", "10:02", false),
            // Turn 3: intermediate assistant text + newer final reply -> folded TurnProcess("turn:u3") + Single(a3-final)
            TranscriptItem::user("u3", "再确认一下方案", "10:03"),
            TranscriptItem::assistant("a3-mid", "先核对一下细节…", "10:03", false),
            TranscriptItem::assistant("a3-final", "最终确认方案如下。", "10:04", false),
            // Turn 4: currently executing tools -> stays live (not folded)
            TranscriptItem::user("u4", "开始第四轮", "10:05"),
            make_tool("t4a", ToolCategory::Read, "read_file"),
            make_tool("t4b", ToolCategory::Exec, "run_command"),
        ];

        let proj = build_transcript_display_projection(&items);
        assert_eq!(
            proj.rows,
            vec![
                // Turn 1
                TranscriptDisplayRow::Single {
                    transcript_index: 0,
                },
                TranscriptDisplayRow::TurnProcess {
                    turn_key: "turn:u1".to_string(),
                    range: 1..3,
                    items: vec![ProcessDisplayItem::ToolGroup {
                        group_key: "t1a".to_string(),
                        range: 1..3,
                    }],
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 3,
                },
                // Turn 2 (pure text, zero process row)
                TranscriptDisplayRow::Single {
                    transcript_index: 4,
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 5,
                },
                // Turn 3
                TranscriptDisplayRow::Single {
                    transcript_index: 6,
                },
                TranscriptDisplayRow::TurnProcess {
                    turn_key: "turn:u3".to_string(),
                    range: 7..8,
                    items: vec![ProcessDisplayItem::Single {
                        transcript_index: 7,
                    }],
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 8,
                },
                // Turn 4 (live)
                TranscriptDisplayRow::Single {
                    transcript_index: 9,
                },
                TranscriptDisplayRow::ToolGroup {
                    group_key: "t4a".to_string(),
                    range: 10..12,
                },
            ]
        );
        assert!(projection_matches_transcript(&proj, &items));

        let thread = make_thread("thr-multi", items);
        let state = ToolGroupViewState::new(Some("thr-multi".into()));
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.reset_for_thread(&list_state, &mut anchor, Some(&thread), None);

        // Expanding Turn 1 leaves Turn 3 folded independently.
        assert!(state.toggle_turn_process(
            &list_state,
            &mut anchor,
            "thr-multi",
            "turn:u1",
            Some(&thread)
        ));
        assert!(state.is_turn_process_expanded("thr-multi", "turn:u1"));
        assert!(!state.is_turn_process_expanded("thr-multi", "turn:u3"));
    }

    #[test]
    fn search_jump_into_folded_turn_process_auto_expands_turn_and_nested_tool_group() {
        let thread = make_thread(
            "thr-search",
            vec![
                TranscriptItem::user("u1", "查一下配置问题", "10:00"),
                make_tool("t1", ToolCategory::Agent, "reasoning"),
                make_tool("t2", ToolCategory::Read, "read_file"),
                TranscriptItem::assistant("mid-note", "中间排查记录：命中关键词", "10:01", false),
                TranscriptItem::assistant("final-reply", "最终结论", "10:02", false),
            ],
        );
        let state = ToolGroupViewState::new(Some("thr-search".into()));
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.reset_for_thread(&list_state, &mut anchor, Some(&thread), None);
        assert_eq!(list_state.item_count(), 3);
        assert!(!state.is_turn_process_expanded("thr-search", "turn:u1"));
        assert!(!state.is_tool_group_expanded("thr-search", "t1"));

        // Jumping to intermediate note (raw index 3) expands TurnProcess("turn:u1") only.
        let landed_note =
            state.scroll_to_transcript_item_in_thread(&list_state, &mut anchor, &thread, 3, true);
        assert_eq!(landed_note, Some(1));
        assert!(state.is_turn_process_expanded("thr-search", "turn:u1"));
        assert!(!state.is_tool_group_expanded("thr-search", "t1"));
        assert!(!anchor.is_at_bottom());

        // Collapse turn again, then jump to raw index 2 ("t2" inside nested ToolGroup("t1")).
        assert!(!state.toggle_turn_process(
            &list_state,
            &mut anchor,
            "thr-search",
            "turn:u1",
            Some(&thread)
        ));
        let landed_tool =
            state.scroll_to_transcript_item_in_thread(&list_state, &mut anchor, &thread, 2, true);
        assert_eq!(landed_tool, Some(1));
        assert!(state.is_turn_process_expanded("thr-search", "turn:u1"));
        assert!(state.is_tool_group_expanded("thr-search", "t1"));
    }

    #[test]
    fn wo_030_jump_into_long_collapsed_tool_group_and_turn_process_sets_positive_intra_row_offset()
    {
        // 1. Standalone live long ToolGroup (16 tools)
        let mut live_items = vec![TranscriptItem::user("u-live", "执行批量检查", "10:00")];
        for i in 0..16 {
            live_items.push(make_tool(
                &format!("t-{i}"),
                ToolCategory::Read,
                "read_file",
            ));
        }
        let live_thread = make_thread("thr-long-live", live_items);
        let live_state = ToolGroupViewState::new(Some("thr-long-live".into()));
        let live_list = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut live_anchor = ScrollAnchorState::AtBottom;
        live_state.reset_for_thread(&live_list, &mut live_anchor, Some(&live_thread), None);
        assert_eq!(live_list.item_count(), 2);

        // Jumping to first tool in group (raw index 1) lands at top of the group row.
        assert_eq!(
            live_state.scroll_to_transcript_item_in_thread(
                &live_list,
                &mut live_anchor,
                &live_thread,
                1,
                true
            ),
            Some(1)
        );
        assert!(live_state.is_tool_group_expanded("thr-long-live", "t-0"));
        assert_eq!(live_list.logical_scroll_top().item_ix, 1);
        assert_eq!(live_list.logical_scroll_top().offset_in_item, px(0.));

        // Jumping to tool #14 near tail of the 16-tool group (raw index 15) sets positive intra-row offset
        // calibrated against `CARD_RAIL_ROW_MIN_HEIGHT + 2px` (28px/row): target top Y = 28 + 14*28 = 420px.
        assert_eq!(
            live_state.scroll_to_transcript_item_in_thread(
                &live_list,
                &mut live_anchor,
                &live_thread,
                15,
                true
            ),
            Some(1)
        );
        let tail_offset = live_list.logical_scroll_top();
        let expected_live_target_y = px(28.0 + 14.0 * 28.0);
        assert_eq!(tail_offset.item_ix, 1);
        assert!(
            tail_offset.offset_in_item > px(0.)
                && tail_offset.offset_in_item < expected_live_target_y
                && expected_live_target_y - tail_offset.offset_in_item <= px(80.),
            "expected intra-row offset strictly above target Y ({expected_live_target_y:?}) and within 80px, got {:?}",
            tail_offset.offset_in_item
        );

        // 2. Folded TurnProcess containing a 16-tool nested ToolGroup + intermediate note + final reply.
        let mut folded_items = vec![TranscriptItem::user("u-fold", "长工具回合", "10:01")];
        for i in 0..16 {
            folded_items.push(make_tool(
                &format!("ft-{i}"),
                ToolCategory::Edit,
                "edit_file",
            ));
        }
        folded_items.push(TranscriptItem::assistant(
            "mid-note",
            "中间阶段小结",
            "10:02",
            false,
        ));
        folded_items.push(TranscriptItem::assistant(
            "final-reply",
            "全部完成",
            "10:03",
            false,
        ));
        let folded_thread = make_thread("thr-long-folded", folded_items);
        let folded_state = ToolGroupViewState::new(Some("thr-long-folded".into()));
        let folded_list = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut folded_anchor = ScrollAnchorState::AtBottom;
        folded_state.reset_for_thread(
            &folded_list,
            &mut folded_anchor,
            Some(&folded_thread),
            None,
        );
        assert_eq!(folded_list.item_count(), 3);

        // Jump to nested tool #14 (raw index 15): auto-expands TurnProcess + nested ToolGroup + positive offset.
        assert_eq!(
            folded_state.scroll_to_transcript_item_in_thread(
                &folded_list,
                &mut folded_anchor,
                &folded_thread,
                15,
                true
            ),
            Some(1)
        );
        assert!(folded_state.is_turn_process_expanded("thr-long-folded", "turn:u-fold"));
        assert!(folded_state.is_tool_group_expanded("thr-long-folded", "ft-0"));
        let folded_offset = folded_list.logical_scroll_top();
        let expected_folded_target_y = px(32.0 + 28.0 + 14.0 * 28.0);
        assert_eq!(folded_offset.item_ix, 1);
        assert!(
            folded_offset.offset_in_item > px(0.)
                && folded_offset.offset_in_item < expected_folded_target_y
                && expected_folded_target_y - folded_offset.offset_in_item <= px(80.),
            "expected intra-row offset inside folded TurnProcess strictly above target Y ({expected_folded_target_y:?}) and within 80px, got {:?}",
            folded_offset.offset_in_item
        );

        // Jump to final reply (Single row index 2): offset resets to 0.
        assert_eq!(
            folded_state.scroll_to_transcript_item_in_thread(
                &folded_list,
                &mut folded_anchor,
                &folded_thread,
                18,
                true
            ),
            Some(2)
        );
        assert_eq!(folded_list.logical_scroll_top().item_ix, 2);
        assert_eq!(folded_list.logical_scroll_top().offset_in_item, px(0.));
    }

    #[test]
    fn leading_turn_without_user_message_migrates_turn_expansion_on_history_prepend() {
        let mut thread = make_thread(
            "thr-leading",
            vec![
                make_tool("t2", ToolCategory::Read, "read_file"),
                make_tool("t3", ToolCategory::Exec, "run_command"),
                TranscriptItem::assistant("a1", "首回合回复", "10:00", false),
            ],
        );
        let state = ToolGroupViewState::new(Some("thr-leading".into()));
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        let mut anchor = ScrollAnchorState::AtBottom;
        state.reset_for_thread(&list_state, &mut anchor, Some(&thread), None);
        assert_eq!(list_state.item_count(), 2);

        // Leading user-less turn uses first item's ID as turn_key ("turn:t2").
        assert!(state.toggle_turn_process(
            &list_state,
            &mut anchor,
            "thr-leading",
            "turn:t2",
            Some(&thread)
        ));
        assert!(state.is_turn_process_expanded("thr-leading", "turn:t2"));

        // Prepend [u0, t1]: turn_key migrates from "turn:t2" -> "turn:u0" and remains expanded.
        let mut page = vec![
            TranscriptItem::user("u0", "更早的问题", "09:55"),
            make_tool("t1", ToolCategory::Agent, "reasoning"),
        ];
        page.append(&mut thread.transcript);
        thread.transcript = page;
        state.apply_history_prepend(
            &list_state,
            &mut anchor,
            &thread,
            2,
            Some(("a1".into(), 0.0)),
        );
        assert_eq!(list_state.item_count(), 3);
        assert!(state.is_turn_process_expanded("thr-leading", "turn:u0"));
        assert!(!state.is_turn_process_expanded("thr-leading", "turn:t2"));

        // Collapse "turn:u0" and prepend another older turn -> must stay collapsed (no resurrection).
        assert!(!state.toggle_turn_process(
            &list_state,
            &mut anchor,
            "thr-leading",
            "turn:u0",
            Some(&thread)
        ));
        let mut earlier = vec![
            TranscriptItem::user("u-prev", "上一轮", "09:50"),
            TranscriptItem::assistant("a-prev", "上一轮回复", "09:51", false),
        ];
        earlier.append(&mut thread.transcript);
        thread.transcript = earlier;
        state.apply_history_prepend(
            &list_state,
            &mut anchor,
            &thread,
            2,
            Some(("a1".into(), 0.0)),
        );
        assert!(!state.is_turn_process_expanded("thr-leading", "turn:u0"));
        assert!(!state.is_turn_process_expanded("thr-leading", "turn:t2"));
    }

    #[test]
    fn pending_interaction_prevents_premature_folding_until_resolved() {
        let mut items = vec![
            TranscriptItem::user("u1", "执行危险命令", "10:00"),
            make_tool("t1", ToolCategory::Read, "read_file"),
            make_approval("int-1", false),
            TranscriptItem::assistant("a1", "等待你的审批", "10:01", false),
        ];

        // Pending interaction inside process range must NOT be hidden inside a folded TurnProcess.
        let proj_pending = build_transcript_display_projection(&items);
        assert!(
            proj_pending
                .rows
                .iter()
                .all(|row| !matches!(row, TranscriptDisplayRow::TurnProcess { .. }))
        );
        assert!(projection_matches_transcript(&proj_pending, &items));

        // Once the interaction is resolved, the preceding process folds cleanly above the final reply.
        items[2] = make_approval("int-1", true);
        let proj_resolved = build_transcript_display_projection(&items);
        assert_eq!(
            proj_resolved.rows,
            vec![
                TranscriptDisplayRow::Single {
                    transcript_index: 0,
                },
                TranscriptDisplayRow::TurnProcess {
                    turn_key: "turn:u1".to_string(),
                    range: 1..3,
                    items: vec![
                        ProcessDisplayItem::Single {
                            transcript_index: 1,
                        },
                        ProcessDisplayItem::Single {
                            transcript_index: 2,
                        },
                    ],
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 3,
                },
            ]
        );
        assert!(projection_matches_transcript(&proj_resolved, &items));
    }

    #[test]
    fn wo030_running_footer_elapsed_formats_optional_hours_and_minutes() {
        let cases = [
            (0, "0秒", "工作中… 0秒"),
            (5, "5秒", "工作中… 5秒"),
            (59, "59秒", "工作中… 59秒"),
            (60, "1分0秒", "工作中… 1分0秒"),
            (65, "1分5秒", "工作中… 1分5秒"),
            (3599, "59分59秒", "工作中… 59分59秒"),
            (3600, "1时0秒", "工作中… 1时0秒"),
            (3605, "1时5秒", "工作中… 1时5秒"),
            (3665, "1时1分5秒", "工作中… 1时1分5秒"),
            (7325, "2时2分5秒", "工作中… 2时2分5秒"),
        ];

        for (secs, expected_elapsed, expected_text) in cases {
            assert_eq!(
                format_running_footer_elapsed(secs),
                expected_elapsed,
                "elapsed_secs={secs}"
            );
            assert_eq!(
                format_running_footer_text(secs),
                expected_text,
                "elapsed_secs={secs}"
            );
        }
    }

    #[test]
    fn wo029_user_message_edit_button_only_visible_for_local_idle_agy_non_watch_messages() {
        // Local idle non-archived agy normal user message -> visible.
        assert!(can_show_user_message_edit_button(
            "thr-agy-1",
            HarnessKind::Agy,
            false,
            false,
            true,
            "请帮我重构这个模块",
        ));

        // Codex & Pi -> hidden.
        assert!(!can_show_user_message_edit_button(
            "thr-codex-1",
            HarnessKind::Codex,
            false,
            false,
            true,
            "请帮我重构这个模块",
        ));
        assert!(!can_show_user_message_edit_button(
            "thr-pi-1",
            HarnessKind::Pi,
            false,
            false,
            true,
            "请帮我重构这个模块",
        ));

        // Remote / archived / busy / optimistic -> hidden.
        assert!(!can_show_user_message_edit_button(
            "thr-agy-1",
            HarnessKind::Agy,
            true,
            false,
            true,
            "远端 agy 消息",
        ));
        assert!(!can_show_user_message_edit_button(
            "thr-agy-1",
            HarnessKind::Agy,
            false,
            true,
            true,
            "已归档 agy 消息",
        ));
        assert!(!can_show_user_message_edit_button(
            "thr-agy-1",
            HarnessKind::Agy,
            false,
            false,
            false,
            "运行中 agy 消息",
        ));
        let optimistic_id = format!("{}1", WorkbenchStore::OPTIMISTIC_THREAD_ID_PREFIX);
        assert!(!can_show_user_message_edit_button(
            &optimistic_id,
            HarnessKind::Agy,
            false,
            false,
            true,
            "乐观占位会话",
        ));

        // System `[workbench thread watch]` wake user message -> hidden.
        assert!(!can_show_user_message_edit_button(
            "thr-agy-1",
            HarnessKind::Agy,
            false,
            false,
            true,
            "[workbench thread watch] Watched child thread(s) reached terminal state.",
        ));
    }

    #[test]
    fn wo014_opening_unloaded_tool_heavy_thread_exposes_latest_user_row_above_collapsed_steps() {
        let mut store = WorkbenchStore::with_demo_data();
        let make_tool = |id: &str| {
            TranscriptItem::tool_call(ToolCallRecord {
                id: id.into(),
                category: ToolCategory::Exec,
                tool_name: "bash".into(),
                summary: id.into(),
                status: ToolStatus::Succeeded,
                line_count: Some(1),
                duration_ms: Some(10),
                payload: ToolPayload::Command {
                    command: format!("run {id}"),
                    output: String::new(),
                    exit_code: Some(0),
                    cwd: None,
                },
                expanded: false,
            })
        };

        let older_page = vec![
            TranscriptItem::user("older-u", "更早的一轮任务", "09:00"),
            TranscriptItem::assistant("older-a", "更早一轮结论", "09:05", false),
        ];
        let mut parent_turn_page = vec![TranscriptItem::user(
            "latest-parent-prompt",
            "主会话委派：检查表格首屏空白问题",
            "10:00",
        )];
        for i in 1..=35 {
            parent_turn_page.push(make_tool(&format!("step-a-{i:02}")));
        }
        let mut tail_page: Vec<TranscriptItem> = (1..=15)
            .map(|i| make_tool(&format!("step-b-{i:02}")))
            .collect();
        tail_page.push(TranscriptItem::assistant(
            "latest-final-reply",
            "已修复并验证通过。",
            "10:12",
            false,
        ));

        store.threads.push(ThreadSummary {
            id: "thr-wo014-ui".into(),
            workspace_id: store.workspaces[0].id.clone(),
            title: "Gpu Table Ho... 子会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 1_700_001_000_000,
            turn_metrics: workbench_core::model::TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: tail_page,
            archived_history_pages: vec![older_page, parent_turn_page],
            total_transcript_items: 54,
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

        assert!(store.select_thread("thr-wo014-ui", None));
        let active = store.active_thread().expect("active thread");
        let projection = build_transcript_display_projection(&active.transcript);

        // Row 0 MUST be the latest parent/user message, followed by collapsed 50-step TurnProcess
        // and the final assistant reply (never a lone collapsed card with missing prompt).
        assert_eq!(projection.rows.len(), 3);
        assert_eq!(
            projection.rows[0],
            TranscriptDisplayRow::Single {
                transcript_index: 0
            }
        );
        assert_eq!(active.transcript[0].id(), "latest-parent-prompt");
        assert!(matches!(
            projection.rows[1],
            TranscriptDisplayRow::TurnProcess { ref range, .. } if range.len() == 50
        ));
        assert_eq!(
            projection.rows[2],
            TranscriptDisplayRow::Single {
                transcript_index: 51
            }
        );
        assert_eq!(active.transcript[51].id(), "latest-final-reply");
        assert!(active.has_more_history());
        assert_eq!(active.archived_history_page_count(), 1);
    }

    #[test]
    fn wo_027_user_message_long_text_fold_thresholds_and_labels() {
        assert_eq!(user_message_fold_stats(""), None);

        // Exactly 16 short lines -> NOT folded.
        let sixteen_lines = (0..16).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        assert_eq!(user_message_fold_stats(&sixteen_lines), None);

        // 17 lines -> folded, reports line count.
        let seventeen_lines = (0..17).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let (lines, chars) = user_message_fold_stats(&seventeen_lines).expect("17 lines folds");
        assert_eq!(lines, 17);
        assert_eq!(format_user_message_expand_label(lines, chars), "展开全部 · 共 17 行");

        // Exactly 1200 chars on 1 line -> NOT folded.
        let exact_1200 = "字".repeat(1200);
        assert_eq!(user_message_fold_stats(&exact_1200), None);

        // 1201 chars on 1 line -> folded, reports char count.
        let over_1200 = "字".repeat(1201);
        let (lines2, chars2) = user_message_fold_stats(&over_1200).expect("1201 chars folds");
        assert_eq!(lines2, 1);
        assert_eq!(chars2, 1201);
        assert_eq!(
            format_user_message_expand_label(lines2, chars2),
            "展开全部 · 共 1201 字"
        );
    }

    #[test]
    fn wo_027_user_message_lifecycle_resolves_sending_active_and_settled_skipping_watch() {
        let transcript = vec![
            TranscriptItem::UserMessage {
                id: "u1".into(),
                content: "第一个愿望".into(),
                timestamp: "21:30".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            },
            TranscriptItem::UserMessage {
                id: "watch-wake-mid".into(),
                content: "[workbench thread watch]\n- thread thr-child: completed".into(),
                timestamp: "21:32".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            },
            TranscriptItem::UserMessage {
                id: "u2".into(),
                content: "第二个愿望".into(),
                timestamp: "21:35".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            },
        ];

        assert_eq!(resolve_last_active_user_message_id(false, &transcript), None);
        assert_eq!(
            resolve_last_active_user_message_id(true, &transcript),
            Some("u2")
        );

        assert_eq!(
            resolve_user_message_lifecycle("thr-real", "u2", Some("u2")),
            UserMessageLifecycle::Active
        );
        assert_eq!(
            resolve_user_message_lifecycle("thr-real", "u1", Some("u2")),
            UserMessageLifecycle::Settled
        );
        let optimistic_tid = format!("{}1", WorkbenchStore::OPTIMISTIC_THREAD_ID_PREFIX);
        assert_eq!(
            resolve_user_message_lifecycle(&optimistic_tid, "u2", Some("u2")),
            UserMessageLifecycle::Sending
        );
    }

    #[test]
    fn wo_115_watch_wake_does_not_mark_previous_user_message_active() {
        let transcript = vec![
            TranscriptItem::UserMessage {
                id: "u-compact".into(),
                content: "/compact".into(),
                timestamp: "21:30".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            },
            TranscriptItem::system_notice("agy-compact-done-1", "上下文压缩已完成", "21:31"),
            TranscriptItem::UserMessage {
                id: "watch-wake".into(),
                content: "[workbench thread watch]\n- thread thr-child: completed".into(),
                timestamp: "21:36".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
            },
        ];

        assert_eq!(
            resolve_last_active_user_message_id(true, &transcript),
            None,
            "a running turn triggered by watch_wake must never retroactively mark an earlier user message active"
        );
        assert_eq!(
            resolve_user_message_lifecycle("thr-real", "u-compact", None),
            UserMessageLifecycle::Settled
        );
    }

    #[test]
    fn wo_027_wish_slip_source_removes_you_byline_and_has_no_repeating_ribbon_animation() {
        let src = include_str!("mod.rs");
        let prod_end = src.find("#[cfg(test)]").unwrap_or(src.len());
        let prod_src = &src[..prod_end];

        let user_msg_start = prod_src
            .find("fn render_user_message(")
            .expect("render_user_message must exist");
        let user_msg_end = prod_src[user_msg_start..]
            .find("fn message_actions(")
            .map(|off| user_msg_start + off)
            .expect("message_actions must follow render_user_message");
        let user_msg_src = &prod_src[user_msg_start..user_msg_end];

        assert!(user_msg_src.contains("theme.wish_slip_colors()"));
        assert!(user_msg_src.contains("render_wish_slip_ribbon("));
        assert!(user_msg_src.contains("prose_line_height_dip()"));
        assert!(!user_msg_src.contains(".child(\"你\")"));
        assert!(!user_msg_src.contains("prose_size * 1.65"));

        let ribbon_start = prod_src
            .find("fn render_wish_slip_ribbon(")
            .expect("render_wish_slip_ribbon must exist");
        let ribbon_src = &prod_src[ribbon_start..user_msg_start];
        assert!(
            !ribbon_src.contains(".repeat()"),
            "Wish Slip ribbon animation must be one-shot (no .repeat())"
        );
        assert!(ribbon_src.contains("theme.reduce_motion"));
    }

    #[test]
    fn wo_091_pi_not_signed_in_notice_detection_strips_prefix_and_builds_terminal_candidates() {
        let direct = format!(
            "{PI_NOT_SIGNED_IN_PREFIX} Pi 未登录或未配置可用模型提供方，请先完成登录。"
        );
        let parsed_direct =
            parse_pi_not_signed_in_notice(&direct).expect("direct prefix must match");
        assert!(!parsed_direct.contains(PI_NOT_SIGNED_IN_PREFIX));
        assert_eq!(
            parsed_direct,
            "Pi 未登录或未配置可用模型提供方，请先完成登录。"
        );

        let wrapped = format!(
            "Pi 会话启动失败：{PI_NOT_SIGNED_IN_PREFIX} Pi 未登录或未配置可用模型提供方。"
        );
        let parsed_wrapped =
            parse_pi_not_signed_in_notice(&wrapped).expect("wrapped prefix must match");
        assert!(!parsed_wrapped.contains(PI_NOT_SIGNED_IN_PREFIX));
        assert_eq!(
            parsed_wrapped,
            "Pi 会话启动失败：Pi 未登录或未配置可用模型提供方。"
        );

        let marker_only =
            parse_pi_not_signed_in_notice(PI_NOT_SIGNED_IN_PREFIX).expect("marker only matches");
        assert!(!marker_only.contains(PI_NOT_SIGNED_IN_PREFIX));
        assert!(!marker_only.is_empty());

        assert_eq!(parse_pi_not_signed_in_notice("普通系统通知"), None);

        let dir = std::env::temp_dir();
        let candidates = crate::layout::pi_login_terminal_command_candidates(&dir);
        assert!(
            !candidates.is_empty(),
            "platform must provide at least one Pi login terminal launch candidate"
        );
        for (_, args) in &candidates {
            let joined = args
                .iter()
                .map(|a| a.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                joined.contains("pi"),
                "terminal candidate must prefill/launch pi command: {joined}"
            );
        }
    }

    #[test]
    fn wo_095_process_range_live_turn_detection_guards_midturn_flips() {
        let mut transcript = vec![
            TranscriptItem::user("u1", "第一轮", "10:00"),
            make_tool("t1", ToolCategory::Read, "read_file"),
            make_tool("t2", ToolCategory::Exec, "shell"),
            TranscriptItem::assistant("a1", "第一轮完成", "10:01", false),
            TranscriptItem::user("u2", "第二轮", "10:02"),
            make_tool("t3", ToolCategory::Read, "read_file"),
            make_tool("t4", ToolCategory::Exec, "shell"),
        ];

        // While running, Turn 1 (range 1..3) is historical (settled), while Turn 2 (5..7) is live.
        assert!(!is_process_range_in_live_turn(true, &transcript, 3));
        assert!(is_process_range_in_live_turn(true, &transcript, 7));

        // Intermediate or streaming AssistantMessage during an active turn must NOT prematurely settle Turn 2.
        transcript.push(TranscriptItem::assistant("a2", "先检查一下配置…", "10:03", true));
        assert!(is_process_range_in_live_turn(true, &transcript, 7));
        let turn2_summary = summarize_turn_process(&transcript[5..7]);
        let midturn_sentence = crate::cards::format_collapsed_turn_process_sentence(
            "turn:u2",
            &turn2_summary,
            is_process_range_in_live_turn(true, &transcript, 7),
            false,
            true,
        );
        let midturn_quip = midturn_sentence.split(" · ").next().unwrap();
        assert!(crate::cards::HUMOR_RUNNING.contains(&midturn_quip));
        assert!(!crate::cards::HUMOR_SUCCEEDED.contains(&midturn_quip));
        assert!(!crate::cards::HUMOR_PARTIAL.contains(&midturn_quip));
        assert!(!crate::cards::HUMOR_FAILED.contains(&midturn_quip));

        // Continuing tool calls after the intermediate AssistantMessage supersedes the prior
        // process group (settling it immediately) while keeping the newest trailing group live.
        transcript.push(make_tool("t5", ToolCategory::Edit, "edit_file"));
        transcript.push(make_tool("t6", ToolCategory::Exec, "shell"));
        assert!(!is_process_range_in_live_turn(true, &transcript, 7));
        assert!(is_process_range_in_live_turn(true, &transcript, 10));

        // When the turn finishes (thread no longer active), both prior and trailing groups settle.
        assert!(!is_process_range_in_live_turn(false, &transcript, 7));
        assert!(!is_process_range_in_live_turn(false, &transcript, 10));
        let settled_sentence = crate::cards::format_collapsed_turn_process_sentence(
            "turn:u2",
            &turn2_summary,
            is_process_range_in_live_turn(false, &transcript, 7),
            false,
            true,
        );
        let settled_quip = settled_sentence.split(" · ").next().unwrap();
        assert!(crate::cards::HUMOR_SUCCEEDED.contains(&settled_quip));

        // Starting a next turn (new UserMessage) also immediately settles Turn 2 even while running.
        transcript.push(TranscriptItem::user("u3", "第三轮", "10:04"));
        assert!(!is_process_range_in_live_turn(true, &transcript, 7));
        assert!(!is_process_range_in_live_turn(true, &transcript, 10));

        // Thread activity helper treats Running & NeedsAttention as active, but agy bg-listening-only as inactive.
        let mut thread = make_thread("thr-live", transcript);
        thread.state = ThreadRunState::Running {
            action_summary: "运行中".into(),
        };
        assert!(is_thread_turn_active(&thread));

        thread.harness = HarnessKind::Agy;
        thread.state = ThreadRunState::Running {
            action_summary: "后台监听中 · 等待子会话".into(),
        };
        assert!(!is_thread_turn_active(&thread));

        thread.state = ThreadRunState::NeedsAttention;
        assert!(is_thread_turn_active(&thread));

        thread.state = ThreadRunState::Completed;
        assert!(!is_thread_turn_active(&thread));
    }

    #[test]
    fn wo_105_superseded_process_groups_settle_while_trailing_stage_stays_live() {
        let group_quip = |transcript: &[TranscriptItem], group_key: &str, range: std::ops::Range<usize>, live: bool| {
            let records: Vec<ToolCallRecord> = transcript[range]
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::ToolCall(rec) => Some(rec.clone()),
                    _ => None,
                })
                .collect();
            let summary = crate::cards::summarize_tool_call_group(&records);
            let sentence = crate::cards::format_collapsed_tool_group_sentence(
                group_key,
                &records,
                &summary,
                live,
                false,
                true,
            );
            sentence.split(" · ").next().unwrap().to_string()
        };

        // Scenario 1 (anti-flicker): trailing tool group stays live during tool-call gaps
        // and when followed only by a streaming AssistantMessage.
        let mut transcript = vec![
            TranscriptItem::user("u1", "跑完多阶段排查", "11:00"),
            make_tool("t1", ToolCategory::Read, "read_file"),
            make_tool("t2", ToolCategory::Exec, "shell"),
        ];
        assert!(is_process_range_in_live_turn(true, &transcript, 3));
        assert!(crate::cards::HUMOR_RUNNING.contains(&group_quip(&transcript, "t1", 1..3, true).as_str()));

        transcript.push(TranscriptItem::assistant("a1", "第一阶段排查中…", "11:01", true));
        assert!(is_process_range_in_live_turn(true, &transcript, 3));

        // Scenario 2a: once the stage narration settles (`is_streaming == false`), the preceding
        // process group immediately settles even before the next tool batch starts.
        transcript[3] = TranscriptItem::assistant("a1", "第一阶段已完成。", "11:01", false);
        assert!(!is_process_range_in_live_turn(true, &transcript, 3));
        assert!(
            crate::cards::HUMOR_SUCCEEDED
                .contains(&group_quip(&transcript, "t1", 1..3, false).as_str())
        );

        // Scenario 2b: long active turn with 3 process stages separated by settled assistant
        // narrations — prior stages settle immediately while only the trailing stage stays live.
        transcript.extend([
            make_tool("t3", ToolCategory::Read, "read_file"),
            make_tool("t4", ToolCategory::Edit, "edit_file"),
            TranscriptItem::assistant("a2", "第二阶段修改完成。", "11:03", false),
            make_tool("t5", ToolCategory::Exec, "shell"),
            make_tool("t6", ToolCategory::Exec, "shell"),
        ]);
        let live_proj = build_transcript_display_projection(&transcript);
        let group_ranges: Vec<(String, std::ops::Range<usize>)> = live_proj
            .rows
            .iter()
            .filter_map(|row| match row {
                TranscriptDisplayRow::ToolGroup { group_key, range } => {
                    Some((group_key.clone(), range.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(group_ranges.len(), 3);
        assert_eq!(group_ranges[0].1, 1..3);
        assert_eq!(group_ranges[1].1, 4..6);
        assert_eq!(group_ranges[2].1, 7..9);

        let stage1_live = is_process_range_in_live_turn(true, &transcript, group_ranges[0].1.end);
        let stage2_live = is_process_range_in_live_turn(true, &transcript, group_ranges[1].1.end);
        let stage3_live = is_process_range_in_live_turn(true, &transcript, group_ranges[2].1.end);
        assert!(!stage1_live);
        assert!(!stage2_live);
        assert!(stage3_live);
        assert!(
            crate::cards::HUMOR_SUCCEEDED
                .contains(&group_quip(&transcript, &group_ranges[0].0, 1..3, stage1_live).as_str())
        );
        assert!(
            crate::cards::HUMOR_SUCCEEDED
                .contains(&group_quip(&transcript, &group_ranges[1].0, 4..6, stage2_live).as_str())
        );
        assert!(
            crate::cards::HUMOR_RUNNING
                .contains(&group_quip(&transcript, &group_ranges[2].0, 7..9, stage3_live).as_str())
        );

        // When a streaming reply begins after Stage 3, the folded TurnProcess and Stage 3 stay
        // live (anti-flicker), while child Stage 1 and Stage 2 remain settled.
        transcript.push(TranscriptItem::assistant("a3", "整理最终结论…", "11:05", true));
        let folded_proj = build_transcript_display_projection(&transcript);
        match &folded_proj.rows[1] {
            TranscriptDisplayRow::TurnProcess { range, items, .. } => {
                assert_eq!(range, &(1..9));
                assert!(is_process_range_in_live_turn(true, &transcript, range.end));
                let child_ends: Vec<usize> = items
                    .iter()
                    .filter_map(|sub| match sub {
                        ProcessDisplayItem::ToolGroup { range, .. } => Some(range.end),
                        _ => None,
                    })
                    .collect();
                assert_eq!(child_ends, vec![3, 6, 9]);
                assert!(!is_process_range_in_live_turn(true, &transcript, 3));
                assert!(!is_process_range_in_live_turn(true, &transcript, 6));
                assert!(is_process_range_in_live_turn(true, &transcript, 9));
            }
            other => panic!("expected folded TurnProcess above streaming reply, got {other:?}"),
        }

        // Scenario 2c: even if an intermediate AssistantMessage remained `is_streaming == true`,
        // a subsequent ToolCall still supersedes the prior process group.
        let streaming_interrupted = vec![
            TranscriptItem::user("u1", "多批工具", "11:10"),
            make_tool("t1", ToolCategory::Read, "read_file"),
            make_tool("t2", ToolCategory::Read, "read_file"),
            TranscriptItem::assistant("a1", "继续查…", "11:10", true),
            make_tool("t3", ToolCategory::Exec, "shell"),
            make_tool("t4", ToolCategory::Exec, "shell"),
        ];
        assert!(!is_process_range_in_live_turn(true, &streaming_interrupted, 3));
        assert!(is_process_range_in_live_turn(true, &streaming_interrupted, 6));

        // Scenario 3: historical turn without an AssistantMessage still settles once a new
        // UserMessage arrives.
        let interrupted_turn = vec![
            TranscriptItem::user("u1", "被打断的一轮", "11:20"),
            make_tool("t1", ToolCategory::Exec, "shell"),
            make_tool("t2", ToolCategory::Exec, "shell"),
            TranscriptItem::user("u2", "新一轮", "11:21"),
        ];
        assert!(!is_process_range_in_live_turn(true, &interrupted_turn, 3));
    }

    #[test]
    fn wo_095_needs_attention_and_pending_interaction_route_group_and_footer_to_waiting_user() {
        let transcript = vec![
            TranscriptItem::user("u1", "执行发布脚本", "10:00"),
            make_tool("t1", ToolCategory::Read, "read_file"),
            make_tool("t2", ToolCategory::Exec, "shell"),
            make_approval("ia-1", false),
        ];
        let mut thread = make_thread("thr-wait", transcript);
        thread.state = ThreadRunState::NeedsAttention;
        thread.turn_metrics.elapsed_secs = Some(12);

        assert!(is_thread_turn_active(&thread));
        assert!(is_thread_waiting_user(&thread));

        // Projection keeps live ToolGroup(1..3) visible above the unresolved approval card.
        let proj = build_transcript_display_projection(&thread.transcript);
        let (group_key, range) = match &proj.rows[1] {
            TranscriptDisplayRow::ToolGroup { group_key, range } => (group_key.clone(), range.clone()),
            other => panic!("expected live ToolGroup above pending interaction, got {other:?}"),
        };
        let turn_is_live = is_process_range_in_live_turn(
            is_thread_turn_active(&thread),
            &thread.transcript,
            range.end,
        );
        assert!(turn_is_live);
        let waiting_user = turn_is_live && is_thread_waiting_user(&thread);
        assert!(waiting_user);

        let records: Vec<ToolCallRecord> = thread.transcript[range]
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::ToolCall(rec) => Some(rec.clone()),
                _ => None,
            })
            .collect();
        let summary = crate::cards::summarize_tool_call_group(&records);
        let group_sentence = crate::cards::format_collapsed_tool_group_sentence(
            &group_key,
            &records,
            &summary,
            turn_is_live,
            waiting_user,
            true,
        );
        let group_quip = group_sentence.split(" · ").next().unwrap();
        assert!(crate::cards::HUMOR_WAITING_USER.contains(&group_quip));
        assert!(!crate::cards::HUMOR_RUNNING.contains(&group_quip));

        // Footer renders in waiting state even when state == NeedsAttention (is_running == false).
        let footer = resolve_running_footer_state(&thread)
            .expect("NeedsAttention must render waiting footer");
        assert!(footer.waiting_user);
        assert_eq!(footer.elapsed_secs, 12);
        let footer_text = crate::cards::format_running_footer_humor(
            "running-footer:thr-wait:u1",
            footer.waiting_user,
            footer.has_active_tools,
            "12秒",
        );
        let footer_quip = footer_text.strip_suffix(" · 12秒").unwrap();
        assert!(crate::cards::HUMOR_WAITING_USER.contains(&footer_quip));
        assert!(!crate::cards::HUMOR_RUNNING.contains(&footer_quip));

        // Running turn with non-reasoning tools uses HUMOR_RUNNING in footer; thinking-only uses HUMOR_THINKING.
        let mut running_tools = make_thread(
            "thr-run-tools",
            vec![
                TranscriptItem::user("u1", "查代码", "10:00"),
                make_tool("t1", ToolCategory::Read, "read_file"),
            ],
        );
        running_tools.state = ThreadRunState::Running {
            action_summary: "运行中".into(),
        };
        let running_tools_footer = resolve_running_footer_state(&running_tools).unwrap();
        assert!(!running_tools_footer.waiting_user);
        assert!(running_tools_footer.has_active_tools);
        let running_tools_text = crate::cards::format_running_footer_humor(
            "running-footer:thr-run-tools:u1",
            running_tools_footer.waiting_user,
            running_tools_footer.has_active_tools,
            "5秒",
        );
        assert!(
            crate::cards::HUMOR_RUNNING
                .contains(&running_tools_text.strip_suffix(" · 5秒").unwrap())
        );

        let mut running_thinking = make_thread(
            "thr-run-think",
            vec![
                TranscriptItem::user("u1", "想想方案", "10:00"),
                make_tool("r1", ToolCategory::Agent, "reasoning"),
            ],
        );
        running_thinking.state = ThreadRunState::Running {
            action_summary: "思考中".into(),
        };
        let thinking_footer = resolve_running_footer_state(&running_thinking).unwrap();
        assert!(!thinking_footer.waiting_user);
        assert!(!thinking_footer.has_active_tools);
        let thinking_text = crate::cards::format_running_footer_humor(
            "running-footer:thr-run-think:u1",
            thinking_footer.waiting_user,
            thinking_footer.has_active_tools,
            "2秒",
        );
        assert!(
            crate::cards::HUMOR_THINKING
                .contains(&thinking_text.strip_suffix(" · 2秒").unwrap())
        );
    }

    #[test]
    fn wo_104_active_turn_status_moves_to_unified_dock_without_external_duplicate() {
        // 1. Idle thread yields inactive dock status state.
        let idle = make_thread("thr-idle", vec![TranscriptItem::user("u1", "hi", "10:00")]);
        let idle_dock = build_composer_dock_status_state(&idle);
        assert!(!idle_dock.active);
        assert_eq!(idle_dock.thread_id, "thr-idle");

        // 2. Running with tools sets active=true, has_active_tools=true, waiting_user=false.
        let mut running = make_thread(
            "thr-run",
            vec![
                TranscriptItem::user("u2", "修 bug", "10:01"),
                make_tool("t1", ToolCategory::Exec, "shell"),
            ],
        );
        running.state = ThreadRunState::Running {
            action_summary: "运行中".into(),
        };
        running.turn_metrics.elapsed_secs = Some(23);
        let run_dock = build_composer_dock_status_state(&running);
        assert!(run_dock.active);
        assert!(!run_dock.waiting_user);
        assert!(run_dock.has_active_tools);
        assert_eq!(run_dock.elapsed_secs, 23);
        assert_eq!(run_dock.footer_key, "running-footer:thr-run:u2");

        // 3. NeedsAttention with pending interaction projects waiting_user=true & pending_summary.
        let mut waiting = make_thread(
            "thr-wait",
            vec![
                TranscriptItem::user("u3", "执行部署", "10:02"),
                make_approval("ia-9", false),
            ],
        );
        waiting.state = ThreadRunState::NeedsAttention;
        waiting.turn_metrics.elapsed_secs = Some(9);
        waiting.pending_interactions.push(
            workbench_core::model::PendingInteractionRef {
                id: "ia-9".into(),
                kind: workbench_core::model::PendingInteractionKind::Approval,
                summary: "git push origin main".into(),
            },
        );
        let wait_dock = build_composer_dock_status_state(&waiting);
        assert!(wait_dock.active);
        assert!(wait_dock.waiting_user);
        assert_eq!(wait_dock.elapsed_secs, 9);
        assert_eq!(
            wait_dock.pending_summary.as_deref(),
            Some("git push origin main")
        );

        // 4. Static guard: thread/mod.rs production code must no longer render an external floating
        //    `render_running_footer` row outside the Unified Dock.
        let prod_src = include_str!("mod.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("thread/mod.rs production source");
        assert!(
            !prod_src.contains("render_running_footer("),
            "running status must render exclusively inside the Scheme A Unified Dock top cap"
        );
    }

    #[test]
    fn wo_103_hidden_background_task_settlement_notice_predicate_matches_only_settlement_notices() {
        let settled_with_code = TranscriptItem::system_notice(
            "agy-bg-settled-2caf3a59-t2496-s12",
            "后台任务 2caf3a59-dead-beef/task-2496 已结清（finished，exit_code=1）",
            "14:20",
        );
        let settled_by_id_only = TranscriptItem::system_notice(
            "agy-bg-settled-sess-t1-s1",
            "custom settlement detail",
            "14:20",
        );
        let settled_legacy_text = TranscriptItem::system_notice(
            "legacy-notice-1",
            "  后台任务 task-99 已结清（finished）",
            "14:21",
        );
        let cancelled_legacy_text = TranscriptItem::system_notice(
            "legacy-notice-2",
            "后台任务 task-100 已取消（cancelled）",
            "14:22",
        );
        assert!(is_hidden_background_task_settlement_notice(
            &settled_with_code
        ));
        assert!(is_hidden_background_task_settlement_notice(
            &settled_by_id_only
        ));
        assert!(is_hidden_background_task_settlement_notice(
            &settled_legacy_text
        ));
        assert!(is_hidden_background_task_settlement_notice(
            &cancelled_legacy_text
        ));

        // Unrelated SystemNotices must remain visible.
        let manual_stop =
            TranscriptItem::system_notice("stop-1", "已手动停止当前回合，保留已生成内容。", "14:23");
        let disconnected =
            TranscriptItem::system_notice("agy-disconnected-1", "agy ACP 进程已退出：EOF", "14:23");
        let bg_other_error =
            TranscriptItem::system_notice("agy-err-1", "后台任务启动失败：权限不足", "14:23");
        assert!(!is_hidden_background_task_settlement_notice(&manual_stop));
        assert!(!is_hidden_background_task_settlement_notice(&disconnected));
        assert!(!is_hidden_background_task_settlement_notice(
            &bg_other_error
        ));

        // Non-SystemNotice items must never be hidden even if ID or text resembles a settlement notice.
        let user_msg = TranscriptItem::user(
            "agy-bg-settled-u1",
            "后台任务 task-1 已结清（finished）",
            "14:24",
        );
        let assistant_msg = TranscriptItem::assistant(
            "agy-bg-settled-a1",
            "后台任务 task-1 已结清（finished）",
            "14:24",
            false,
        );
        let tool_call = make_tool("agy-bg-settled-t1", ToolCategory::Exec, "shell");
        assert!(!is_hidden_background_task_settlement_notice(&user_msg));
        assert!(!is_hidden_background_task_settlement_notice(
            &assistant_msg
        ));
        assert!(!is_hidden_background_task_settlement_notice(&tool_call));
    }

    #[test]
    fn wo_103_projection_omits_background_task_settlement_notices_across_turn_positions() {
        // 1. Trailing after a folded turn's final reply: hidden notice is omitted while visible
        //    SystemNotice remains isolated below the final reply.
        let before = vec![
            TranscriptItem::user("u1", "跑后台测试", "14:00"),
            make_tool("t1", ToolCategory::Exec, "shell"),
            TranscriptItem::assistant("a1", "已启动后台测试。", "14:01", false),
        ];
        let proj_before = build_transcript_display_projection(&before);

        let mut after_hidden = before.clone();
        after_hidden.push(TranscriptItem::system_notice(
            "agy-bg-settled-sess1-t1-s5",
            "后台任务 sess1/task-1 已结清（finished，exit_code=0）",
            "14:02",
        ));
        let proj_after_hidden = build_transcript_display_projection(&after_hidden);
        assert_eq!(proj_after_hidden.rows, proj_before.rows);
        assert_eq!(proj_after_hidden.row_keys, proj_before.row_keys);
        assert_eq!(proj_after_hidden.display_row_for_transcript_index(3), None);
        assert!(projection_matches_transcript(
            &proj_after_hidden,
            &after_hidden
        ));
        assert_eq!(
            compute_display_list_patch(
                &proj_before.rows,
                &proj_before.row_keys,
                proj_before.rows.len(),
                &proj_after_hidden.rows,
                &proj_after_hidden.row_keys,
                true,
            ),
            DisplayListPatch::None
        );

        let mut with_visible_tail = after_hidden;
        with_visible_tail.push(TranscriptItem::system_notice(
            "stop-1",
            "已手动停止当前回合。",
            "14:03",
        ));
        let proj_visible_tail = build_transcript_display_projection(&with_visible_tail);
        assert_eq!(
            proj_visible_tail.rows,
            vec![
                TranscriptDisplayRow::Single {
                    transcript_index: 0,
                },
                TranscriptDisplayRow::TurnProcess {
                    turn_key: "turn:u1".to_string(),
                    range: 1..2,
                    items: vec![ProcessDisplayItem::Single {
                        transcript_index: 1,
                    }],
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 2,
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 4,
                },
            ]
        );
        assert_eq!(proj_visible_tail.display_row_for_transcript_index(3), None);
        assert_eq!(
            proj_visible_tail.display_row_for_transcript_index(4),
            Some(3)
        );
        assert!(projection_matches_transcript(
            &proj_visible_tail,
            &with_visible_tail
        ));

        // 2. Hidden notice as the ONLY item before final reply must NOT create an empty TurnProcess.
        let hidden_only_before_reply = vec![
            TranscriptItem::user("u2", "继续", "14:04"),
            TranscriptItem::system_notice(
                "legacy-settled",
                "后台任务 sess1/task-2 已取消（cancelled）",
                "14:05",
            ),
            TranscriptItem::assistant("a2", "好的，继续处理。", "14:05", false),
        ];
        let proj_pure = build_transcript_display_projection(&hidden_only_before_reply);
        assert_eq!(
            proj_pure.rows,
            vec![
                TranscriptDisplayRow::Single {
                    transcript_index: 0,
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 2,
                },
            ]
        );
        assert_eq!(proj_pure.display_row_for_transcript_index(1), None);
        assert!(projection_matches_transcript(
            &proj_pure,
            &hidden_only_before_reply
        ));

        // 3. Hidden notice sitting inside a folded TurnProcess (including at range.start) is
        //    omitted from sub-items and first_transcript_index points to the first visible item.
        let hidden_inside_process = vec![
            TranscriptItem::user("u3", "核查结果", "14:06"),
            TranscriptItem::system_notice(
                "agy-bg-settled-sess1-t3-s8",
                "后台任务 sess1/task-3 已结清（finished，exit_code=1）",
                "14:06",
            ),
            make_tool("t3", ToolCategory::Read, "read_file"),
            TranscriptItem::system_notice(
                "agy-bg-settled-sess1-t4-s9",
                "后台任务 sess1/task-4 已结清（finished）",
                "14:07",
            ),
            TranscriptItem::assistant("a3", "核查完成。", "14:07", false),
        ];
        let proj_inside = build_transcript_display_projection(&hidden_inside_process);
        assert_eq!(
            proj_inside.rows,
            vec![
                TranscriptDisplayRow::Single {
                    transcript_index: 0,
                },
                TranscriptDisplayRow::TurnProcess {
                    turn_key: "turn:u3".to_string(),
                    range: 1..4,
                    items: vec![ProcessDisplayItem::Single {
                        transcript_index: 2,
                    }],
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 4,
                },
            ]
        );
        assert_eq!(proj_inside.rows[1].first_transcript_index(), 2);
        assert_eq!(proj_inside.display_row_for_transcript_index(1), None);
        assert_eq!(proj_inside.display_row_for_transcript_index(2), Some(1));
        assert_eq!(proj_inside.display_row_for_transcript_index(3), None);
        assert!(projection_matches_transcript(
            &proj_inside,
            &hidden_inside_process
        ));

        // 4. Live turn (no final reply yet) omits hidden settlement notices while preserving
        //    visible tools and notices.
        let live_turn = vec![
            TranscriptItem::user("u4", "实时执行", "14:08"),
            make_tool("t4", ToolCategory::Exec, "shell"),
            TranscriptItem::system_notice(
                "agy-bg-settled-sess1-t5-s10",
                "后台任务 sess1/task-5 已结清（finished，exit_code=0）",
                "14:09",
            ),
            TranscriptItem::system_notice("warn-1", "检测到工作区变更", "14:09"),
        ];
        let proj_live = build_transcript_display_projection(&live_turn);
        assert_eq!(
            proj_live.rows,
            vec![
                TranscriptDisplayRow::Single {
                    transcript_index: 0,
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 1,
                },
                TranscriptDisplayRow::Single {
                    transcript_index: 3,
                },
            ]
        );
        assert_eq!(proj_live.display_row_for_transcript_index(2), None);
        assert_eq!(proj_live.display_row_for_transcript_index(3), Some(2));
        assert!(projection_matches_transcript(&proj_live, &live_turn));
    }

    impl AssistantRowRailMetrics {
        /// Start `x` of the assistant header icon column relative to `reading_lane` (`-32.0`).
        const fn header_start_x(self) -> f32 {
            -self.header_leading_px
        }

        /// Start `x` of the assistant header label and prose body relative to `reading_lane` (`0.0`).
        const fn body_start_x(self) -> f32 {
            -self.header_leading_px + self.body_left_inset_px
        }
    }

    #[test]
    fn wo_108_assistant_header_aligns_with_status_rail_while_body_keeps_indent() {
        let status_rail_start_x = -crate::cards::CARD_RAIL_GUTTER_WIDTH;
        let metrics = AssistantRowRailMetrics::DEFAULT;

        assert_eq!(
            TRANSCRIPT_STATUS_RAIL_LEADING_PX,
            crate::cards::CARD_RAIL_GUTTER_WIDTH
        );
        // Header icon column starts at the exact same x as the process / watch-notice status rail.
        assert_eq!(metrics.header_start_x(), status_rail_start_x);
        // Prose body & bottom actions preserve the exact original 0.0 reading-lane indentation.
        assert_eq!(metrics.body_start_x(), 0.0);

        // Both streaming and settled assistant messages share the status rail leading overhang,
        // matching tool calls & watch-wake rows while leaving ordinary user messages unchanged.
        let streaming_msg = TranscriptItem::assistant("a-stream", "思考中…", "15:50", true);
        let settled_msg = TranscriptItem::assistant("a-done", "完成回复。", "15:50", false);
        let tool_msg = make_tool("t-1", ToolCategory::Exec, "shell");
        let watch_msg = TranscriptItem::user("u-watch", "[workbench thread watch]\n- [c](thread://c): succeeded", "15:50");
        let normal_user_msg = TranscriptItem::user("u-plain", "你好", "15:50");

        assert_eq!(
            transcript_item_rail_leading_px(&streaming_msg, false),
            crate::cards::CARD_RAIL_GUTTER_WIDTH
        );
        assert_eq!(
            transcript_item_rail_leading_px(&settled_msg, false),
            crate::cards::CARD_RAIL_GUTTER_WIDTH
        );
        assert_eq!(
            transcript_item_rail_leading_px(&tool_msg, false),
            crate::cards::CARD_RAIL_GUTTER_WIDTH
        );
        assert_eq!(
            transcript_item_rail_leading_px(&watch_msg, true),
            crate::cards::CARD_RAIL_GUTTER_WIDTH
        );
        assert_eq!(transcript_item_rail_leading_px(&normal_user_msg, false), 0.0);
    }
}
