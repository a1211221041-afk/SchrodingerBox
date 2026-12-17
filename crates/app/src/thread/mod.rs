//! Center conversation paper sheet (`r-xl = 22 DIP`, exact `48 DIP` header,
//! centered empty state with workspace selector & composer card, virtualized `gpui::list`
//! transcript with reading anchor / jump-to-bottom / history pagination, segment & code-block
//! selection, whole-message copy, and bottom floating dock).

pub mod annotations;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, Entity, FocusHandle, FollowMode, Image, InteractiveElement, IntoElement,
    ListAlignment, ListOffset, ListState, MouseButton, ObjectFit, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledImage as _, Task, WeakEntity, Window, div, img, list,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_base::{GlobalState, TextSelectionScopeId};
use gpui_component::input::{InputState, TextareaState};
use gpui_component::text::{TextView, TextViewState};
use gpui_kit_assets::IconName;
use workbench_core::layout::{
    LayoutMetrics, THREAD_HEADER_HEIGHT, WINDOW_CONTROL_SIZE, WindowChromeMode, WindowControlsSlot,
};
use workbench_core::lifecycle::DisconnectBannerState;
use workbench_core::model::{
    ActiveRemoteThreadState, AgyBackgroundStatus, AgyPlanSnapshot, AgyPlanStepStatus,
    DraftAnnotation, FORK_DISK_DISCLAIMER, ForkMode, HarnessKind, ScrollAnchorState, ScrollCommand,
    StreamApplyResult, StreamDeltaBatcher, ThreadForkInfo, ThreadReference, ThreadRunState,
    ThreadSummary, ThreadWorktreeInfo, ToolCallRecord, TranscriptItem, WorkbenchStore,
    format_fork_origin_summary, parse_workbench_anchor_url, resolve_assistant_annotation_context,
};
use workbench_core::peer::PairedPeerRecord;
use workbench_core::theme::SignalPriority;

use crate::cards::{render_interaction_card, render_tool_call_card, render_tool_call_group_card};
use crate::composer::{
    ComposerCardProps, ComposerPlacement, ComposerPopupMenu, format_composer_status_strip,
    format_reference_chip_title, format_reference_host_tag, render_composer_card,
};
use crate::layout::{WorkbenchShell, WorkspaceQuickMenuTarget};
use crate::theme::GpuiTheme;
use crate::thread::annotations::{TranscriptTextViewCache, render_anchor_jump_pills};
use crate::window::{drag_spacer, render_window_controls};

const LIST_OVERDRAW_PX: f32 = 360.0;
const COPIED_FEEDBACK_DURATION: Duration = crate::theme::INLINE_CHECK_DURATION;

/// Logical display row rendered by the virtualized transcript `ListState` (`WO-005`).
///
/// Adjacent runs of `>= 2` [`TranscriptItem::ToolCall`] items (including `reasoning` items)
/// collapse into a single [`Self::ToolGroup`] row whose stable `group_key` is the first member's
/// item ID. Isolated single tool calls and all non-tool items remain [`Self::Single`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptDisplayRow {
    Single {
        transcript_index: usize,
    },
    ToolGroup {
        group_key: String,
        range: Range<usize>,
    },
}

impl TranscriptDisplayRow {
    pub fn first_transcript_index(&self) -> usize {
        match self {
            Self::Single { transcript_index } => *transcript_index,
            Self::ToolGroup { range, .. } => range.start,
        }
    }

    pub fn item_count(&self) -> usize {
        match self {
            Self::Single { .. } => 1,
            Self::ToolGroup { range, .. } => range.len(),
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
        self.item_to_row.get(raw_index).copied()
    }

    pub fn display_row_for_group_key(&self, group_key: &str) -> Option<usize> {
        self.rows.iter().position(|row| match row {
            TranscriptDisplayRow::ToolGroup { group_key: key, .. } => key == group_key,
            TranscriptDisplayRow::Single { .. } => false,
        })
    }
}

/// Projects a raw transcript slice into virtualized display rows, merging consecutive runs of
/// `>= 2` [`TranscriptItem::ToolCall`] records while leaving isolated single tool calls untouched.
pub fn build_transcript_display_projection(items: &[TranscriptItem]) -> TranscriptDisplayProjection {
    let mut rows = Vec::with_capacity(items.len());
    let mut row_keys = Vec::with_capacity(items.len());
    let mut item_to_row = vec![0usize; items.len()];

    let mut i = 0usize;
    while i < items.len() {
        let row_idx = rows.len();
        if matches!(items[i], TranscriptItem::ToolCall(_)) {
            let start = i;
            let mut end = i + 1;
            while end < items.len() && matches!(items[end], TranscriptItem::ToolCall(_)) {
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
        && old_rows[prefix].item_count() == new_rows[prefix].item_count()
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
            && old_rows[old_ix].item_count() == new_rows[new_ix].item_count()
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

    let mut expected_next = 0usize;
    for (row_ix, row) in projection.rows.iter().enumerate() {
        let key = projection.row_keys[row_ix].as_str();
        match row {
            TranscriptDisplayRow::Single { transcript_index } => {
                let idx = *transcript_index;
                if idx != expected_next || idx >= items.len() || items[idx].id() != key {
                    return false;
                }
                if matches!(items[idx], TranscriptItem::ToolCall(_)) {
                    let prev_is_tool =
                        idx > 0 && matches!(items[idx - 1], TranscriptItem::ToolCall(_));
                    let next_is_tool = idx + 1 < items.len()
                        && matches!(items[idx + 1], TranscriptItem::ToolCall(_));
                    if prev_is_tool || next_is_tool {
                        return false;
                    }
                }
                expected_next += 1;
            }
            TranscriptDisplayRow::ToolGroup { group_key, range } => {
                if range.start != expected_next
                    || range.len() < 2
                    || range.end > items.len()
                    || group_key.as_str() != key
                    || items[range.start].id() != key
                {
                    return false;
                }
                if !items[range.clone()]
                    .iter()
                    .all(|it| matches!(it, TranscriptItem::ToolCall(_)))
                {
                    return false;
                }
                let prev_is_tool = range.start > 0
                    && matches!(items[range.start - 1], TranscriptItem::ToolCall(_));
                let next_is_tool = range.end < items.len()
                    && matches!(items[range.end], TranscriptItem::ToolCall(_));
                if prev_is_tool || next_is_tool {
                    return false;
                }
                expected_next = range.end;
            }
        }
    }

    expected_next == items.len()
}

/// Thread-scoped state key preventing tool group expansion collisions across threads.
pub fn tool_group_state_key(thread_id: &str, group_key: &str) -> String {
    format!("{thread_id}\0{group_key}")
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
        let TranscriptDisplayRow::ToolGroup { group_key, range } = row else {
            continue;
        };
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
}

impl ToolGroupViewState {
    fn new(initial_thread_id: Option<String>) -> Self {
        Self {
            cache: RefCell::new(TranscriptDisplayCache {
                thread_id: initial_thread_id,
                ..Default::default()
            }),
            expanded: RefCell::new(BTreeSet::new()),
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
                let display_ix = cache.projection.display_row_for_transcript_index(raw_idx)?;
                let group_key = match cache.projection.rows.get(display_ix)? {
                    TranscriptDisplayRow::ToolGroup { group_key, .. } => Some(group_key.clone()),
                    TranscriptDisplayRow::Single { .. } => None,
                };
                Some((display_ix, group_key))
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

        if let Some((display_ix, group_to_expand)) = target_display_scroll {
            if let Some(group_key) = group_to_expand {
                let state_key = tool_group_state_key(&thread.id, &group_key);
                if self.expanded.borrow_mut().insert(state_key) {
                    list_state.remeasure_items(display_ix..display_ix + 1);
                }
            }
            list_state.pause_following_tail();
            list_state.scroll_to(ListOffset {
                item_ix: display_ix,
                offset_in_item: px(0.),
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

    fn toggle_tool_group(
        &self,
        list_state: &ListState,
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
            let (display_ix, group_range) = {
                let cache = self.cache.borrow();
                let display_ix = cache.projection.display_row_for_group_key(group_key);
                let range = display_ix.and_then(|ix| match cache.projection.rows.get(ix) {
                    Some(TranscriptDisplayRow::ToolGroup { range, .. }) => Some(range.clone()),
                    _ => None,
                });
                (display_ix, range)
            };
            // Defensive cleanup (`P2-2`): when collapsing a group, clear any stale member keys
            // inside its range so later upward prepends can never resurrect it.
            if !now_expanded
                && let Some(range) = group_range
            {
                let mut set = self.expanded.borrow_mut();
                for idx in range {
                    if let Some(it) = thread.transcript.get(idx) {
                        set.remove(&tool_group_state_key(thread_id, it.id()));
                    }
                }
            }
            if let Some(ix) = display_ix {
                // Pause tail-following so expanding a group at bottom does not push the newly
                // revealed group header out of the viewport (`P1-2`).
                list_state.pause_following_tail();
                list_state.remeasure_items(ix..ix + 1);
                if now_expanded {
                    list_state.scroll_to_reveal_item(ix);
                }
            }
        }
        now_expanded
    }

    fn scroll_to_transcript_item_in_thread(
        &self,
        list_state: &ListState,
        thread: &ThreadSummary,
        transcript_index: usize,
        expand_group: bool,
    ) -> Option<usize> {
        self.sync_with_thread(list_state, thread);
        let (display_ix, group_to_expand) = {
            let cache = self.cache.borrow();
            let display_ix = cache
                .projection
                .display_row_for_transcript_index(transcript_index)?;
            let group_key = match cache.projection.rows.get(display_ix) {
                Some(TranscriptDisplayRow::ToolGroup { group_key, .. }) if expand_group => {
                    Some(group_key.clone())
                }
                _ => None,
            };
            (display_ix, group_key)
        };
        if let Some(group_key) = group_to_expand {
            let state_key = tool_group_state_key(&thread.id, &group_key);
            if self.expanded.borrow_mut().insert(state_key) {
                list_state.remeasure_items(display_ix..display_ix + 1);
            }
        }
        list_state.pause_following_tail();
        list_state.scroll_to(ListOffset {
            item_ix: display_ix,
            offset_in_item: px(0.),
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
            let display_ix = self
                .cache
                .borrow()
                .projection
                .display_row_for_transcript_index(index);
            if let Some(display_ix) = display_ix {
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

    fn scroll_to_item(&self, list_state: &ListState, index: usize) {
        let resolved = {
            let cache = self.cache.borrow();
            if !cache.dirty
                && list_state.item_count() == cache.projection.rows.len()
                && let Some(display_ix) = cache.projection.display_row_for_transcript_index(index)
            {
                let group_key = match cache.projection.rows.get(display_ix) {
                    Some(TranscriptDisplayRow::ToolGroup { group_key, .. }) => cache
                        .thread_id
                        .as_ref()
                        .map(|tid| (tid.clone(), group_key.clone())),
                    _ => None,
                };
                Some((display_ix, group_key))
            } else {
                None
            }
        };

        if let Some((display_ix, group_to_expand)) = resolved {
            if let Some((tid, group_key)) = group_to_expand {
                let state_key = tool_group_state_key(&tid, &group_key);
                if self.expanded.borrow_mut().insert(state_key) {
                    list_state.remeasure_items(display_ix..display_ix + 1);
                }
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
            let display_ix = self
                .cache
                .borrow()
                .projection
                .display_row_for_transcript_index(index);
            if let Some(display_ix) = display_ix {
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

/// Stateful GPUI controller bridging `workbench_core`'s pure transcript state machines
/// (`ScrollAnchorState`, `StreamDeltaBatcher`) with `gpui::ListState` and `gpui-component`
/// `TextViewState` / window-level `TextSelection` (`V3-11`).
pub struct TranscriptController {
    pub active_thread_id: Option<String>,
    pub list_state: ListState,
    pub scroll_anchor: ScrollAnchorState,
    pub selection_scope: TextSelectionScopeId,
    pub text_views: TranscriptTextViewCache,
    pub focused_annotation_id: Option<String>,
    pub focus_handle: FocusHandle,
    pub stream_batcher: StreamDeltaBatcher,
    pub stream_started_at: Instant,
    stream_flush_task: Option<Task<()>>,
    copied_feedback_key: Option<String>,
    copied_clear_task: Option<Task<()>>,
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
            selection_scope: TextSelectionScopeId::default(),
            text_views: TranscriptTextViewCache::default(),
            focused_annotation_id: None,
            focus_handle: cx.focus_handle(),
            stream_batcher: StreamDeltaBatcher::default(),
            stream_started_at: Instant::now(),
            stream_flush_task: None,
            copied_feedback_key: None,
            copied_clear_task: None,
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

    pub fn toggle_tool_group(
        &self,
        thread_id: &str,
        group_key: &str,
        active_thread: Option<&ThreadSummary>,
    ) -> bool {
        self.grouping
            .toggle_tool_group(&self.list_state, thread_id, group_key, active_thread)
    }

    /// Scrolls the active thread's virtual list to raw `transcript_index`, automatically expanding
    /// the enclosing tool-call group when `expand_group` is `true` and the target is folded.
    pub fn scroll_to_transcript_item_in_thread(
        &mut self,
        thread: &ThreadSummary,
        transcript_index: usize,
        expand_group: bool,
    ) -> Option<usize> {
        self.grouping.scroll_to_transcript_item_in_thread(
            &self.list_state,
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
        self.grouping
            .remeasure_transcript_item_in_thread(&self.list_state, thread, transcript_index);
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
        self.focused_annotation_id = None;
        self.scroll_anchor = ScrollAnchorState::AtBottom;
        self.grouping.reset_for_thread(
            &self.list_state,
            &mut self.scroll_anchor,
            thread,
            focused_interaction_id,
        );
    }

    /// Scrolls the virtualized transcript list to raw `index` and pauses tail-following so an
    /// annotation anchor jump (`reveal_range`) or search hit can bring the exact row into view.
    /// If the target falls inside a collapsed tool group, that group is automatically expanded.
    pub fn scroll_to_item(&mut self, index: usize) {
        self.grouping.scroll_to_item(&self.list_state, index);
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
    }

    /// Remeasures the virtual list row containing raw `index` after height-changing state updates
    /// (e.g. expanding/collapsing a tool card or resolving an inline interaction card).
    pub fn remeasure_item(&mut self, index: usize) {
        self.grouping.remeasure_item(&self.list_state, index);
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

    pub fn jump_to_bottom(&mut self) {
        let _ = self.scroll_anchor.jump_to_bottom();
        self.list_state.set_follow_mode(FollowMode::Tail);
        self.list_state.scroll_to_end();
    }

    pub fn show_jump_to_bottom(&self) -> bool {
        self.scroll_anchor.show_jump_to_bottom()
    }

    pub fn show_load_earlier_banner(&self, thread: &ThreadSummary) -> bool {
        self.grouping.show_load_earlier_banner(
            &self.list_state,
            self.active_thread_id.as_deref(),
            thread,
        )
    }

    pub fn copied_feedback_key(&self) -> Option<&str> {
        self.copied_feedback_key.as_deref()
    }

    pub fn mark_copied(&mut self, key: String, cx: &mut Context<WorkbenchShell>) {
        self.copied_feedback_key = Some(key);
        self.copied_clear_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(COPIED_FEEDBACK_DURATION).await;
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
    pub metrics: &'a LayoutMetrics,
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
    pub show_load_earlier: bool,
    pub archived_pages_remaining: usize,
    pub agy_plan_expanded: bool,
    pub core_error: Option<&'a str>,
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
    let active_thread = store.active_display_thread();
    let workspace_name = active_remote
        .map(|r| r.shared_workspace_id.as_str())
        .or_else(|| store.active_thread_workspace().map(|w| w.name.as_str()))
        .unwrap_or("未选择工作区");
    let active_harness = store.active_harness();
    let active_models = store.active_available_models();
    let active_thinking_levels = store.active_thinking_levels();
    let active_agy_bg = store
        .active_thread()
        .filter(|t| t.harness == HarnessKind::Agy)
        .and_then(|t| store.agy_background_status_for(&t.id));
    let active_agy_plan = if active_remote.is_none() {
        store
            .active_thread()
            .filter(|t| t.harness == HarnessKind::Agy)
            .and_then(|t| store.agy_plan_for(&t.id).map(|plan| (t.id.clone(), plan)))
    } else {
        None
    };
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
    let is_running = active_remote.is_none()
        && active_thread.is_some_and(|t| {
            (t.state.is_running() && !is_agy_bg_listening_only)
                || t.state == ThreadRunState::NeedsAttention
                || t.has_pending_interactions()
        });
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
    let remote_host_name = active_remote.map(|r| r.host_display_name.as_str());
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

    div()
        .id("workbench-thread-sheet")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .rounded(theme.r_shell)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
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
        // V3-12: Lightweight collapsible single-line agy plan bar (zero footprint when absent/non-agy)
        .when_some(active_agy_plan, |sheet, (tid, plan)| {
            sheet.child(render_agy_plan_strip(
                theme,
                tid,
                plan,
                props.agy_plan_expanded,
                cx,
            ))
        })
        // Either centered empty state (M0-05) or virtualized active thread transcript (M0-06/07)
        .when(active_thread.is_none(), |sheet| {
            sheet.child(render_empty_state(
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
                status_left.clone(),
                status_right.clone(),
                window,
                cx,
            ))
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
                    props.show_load_earlier,
                    props.archived_pages_remaining,
                    props.shell.clone(),
                    cx,
                ))
                .child(
                    div()
                        .px(px(if metrics.is_drawer_mode || metrics.main_width < 480.0 {
                            10.
                        } else {
                            18.
                        }))
                        .pb(px(14.))
                        .pt(px(6.))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .w_full()
                                .max_w(px(760.))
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
                                    theme,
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
                                        selected_model: store.selected_model(),
                                        available_models: &active_models,
                                        thinking_level: store.thinking_level,
                                        available_thinking_levels: &active_thinking_levels,
                                        open_menu: props.open_composer_menu,
                                        references: store
                                            .draft_references_for(active_draft_key.as_deref()),
                                        annotations: store
                                            .draft_annotations_for(active_draft_key.as_deref()),
                                        images: store
                                            .draft_images_for(active_draft_key.as_deref()),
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

fn render_agy_plan_strip(
    theme: &GpuiTheme,
    thread_id: String,
    plan: &AgyPlanSnapshot,
    expanded: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let completed = plan.completed_count();
    let total = plan.total_count();
    let summary = plan.header_summary();
    let progress_ratio = if total > 0 {
        (completed as f32 / total as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bar_fill_px = (48.0 * progress_ratio).round();
    let chevron_icon = if expanded {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    let all_done = total > 0 && completed == total;

    div()
        .id("thread-agy-plan-strip")
        .flex_shrink_0()
        .flex()
        .flex_col()
        .border_b_1()
        .border_color(theme.line)
        .bg(theme.inset.opacity(0.65))
        .child(
            div()
                .id("btn-toggle-agy-plan")
                .h(px(30.))
                .px(px(14.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_agy_plan_expanded(thread_id.clone(), cx);
                }))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            svg()
                                .path(chevron_icon.path())
                                .size(px(12.))
                                .flex_shrink_0()
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if all_done { theme.good_ink } else { theme.text })
                                .truncate()
                                .child(summary),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .flex_shrink_0()
                        .child(
                            div()
                                .w(px(48.))
                                .h(px(4.))
                                .rounded_full()
                                .bg(theme.line)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .w(px(bar_fill_px))
                                        .h_full()
                                        .rounded_full()
                                        .bg(if all_done {
                                            theme.signal_success
                                        } else {
                                            theme.signal_running
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(format!("{completed}/{total}")),
                        ),
                ),
        )
        .when(expanded, |strip| {
            strip.child(
                div()
                    .id("thread-agy-plan-steps")
                    .max_h(px(196.))
                    .overflow_y_scroll()
                    .px(px(16.))
                    .py(px(6.))
                    .bg(theme.panel)
                    .border_t_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(plan.entries.iter().enumerate().map(|(idx, entry)| {
                        let (icon, priority, text_color) = match entry.status {
                            AgyPlanStepStatus::Completed => (
                                IconName::CircleCheck,
                                SignalPriority::Success,
                                theme.text_muted,
                            ),
                            AgyPlanStepStatus::InProgress => (
                                IconName::CircleDot,
                                SignalPriority::Running,
                                theme.text,
                            ),
                            AgyPlanStepStatus::Pending => (
                                IconName::Circle,
                                SignalPriority::Idle,
                                theme.text_muted,
                            ),
                            AgyPlanStepStatus::Skipped => (
                                IconName::CircleX,
                                SignalPriority::Idle,
                                theme.text_faint,
                            ),
                            AgyPlanStepStatus::Failed => (
                                IconName::CircleAlert,
                                SignalPriority::Error,
                                theme.signal_error_ink,
                            ),
                        };
                        let sig = theme.signal(priority);
                        let icon_color = if priority == SignalPriority::Idle {
                            theme.text_faint
                        } else {
                            sig.dot
                        };
                        let badge_bg = sig.bg;
                        let badge_fg = if priority == SignalPriority::Idle {
                            theme.text_faint
                        } else {
                            sig.ink
                        };
                        let priority = entry
                            .priority
                            .as_deref()
                            .filter(|p| !p.trim().is_empty())
                            .map(str::to_string);
                        div()
                            .id(SharedString::from(format!("agy-plan-step-{idx}")))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .py(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        svg()
                                            .path(icon.path())
                                            .size(px(12.))
                                            .flex_shrink_0()
                                            .text_color(icon_color),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .font_weight(if entry.status == AgyPlanStepStatus::InProgress {
                                                gpui::FontWeight::MEDIUM
                                            } else {
                                                gpui::FontWeight::NORMAL
                                            })
                                            .text_color(text_color)
                                            .truncate()
                                            .child(entry.content.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .flex_shrink_0()
                                    .when_some(priority, |row, prio| {
                                        row.child(
                                            div()
                                                .px(px(4.))
                                                .h(px(15.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.inset)
                                                .flex()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .font(theme.fonts.mono_font.clone())
                                                        .text_size(px(9.5))
                                                        .text_color(theme.text_faint)
                                                        .child(prio),
                                                ),
                                        )
                                    })
                                    .child(
                                        div()
                                            .px(px(5.))
                                            .h(px(15.))
                                            .rounded(theme.r_chip)
                                            .bg(badge_bg)
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .font(theme.fonts.mono_font.clone())
                                                    .text_size(px(9.5))
                                                    .text_color(badge_fg)
                                                    .child(entry.status.code()),
                                            ),
                                    ),
                            )
                    })),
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
fn render_thread_worktree_strip(
    theme: &GpuiTheme,
    wt: &ThreadWorktreeInfo,
) -> impl IntoElement {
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
                .h(px(17.))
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
                        .text_size(px(10.))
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
                        .h(px(18.))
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
                                .text_size(px(10.5))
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
                            .h(px(20.))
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
                                    .text_size(px(11.))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(origin_summary.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme.text_muted)
                                    .child("· 回看原会话"),
                            ),
                    )
                })
                .when(source_tid.is_none(), |row| {
                    row.child(
                        div()
                            .text_size(px(11.))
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
                    .text_size(px(10.5))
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
            header.child(
                crate::theme::with_neutral_focus(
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
                ),
            )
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
                            .h(px(20.))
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
                        .h(px(20.))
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
                            badge.child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(if has_pending {
                                        theme.signal_pending
                                    } else {
                                        theme.signal_running
                                    }),
                            )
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
        .child(
            crate::theme::with_neutral_focus(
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
            ),
        )
        // `[◨]` right session inspector toggle with unread-changes indicator dot
        .child(
            crate::theme::with_neutral_focus(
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
            ),
        )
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
    status_left: String,
    status_right: String,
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
    let workspace_pill_label = if store.workspaces.is_empty() {
        "选择本地工作区…"
    } else {
        workspace_name
    };
    let empty_enter_hint = if is_submitting {
        "正在提交，请稍候…"
    } else if is_composing {
        "输入法组合中 · Enter 上屏"
    } else {
        "Enter 发送 · Shift+Enter 换行"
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
        // Empty-state-only 4-corner ultra-faint 1px `+` precision crosshairs (`V4-05`).
        .child(render_empty_corner_crosshair(theme, true, true))
        .child(render_empty_corner_crosshair(theme, true, false))
        .child(render_empty_corner_crosshair(theme, false, true))
        .child(render_empty_corner_crosshair(theme, false, false))
        .child(
            div()
                .w_full()
                .max_w(px(680.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(if is_short { 10. } else { 16. }))
                // Centered product emblem + title (`✧` + `许愿机` + prompt)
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
                                .rounded(theme.r_shell)
                                .bg(theme.ink)
                                .flex()
                                .items_center()
                                .justify_center()
                                // Architectural 1px hairline expand arms (0..130ms precision ignition)
                                .when(motion_snap.ignition_active && emblem_arm_px > 0.0, |box_el| {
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
                                })
                                .child(
                                    div()
                                        .text_size(px(20.))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(theme.ink_fg)
                                        .child("✧"),
                                ),
                        )
                        .child(
                            div()
                                .id("empty-ignition-title-wipe")
                                .relative()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .text_size(px(22.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("许愿机"),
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
                                .text_size(px(theme.typo.ui_size))
                                .text_color(theme.text_muted)
                                .child("选择工作区，告诉我你想完成什么。"),
                        ),
                )
                // Compact `[本机] [当前工作区 ▾]` quick selection capsules (`V4-19`)
                .child(
                    div()
                        .id("empty-workspace-target-row")
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("empty-target-local-pill")
                                .h(px(30.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    svg()
                                        .path(IconName::Laptop.path())
                                        .size(px(12.5))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("本机"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-empty-workspace-picker")
                                .h(px(30.))
                                .px(px(11.))
                                .max_w(px(300.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .bg(if workspace_menu_open {
                                    theme.active
                                } else {
                                    theme.raised
                                })
                                .border_1()
                                .border_color(if workspace_menu_open {
                                    theme.line_strong
                                } else {
                                    theme.line
                                })
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_workspace_quick_menu(
                                        WorkspaceQuickMenuTarget::EmptyState,
                                        cx,
                                    );
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    svg()
                                        .path(IconName::FolderOpen.path())
                                        .size(px(13.))
                                        .flex_shrink_0()
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(workspace_pill_label.to_string()),
                                )
                                .child(
                                    svg()
                                        .path(IconName::ChevronDown.path())
                                        .size(px(12.))
                                        .flex_shrink_0()
                                        .text_color(theme.text_faint),
                                ),
                        ),
                )
                // Centered composer card (same visual language as the bottom floating dock)
                .child(render_composer_card(
                    theme,
                    ComposerCardProps {
                        placement: ComposerPlacement::CenteredEmpty,
                        textarea: composer,
                        can_send,
                        is_running: false,
                        is_submitting,
                        is_composing,
                        workspace_name,
                        active_harness,
                        is_remote: false,
                        selected_model: store.selected_model(),
                        available_models: active_models,
                        thinking_level: store.thinking_level,
                        available_thinking_levels: active_thinking_levels,
                        open_menu: open_composer_menu,
                        references: store.draft_references_for(store.active_thread_id.as_deref()),
                        annotations: store.draft_annotations_for(store.active_thread_id.as_deref()),
                        images: store.draft_images_for(store.active_thread_id.as_deref()),
                        image_thumbnails: draft_image_thumbnails,
                        paired_peers: &store.paired_peers,
                        turn_metrics,
                        status_left,
                        status_right,
                    },
                    window,
                    cx,
                ))
                // Bottom `Enter 发送` hint beneath empty-state composer (`V4-19`)
                .child(
                    div()
                        .id("empty-enter-hint")
                        .text_size(px(theme.typo.caption_size))
                        .text_color(if is_composing {
                            theme.signal_running_ink
                        } else {
                            theme.text_faint
                        })
                        .child(empty_enter_hint),
                ),
        )
}

/// Renders the lightweight floating recent-workspaces switcher triggered by clicking the header
/// workspace name or the empty-state `[当前工作区 ▾]` capsule (`V4-19`).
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
    let pulse = crate::theme::motion::sample_popover_pulse(
        "popover-pulse-ws-quick",
        pulse_gen,
        window,
        cx,
    );
    const MENU_W: f32 = 256.0;
    let row_count = store.workspaces.len().clamp(1, 7) + 1;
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
                .child(
                    div()
                        .px(px(8.))
                        .py(px(4.))
                        .text_size(px(10.5))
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
                                                .path(if is_selected {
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
                                                .child(ws.name.clone()),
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
                                                .text_size(px(10.))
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
                .when(store.workspaces.is_empty(), |card| {
                    card.child(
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
                                    .child("或手动输入目录路径…"),
                            ),
                    )
                }),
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
    let clamped_x = (main_right - right_reserve - MENU_W).clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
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
                        .text_size(px(10.5))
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
                                    .child("在右栏查看会话详情"),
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
    show_load_earlier: bool,
    archived_pages_remaining: usize,
    shell_weak: WeakEntity<WorkbenchShell>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let list_shell = shell_weak.clone();
    let running_summary = thread.state.running_summary().map(str::to_string);
    let completed_label = matches!(thread.state, ThreadRunState::Completed)
        .then(|| format!("回合已完成 · {}", thread.updated_label));
    let show_fork_empty_banner = thread.transcript.is_empty() && active_fork_info.is_some();

    div()
        .id("workbench-thread-transcript-shell")
        .relative()
        .flex_1()
        .min_h(px(0.))
        .flex()
        .flex_col()
        .track_focus(&transcript_focus)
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
                    .id("fork-empty-origin-card")
                    .mx_auto()
                    .mt(px(28.))
                    .px(px(16.))
                    .py(px(12.))
                    .w_full()
                    .max_w(px(640.))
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
            )
        })
        // Virtualized variable-height list: only builds elements around the visible viewport
        .child(
            list(list_state, move |ix, _window, cx| {
                let Some(shell_entity) = list_shell.upgrade() else {
                    return div().into_any_element();
                };
                let theme = cx.global::<GpuiTheme>().clone();

                enum RowRenderSnapshot {
                    Single {
                        thread_id: String,
                        item: Box<TranscriptItem>,
                        paired_peers: Vec<PairedPeerRecord>,
                        focused_interaction_id: Option<String>,
                        is_search_target: bool,
                        remote_host_label: Option<String>,
                        copied_key: Option<String>,
                        anchor_annotations: Vec<DraftAnnotation>,
                        question_input: Option<Entity<InputState>>,
                        question_textarea: Option<Entity<TextareaState>>,
                        is_first: bool,
                        is_last: bool,
                    },
                    ToolGroup {
                        thread_id: String,
                        group_key: String,
                        records: Vec<ToolCallRecord>,
                        expanded: bool,
                        search_target_item_id: Option<String>,
                        is_first: bool,
                        is_last: bool,
                    },
                }

                // Read lightweight snapshot data first so we never nest `read` + `update` on `shell_entity`.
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
                    let is_first = ix == 0;
                    let is_last = ix + 1 == total_rows;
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
                                } => resolve_assistant_annotation_context(
                                    &active_thread.transcript,
                                    id,
                                )
                                .to_vec(),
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
                            RowRenderSnapshot::Single {
                                thread_id: active_thread.id.clone(),
                                item: Box::new(item.clone()),
                                paired_peers: shell_ref.store().paired_peers.clone(),
                                focused_interaction_id: shell_ref
                                    .store()
                                    .focused_interaction_id
                                    .clone(),
                                is_search_target,
                                remote_host_label,
                                copied_key: shell_ref.copied_feedback_key().map(str::to_string),
                                anchor_annotations,
                                question_input,
                                question_textarea,
                                is_first,
                                is_last,
                            }
                        }
                        TranscriptDisplayRow::ToolGroup { group_key, range } => {
                            let Some(slice) = active_thread.transcript.get(range) else {
                                return div().into_any_element();
                            };
                            let records: Vec<ToolCallRecord> = slice
                                .iter()
                                .filter_map(|item| match item {
                                    TranscriptItem::ToolCall(rec) => Some(rec.clone()),
                                    _ => None,
                                })
                                .collect();
                            if records.is_empty() {
                                return div().into_any_element();
                            }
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
                                expanded,
                                search_target_item_id,
                                is_first,
                                is_last,
                            }
                        }
                    }
                };

                match row_snapshot {
                    RowRenderSnapshot::ToolGroup {
                        thread_id,
                        group_key,
                        records,
                        expanded,
                        search_target_item_id,
                        is_first,
                        is_last,
                    } => {
                        let top_pad = if is_first { px(18.) } else { px(0.) };
                        let bottom_pad = if is_last { px(24.) } else { px(16.) };
                        div()
                            .w_full()
                            .px(px(26.))
                            .pt(top_pad)
                            .pb(bottom_pad)
                            .flex()
                            .justify_center()
                            .child(
                                div().w_full().max_w(px(760.)).child(
                                    render_tool_call_group_card(
                                        &theme,
                                        &thread_id,
                                        &group_key,
                                        &records,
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
                        item,
                        paired_peers,
                        focused_interaction_id,
                        is_search_target,
                        remote_host_label,
                        copied_key,
                        anchor_annotations,
                        question_input,
                        question_textarea,
                        is_first,
                        is_last,
                    } => {
                        // Lazily obtain / sync `Entity<TextViewState>` and bounded thumbnails for User messages.
                        let (text_view_state, referenced_anchor_indices, user_image_thumbs) =
                            match item.as_ref() {
                                TranscriptItem::UserMessage {
                                    id,
                                    content,
                                    images,
                                    ..
                                } => {
                                    let (tv, thumbs) = shell_entity.update(cx, |this, cx| {
                                        let tv = if !content.is_empty() {
                                            Some(this.ensure_message_text_view(
                                                &thread_id, id, content, false, 0, cx,
                                            ))
                                        } else {
                                            None
                                        };
                                        let thumbs: Vec<Option<Arc<Image>>> = images
                                            .iter()
                                            .map(|att| this.ensure_thread_thumbnail(att))
                                            .collect();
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
                            &item,
                            &paired_peers,
                            focused_interaction_id.as_deref(),
                            is_search_target,
                            remote_host_label.as_deref(),
                            copied_key.as_deref(),
                            text_view_state,
                            &user_image_thumbs,
                            &anchor_annotations,
                            &referenced_anchor_indices,
                            question_input,
                            question_textarea,
                            approve_sweep,
                            is_first,
                            is_last,
                            list_shell.clone(),
                        )
                    }
                }
            })
            .flex_1()
            .min_h(px(0.))
            .w_full(),
        )
        // Slim turn status strip above the composer dock (keeps ListState 1:1 with transcript items)
        .when(running_summary.is_some() || completed_label.is_some(), |col| {
            col.child(
                div()
                    .px(px(26.))
                    .pt(px(4.))
                    .pb(px(2.))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(760.))
                            .when_some(running_summary.clone(), |strip, action| {
                                strip.child(render_running_footer(theme, &action))
                            })
                            .when_some(completed_label.clone(), |strip, label| {
                                strip.child(render_completed_footer(theme, &label))
                            }),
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
        // Floating "回到底部" button directly above the composer dock when scrolled off tail
        .when(show_jump_to_bottom, |container| {
            container.child(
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
                                    .child("回到底部"),
                            ),
                    ),
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_virtual_transcript_row(
    theme: &GpuiTheme,
    thread_id: &str,
    item: &TranscriptItem,
    paired_peers: &[PairedPeerRecord],
    focused_interaction_id: Option<&str>,
    is_search_target: bool,
    remote_host_label: Option<&str>,
    copied_key: Option<&str>,
    text_view_state: Option<Entity<TextViewState>>,
    user_image_thumbs: &[Option<Arc<Image>>],
    anchor_annotations: &[DraftAnnotation],
    referenced_anchor_indices: &[usize],
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    approve_sweep: Option<f32>,
    is_first: bool,
    is_last: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    let top_pad = if is_first { px(18.) } else { px(0.) };
    let bottom_pad = if is_last { px(24.) } else { px(16.) };

    div()
        .w_full()
        .px(px(26.))
        .pt(top_pad)
        .pb(bottom_pad)
        .flex()
        .justify_center()
        .child(
            div()
                .w_full()
                .max_w(px(760.))
                .child(render_transcript_item(
                    theme,
                    thread_id,
                    item,
                    paired_peers,
                    focused_interaction_id,
                    is_search_target,
                    remote_host_label,
                    copied_key,
                    text_view_state,
                    user_image_thumbs,
                    anchor_annotations,
                    referenced_anchor_indices,
                    question_input,
                    question_textarea,
                    approve_sweep,
                    shell,
                )),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_transcript_item(
    theme: &GpuiTheme,
    thread_id: &str,
    item: &TranscriptItem,
    paired_peers: &[PairedPeerRecord],
    focused_interaction_id: Option<&str>,
    is_search_target: bool,
    remote_host_label: Option<&str>,
    copied_key: Option<&str>,
    text_view_state: Option<Entity<TextViewState>>,
    user_image_thumbs: &[Option<Arc<Image>>],
    anchor_annotations: &[DraftAnnotation],
    referenced_anchor_indices: &[usize],
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    approve_sweep: Option<f32>,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    match item {
        TranscriptItem::UserMessage {
            id,
            content,
            timestamp,
            references,
            annotations,
            images,
        } => render_user_message(
            theme,
            thread_id,
            id,
            content,
            timestamp,
            references,
            annotations,
            images,
            user_image_thumbs,
            paired_peers,
            text_view_state,
            is_search_target,
            remote_host_label.is_none(),
            copied_key,
            shell,
        )
        .into_any_element(),
        TranscriptItem::AssistantMessage {
            id,
            content,
            timestamp,
            is_streaming,
            ..
        } => render_assistant_message(
            theme,
            thread_id,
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
            render_tool_call_card(theme, thread_id, record, shell).into_any_element()
        }
        TranscriptItem::Interaction { card, .. } => {
            let is_focused = focused_interaction_id == Some(card.id.as_str());
            render_interaction_card(
                theme,
                thread_id,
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
            content, timestamp, ..
        } => render_system_notice(theme, content, timestamp).into_any_element(),
    }
}

fn render_system_notice(theme: &GpuiTheme, content: &str, timestamp: &str) -> impl IntoElement {
    div()
        .w_full()
        .px(px(12.))
        .py(px(8.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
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
                .flex_row()
                .items_center()
                .gap(px(7.))
                .child(
                    svg()
                        .path(IconName::CircleAlert.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text_muted)
                        .child(content.to_string()),
                ),
        )
        .child(
            div()
                .font_features(theme.tabular_nums())
                .text_size(px(10.5))
                .text_color(theme.text_faint)
                .flex_shrink_0()
                .child(timestamp.to_string()),
        )
}

/// Renders one ultra-faint 1px `+` precision crosshair mark strictly in a corner of the empty-state canvas (`V4-05`).
fn render_empty_corner_crosshair(
    theme: &GpuiTheme,
    top: bool,
    left: bool,
) -> impl IntoElement {
    let color = theme.line.opacity(0.85);
    let mut anchor = div()
        .absolute()
        .w(px(9.))
        .h(px(9.));
    anchor = if top {
        anchor.top(px(14.))
    } else {
        anchor.bottom(px(14.))
    };
    anchor = if left {
        anchor.left(px(14.))
    } else {
        anchor.right(px(14.))
    };

    anchor
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(4.))
                .w(px(9.))
                .h(px(1.))
                .bg(color),
        )
        .child(
            div()
                .absolute()
                .left(px(4.))
                .top(px(0.))
                .w(px(1.))
                .h(px(9.))
                .bg(color),
        )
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
    paired_peers: &[PairedPeerRecord],
    text_view_state: Option<Entity<TextViewState>>,
    is_search_target: bool,
    allow_fork: bool,
    copied_key: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let feedback_key = format!("msg:{item_id}");
    let copied = copied_key == Some(feedback_key.as_str());

    div()
        .w_full()
        .flex()
        .flex_row()
        .justify_end()
        .child(
            div()
                .max_w(px(580.))
                .px(px(14.))
                .py(px(10.))
                .rounded(theme.r_shell)
                .bg(if is_search_target {
                    theme.caution.opacity(0.09)
                } else {
                    theme.raised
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
                .when(!references.is_empty(), |bubble| {
                    bubble.child(render_readonly_reference_chips(
                        theme,
                        item_id,
                        references,
                        paired_peers,
                    ))
                })
                .when(!annotations.is_empty(), |bubble| {
                    bubble.child(render_readonly_user_annotations(
                        theme,
                        item_id,
                        annotations,
                        shell.clone(),
                    ))
                })
                .when(!images.is_empty(), |bubble| {
                    bubble.child(render_user_message_images(
                        theme,
                        item_id,
                        images,
                        image_thumbs,
                    ))
                })
                .when_some(text_view_state, |bubble, tv_state| {
                    bubble.child(
                        div()
                            .w_full()
                            .text_size(px(theme.typo.ui_size))
                            .line_height(px(theme.typo.ui_line_height))
                            .text_color(theme.text)
                            .child(
                                TextView::new(&tv_state)
                                    .selectable(true)
                                    .scrollable(false)
                                    .style(theme.markdown_text_view_style()),
                            ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .font_features(theme.tabular_nums())
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(timestamp.to_string()),
                        )
                        .child(render_message_copy_button(
                            theme,
                            item_id,
                            feedback_key,
                            content.to_string(),
                            copied,
                            shell.clone(),
                        ))
                        .when(allow_fork, |row| {
                            row.child(render_message_fork_button(
                                theme,
                                thread_id,
                                item_id,
                                shell.clone(),
                            ))
                        }),
                ),
        )
}

fn render_user_message_images(
    theme: &GpuiTheme,
    item_id: &str,
    images: &[workbench_core::model::ImageAttachment],
    image_thumbs: &[Option<Arc<Image>>],
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("user-msg-images-{item_id}")))
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(8.))
        .children(images.iter().enumerate().map(|(idx, att)| {
            let thumb = image_thumbs.get(idx).and_then(|o| o.clone());
            let caption = format!("{}×{} · {}", att.width, att.height, att.format_size());
            let name = att.display_name();

            div()
                .id(SharedString::from(format!("user-msg-img-{item_id}-{idx}")))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(match thumb {
                    Some(thumb_img) => div()
                        .w(px(136.))
                        .h(px(96.))
                        .bg(theme.bg)
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(thumb_img)
                                .w(px(136.))
                                .h(px(96.))
                                .object_fit(ObjectFit::Cover),
                        ),
                    None => div()
                        .w(px(136.))
                        .h(px(64.))
                        .px(px(8.))
                        .bg(theme.inset)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(format!("附件缺失 · {name}")),
                        ),
                })
                .child(
                    div()
                        .px(px(6.))
                        .py(px(3.))
                        .max_w(px(136.))
                        .text_size(px(10.))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(caption),
                )
        }))
}

fn render_readonly_user_annotations(
    theme: &GpuiTheme,
    item_id: &str,
    annotations: &[DraftAnnotation],
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("user-msg-anns-{item_id}")))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .children(annotations.iter().enumerate().map(|(idx, ann)| {
            let num = idx + 1;
            let quote = ann.compact_quote(42);
            let note = ann.compact_note(72);
            let ann_clone = ann.clone();
            let shell = shell.clone();
            div()
                .id(SharedString::from(format!(
                    "user-msg-ann-card-{item_id}-{idx}"
                )))
                .px(px(8.))
                .py(px(5.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    GlobalState::suppress_text_selection(cx);
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = shell.update(cx, |this, cx| {
                        this.jump_to_annotation_target(&ann_clone, cx);
                    });
                })
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .min_w(px(0.))
                        .child(
                            div()
                                .px(px(4.))
                                .h(px(15.))
                                .rounded(theme.r_chip)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(9.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child(format!("#{num}")),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(format!("「{quote}」")),
                        ),
                )
                .when(!note.is_empty(), |card| {
                    card.child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .text_color(theme.text)
                            .truncate()
                            .child(note),
                    )
                })
        }))
}

fn render_readonly_reference_chips(
    theme: &GpuiTheme,
    item_id: &str,
    references: &[ThreadReference],
    paired_peers: &[PairedPeerRecord],
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("user-msg-refs-{item_id}")))
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.))
        .children(references.iter().enumerate().map(|(idx, reference)| {
            let short_title = format_reference_chip_title(&reference.title);
            let remote_host_tag = format_reference_host_tag(reference, paired_peers);

            div()
                .id(SharedString::from(format!(
                    "user-msg-ref-chip-{item_id}-{idx}"
                )))
                .h(px(22.))
                .px(px(6.))
                .max_w(px(320.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .when_some(remote_host_tag, |chip, host_tag| {
                    chip.child(
                        div()
                            .px(px(4.))
                            .h(px(15.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text_muted)
                                    .child(host_tag),
                            ),
                    )
                })
                .child(
                    div()
                        .px(px(4.))
                        .h(px(15.))
                        .rounded(theme.r_chip)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(9.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child(reference.harness.label()),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(short_title),
                )
        }))
}

#[allow(clippy::too_many_arguments)]
fn render_assistant_message(
    theme: &GpuiTheme,
    thread_id: &str,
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
    let code_item_id = item_id.to_string();

    div()
        .w_full()
        .when(is_search_target, |el| {
            el.px(px(10.))
                .py(px(8.))
                .rounded(theme.r_md)
                .bg(theme.caution.opacity(0.08))
                .border_1()
                .border_color(theme.search_match_border())
        })
        .flex()
        .flex_col()
        .gap(px(8.))
        // Continuous frameless Markdown rendered via `gpui-component` `TextView` (`V3-11`):
        // supports arbitrary cross-paragraph, cross-list, cross-code-block, and cross-message selection.
        .when_some(text_view_state, |col, tv_state| {
            col.child(
                div()
                    .w_full()
                    .text_size(px(theme.typo.prose_size))
                    .line_height(px(theme.typo.prose_line_height_dip()))
                    .text_color(theme.text)
                    .child(
                        TextView::new(&tv_state)
                            .selectable(true)
                            .scrollable(false)
                            .style(theme.markdown_text_view_style())
                            .code_block_actions(move |block, _window, cx| {
                                let theme = cx.global::<GpuiTheme>();
                                let code_text = block.code().to_string();
                                let fb_key = format!(
                                    "code:{code_item_id}:{}",
                                    code_text.len()
                                );
                                let is_copied = code_shell
                                    .upgrade()
                                    .is_some_and(|sh| sh.read(cx).copied_feedback_key() == Some(fb_key.as_str()));
                                let click_shell = code_shell.clone();
                                div()
                                    .id("btn-tv-copy-code")
                                    .h(px(22.))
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
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(if is_copied {
                                                theme.good_ink
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(if is_copied { "已复制" } else { "复制代码" }),
                                    )
                            })
                            .on_link_click(move |url, _event, _window, cx| {
                                if let Some((assistant_id, anchor_idx)) =
                                    parse_workbench_anchor_url(url.as_ref())
                                {
                                    let aid = assistant_id.to_string();
                                    let _ = link_shell.update(cx, |this, cx| {
                                        this.jump_to_message_annotation_anchor(
                                            &aid, anchor_idx, cx,
                                        );
                                    });
                                } else {
                                    cx.open_url(url.as_ref());
                                }
                            }),
                    ),
            )
        })
        // Subtle action strip under the message: timestamp + streaming indicator + copy + anchor jump pills
        .child(
            div()
                .pt(px(2.))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(10.5))
                        .text_color(theme.text_faint)
                        .child(timestamp.to_string()),
                )
                .when(is_streaming, |row| {
                    row.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(theme.signal_running),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme.signal_running_ink)
                                    .child("流式输出中"),
                            ),
                    )
                })
                .child(render_message_copy_button(
                    theme,
                    item_id,
                    feedback_key,
                    raw_content.to_string(),
                    copied,
                    shell.clone(),
                ))
                .when(!is_streaming && allow_fork, |row| {
                    row.child(render_message_fork_button(
                        theme,
                        thread_id,
                        item_id,
                        shell.clone(),
                    ))
                })
                .when(
                    !is_streaming && !referenced_anchor_indices.is_empty() && !anchor_annotations.is_empty(),
                    |row| {
                        row.child(render_anchor_jump_pills(
                            theme,
                            item_id,
                            referenced_anchor_indices,
                            anchor_annotations,
                            shell,
                        ))
                    },
                ),
        )
}

fn render_message_copy_button(
    theme: &GpuiTheme,
    item_id: &str,
    feedback_key: String,
    payload: String,
    copied: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("btn-copy-msg-{item_id}")))
        .h(px(22.))
        .px(px(7.))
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
                .size(px(11.))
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
        .h(px(22.))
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
                .text_size(px(10.5))
                .text_color(theme.text_faint)
                .child("从此分叉"),
        )
}

fn render_running_footer(theme: &GpuiTheme, action: &str) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .w(px(7.))
                .h(px(7.))
                .rounded_full()
                .bg(theme.signal_running)
                .flex_shrink_0(),
        )
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(format!("工作中… {action}")),
        )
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
    use workbench_core::model::{ToolPayload, ToolStatus, TurnMetrics};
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
            has_older_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
        }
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
        let anchor = ScrollAnchorState::AtBottom;
        state.sync_with_thread(&list_state, &thread);
        assert_eq!(list_state.item_count(), 2);

        let proj1 = build_transcript_display_projection(&thread.transcript);
        // Append second adjacent tool -> row 1 upgrades from Single to ToolGroup("t1", 1..3).
        thread
            .transcript
            .push(make_tool("t2", ToolCategory::Exec, "run_command"));
        state.apply_tail_stream_update(&list_state, &anchor, StreamApplyResult::AppendedNew { index: 2 });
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
        assert!(state.toggle_tool_group(&list_state, "thr-1", "t1", Some(&thread)));
        assert!(state.is_tool_group_expanded("thr-1", "t1"));

        thread
            .transcript
            .push(make_tool("t3", ToolCategory::Edit, "write_file"));
        state.apply_tail_stream_update(&list_state, &anchor, StreamApplyResult::AppendedNew { index: 3 });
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

        // Appending an assistant reply splices strictly at tail without touching earlier rows.
        thread
            .transcript
            .push(TranscriptItem::assistant("a1", "已完成", "10:02", false));
        state.apply_tail_stream_update(&list_state, &anchor, StreamApplyResult::AppendedNew { index: 4 });
        state.sync_with_thread(&list_state, &thread);
        assert_eq!(list_state.item_count(), 3);

        let proj4 = build_transcript_display_projection(&thread.transcript);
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
                old_range: 2..2,
                new_count: 1,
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

        // Expanding the tail group must stop tail-following and bring the group header into view (`P1-2`).
        assert!(state.toggle_tool_group(&list_state, "thr-tail", "t1", Some(&thread)));
        assert!(state.is_tool_group_expanded("thr-tail", "t1"));
        assert!(!list_state.is_following_tail());
        assert_eq!(list_state.logical_scroll_top().item_ix, 1);

        // Collapsing toggles back to folded state cleanly.
        assert!(!state.toggle_tool_group(&list_state, "thr-tail", "t1", Some(&thread)));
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

        // Jump to raw index 2 ("t2") inside collapsed ToolGroup("t1", 1..4).
        let landed = state.scroll_to_transcript_item_in_thread(&list_state, &remote_thread, 2, true);
        assert_eq!(landed, Some(1));
        assert!(state.is_tool_group_expanded("remote-thr-1", "t1"));
        assert!(!state.is_tool_group_expanded("other-thr", "t1"));
        assert!(!list_state.is_following_tail());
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

        // Insert a second tool in the middle (same total display row count = 3, row 1 becomes ToolGroup).
        thread
            .transcript
            .insert(2, make_tool("t2", ToolCategory::Exec, "run_command"));
        state.mark_tail_dirty(&[2], false);

        // `display_row_at` returns the latest view row without mutating `cache.projection` (`P2-1`).
        let (row, total) = state.display_row_at(&thread, 1).expect("fallback row");
        assert_eq!(total, 3);
        assert_eq!(
            row,
            TranscriptDisplayRow::ToolGroup {
                group_key: "t1".to_string(),
                range: 1..3,
            }
        );
        assert!(state.cache.borrow().dirty);
        assert_eq!(
            state.cache.borrow().projection.rows[1],
            TranscriptDisplayRow::Single {
                transcript_index: 1,
            }
        );

        // Subsequent `sync_with_thread` still sees the old mirror and updates cache cleanly.
        state.sync_with_thread(&list_state, &thread);
        assert!(!state.cache.borrow().dirty);
        assert_eq!(list_state.item_count(), 3);
        assert_eq!(
            state.cache.borrow().projection.rows[1],
            TranscriptDisplayRow::ToolGroup {
                group_key: "t1".to_string(),
                range: 1..3,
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

        // Expand initial group ("t2").
        assert!(state.toggle_tool_group(&list_state, "thr-hist", "t2", Some(&thread)));
        assert!(state.is_tool_group_expanded("thr-hist", "t2"));

        // First prepend: [u0, t1] merges with [t2, t3] -> ToolGroup("t1", 1..4).
        let mut page1 = vec![
            TranscriptItem::user("u0", "历史消息", "09:50"),
            make_tool("t1", ToolCategory::Agent, "reasoning"),
        ];
        page1.append(&mut thread.transcript);
        thread.transcript = page1;
        state.apply_history_prepend(&list_state, &mut anchor, &thread, 2, Some(("a1".into(), 0.0)));
        assert_eq!(list_state.item_count(), 3);
        assert!(state.is_tool_group_expanded("thr-hist", "t1"));
        assert!(!state.is_tool_group_expanded("thr-hist", "t2"));

        // User collapses the migrated group ("t1").
        assert!(!state.toggle_tool_group(&list_state, "thr-hist", "t1", Some(&thread)));
        assert!(!state.is_tool_group_expanded("thr-hist", "t1"));

        // Second prepend: [t0] merges at front -> ToolGroup("t0", 1..5); must STAY collapsed (`P2-2`).
        thread
            .transcript
            .insert(1, make_tool("t0", ToolCategory::Read, "read_file"));
        state.apply_history_prepend(&list_state, &mut anchor, &thread, 1, Some(("a1".into(), 0.0)));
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
        let local = make_thread("local-thr", vec![TranscriptItem::user("lu1", "本地消息", "09:00")]);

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

        // Same-length middle row upgrade (Single -> ToolGroup) produces targeted Remeasure.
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
}
