//! Mica navigation tree, compact family rail and cross-host pending requests.

pub mod peer_panel;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gpui::{
    AnyElement, AppContext as _, Context, Easing as SpriteEasing, Entity, Focusable as _, Global,
    HighlightStyle, Image, ImageFormat, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ObjectFit, ParentElement, SharedString, StatefulInteractiveElement, Styled,
    StyledImage as _, StyledText, TimedTransformation, Transformation, Window, div, img,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::delegation::DelegationPhase;
use workbench_core::model::{
    HarnessKind, PeerConnectionStatus, PeerTransportKind, PendingInteractionKind,
    SearchHighlightSpan, SidebarFilter, ThreadReference, ThreadRunState, ThreadSummary,
    TurnMetrics, WorkbenchStore, WorkspaceProject,
};
use workbench_core::peer::RemoteThreadSummary;
use workbench_core::store::WorkspaceThreadCounts;
use workbench_core::theme::{SignalPriority, ThemeMode};

pub use peer_panel::{
    PeerHostGroupState, PeerManagerModalProps, PeerModalFeedback, SidebarHostFilter,
    build_sidebar_host_tabs, filter_remote_threads, format_short_host_tag,
    remote_host_accent_color, render_peer_manager_modal, resolve_sidebar_host_filter,
};
#[cfg(test)]
pub use peer_panel::{
    REMOTE_HOST_PALETTE_LEN, remote_host_color_index, remote_host_color_index_for_peers,
};

use crate::composer::{DraggedThreadRef, ThreadDragPreview};
use crate::layout::WorkbenchShell;
use crate::settings::SettingsSection;
use crate::theme::{
    GpuiTheme, TurnOutcome, local_thread_pref_key, remote_thread_pref_key,
    thread_reference_pref_key,
};

/// Maximum number of pinned pending items shown in the collapsed "需要你" section (`V4-18`).
pub const NEEDS_YOU_PINNED_LIMIT: usize = 3;

/// Explicit pointer travel threshold (in DIP) separating a gentle thread-switch click from
/// an intentional thread drag into the composer (`M4-08`/`M6-06`).
pub const THREAD_DRAG_THRESHOLD_PX: f32 = 6.0;

/// Identifies whether a sidebar thread row press targeted a local thread or a remote host thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarRowPressTarget {
    Local {
        thread_id: String,
        focus_interaction_id: Option<String>,
    },
    Remote {
        host_id: String,
        thread_id: String,
        shared_workspace_id: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct ActiveRowPress {
    target: SidebarRowPressTarget,
    down_x: f32,
    down_y: f32,
    max_distance_px: f32,
    gpui_drag_started: bool,
    dropped: bool,
}

/// Deterministic pointer-gesture classifier guarding sidebar thread rows (local & remote)
/// against accidental active-thread switches when initiating a drag (`M4-08`/`M6-06`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThreadDragThresholdTracker {
    pressed: Option<ActiveRowPress>,
}

impl ThreadDragThresholdTracker {
    pub fn begin_press(
        &mut self,
        thread_id: String,
        focus_interaction_id: Option<String>,
        x: f32,
        y: f32,
    ) {
        self.pressed = Some(ActiveRowPress {
            target: SidebarRowPressTarget::Local {
                thread_id,
                focus_interaction_id,
            },
            down_x: x,
            down_y: y,
            max_distance_px: 0.0,
            gpui_drag_started: false,
            dropped: false,
        });
    }

    pub fn begin_remote_press(
        &mut self,
        host_id: String,
        thread_id: String,
        shared_workspace_id: String,
        x: f32,
        y: f32,
    ) {
        self.pressed = Some(ActiveRowPress {
            target: SidebarRowPressTarget::Remote {
                host_id,
                thread_id,
                shared_workspace_id,
            },
            down_x: x,
            down_y: y,
            max_distance_px: 0.0,
            gpui_drag_started: false,
            dropped: false,
        });
    }

    /// Updates maximum pointer displacement since `MouseDown`, returning `true` once the drag
    /// threshold (`THREAD_DRAG_THRESHOLD_PX`) has been crossed.
    pub fn record_move(&mut self, x: f32, y: f32) -> bool {
        let Some(ref mut press) = self.pressed else {
            return false;
        };
        let dx = x - press.down_x;
        let dy = y - press.down_y;
        let dist = dx.hypot(dy);
        if dist > press.max_distance_px {
            press.max_distance_px = dist;
        }
        press.max_distance_px >= THREAD_DRAG_THRESHOLD_PX
    }

    pub fn mark_gpui_drag_started(&mut self) {
        if let Some(ref mut press) = self.pressed {
            press.gpui_drag_started = true;
        }
    }

    pub fn mark_dropped(&mut self) {
        if let Some(ref mut press) = self.pressed {
            press.dropped = true;
        }
    }

    #[cfg(test)]
    pub fn has_exceeded_threshold(&self) -> bool {
        self.pressed
            .as_ref()
            .is_some_and(|p| p.max_distance_px >= THREAD_DRAG_THRESHOLD_PX)
    }

    /// Returns `true` when `.on_click` on local `thread_id` must be suppressed because the pointer
    /// crossed the drag threshold or entered a drag/drop gesture.
    pub fn should_suppress_click(&self, thread_id: &str) -> bool {
        self.pressed.as_ref().is_some_and(|p| {
            matches!(&p.target, SidebarRowPressTarget::Local { thread_id: tid, .. } if tid == thread_id)
                && (p.max_distance_px >= THREAD_DRAG_THRESHOLD_PX
                    || p.gpui_drag_started
                    || p.dropped)
        })
    }

    /// Returns `true` when `.on_click` on remote `(host_id, thread_id)` must be suppressed.
    pub fn should_suppress_remote_click(&self, host_id: &str, thread_id: &str) -> bool {
        self.pressed.as_ref().is_some_and(|p| {
            matches!(
                &p.target,
                SidebarRowPressTarget::Remote { host_id: h, thread_id: tid, .. }
                    if h == host_id && tid == thread_id
            ) && (p.max_distance_px >= THREAD_DRAG_THRESHOLD_PX
                || p.gpui_drag_started
                || p.dropped)
        })
    }

    /// Clears the in-flight press on `MouseUp`. If GPUI started a drag at its built-in 2px
    /// threshold but the user released cleanly below [`THREAD_DRAG_THRESHOLD_PX`] without
    /// dropping, returns `Some(target)` so a gentle shaky click still activates the row.
    pub fn finish_mouse_up_target(&mut self) -> Option<SidebarRowPressTarget> {
        let press = self.pressed.take()?;
        if press.gpui_drag_started
            && press.max_distance_px < THREAD_DRAG_THRESHOLD_PX
            && !press.dropped
        {
            Some(press.target)
        } else {
            None
        }
    }

    /// Convenience wrapper preserved for existing local thread press tests.
    #[cfg(test)]
    pub fn finish_mouse_up(&mut self) -> Option<(String, Option<String>)> {
        match self.finish_mouse_up_target()? {
            SidebarRowPressTarget::Local {
                thread_id,
                focus_interaction_id,
            } => Some((thread_id, focus_interaction_id)),
            SidebarRowPressTarget::Remote { .. } => None,
        }
    }
}

/// Active right-click context menu state anchored to a sidebar thread row (`M4-07`, `WO-018`, `WO-029`).
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadContextMenuState {
    pub reference: ThreadReference,
    /// Whether the underlying thread record has a non-empty `parent_thread_id` (enables Detach / Reattach).
    pub has_parent_thread: bool,
    /// Unread descendant pref keys beneath this thread, enabling「子会话全部标为已读」(`WO-029`).
    pub unread_descendant_keys: Vec<String>,
    pub x: f32,
    pub y: f32,
}

/// Active centered modal state for renaming a local thread (`WO-007`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameThreadModalState {
    pub thread_id: String,
    pub original_title: String,
}

/// Active secondary confirmation dialog state for archiving a local thread and its descendants (`WO-007`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveThreadConfirmState {
    pub thread_id: String,
    pub title: String,
    pub descendant_count: usize,
}

/// Active right-click context menu state anchored to a sidebar workspace row (`V4-17`).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceContextMenuState {
    pub workspace_id: String,
    pub workspace_name: String,
    pub workspace_path: String,
    pub x: f32,
    pub y: f32,
}

/// One permanent workspace group in the left sidebar tree, preserving 0-thread empty projects (`V4-17`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarWorkspaceGroup<'a> {
    pub workspace: &'a WorkspaceProject,
    pub threads: Vec<&'a ThreadSummary>,
}

/// Returns `true` when a local thread is directly active (pending approval/question or running,
/// including reawakened delegated children and active `agy` background listeners) for the
/// sidebar "仅筛选活跃会话" filter (`WO-106`).
pub fn is_local_thread_active_for_filter(thread: &ThreadSummary, store: &WorkbenchStore) -> bool {
    matches!(
        classify_local_thread_activity(thread, store, &BTreeMap::new()),
        Some(ActiveSessionBadge::PendingApproval | ActiveSessionBadge::Running)
    )
}

/// Returns `true` when a remote thread is directly active (pending approval/question or running,
/// including active delegation phases) for the sidebar "仅筛选活跃会话" filter (`WO-106`).
pub fn is_remote_thread_active_for_filter(remote: &RemoteThreadSummary) -> bool {
    matches!(
        classify_remote_thread_activity(remote, &BTreeMap::new()),
        Some(ActiveSessionBadge::PendingApproval | ActiveSessionBadge::Running)
    )
}

/// Retains threads that are directly active (and match search directly or via an ancestor)
/// together with every ancestor along their `parent_thread_id` chain up to the root (`WO-106`).
///
/// Cycle-safe against malformed `parent_thread_id` links and preserves original slice order.
fn retain_active_threads_with_ancestors<'a, T, IdFn, ParentFn, ActiveFn, SearchFn>(
    threads: &[&'a T],
    id_of: IdFn,
    parent_of: ParentFn,
    is_active: ActiveFn,
    matches_search: SearchFn,
) -> Vec<&'a T>
where
    IdFn: Fn(&'a T) -> &'a str,
    ParentFn: Fn(&'a T) -> Option<&'a str>,
    ActiveFn: Fn(&'a T) -> bool,
    SearchFn: Fn(&'a T) -> bool,
{
    if threads.is_empty() {
        return Vec::new();
    }
    let by_id: BTreeMap<&'a str, &'a T> = threads.iter().map(|&t| (id_of(t), t)).collect();
    let mut keep_ids: BTreeSet<&'a str> = BTreeSet::new();

    for &thread in threads {
        if !is_active(thread) {
            continue;
        }
        let mut chain: Vec<&'a str> = Vec::new();
        let mut visited: BTreeSet<&'a str> = BTreeSet::new();
        let mut chain_matches_search = false;
        let mut cursor = Some(thread);
        while let Some(node) = cursor {
            let nid = id_of(node);
            if !visited.insert(nid) {
                break;
            }
            if matches_search(node) {
                chain_matches_search = true;
            }
            chain.push(nid);
            cursor = parent_of(node)
                .map(str::trim)
                .filter(|pid| !pid.is_empty() && *pid != nid)
                .and_then(|pid| by_id.get(pid).copied());
        }
        if chain_matches_search {
            keep_ids.extend(chain);
        }
    }

    threads
        .iter()
        .copied()
        .filter(|&t| keep_ids.contains(id_of(t)))
        .collect()
}

/// Collects permanent workspace groups for the left sidebar tree (`V4-17`, `WO-106`).
///
/// Unlike `WorkbenchStore::filtered_workspace_groups`, this preserves 0-thread empty projects
/// whenever no active filter hides them (including SQLite persistence mode where
/// `sqlite_search_result_ids` is `Some(...)` even for empty search queries), matches
/// workspace name/path when searching locally without `inbox_only`, and when `inbox_only`
/// ("仅筛选活跃会话") is active retains running/pending sessions together with their full
/// ancestor chain up to the root.
pub fn sidebar_workspace_groups<'a>(store: &'a WorkbenchStore) -> Vec<SidebarWorkspaceGroup<'a>> {
    let query = store.filter.search_query.trim().to_lowercase();
    let has_query = !query.is_empty();
    let active_only = store.filter.inbox_only;
    let matched_set: Option<BTreeSet<&str>> = store
        .sqlite_search_result_ids
        .as_ref()
        .map(|ids| ids.iter().map(String::as_str).collect());
    let search_only_filter = SidebarFilter {
        search_query: store.filter.search_query.clone(),
        inbox_only: false,
    };

    let mut groups: Vec<SidebarWorkspaceGroup<'a>> = store
        .workspaces
        .iter()
        .filter_map(|workspace| {
            let threads: Vec<&ThreadSummary> = if active_only {
                let ws_threads: Vec<&ThreadSummary> = store
                    .threads
                    .iter()
                    .filter(|t| t.workspace_id == workspace.id)
                    .collect();
                let ws_matches_query = has_query
                    && (workspace.name.to_lowercase().contains(&query)
                        || workspace.path.to_lowercase().contains(&query));
                retain_active_threads_with_ancestors(
                    &ws_threads,
                    |t| t.id.as_str(),
                    |t| t.parent_thread_id.as_deref(),
                    |t| is_local_thread_active_for_filter(t, store),
                    |t| {
                        !has_query
                            || ws_matches_query
                            || matched_set
                                .as_ref()
                                .is_some_and(|set| set.contains(t.id.as_str()))
                            || search_only_filter.matches_thread(t)
                    },
                )
            } else {
                match (store.sqlite_search_result_ids.as_ref(), matched_set.as_ref()) {
                    (Some(matched_ids), Some(set)) => matched_ids
                        .iter()
                        .filter_map(|id| store.threads.iter().find(|t| t.id == *id))
                        .filter(|t| {
                            t.workspace_id == workspace.id && set.contains(t.id.as_str())
                        })
                        .collect(),
                    _ => store
                        .threads
                        .iter()
                        .filter(|t| {
                            t.workspace_id == workspace.id
                                && search_only_filter.matches_thread(t)
                        })
                        .collect(),
                }
            };
            let workspace_matches = has_query
                && !active_only
                && (workspace.name.to_lowercase().contains(&query)
                    || workspace.path.to_lowercase().contains(&query));
            if (!has_query && !active_only) || !threads.is_empty() || workspace_matches {
                Some(SidebarWorkspaceGroup { workspace, threads })
            } else {
                None
            }
        })
        .collect();
    // WO-113: Always pin the built-in「未分类」default workspace to the top of local workspaces.
    groups.sort_by_key(|g| !workbench_core::model::is_uncategorized_workspace_id(&g.workspace.id));
    groups
}

/// Resolves the sidebar workspace header icon (`WO-113`: built-in「未分类」uses `IconName::Inbox`).
pub(crate) fn local_workspace_row_icon(workspace_id: &str, collapsed: bool) -> IconName {
    if workbench_core::model::is_uncategorized_workspace_id(workspace_id) {
        IconName::Inbox
    } else if collapsed {
        IconName::Folder
    } else {
        IconName::FolderOpen
    }
}

/// Source target of a global "需要你" pending item (`V4-18`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NeedsYouSource {
    Local {
        thread_id: String,
        workspace_id: String,
    },
    Remote {
        host_id: String,
        host_display_name: String,
        shared_workspace_id: String,
        thread_id: String,
    },
}

/// Single pending approval or question surfaced in the pinned "需要你" section (`V4-18`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsYouEntry {
    pub interaction_id: String,
    pub kind: PendingInteractionKind,
    pub thread_title: String,
    pub summary: String,
    pub updated_at_ms: i64,
    pub source: NeedsYouSource,
}

/// Paired remote host whose pending count is currently unknown (unsynced / offline / reconnecting).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncertainRemoteHost {
    pub host_id: String,
    pub display_name: String,
    pub status: PeerConnectionStatus,
}

/// Projection for the pinned global "需要你" section (`V4-18`).
///
/// Strictly independent of search query, pagination (`sqlite_search_result_ids`), inbox filter,
/// and workspace/parent collapse state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsYouProjection {
    pub total_count: usize,
    pub visible_items: Vec<NeedsYouEntry>,
    pub has_overflow: bool,
    pub expanded: bool,
    pub uncertain_remote_hosts: Vec<UncertainRemoteHost>,
}

impl NeedsYouProjection {
    pub fn is_hidden(&self) -> bool {
        self.total_count == 0
    }
}

/// Formats a truthful pending-status label for a paired remote host without ever fabricating "0 待处理"
/// when the host has not yet synced, is reconnecting, or is offline (`V4-18`).
pub fn remote_host_pending_truth_label(
    store: &WorkbenchStore,
    peer: &workbench_core::peer::PairedPeerRecord,
) -> Option<String> {
    if peer.revoked {
        return None;
    }
    let status = store.peer_connection_status(peer);
    let host_state = store.remote_host_states.get(&peer.host_id);
    if status != PeerConnectionStatus::Online
        || host_state.is_none()
        || host_state.is_some_and(|s| s.last_error.is_some())
    {
        return Some(match status {
            PeerConnectionStatus::Idle => "未同步 · 待处理未知".to_string(),
            PeerConnectionStatus::Reconnecting => "重连中 · 待处理未知".to_string(),
            PeerConnectionStatus::Offline => "离线 · 待处理未知".to_string(),
            PeerConnectionStatus::Online => "同步异常 · 待处理未知".to_string(),
            PeerConnectionStatus::Revoked => return None,
        });
    }
    let count = host_state.map_or(0, |s| s.pending_interactions.len());
    if count > 0 {
        Some(format!("{count} 待处理"))
    } else {
        None
    }
}

/// Builds the global "需要你" projection across all local threads and non-revoked remote hosts (`V4-18`).
pub fn build_needs_you_projection(store: &WorkbenchStore, expanded: bool) -> NeedsYouProjection {
    let mut entries: Vec<NeedsYouEntry> = Vec::new();

    for thread in &store.threads {
        for pending in &thread.pending_interactions {
            entries.push(NeedsYouEntry {
                interaction_id: pending.id.clone(),
                kind: pending.kind,
                thread_title: thread.title.clone(),
                summary: pending.summary.clone(),
                updated_at_ms: thread.updated_at_ms,
                source: NeedsYouSource::Local {
                    thread_id: thread.id.clone(),
                    workspace_id: thread.workspace_id.clone(),
                },
            });
        }
    }

    for (host_id, st) in &store.remote_host_states {
        let is_revoked = store
            .paired_peers
            .iter()
            .find(|p| p.host_id == *host_id)
            .is_some_and(|p| p.revoked);
        if is_revoked {
            continue;
        }
        let host_display_name = store.peer_display_name(host_id);
        for item in &st.pending_interactions {
            entries.push(NeedsYouEntry {
                interaction_id: item.interaction_id.clone(),
                kind: item.kind,
                thread_title: item.thread_title.clone(),
                summary: item.summary.clone(),
                updated_at_ms: item.updated_at_ms,
                source: NeedsYouSource::Remote {
                    host_id: item.host_id.clone(),
                    host_display_name: host_display_name.clone(),
                    shared_workspace_id: item.shared_workspace_id.clone(),
                    thread_id: item.thread_id.clone(),
                },
            });
        }
    }

    entries.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.interaction_id.cmp(&b.interaction_id))
    });

    let total_count = entries.len();
    let has_overflow = total_count > NEEDS_YOU_PINNED_LIMIT;
    let visible_items = if expanded || !has_overflow {
        entries
    } else {
        entries.into_iter().take(NEEDS_YOU_PINNED_LIMIT).collect()
    };

    let uncertain_remote_hosts = store
        .paired_peers
        .iter()
        .filter(|peer| !peer.revoked)
        .filter_map(|peer| {
            let status = store.peer_connection_status(peer);
            let host_state = store.remote_host_states.get(&peer.host_id);
            let uncertain = status != PeerConnectionStatus::Online
                || host_state.is_none()
                || host_state.is_some_and(|s| s.last_error.is_some());
            uncertain.then(|| UncertainRemoteHost {
                host_id: peer.host_id.clone(),
                display_name: peer.display_name.clone(),
                status,
            })
        })
        .collect();

    NeedsYouProjection {
        total_count,
        visible_items,
        has_overflow,
        expanded,
        uncertain_remote_hosts,
    }
}

/// Maximum tree depth rendered with full dedicated guide columns (`1=child`, `2=grandchild`,
/// `3=great-grandchild`). Deeper nodes (`depth >= 4`) keep a capped indent and render an explicit
/// `L{depth}` badge so titles stay readable in compact sidebars (`WO-004`).
pub const TREE_MAX_FULL_DEPTH: usize = 3;
const TREE_LANE_START_X: f32 = 15.0;
const TREE_LANE_STEP_PX: f32 = 16.0;
const TREE_BRANCH_ARM_PX: f32 = 8.0;
const TREE_DEEP_BRANCH_X: f32 = 63.0;
const TREE_DEEP_INDENT_PX: f32 = 64.0;

/// Fixed horizontal geometry constants for sidebar descendant rows (`depth >= 1`) (`WO-097`).
///
/// Every descendant row reserves a fixed chevron slot so sibling parents and leaf rows align their
/// harness icons (`icon_x`) and titles (`title_x`) on the exact same vertical columns, while each
/// nested generation steps strictly right by `DESCENDANT_INDENT_STEP_PX` up to `TREE_MAX_FULL_DEPTH`.
pub const DESCENDANT_ROW_PL_PX: f32 = 4.0;
pub const DESCENDANT_CHEVRON_SLOT_PX: f32 = 14.0;
pub const DESCENDANT_ROW_GAP_PX: f32 = 4.0;
pub const DESCENDANT_ICON_SIZE_PX: f32 = 12.0;
pub const DESCENDANT_INDENT_STEP_PX: f32 = 18.0;

/// Fixed horizontal chevron gutter reserved on every L2 primary/standalone session row (`WO-056` / `WO-062`),
/// ensuring engine icons across both row types align on the exact same vertical column (`x = 26px`).
pub const SIDEBAR_L2_CHEVRON_GUTTER_PX: f32 = 16.0;

/// Maximum number of recent child sessions shown by default before smart-folding the calm tail (`WO-056` / `WO-062`).
pub const SIDEBAR_RECENT_CHILDREN_LIMIT: usize = 5;

/// Per-parent expanded-all memory for smart-folded long child session lists (`WO-056` / `WO-062`).
/// Stored as a GPUI [`Global`] keyed by stable parent pref key (`local:<id>` / `remote:<host>:<id>`).
#[derive(Debug, Default)]
struct SidebarExpandedChildren {
    expanded_parents: BTreeSet<String>,
}

impl Global for SidebarExpandedChildren {}

fn is_parent_children_expanded(parent_key: &str, cx: &Context<WorkbenchShell>) -> bool {
    cx.try_global::<SidebarExpandedChildren>()
        .is_some_and(|state| state.expanded_parents.contains(parent_key))
}

fn toggle_parent_children_expanded(parent_key: String, cx: &mut Context<WorkbenchShell>) {
    let state = cx.default_global::<SidebarExpandedChildren>();
    if !state.expanded_parents.remove(&parent_key) {
        state.expanded_parents.insert(parent_key);
    }
    cx.notify();
}

/// Strips residual Markdown bold delimiters (`**`) from a sidebar session title for cleaner scanning (`WO-056` / `WO-062`).
pub fn strip_sidebar_markdown_bold(title: &str) -> String {
    title.replace("**", "")
}

/// Strips residual Markdown bold delimiters (`**`) while remapping UTF-8 byte highlight spans cleanly (`WO-056` / `WO-062`).
pub fn strip_sidebar_markdown_bold_with_highlights(
    text: &str,
    highlights: &[SearchHighlightSpan],
) -> (String, Vec<SearchHighlightSpan>) {
    if !text.contains("**") {
        return (text.to_string(), highlights.to_vec());
    }
    let bytes = text.as_bytes();
    let mut byte_map = vec![0usize; bytes.len() + 1];
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'*' {
            let cur = out.len();
            byte_map[i] = cur;
            byte_map[i + 1] = cur;
            i += 2;
        } else {
            let ch = text[i..]
                .chars()
                .next()
                .expect("valid utf-8 char boundary while stripping markdown bold");
            let ch_len = ch.len_utf8();
            let start_out = out.len();
            out.push(ch);
            for offset in 0..ch_len {
                byte_map[i + offset] = start_out;
            }
            i += ch_len;
        }
    }
    byte_map[bytes.len()] = out.len();

    let mapped = highlights
        .iter()
        .filter_map(|span| {
            if span.start >= span.end
                || span.end > text.len()
                || !text.is_char_boundary(span.start)
                || !text.is_char_boundary(span.end)
            {
                return None;
            }
            let new_start = byte_map[span.start];
            let new_end = byte_map[span.end];
            (new_start < new_end).then_some(SearchHighlightSpan {
                start: new_start,
                end: new_end,
            })
        })
        .collect();

    (out, mapped)
}

/// Default number of root session families shown per local workspace before folding (`WO-112`).
pub const WORKSPACE_DEFAULT_VISIBLE_ROOTS: usize = 5;

/// Projection slice describing which root families in one local workspace are visible
/// and whether an inline "加载更多 / 收起" footer row should be rendered (`WO-112`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceVisibleRootsSlice {
    /// Indices into the workspace's `families` slice to render, preserving original sort order.
    pub visible_indices: Vec<usize>,
    /// True total non-pinned root sessions in this workspace (in-memory + unloaded SQLite rows).
    pub workspace_total_roots: usize,
    /// Number of root sessions currently hidden (`workspace_total_roots.saturating_sub(visible_roots)`).
    pub hidden_count: usize,
    /// True when the workspace is manually expanded and can collapse back to
    /// [`WORKSPACE_DEFAULT_VISIBLE_ROOTS`].
    pub can_collapse: bool,
}

/// Computes how many active non-pinned root sessions for a local workspace still reside only in
/// SQLite (`db_root_total - loaded_roots_in_ws`), saturating cleanly at `0` (`WO-112`).
pub fn compute_unloaded_workspace_roots(
    loaded_normal_roots: usize,
    pinned_root_count: usize,
    db_root_total: Option<usize>,
) -> usize {
    let Some(db_total) = db_root_total else {
        return 0;
    };
    let loaded_total = loaded_normal_roots.saturating_add(pinned_root_count);
    db_total.saturating_sub(loaded_total)
}

/// Selects visible root family indices for a local workspace under the per-workspace pagination
/// policy (`WO-112`):
///
/// - When `bypass_truncation` is `true` (active search query or「仅筛选活跃会话」), all loaded
///   matches are shown with zero truncation and no fold/collapse row.
/// - When `expanded_all` is `false`, shows the first [`WORKSPACE_DEFAULT_VISIBLE_ROOTS`] (5)
///   root families plus any protected root ranked later (currently selected, running, or pending
///   approval) and reports `hidden_count = workspace_total_roots.saturating_sub(visible_roots)`.
/// - When `expanded_all` is `true`, shows all loaded root families and sets `can_collapse = true`
///   whenever `workspace_total_roots > WORKSPACE_DEFAULT_VISIBLE_ROOTS` and all roots are loaded.
pub fn select_visible_workspace_roots(
    protected_roots: &[bool],
    unloaded_sqlite_roots: usize,
    expanded_all: bool,
    bypass_truncation: bool,
) -> WorkspaceVisibleRootsSlice {
    if bypass_truncation {
        return WorkspaceVisibleRootsSlice {
            visible_indices: (0..protected_roots.len()).collect(),
            workspace_total_roots: protected_roots.len(),
            hidden_count: 0,
            can_collapse: false,
        };
    }

    let workspace_total_roots = protected_roots.len().saturating_add(unloaded_sqlite_roots);
    if expanded_all {
        let visible_indices: Vec<usize> = (0..protected_roots.len()).collect();
        let hidden_count = workspace_total_roots.saturating_sub(visible_indices.len());
        return WorkspaceVisibleRootsSlice {
            visible_indices,
            workspace_total_roots,
            hidden_count,
            can_collapse: hidden_count == 0
                && workspace_total_roots > WORKSPACE_DEFAULT_VISIBLE_ROOTS,
        };
    }

    let mut visible_indices = Vec::with_capacity(
        protected_roots
            .len()
            .min(WORKSPACE_DEFAULT_VISIBLE_ROOTS + 2),
    );
    for (idx, &is_protected) in protected_roots.iter().enumerate() {
        if idx < WORKSPACE_DEFAULT_VISIBLE_ROOTS || is_protected {
            visible_indices.push(idx);
        }
    }
    let hidden_count = workspace_total_roots.saturating_sub(visible_indices.len());
    WorkspaceVisibleRootsSlice {
        visible_indices,
        workspace_total_roots,
        hidden_count,
        can_collapse: false,
    }
}

/// Returns `true` when a local workspace root family must stay visible even if ranked past
/// [`WORKSPACE_DEFAULT_VISIBLE_ROOTS`]: currently selected (root or any descendant) or carrying
/// a running / pending-approval signal (`WO-112`).
pub fn is_local_family_protected(
    entry: &SidebarLocalFamilyEntry<'_>,
    store: &WorkbenchStore,
) -> bool {
    let root_id = entry.family.root.thread.id.as_str();
    let is_selected = store.active_remote_thread.is_none()
        && store.active_thread_id.as_deref().is_some_and(|active_id| {
            if active_id == root_id
                || entry
                    .family
                    .descendants
                    .iter()
                    .any(|d| d.thread.id == active_id)
            {
                return true;
            }
            let mut cursor = store.threads.iter().find(|t| t.id == active_id);
            let mut hops = 0usize;
            while let Some(node) = cursor {
                if node.id == root_id {
                    return true;
                }
                hops += 1;
                if hops > 32 {
                    break;
                }
                cursor = node
                    .parent_thread_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|pid| !pid.is_empty() && *pid != node.id.as_str())
                    .and_then(|pid| store.threads.iter().find(|t| t.id == pid));
            }
            false
        });
    let is_running_or_pending = matches!(
        entry.activity,
        Some(ActiveSessionBadge::PendingApproval | ActiveSessionBadge::Running)
    ) || is_local_thread_active_for_filter(entry.family.root.thread, store);
    is_selected || is_running_or_pending
}

/// Projection result for smart-folding long L3 child session lists (`WO-056` / `WO-062`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleChildSlice {
    /// Indices into the family's `descendants` slice to render.
    pub visible_indices: Vec<usize>,
    /// Number of descendant rows currently folded into the trailing "展开其余 N 条" row.
    pub hidden_count: usize,
    /// True when the list is manually expanded and collapsing would hide at least one calm row.
    pub can_collapse: bool,
}

/// Selects visible child indices under the smart-folding policy (`WO-056` / `WO-062`):
///
/// - Each element of `nodes` is `(depth, is_protected)` in pre-order DFS traversal.
/// - Descendants are grouped into direct-child branches (each `depth <= 1` node plus its nested subtree).
/// - When `expanded_all` is false and there are more than [`SIDEBAR_RECENT_CHILDREN_LIMIT`] (5) branches,
///   the 5 most recent branches stay visible and ANY branch containing a running, pending, unread, or
///   selected child is **never** folded.
pub fn select_visible_children(nodes: &[(usize, bool)], expanded_all: bool) -> VisibleChildSlice {
    if nodes.is_empty() {
        return VisibleChildSlice {
            visible_indices: Vec::new(),
            hidden_count: 0,
            can_collapse: false,
        };
    }

    let mut branches: Vec<std::ops::Range<usize>> = Vec::new();
    let mut branch_start = 0usize;
    for (idx, &(depth, _)) in nodes.iter().enumerate().skip(1) {
        if depth <= 1 {
            branches.push(branch_start..idx);
            branch_start = idx;
        }
    }
    branches.push(branch_start..nodes.len());

    let mut folded_visible: Vec<usize> = Vec::with_capacity(nodes.len());
    let mut would_hide_count = 0usize;
    for (branch_idx, range) in branches.into_iter().enumerate() {
        let protected = range.clone().any(|idx| nodes[idx].1);
        if branch_idx < SIDEBAR_RECENT_CHILDREN_LIMIT || protected {
            folded_visible.extend(range);
        } else {
            would_hide_count += range.len();
        }
    }

    if expanded_all || would_hide_count == 0 {
        VisibleChildSlice {
            visible_indices: (0..nodes.len()).collect(),
            hidden_count: 0,
            can_collapse: expanded_all && would_hide_count > 0,
        }
    } else {
        VisibleChildSlice {
            visible_indices: folded_visible,
            hidden_count: would_hide_count,
            can_collapse: false,
        }
    }
}

fn is_local_child_protected(
    thread: &ThreadSummary,
    store: &WorkbenchStore,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    is_selected: bool,
) -> bool {
    is_selected || classify_local_thread_activity(thread, store, unread_threads).is_some()
}

fn is_remote_child_protected(
    remote: &RemoteThreadSummary,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    is_selected: bool,
) -> bool {
    let pref_key = remote_thread_pref_key(&remote.host_id, &remote.thread_id);
    is_selected
        || remote.pending_interaction_count > 0
        || remote.state == ThreadRunState::NeedsAttention
        || remote.state.is_running()
        || matches!(
            remote.delegation_phase,
            Some(
                DelegationPhase::Registered
                    | DelegationPhase::Dispatching
                    | DelegationPhase::Accepted
            )
        )
        || unread_threads.contains_key(&pref_key)
        || classify_remote_thread_activity(remote, unread_threads).is_some()
}

/// Mutually-exclusive progress bucket used to aggregate descendant status counts (`WO-020`, `WO-026`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescendantProgressBucket {
    Pending,
    Running,
    Failed,
    Completed,
    Idle,
}

fn delegation_blocks_running(phase: DelegationPhase) -> bool {
    phase.is_terminal() || phase == DelegationPhase::UnknownDispatch
}

// A stale local Running snapshot must not override a settled or interrupted delegation.
fn local_sidebar_state(thread: &ThreadSummary) -> &ThreadRunState {
    if thread.state.is_running()
        && thread
            .delegation_phase
            .is_some_and(delegation_blocks_running)
    {
        return &ThreadRunState::Idle;
    }
    &thread.state
}

fn local_thread_is_running(thread: &ThreadSummary, store: &WorkbenchStore) -> bool {
    match thread.delegation_phase {
        Some(_) => local_tree_status(thread) == Some(TreeStatus::Running),
        None => {
            thread.state.is_running()
                || store
                    .agy_background_statuses
                    .get(&thread.id)
                    .is_some_and(|st| st.is_listening())
        }
    }
}

/// Classifies one descendant thread into a mutually-exclusive progress bucket (`WO-026`).
///
/// Priority order: `Pending` > `Running` > `Failed` > `Completed` > `Idle`.
pub fn classify_descendant_progress(thread: &ThreadSummary) -> DescendantProgressBucket {
    if thread.has_pending_interactions() || thread.state == ThreadRunState::NeedsAttention {
        DescendantProgressBucket::Pending
    } else if local_sidebar_state(thread).is_running() {
        DescendantProgressBucket::Running
    } else if thread.delegation_phase == Some(DelegationPhase::Failed) {
        DescendantProgressBucket::Failed
    } else if thread.state == ThreadRunState::Completed
        || thread.delegation_phase == Some(DelegationPhase::Succeeded)
    {
        DescendantProgressBucket::Completed
    } else {
        DescendantProgressBucket::Idle
    }
}

/// Responsive density tier for the Scheme A collapsed parent child-count chip (`WO-026` §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChipTier {
    /// Sidebar width `>= 300 DIP`: shows up to 2 active signal buckets side-by-side (`◆1 ●2 /5`).
    Full,
    /// Sidebar width `240..300 DIP` (default 256 / 288): top-priority single bucket (`●2/5`, idle `≋5`).
    Single,
    /// Sidebar width `< 240 DIP`: count-only compact chip (`●2`, idle `5`) protecting title legibility.
    Minimal,
}

/// Maps sidebar width in DIP to the Scheme A chip density tier without text measurement (`WO-026`).
pub(crate) fn parent_chip_tier(sidebar_width: f32) -> ChipTier {
    if sidebar_width >= 300.0 {
        ChipTier::Full
    } else if sidebar_width >= 240.0 {
        ChipTier::Single
    } else {
        ChipTier::Minimal
    }
}

/// Highest-priority signal bucket displayed by [`ParentChipModel`] (`WO-026` §4.2).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentChipPrimary {
    Pending,
    Running,
    Failed,
    Idle,
}

/// Structured model for the descendant count capsule shared by sidebar rows
/// and top session tabs (`WO-026` §4.2, `WO-029` §5.6, `WO-098`).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParentChipModel {
    pub pending: usize,
    pub running: usize,
    pub failed: usize,
    pub total: usize,
    pub unread: usize,
    pub failed_unread: usize,
    pub tier: ChipTier,
}

impl ParentChipModel {
    pub fn from_counts(
        pending: usize,
        running: usize,
        failed: usize,
        total: usize,
        unread: usize,
        failed_unread: usize,
        tier: ChipTier,
    ) -> Option<Self> {
        if total == 0 {
            return None;
        }
        Some(Self {
            pending,
            running,
            failed,
            total,
            unread,
            failed_unread,
            tier,
        })
    }

    pub fn from_local_node(node: &SidebarTreeNode<'_>, sidebar_width: f32) -> Option<Self> {
        if node.child_count == 0 {
            return None;
        }
        Self::from_counts(
            node.pending_descendant_count,
            node.running_descendant_count,
            node.failed_descendant_count,
            node.descendant_count.max(node.child_count),
            node.unread_descendant_count,
            node.failed_unread_descendant_count,
            parent_chip_tier(sidebar_width),
        )
    }

    pub fn from_remote_node(node: &SidebarRemoteTreeNode<'_>, sidebar_width: f32) -> Option<Self> {
        if node.child_count == 0 {
            return None;
        }
        Self::from_counts(
            node.pending_descendant_count,
            node.running_descendant_count,
            node.failed_descendant_count,
            node.descendant_count.max(node.child_count),
            node.unread_descendant_count,
            node.failed_unread_descendant_count,
            parent_chip_tier(sidebar_width),
        )
    }

    pub const fn read_count(self) -> usize {
        self.total.saturating_sub(self.unread)
    }

    pub const fn format_unread_read_counts(self) -> (usize, usize) {
        (self.unread, self.read_count())
    }

    #[allow(dead_code)]
    pub const fn primary(self) -> ParentChipPrimary {
        if self.pending > 0 {
            ParentChipPrimary::Pending
        } else if self.running > 0 {
            ParentChipPrimary::Running
        } else if self.failed > 0 {
            ParentChipPrimary::Failed
        } else {
            ParentChipPrimary::Idle
        }
    }
}

/// Renders the shared `{unread}/{read}` descendant count capsule (`WO-098`)
/// used by both top session tabs (`session_tabs.rs`) and collapsed sidebar parent rows.
pub(crate) fn render_parent_child_chip(
    theme: &GpuiTheme,
    model: &ParentChipModel,
    with_chevron: bool,
    dropdown_open: bool,
    _badge_ring: gpui::Hsla,
    offline: bool,
) -> AnyElement {
    let (unread, read) = model.format_unread_read_counts();
    let is_dark = theme.mode == ThemeMode::Dark;
    let has_unread = !offline && unread > 0;
    let bg = if !has_unread {
        None
    } else if model.failed_unread > 0 {
        Some(theme.signal(SignalPriority::Error).bg)
    } else {
        Some(v7_blue_tint(theme.mode).opacity(if is_dark { 0.16 } else { 0.12 }))
    };
    let faint = if offline {
        theme.text_ghost
    } else {
        theme.text_faint
    };
    let unread_ink = if offline {
        theme.text_ghost
    } else if unread > 0 {
        if model.failed_unread > 0 {
            theme.bad_ink
        } else {
            v7_blue_tint(theme.mode)
        }
    } else {
        faint
    };

    let mut chip = div()
        .h(px(18.))
        .px(px(6.))
        .rounded(px(9.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .font(theme.fonts.mono_font.clone())
        .font_features(theme.tabular_nums())
        .text_size(theme.fonts.micro_label())
        .line_height(px(14.))
        .when_some(bg, |el, color| el.bg(color))
        .border_1()
        .border_color(if dropdown_open {
            theme.line_strong
        } else if bg.is_some() {
            theme.panel.opacity(0.0)
        } else {
            theme.line
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(
                    div()
                        .when(has_unread, |el| el.font_weight(gpui::FontWeight::SEMIBOLD))
                        .text_color(unread_ink)
                        .child(unread.to_string()),
                )
                .child(div().text_color(faint).child(format!("/{read}"))),
        );

    if with_chevron {
        chip = chip.child(
            svg()
                .path(IconName::ChevronDown.path())
                .size(px(10.))
                .flex_shrink_0()
                .text_color(faint),
        );
    }

    chip.into_any_element()
}

fn format_parent_chip_tooltip(
    action_prefix: &str,
    total: usize,
    running: usize,
    pending: usize,
    failed: usize,
    completed: usize,
    unread: usize,
    failed_unread: usize,
) -> String {
    let read = total.saturating_sub(unread);
    let mut tip = format!("{action_prefix} · 共 {total} 个\n未读 {unread} · 已读 {read}");
    if failed_unread > 0 {
        tip.push_str(&format!("（失败 {failed_unread}）"));
    }
    tip.push_str(&format!(
        "\n运行中 {running} · 待审批 {pending} · 失败 {failed} · 已完成 {completed}"
    ));
    tip
}

/// One visible node in the flattened sidebar parent-child thread tree (`M4-07`, `WO-004`, `WO-020`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarTreeNode<'a> {
    pub thread: &'a ThreadSummary,
    /// True nesting depth (`0` = root, `1` = child, `2` = grandchild, `3` = great-grandchild, `4+` = deeper).
    pub depth: usize,
    /// Number of direct child threads attached to this node.
    pub child_count: usize,
    /// Total number of descendant threads beneath this node (children + grandchildren + deeper).
    pub descendant_count: usize,
    /// Number of descendant threads classified as completed (`WO-020`).
    pub completed_descendant_count: usize,
    /// Number of descendant threads currently in a running state.
    pub running_descendant_count: usize,
    /// Number of descendant threads that have pending user interactions.
    pub pending_descendant_count: usize,
    /// Number of descendant threads classified as failed (`WO-026`).
    pub failed_descendant_count: usize,
    /// Number of descendant threads currently marked as unread (`WO-029`).
    pub unread_descendant_count: usize,
    /// Number of unread descendant threads whose turn outcome was `Failed` (`WO-029`).
    pub failed_unread_descendant_count: usize,
    pub collapsed: bool,
    pub is_last_sibling: bool,
    /// One entry per ancestor level `1..depth` (`len == depth.saturating_sub(1)`).
    /// `true` indicates that ancestor still has following siblings and requires a continuing
    /// vertical guide rail `│`; empty for roots and direct children (`depth <= 1`) because
    /// top-level sibling roots are visually separated.
    pub ancestor_continuations: Vec<bool>,
}

/// One root session and its visible descendants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarThreadFamily<'a> {
    pub root: SidebarTreeNode<'a>,
    pub descendants: Vec<SidebarTreeNode<'a>>,
}

impl<'a> SidebarThreadFamily<'a> {
    /// Returns `true` when the root has visible expanded descendants rendered inside the well.
    pub fn has_open_well(&self) -> bool {
        !self.descendants.is_empty()
    }

    /// Returns `true` when the root owns descendants that are currently collapsed.
    pub fn is_collapsed_parent(&self) -> bool {
        self.root.child_count > 0 && self.root.collapsed
    }
}

/// Partition the flattened tree into root families without changing display order.
pub fn group_sidebar_thread_families<'a>(
    nodes: Vec<SidebarTreeNode<'a>>,
) -> Vec<SidebarThreadFamily<'a>> {
    let mut families: Vec<SidebarThreadFamily<'a>> = Vec::new();
    for node in nodes {
        if node.depth == 0 || families.is_empty() {
            families.push(SidebarThreadFamily {
                root: node,
                descendants: Vec::new(),
            });
        } else if let Some(current) = families.last_mut() {
            current.descendants.push(node);
        }
    }
    families
}

/// Deterministic horizontal guide geometry for one sidebar tree row (`WO-004`).
#[derive(Debug, Clone, PartialEq)]
pub struct SidebarTreeGuideLayout {
    pub indent_px: f32,
    pub branch_rail_x: f32,
    pub branch_arm_px: f32,
    /// `(rail_x, ancestor_depth, continues)` for each rendered ancestor continuation lane.
    pub ancestor_rails: Vec<(f32, usize, bool)>,
    pub compact_overflow: bool,
}

/// Computes pixel-aligned guide rail positions for a node at `depth` (`WO-004`).
///
/// Depths 1..=3 use 16 DIP lanes. Deeper branches share the fourth lane.
pub fn compute_tree_guide_layout(
    depth: usize,
    ancestor_continuations: &[bool],
) -> SidebarTreeGuideLayout {
    if depth == 0 {
        return SidebarTreeGuideLayout {
            indent_px: 0.0,
            branch_rail_x: 0.0,
            branch_arm_px: 0.0,
            ancestor_rails: Vec::new(),
            compact_overflow: false,
        };
    }

    if depth <= TREE_MAX_FULL_DEPTH {
        let mut ancestor_rails = Vec::with_capacity(depth.saturating_sub(1));
        for (idx, &continues) in ancestor_continuations
            .iter()
            .take(depth.saturating_sub(1))
            .enumerate()
        {
            let rail_x = TREE_LANE_START_X + (idx as f32) * TREE_LANE_STEP_PX;
            ancestor_rails.push((rail_x, idx + 1, continues));
        }
        let branch_rail_x = TREE_LANE_START_X + ((depth - 1) as f32) * TREE_LANE_STEP_PX;
        SidebarTreeGuideLayout {
            indent_px: depth as f32 * TREE_LANE_STEP_PX,
            branch_rail_x,
            branch_arm_px: TREE_BRANCH_ARM_PX,
            ancestor_rails,
            compact_overflow: false,
        }
    } else {
        let mut ancestor_rails = Vec::with_capacity(TREE_MAX_FULL_DEPTH + 1);
        for idx in 0..2 {
            let continues = ancestor_continuations.get(idx).copied().unwrap_or(false);
            let rail_x = TREE_LANE_START_X + (idx as f32) * TREE_LANE_STEP_PX;
            ancestor_rails.push((rail_x, idx + 1, continues));
        }
        let depth3_continues = ancestor_continuations.get(2).copied().unwrap_or(false);
        let depth3_rail_x = TREE_LANE_START_X + 2.0 * TREE_LANE_STEP_PX;
        ancestor_rails.push((depth3_rail_x, 3, depth3_continues));

        let deep_ancestor_continues = ancestor_continuations
            .get(3..)
            .is_some_and(|tail| tail.iter().any(|&c| c));
        if deep_ancestor_continues {
            ancestor_rails.push((TREE_DEEP_BRANCH_X, 4, true));
        }

        SidebarTreeGuideLayout {
            indent_px: TREE_DEEP_INDENT_PX,
            branch_rail_x: TREE_DEEP_BRANCH_X,
            branch_arm_px: TREE_BRANCH_ARM_PX,
            ancestor_rails,
            compact_overflow: true,
        }
    }
}

/// The v4 tree uses the same lanes for direct and nested children.
pub fn compute_well_guide_layout(
    depth: usize,
    ancestor_continuations: &[bool],
) -> SidebarTreeGuideLayout {
    compute_tree_guide_layout(depth, ancestor_continuations)
}

/// Deterministic horizontal geometry for a rendered sidebar descendant row (`depth >= 1`) (`WO-097`).
///
/// All x-coordinates are measured relative to the inner left edge of the root family well
/// (`ml(34px) + border_l_1()`), where `depth = 1` sits flush against the family well rail (`x = 0`).
#[derive(Debug, Clone, PartialEq)]
pub struct DescendantRowGeometry {
    /// Additional left indent for nested generations (`depth >= 2`), capped at
    /// `TREE_MAX_FULL_DEPTH * DESCENDANT_INDENT_STEP_PX` (`54.0px`).
    pub extra_indent_px: f32,
    /// X position of this row's own nested branch rail (`border_l_1()`) when `depth >= 2`.
    pub branch_rail_x: Option<f32>,
    /// X positions inside `0..extra_indent_px` for continuing ancestor rails (`ancestor_depth >= 2`
    /// and `continues == true`). `ancestor_depth = 1` is already drawn by the outer family well.
    pub continuation_rail_xs: Vec<f32>,
    /// X center of the fixed chevron slot (`extra_indent_px + pl + chevron / 2`).
    pub chevron_center_x: f32,
    /// X left edge of the Harness icon (`extra_indent_px + pl + chevron + gap`), identical for
    /// both parent rows (`child_count > 0`) and leaf rows (`child_count == 0`).
    pub icon_x: f32,
    /// X left edge of the title column (`icon_x + icon_size + gap`), identical for both parent
    /// rows (`child_count > 0`) and leaf rows (`child_count == 0`).
    pub title_x: f32,
    /// Compact `L{depth}` badge shown when `depth > TREE_MAX_FULL_DEPTH` (`depth >= 4`) after
    /// indent capping.
    pub depth_badge: Option<String>,
}

/// Computes deterministic horizontal alignment and vertical continuation rails for a sidebar
/// descendant row (`WO-097`).
pub fn compute_descendant_row_geometry(
    depth: usize,
    ancestor_continuations: &[bool],
) -> DescendantRowGeometry {
    let extra_levels = depth.saturating_sub(1).min(TREE_MAX_FULL_DEPTH);
    let extra_indent_px = (extra_levels as f32) * DESCENDANT_INDENT_STEP_PX;
    let branch_rail_x = (depth > 1).then_some(extra_indent_px);

    let mut continuation_rail_xs = Vec::new();
    if depth > 1 {
        let max_ancestor_depth = (depth - 1).min(TREE_MAX_FULL_DEPTH);
        for ancestor_depth in 2..=max_ancestor_depth {
            let idx = ancestor_depth - 1;
            if ancestor_continuations.get(idx).copied().unwrap_or(false) {
                continuation_rail_xs
                    .push(((ancestor_depth - 1) as f32) * DESCENDANT_INDENT_STEP_PX);
            }
        }
    }

    let chevron_center_x =
        extra_indent_px + DESCENDANT_ROW_PL_PX + DESCENDANT_CHEVRON_SLOT_PX * 0.5;
    let icon_x =
        extra_indent_px + DESCENDANT_ROW_PL_PX + DESCENDANT_CHEVRON_SLOT_PX + DESCENDANT_ROW_GAP_PX;
    let title_x = icon_x + DESCENDANT_ICON_SIZE_PX + DESCENDANT_ROW_GAP_PX;
    let depth_badge = (depth > TREE_MAX_FULL_DEPTH).then(|| format!("L{depth}"));

    DescendantRowGeometry {
        extra_indent_px,
        branch_rail_x,
        continuation_rail_xs,
        chevron_center_x,
        icon_x,
        title_x,
        depth_badge,
    }
}

/// Child stems share their x coordinate with the next lane.
#[cfg(test)]
fn child_branch_rail_x(parent_depth: usize) -> f32 {
    let child_depth = parent_depth + 1;
    if child_depth <= TREE_MAX_FULL_DEPTH {
        TREE_LANE_START_X + ((child_depth - 1) as f32) * TREE_LANE_STEP_PX
    } else {
        TREE_DEEP_BRANCH_X
    }
}

/// Organizes a workspace's threads into a deterministic parent-child hierarchy tree (`M4-07`, `WO-004`).
///
/// - Children whose `parent_thread_id` is present in `threads` nest directly beneath their parent.
/// - Threads whose parent is absent (e.g. filtered out by search/inbox) remain visible as roots.
/// - Computes true `depth`, `is_last_sibling`, `ancestor_continuations`, `descendant_count`,
///   `running_descendant_count`, and `pending_descendant_count` across arbitrarily deep trees.
/// - Collapsed parents hide their descendants while preserving accurate descendant metrics.
/// - Cycle-safe against malformed `parent_thread_id` graphs.
#[allow(dead_code)]
pub fn build_sidebar_thread_tree<'a>(
    threads: &[&'a ThreadSummary],
    collapsed_parents: &BTreeSet<String>,
) -> Vec<SidebarTreeNode<'a>> {
    build_sidebar_thread_tree_with_detached(threads, collapsed_parents, &BTreeSet::new())
}

/// Organizes a workspace's threads into a parent-child hierarchy while promoting any thread whose
/// stable pref key (`local:<id>`) is present in `detached_threads` to a top-level root (`WO-018`).
///
/// Underlying `parent_thread_id` / `delegation_request_id` records are never mutated; detached
/// sub-sessions keep their own non-detached descendants nested beneath them.
pub fn build_sidebar_thread_tree_with_detached<'a>(
    threads: &[&'a ThreadSummary],
    collapsed_parents: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
) -> Vec<SidebarTreeNode<'a>> {
    build_sidebar_thread_tree_with_unread(
        threads,
        collapsed_parents,
        detached_threads,
        &BTreeMap::new(),
    )
}

/// Builds a deterministic parent-child hierarchy honoring `detached_threads` and computing
/// descendant unread counts from `unread_threads` (`WO-018`, `WO-029`).
pub fn build_sidebar_thread_tree_with_unread<'a>(
    threads: &[&'a ThreadSummary],
    collapsed_parents: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> Vec<SidebarTreeNode<'a>> {
    let present_ids: BTreeSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
    let mut children_by_parent: BTreeMap<&str, Vec<&'a ThreadSummary>> = BTreeMap::new();
    let mut roots: Vec<&'a ThreadSummary> = Vec::new();

    for &thread in threads {
        let is_detached = detached_threads.contains(&local_thread_pref_key(&thread.id));
        let parent_in_group = (!is_detached)
            .then(|| {
                thread
                    .parent_thread_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|pid| {
                        !pid.is_empty() && *pid != thread.id.as_str() && present_ids.contains(pid)
                    })
            })
            .flatten();
        if let Some(pid) = parent_in_group {
            children_by_parent.entry(pid).or_default().push(thread);
        } else {
            roots.push(thread);
        }
    }
    for children in children_by_parent.values_mut() {
        children.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    let mut out = Vec::with_capacity(threads.len());
    let mut visited: BTreeSet<&str> = BTreeSet::new();

    fn collect_descendant_stats<'a>(
        parent_id: &str,
        children_by_parent: &BTreeMap<&str, Vec<&'a ThreadSummary>>,
        already_visited: &BTreeSet<&'a str>,
        unread_threads: &BTreeMap<String, TurnOutcome>,
        counted: &mut BTreeSet<&'a str>,
    ) -> (usize, usize, usize, usize, usize, usize, usize) {
        let mut total = 0usize;
        let mut completed = 0usize;
        let mut running = 0usize;
        let mut pending = 0usize;
        let mut failed = 0usize;
        let mut unread = 0usize;
        let mut failed_unread = 0usize;
        if let Some(children) = children_by_parent.get(parent_id) {
            for child in children {
                let cid = child.id.as_str();
                if already_visited.contains(cid) || !counted.insert(cid) {
                    continue;
                }
                total += 1;
                match classify_descendant_progress(child) {
                    DescendantProgressBucket::Pending => pending += 1,
                    DescendantProgressBucket::Running => running += 1,
                    DescendantProgressBucket::Failed => failed += 1,
                    DescendantProgressBucket::Completed => completed += 1,
                    DescendantProgressBucket::Idle => {}
                }
                if let Some(outcome) = unread_threads.get(&local_thread_pref_key(cid)).copied() {
                    unread += 1;
                    if outcome == TurnOutcome::Failed {
                        failed_unread += 1;
                    }
                }
                let (
                    sub_total,
                    sub_completed,
                    sub_running,
                    sub_pending,
                    sub_failed,
                    sub_unread,
                    sub_failed_unread,
                ) = collect_descendant_stats(
                    cid,
                    children_by_parent,
                    already_visited,
                    unread_threads,
                    counted,
                );
                total += sub_total;
                completed += sub_completed;
                running += sub_running;
                pending += sub_pending;
                failed += sub_failed;
                unread += sub_unread;
                failed_unread += sub_failed_unread;
            }
        }
        (total, completed, running, pending, failed, unread, failed_unread)
    }

    fn mark_descendants_visited<'a>(
        parent_id: &str,
        children_by_parent: &BTreeMap<&str, Vec<&'a ThreadSummary>>,
        visited: &mut BTreeSet<&'a str>,
    ) {
        if let Some(children) = children_by_parent.get(parent_id) {
            for child in children {
                if visited.insert(child.id.as_str()) {
                    mark_descendants_visited(child.id.as_str(), children_by_parent, visited);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_subtree<'a>(
        thread: &'a ThreadSummary,
        depth: usize,
        is_last_sibling: bool,
        ancestor_continuations: &mut Vec<bool>,
        children_by_parent: &BTreeMap<&str, Vec<&'a ThreadSummary>>,
        collapsed_parents: &BTreeSet<String>,
        unread_threads: &BTreeMap<String, TurnOutcome>,
        visited: &mut BTreeSet<&'a str>,
        out: &mut Vec<SidebarTreeNode<'a>>,
    ) {
        if !visited.insert(thread.id.as_str()) {
            return;
        }
        let effective_children: Vec<&'a ThreadSummary> = children_by_parent
            .get(thread.id.as_str())
            .map(|kids| {
                kids.iter()
                    .copied()
                    .filter(|c| !visited.contains(c.id.as_str()))
                    .collect()
            })
            .unwrap_or_default();

        let mut counted = BTreeSet::new();
        let (
            descendant_count,
            completed_descendant_count,
            running_descendant_count,
            pending_descendant_count,
            failed_descendant_count,
            unread_descendant_count,
            failed_unread_descendant_count,
        ) = collect_descendant_stats(
            thread.id.as_str(),
            children_by_parent,
            visited,
            unread_threads,
            &mut counted,
        );
        let child_count = effective_children.len();
        let collapsed = child_count > 0 && collapsed_parents.contains(&thread.id);

        out.push(SidebarTreeNode {
            thread,
            depth,
            child_count,
            descendant_count,
            completed_descendant_count,
            running_descendant_count,
            pending_descendant_count,
            failed_descendant_count,
            unread_descendant_count,
            failed_unread_descendant_count,
            collapsed,
            is_last_sibling,
            ancestor_continuations: ancestor_continuations.clone(),
        });

        if collapsed {
            mark_descendants_visited(thread.id.as_str(), children_by_parent, visited);
            return;
        }

        if depth >= 1 {
            ancestor_continuations.push(!is_last_sibling);
        }
        let len = effective_children.len();
        for (idx, child) in effective_children.into_iter().enumerate() {
            push_subtree(
                child,
                depth + 1,
                idx + 1 == len,
                ancestor_continuations,
                children_by_parent,
                collapsed_parents,
                unread_threads,
                visited,
                out,
            );
        }
        if depth >= 1 {
            ancestor_continuations.pop();
        }
    }

    let mut ancestor_continuations = Vec::new();
    let root_len = roots.len();
    for (idx, root) in roots.into_iter().enumerate() {
        push_subtree(
            root,
            0,
            idx + 1 == root_len,
            &mut ancestor_continuations,
            &children_by_parent,
            collapsed_parents,
            unread_threads,
            &mut visited,
            &mut out,
        );
    }

    // Fallback: if a pure cycle existed with no roots, emit remaining threads at depth 0.
    if visited.len() < threads.len() {
        for &thread in threads {
            if !visited.contains(thread.id.as_str()) {
                push_subtree(
                    thread,
                    0,
                    true,
                    &mut ancestor_continuations,
                    &children_by_parent,
                    collapsed_parents,
                    unread_threads,
                    &mut visited,
                    &mut out,
                );
            }
        }
    }

    out
}

/// Prefix used to namespace remote parent thread collapse keys inside `collapsed_parent_threads`
/// so local and remote thread IDs never collide (`WO-049` AC-2).
pub const REMOTE_COLLAPSE_KEY_PREFIX: &str = "remote:";

/// Builds the deterministic collapse-state key for a remote parent thread (`WO-049` AC-2).
pub fn remote_parent_collapse_key(host_id: &str, thread_id: &str) -> String {
    format!("{REMOTE_COLLAPSE_KEY_PREFIX}{host_id}:{thread_id}")
}

const HARNESS_SVG_CODEX: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><path d="M11.217 19.384a3.501 3.501 0 0 0 6.783 -1.217v-5.167l-6 -3.35"/><path d="M5.214 15.014a3.501 3.501 0 0 0 4.446 5.266l4.34 -2.534v-6.946"/><path d="M6 7.63c-1.391 -.236 -2.787 .395 -3.534 1.689a3.474 3.474 0 0 0 1.271 4.745l4.263 2.514l6 -3.348"/><path d="M12.783 4.616a3.501 3.501 0 0 0 -6.783 1.217v5.067l6 3.45"/><path d="M18.786 8.986a3.501 3.501 0 0 0 -4.446 -5.266l-4.34 2.534v6.946"/><path d="M18 16.302c1.391 .236 2.787 -.395 3.534 -1.689a3.474 3.474 0 0 0 -1.271 -4.745l-4.308 -2.514l-5.955 3.42"/></svg>"#;

const HARNESS_SVG_AGY: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="currentColor" stroke="none"><path d="M12 0C13.2 7.6 16.4 10.8 24 12 16.4 13.2 13.2 16.4 12 24 10.8 16.4 7.6 13.2 0 12 7.6 10.8 10.8 7.6 12 0Z"/></svg>"#;

const HARNESS_PNG_AGY: &[u8] = include_bytes!("../../assets/harness-antigravity.png");

const HARNESS_SVG_CLAUDE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="currentColor" stroke="none"><path fill="currentColor" fill-rule="nonzero" d="M4.709 15.955l4.72-2.647.08-.23-.08-.128H9.2l-.79-.048-2.698-.073-2.339-.097-2.266-.122-.571-.121L0 11.784l.055-.352.48-.321.686.06 1.52.103 2.278.158 1.652.097 2.449.255h.389l.055-.157-.134-.098-.103-.097-2.358-1.596-2.552-1.688-1.336-.972-.724-.491-.364-.462-.158-1.008.656-.722.881.06.225.061.893.686 1.908 1.476 2.491 1.833.365.304.145-.103.019-.073-.164-.274-1.355-2.446-1.446-2.49-.644-1.032-.17-.619a2.97 2.97 0 01-.104-.729L6.283.134 6.696 0l.996.134.42.364.62 1.414 1.002 2.229 1.555 3.03.456.898.243.832.091.255h.158V9.01l.128-1.706.237-2.095.23-2.695.08-.76.376-.91.747-.492.584.28.48.685-.067.444-.286 1.851-.559 2.903-.364 1.942h.212l.243-.242.985-1.306 1.652-2.064.73-.82.85-.904.547-.431h1.033l.76 1.129-.34 1.166-1.064 1.347-.881 1.142-1.264 1.7-.79 1.36.073.11.188-.02 2.856-.606 1.543-.28 1.841-.315.833.388.091.395-.328.807-1.969.486-2.309.462-3.439.813-.042.03.049.061 1.549.146.662.036h1.622l3.02.225.79.522.474.638-.079.485-1.215.62-1.64-.389-3.829-.91-1.312-.329h-.182v.11l1.093 1.068 2.006 1.81 2.509 2.33.127.578-.322.455-.34-.049-2.205-1.657-.851-.747-1.926-1.62h-.128v.17l.444.649 2.345 3.521.122 1.08-.17.353-.608.213-.668-.122-1.374-1.925-1.415-2.167-1.143-1.943-.14.08-.674 7.254-.316.37-.729.28-.607-.461-.322-.747.322-1.476.389-1.924.315-1.53.286-1.9.17-.632-.012-.042-.14.018-1.434 1.967-2.18 2.945-1.726 1.845-.414.164-.717-.37.067-.662.401-.589 2.388-3.036 1.44-1.882.93-1.086-.006-.158h-.055L4.132 18.56l-1.13.146-.487-.456.061-.746.231-.243 1.908-1.312-.006.006z"/></svg>"#;

const HARNESS_SVG_PI: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 800 800" fill="currentColor" stroke="none"><path fill="currentColor" fill-rule="evenodd" d="M165.29 165.29 H517.36 V400 H400 V517.36 H282.65 V634.72 H165.29 Z M282.65 282.65 V400 H400 V282.65 Z"/><path fill="currentColor" d="M517.36 400 H634.72 V634.72 H517.36 Z"/></svg>"#;

/// Embedded full-color Google Antigravity official mark (`harness-antigravity.png`)
/// decoded once into GPUI's image cache (`WO-098`).
fn agy_harness_icon_image() -> Arc<Image> {
    static ICON: LazyLock<Arc<Image>> =
        LazyLock::new(|| Arc::new(Image::from_bytes(ImageFormat::Png, HARNESS_PNG_AGY.to_vec())));
    ICON.clone()
}

/// Refined Harness vector identity rendered across active, child, remote, and recent sidebar rows
/// matching `.workorders/047/v7-graphite-medium.html` (`WO-049` AC-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SidebarHarnessIcon {
    Codex,
    AgyGemini,
    Claude,
    Pi,
}

impl SidebarHarnessIcon {
    /// Resolves the sidebar Harness icon from engine kind and optional model identifier.
    ///
    /// - `HarnessKind::Codex` -> `Codex` (OpenAI knot)
    /// - `HarnessKind::Agy` -> `AgyGemini` (4-point Gemini sparkle)
    /// - `HarnessKind::Pi` running a Claude model -> `Claude` (13-ray sunburst)
    /// - `HarnessKind::Pi` otherwise -> `Pi` (calligraphic π)
    pub fn from_harness_and_model(harness: HarnessKind, model_id: Option<&str>) -> Self {
        match harness {
            HarnessKind::Codex => Self::Codex,
            HarnessKind::Agy => Self::AgyGemini,
            HarnessKind::Pi => {
                if model_id.is_some_and(|m| m.to_ascii_lowercase().contains("claude")) {
                    Self::Claude
                } else {
                    Self::Pi
                }
            }
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::AgyGemini => "agy / Gemini",
            Self::Claude => "Claude",
            Self::Pi => "Pi",
        }
    }

    /// Restrained engine accent color tuned for both v7.2 dark graphite and light stone themes.
    pub fn color(self, mode: ThemeMode) -> gpui::Hsla {
        let hex = match (self, mode) {
            (Self::Codex, ThemeMode::Dark) => 0x90b5ff,
            (Self::Codex, ThemeMode::Light) => 0x33598d,
            (Self::AgyGemini, ThemeMode::Dark) => 0xaaa7f4,
            (Self::AgyGemini, ThemeMode::Light) => 0x564993,
            (Self::Claude, ThemeMode::Dark) => 0xe2a473,
            (Self::Claude, ThemeMode::Light) => 0x89451c,
            (Self::Pi, ThemeMode::Dark) => 0x77cbb9,
            (Self::Pi, ThemeMode::Light) => 0x186153,
        };
        gpui::Hsla::from(gpui::rgb(hex))
    }

    /// Inline SVG vector markup matching v7.2 1:1.
    pub const fn svg_bytes(self) -> &'static [u8] {
        match self {
            Self::Codex => HARNESS_SVG_CODEX,
            Self::AgyGemini => HARNESS_SVG_AGY,
            Self::Claude => HARNESS_SVG_CLAUDE,
            Self::Pi => HARNESS_SVG_PI,
        }
    }
}

/// Restrained remote-host & unread accent tint matching v7.2 `--blue` (`#91bce7` / `#2f5080`).
pub(crate) fn v7_blue_tint(mode: ThemeMode) -> gpui::Hsla {
    let hex = match mode {
        ThemeMode::Dark => 0x91bce7,
        ThemeMode::Light => 0x2f5080,
    };
    gpui::Hsla::from(gpui::rgb(hex))
}

/// Inline urgency tier rendered directly on sidebar session rows (`WO-018`, `WO-029`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActiveSessionBadge {
    /// Pending approval or user question on the root or any descendant.
    PendingApproval = 0,
    /// Actively running, streaming, delegated, or agy background listening.
    Running = 1,
    /// Turn ended in failure while user was not viewing this session (`WO-029`).
    UnreadFailed = 2,
    /// Turn completed while user was not viewing this session (`WO-029`).
    UnreadDone = 3,
}

/// Rounded 2×10 bar sprite used by the B4 Directional Scan running indicator (`WO-061` / `WO-062`).
pub(crate) const RUNNING_BAR_2X10_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 2 10"><rect width="2" height="10" rx="1" fill="currentColor"/></svg>"#;

/// Single pose for one bar in [`RunningBars`] (`sy <= 1.0` keeps rasterization sharp).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RunningBarPose {
    pub sy: f32,
    pub tx: f32,
    pub alpha: f32,
}

impl RunningBarPose {
    pub(crate) const fn new(sy: f32, tx: f32, alpha: f32) -> Self {
        Self { sy, tx, alpha }
    }

    pub(crate) fn transformation(self) -> Transformation {
        Transformation::scale(gpui::size(1.0, self.sy))
            .with_translation(gpui::point(px(self.tx), px(0.)))
            .with_alpha(self.alpha)
    }
}

/// Data-driven specification for one bar of a multi-bar GPU running indicator (`WO-061`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunningBarSpec {
    pub svg: &'static [u8],
    pub x: f32,
    pub w: f32,
    pub h: f32,
    pub tint: f32,
    pub period_ms: u64,
    pub alternate: bool,
    pub phase: f32,
    pub from: RunningBarPose,
    pub to: RunningBarPose,
    pub ease: (SpriteEasing, SpriteEasing, SpriteEasing),
}

/// Full variant definition for the sidebar running indicator (`WO-061` / `WO-062`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunningBars {
    pub max_fps: f32,
    pub bars: &'static [RunningBarSpec],
    pub reduce_motion: &'static [RunningBarPose],
}

/// Scheme B4 · 阶梯推进（Directional Scan）：
/// 3×2px bars at x = 1.0 / 5.0 / 9.0 (gap 2.0px, 1px left/right margin in 12×12),
/// height 6.6→8.0px (sy 0.66→0.80), alpha 0.30→1.0, 1500ms alternating cycle,
/// left→right phase [0.24, 0.12, 0.0], 24 fps cap.
pub(crate) const RUNNING_B4: RunningBars = RunningBars {
    max_fps: 24.0,
    bars: &[
        RunningBarSpec {
            svg: RUNNING_BAR_2X10_SVG,
            x: 1.0,
            w: 2.0,
            h: 10.0,
            tint: 1.0,
            period_ms: 1500,
            alternate: true,
            phase: 0.24,
            from: RunningBarPose::new(0.66, 0.0, 0.3),
            to: RunningBarPose::new(0.8, 0.0, 1.0),
            ease: (
                SpriteEasing::Quadratic,
                SpriteEasing::Quadratic,
                SpriteEasing::Quadratic,
            ),
        },
        RunningBarSpec {
            svg: RUNNING_BAR_2X10_SVG,
            x: 5.0,
            w: 2.0,
            h: 10.0,
            tint: 1.0,
            period_ms: 1500,
            alternate: true,
            phase: 0.12,
            from: RunningBarPose::new(0.66, 0.0, 0.3),
            to: RunningBarPose::new(0.8, 0.0, 1.0),
            ease: (
                SpriteEasing::Quadratic,
                SpriteEasing::Quadratic,
                SpriteEasing::Quadratic,
            ),
        },
        RunningBarSpec {
            svg: RUNNING_BAR_2X10_SVG,
            x: 9.0,
            w: 2.0,
            h: 10.0,
            tint: 1.0,
            period_ms: 1500,
            alternate: true,
            phase: 0.0,
            from: RunningBarPose::new(0.66, 0.0, 0.3),
            to: RunningBarPose::new(0.8, 0.0, 1.0),
            ease: (
                SpriteEasing::Quadratic,
                SpriteEasing::Quadratic,
                SpriteEasing::Quadratic,
            ),
        },
    ],
    reduce_motion: &[
        RunningBarPose::new(0.66, 0.0, 0.45),
        RunningBarPose::new(0.73, 0.0, 0.72),
        RunningBarPose::new(0.8, 0.0, 1.0),
    ],
};

/// Renders a GPU-composited zero-view-repaint multi-bar running indicator (`WO-061` / `WO-062`).
///
/// Uses `Svg::with_timed_transformation` phase-locked to the app's shared animation clock so
/// concurrent running rows stay synchronized without per-frame view repaints. When `reduce_motion`
/// is true, renders the explicit static stepped pose (`spec.reduce_motion`).
pub(crate) fn render_running_bars(
    spec: &RunningBars,
    color: gpui::Hsla,
    reduce_motion: bool,
) -> AnyElement {
    div()
        .size(px(12.))
        .flex_shrink_0()
        .relative()
        .children(spec.bars.iter().zip(spec.reduce_motion).map(|(bar, still)| {
            let el = svg()
                .data(bar.svg)
                .w(px(bar.w))
                .h(px(bar.h))
                .absolute()
                .left(px(bar.x))
                .top(px((12.0 - bar.h) / 2.0))
                .text_color(color.opacity(bar.tint));
            if reduce_motion {
                return el.with_transformation(still.transformation());
            }
            let timed = TimedTransformation::new(Duration::from_millis(bar.period_ms))
                .from(bar.from.transformation())
                .to(bar.to.transformation())
                .with_scale_easing(bar.ease.0)
                .with_translation_easing(bar.ease.1)
                .with_alpha_easing(bar.ease.2)
                .with_phase(bar.phase);
            let timed = if spec.max_fps <= 24.0 {
                timed.with_max_fps(24.)
            } else {
                timed.with_max_fps(spec.max_fps)
            };
            el.with_timed_transformation(if bar.alternate {
                timed.alternate()
            } else {
                timed
            })
        }))
        .into_any_element()
}

/// Renders the Scheme B4 stepped-progress running indicator in emerald green (`theme.good`),
/// falling back to the static stepped pose when `offline` or `theme.reduce_motion` is active.
pub(crate) fn render_doing_glint(theme: &GpuiTheme, offline: bool) -> AnyElement {
    let color = if offline {
        theme.text_ghost
    } else {
        theme.good
    };
    render_running_bars(&RUNNING_B4, color, offline || theme.reduce_motion)
}

/// Mutually exclusive trailing status rendered in the unified 12×12 sidebar row slot (`WO-029` §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidebarRowStatus {
    Pending { count: usize },
    Running,
    UnreadFailed,
    UnreadDone,
    ReadFailed,
    ReadDoneChild,
    Idle,
}

/// Resolves the highest-priority trailing status for one sidebar row (`WO-029` §6.1).
///
/// Priority: `Pending > Running > UnreadFailed > UnreadDone > ReadFailed > ReadDoneChild > Idle`.
pub(crate) fn resolve_row_status(
    has_pending: bool,
    pending_count: usize,
    is_running: bool,
    unread: Option<TurnOutcome>,
    is_failed_settled: bool,
    is_done_settled: bool,
    is_child: bool,
) -> SidebarRowStatus {
    if has_pending {
        return SidebarRowStatus::Pending {
            count: pending_count.max(1),
        };
    }
    if is_running {
        return SidebarRowStatus::Running;
    }
    match unread {
        Some(TurnOutcome::Failed) => return SidebarRowStatus::UnreadFailed,
        Some(TurnOutcome::Done) => return SidebarRowStatus::UnreadDone,
        None => {}
    }
    if is_failed_settled {
        return SidebarRowStatus::ReadFailed;
    }
    if is_child && is_done_settled {
        return SidebarRowStatus::ReadDoneChild;
    }
    SidebarRowStatus::Idle
}

/// Returns `true` when the row title should render in `SEMIBOLD` + `theme.text` (`WO-029` §6.1).
///
/// Covers pending approval, unread done/failed, and the exception where an unread session starts
/// another turn (trailing shows doing glint while title remains bold until viewed).
pub(crate) const fn row_title_needs_attention(
    status: SidebarRowStatus,
    unread: Option<TurnOutcome>,
) -> bool {
    matches!(
        status,
        SidebarRowStatus::Pending { .. }
            | SidebarRowStatus::UnreadFailed
            | SidebarRowStatus::UnreadDone
    ) || unread.is_some()
}

/// Renders the aligned 12×12 trailing status indicator for a sidebar row (`WO-029` §6.2–6.3).
///
/// Returns `None` for `Idle` so titles expand to the full row width when calm.
pub(crate) fn render_status_slot(
    theme: &GpuiTheme,
    status: SidebarRowStatus,
    offline: bool,
) -> Option<AnyElement> {
    match status {
        SidebarRowStatus::Pending { count } => {
            let color = if offline {
                theme.text_ghost
            } else {
                theme.signal_pending_ink
            };
            Some(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(3.))
                    .child(
                        svg()
                            .path(IconName::ShieldCheck.path())
                            .size(px(13.))
                            .text_color(color),
                    )
                    .when(count > 1, |el| {
                        el.child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.micro_label())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(count.to_string()),
                        )
                    })
                    .into_any_element(),
            )
        }
        SidebarRowStatus::Running => Some(render_doing_glint(theme, offline)),
        SidebarRowStatus::UnreadDone => {
            let color = if offline {
                theme.text_ghost
            } else {
                v7_blue_tint(theme.mode)
            };
            Some(
                div()
                    .size(px(12.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().size(px(7.)).rounded_full().bg(color))
                    .into_any_element(),
            )
        }
        SidebarRowStatus::UnreadFailed => {
            let bg = if offline {
                theme.text_ghost
            } else {
                theme.bad
            };
            Some(
                div()
                    .size(px(12.))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(bg)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        svg()
                            .path(IconName::X.path())
                            .size(px(8.))
                            .text_color(theme.panel),
                    )
                    .into_any_element(),
            )
        }
        SidebarRowStatus::ReadFailed => {
            let color = if offline {
                theme.text_ghost
            } else {
                theme.bad.opacity(0.55)
            };
            Some(
                div()
                    .size(px(12.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        svg()
                            .path(IconName::CircleX.path())
                            .size(px(11.))
                            .text_color(color),
                    )
                    .into_any_element(),
            )
        }
        SidebarRowStatus::ReadDoneChild => {
            let color = if offline {
                theme.text_ghost
            } else {
                theme.text_faint.opacity(0.70)
            };
            Some(
                div()
                    .size(px(12.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        svg()
                            .path(IconName::CircleCheck.path())
                            .size(px(11.))
                            .text_color(color),
                    )
                    .into_any_element(),
            )
        }
        SidebarRowStatus::Idle => None,
    }
}

/// Formats line 2 of the sidebar row hover tooltip carrying relocated elapsed/updated times (`WO-029` §3.1).
pub(crate) fn format_local_sidebar_status_tooltip(
    thread: &ThreadSummary,
    store: &WorkbenchStore,
    last_outcome: Option<TurnOutcome>,
    unread: Option<TurnOutcome>,
) -> String {
    let elapsed = format_compact_elapsed(&thread.turn_metrics);
    if thread.has_pending_interactions() || thread.state == ThreadRunState::NeedsAttention {
        if let Some(summary) = thread
            .first_pending_interaction()
            .map(|p| p.summary.trim())
            .filter(|s| !s.is_empty())
        {
            return format!("待审批 · {summary}");
        }
        return "待审批".to_string();
    }
    if local_thread_is_running(thread, store) {
        let mut parts = vec!["运行中".to_string()];
        if let ThreadRunState::Running { action_summary } = &thread.state {
            let summary = action_summary.trim();
            if !summary.is_empty() {
                parts.push(summary.to_string());
            }
        }
        if let Some(el) = elapsed {
            parts.push(format!("已运行 {el}"));
        }
        return parts.join(" · ");
    }
    let is_failed = unread == Some(TurnOutcome::Failed)
        || last_outcome == Some(TurnOutcome::Failed)
        || thread.delegation_phase == Some(DelegationPhase::Failed);
    if is_failed {
        return format!("已失败 · 最近更新 {}", thread.updated_label);
    }
    let is_done = unread == Some(TurnOutcome::Done)
        || thread.state == ThreadRunState::Completed
        || thread.delegation_phase == Some(DelegationPhase::Succeeded);
    if is_done {
        return match elapsed {
            Some(el) => format!("已完成 · 最近更新 {} · 上轮用时 {el}", thread.updated_label),
            None => format!("已完成 · 最近更新 {}", thread.updated_label),
        };
    }
    format!("最近更新 {}", thread.updated_label)
}

/// Formats line 2 of the remote sidebar row hover tooltip (`WO-029` §3.1).
pub(crate) fn format_remote_sidebar_status_tooltip(
    remote: &RemoteThreadSummary,
    last_outcome: Option<TurnOutcome>,
    unread: Option<TurnOutcome>,
) -> String {
    if remote.pending_interaction_count > 0 || remote.state == ThreadRunState::NeedsAttention {
        return format!("待审批（{} 项）", remote.pending_interaction_count.max(1));
    }
    let active_delegation = matches!(
        remote.delegation_phase,
        Some(
            DelegationPhase::Registered
                | DelegationPhase::Dispatching
                | DelegationPhase::Accepted
        )
    );
    if remote.state.is_running() || active_delegation {
        if let ThreadRunState::Running { action_summary } = &remote.state {
            let summary = action_summary.trim();
            if !summary.is_empty() {
                return format!("运行中 · {summary}");
            }
        }
        return "运行中".to_string();
    }
    let is_failed = unread == Some(TurnOutcome::Failed)
        || last_outcome == Some(TurnOutcome::Failed)
        || remote.delegation_phase == Some(DelegationPhase::Failed);
    if is_failed {
        return format!("已失败 · 最近更新 {}", remote.updated_label);
    }
    let is_done = unread == Some(TurnOutcome::Done)
        || remote.state == ThreadRunState::Completed
        || remote.delegation_phase == Some(DelegationPhase::Succeeded);
    if is_done {
        return format!("已完成 · 最近更新 {}", remote.updated_label);
    }
    format!("最近更新 {}", remote.updated_label)
}

/// Formats compact tabular elapsed duration (`42s` or `1m18s`) matching v7.2 `.timer`, returning
/// `None` when no real elapsed duration has been measured.
pub fn format_compact_elapsed(metrics: &TurnMetrics) -> Option<String> {
    let secs = metrics.elapsed_secs?;
    let mins = secs / 60;
    let rem = secs % 60;
    if mins > 0 {
        Some(format!("{mins}m{rem:02}s"))
    } else {
        Some(format!("{rem:02}s"))
    }
}

/// Formats a truthful compact peer micro-badge label (`Ubuntu-Lab · 在线`, `Ubuntu-Lab · 离线`,
/// etc.) without fabricating unmeasured latency numbers (`WO-049` AC-2).
pub fn format_remote_peer_micro_label(
    display_name: &str,
    status: PeerConnectionStatus,
    transport: PeerTransportKind,
) -> String {
    let short = format_short_host_tag(display_name);
    match status {
        PeerConnectionStatus::Online => {
            if transport == PeerTransportKind::Relay {
                format!("{short} · Relay")
            } else {
                format!("{short} · 在线")
            }
        }
        PeerConnectionStatus::Reconnecting => format!("{short} · 重连中"),
        PeerConnectionStatus::Offline => format!("{short} · 离线"),
        PeerConnectionStatus::Idle => format!("{short} · 待同步"),
        PeerConnectionStatus::Revoked => format!("{short} · 已吊销"),
    }
}

/// Formats the sidebar footer connection summary, keeping `"本机 · 已连接"` when no remote peer is
/// currently online and surfacing online paired hosts compactly when connected (`WO-049` AC-2).
pub fn format_sidebar_footer_status(store: &WorkbenchStore, local_connected: bool) -> String {
    if !local_connected {
        return "本机 · 离线".to_string();
    }
    let online_peers: Vec<&str> = store
        .paired_peers
        .iter()
        .filter(|peer| {
            !peer.revoked && store.peer_connection_status(peer) == PeerConnectionStatus::Online
        })
        .map(|peer| peer.display_name.as_str())
        .collect();
    match online_peers.as_slice() {
        [] => "本机 · 已连接".to_string(),
        [single] => format!("本机 · {} 在线", format_short_host_tag(single)),
        many => format!("本机 · {} 台远端在线", many.len()),
    }
}

/// Classifies direct activity of one local thread (`WO-049` AC-1, `WO-029`).
pub fn classify_local_thread_activity(
    thread: &ThreadSummary,
    store: &WorkbenchStore,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> Option<ActiveSessionBadge> {
    if thread.has_pending_interactions() || thread.state == ThreadRunState::NeedsAttention {
        return Some(ActiveSessionBadge::PendingApproval);
    }
    if local_thread_is_running(thread, store) {
        return Some(ActiveSessionBadge::Running);
    }
    match unread_threads.get(&local_thread_pref_key(&thread.id)).copied() {
        Some(TurnOutcome::Failed) => Some(ActiveSessionBadge::UnreadFailed),
        Some(TurnOutcome::Done) => Some(ActiveSessionBadge::UnreadDone),
        None => None,
    }
}

/// Classifies direct activity of one remote thread summary (`WO-049` AC-2, `WO-029`).
pub fn classify_remote_thread_activity(
    remote: &RemoteThreadSummary,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> Option<ActiveSessionBadge> {
    if remote.pending_interaction_count > 0 || remote.state == ThreadRunState::NeedsAttention {
        return Some(ActiveSessionBadge::PendingApproval);
    }
    let active_delegation = matches!(
        remote.delegation_phase,
        Some(
            DelegationPhase::Registered
                | DelegationPhase::Dispatching
                | DelegationPhase::Accepted
        )
    );
    if remote.state.is_running() || active_delegation {
        return Some(ActiveSessionBadge::Running);
    }
    match unread_threads
        .get(&remote_thread_pref_key(&remote.host_id, &remote.thread_id))
        .copied()
    {
        Some(TurnOutcome::Failed) => Some(ActiveSessionBadge::UnreadFailed),
        Some(TurnOutcome::Done) => Some(ActiveSessionBadge::UnreadDone),
        None => None,
    }
}

fn classify_remote_descendant_progress(remote: &RemoteThreadSummary) -> DescendantProgressBucket {
    if remote.pending_interaction_count > 0 || remote.state == ThreadRunState::NeedsAttention {
        DescendantProgressBucket::Pending
    } else if remote.state.is_running() {
        DescendantProgressBucket::Running
    } else if remote.delegation_phase == Some(DelegationPhase::Failed) {
        DescendantProgressBucket::Failed
    } else if remote.state == ThreadRunState::Completed
        || remote.delegation_phase == Some(DelegationPhase::Succeeded)
    {
        DescendantProgressBucket::Completed
    } else {
        DescendantProgressBucket::Idle
    }
}

/// One visible node in a remote host's parent-child thread tree (`WO-049` AC-2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarRemoteTreeNode<'a> {
    pub remote: &'a RemoteThreadSummary,
    pub depth: usize,
    pub child_count: usize,
    pub descendant_count: usize,
    pub completed_descendant_count: usize,
    pub running_descendant_count: usize,
    pub pending_descendant_count: usize,
    pub failed_descendant_count: usize,
    pub unread_descendant_count: usize,
    pub failed_unread_descendant_count: usize,
    pub collapsed: bool,
    pub is_last_sibling: bool,
    pub ancestor_continuations: Vec<bool>,
}

/// Builds a deterministic, cycle-safe parent-child hierarchy for one remote host's threads using
/// namespaced keys in `collapsed_parents` (`WO-049` AC-2).
#[allow(dead_code)]
pub fn build_sidebar_remote_thread_tree<'a>(
    threads: &[&'a RemoteThreadSummary],
    host_id: &str,
    collapsed_parents: &BTreeSet<String>,
) -> Vec<SidebarRemoteTreeNode<'a>> {
    build_sidebar_remote_thread_tree_with_detached(
        threads,
        host_id,
        collapsed_parents,
        &BTreeSet::new(),
    )
}

/// Builds a remote host's parent-child hierarchy while promoting any child whose stable pref key
/// (`remote:<host_id>:<thread_id>`) is in `detached_threads` to a top-level root (`WO-018`).
pub fn build_sidebar_remote_thread_tree_with_detached<'a>(
    threads: &[&'a RemoteThreadSummary],
    host_id: &str,
    collapsed_parents: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
) -> Vec<SidebarRemoteTreeNode<'a>> {
    build_sidebar_remote_thread_tree_with_unread(
        threads,
        host_id,
        collapsed_parents,
        detached_threads,
        &BTreeMap::new(),
    )
}

/// Builds a remote host's parent-child hierarchy honoring `detached_threads` and counting
/// descendant unread markers from `unread_threads` (`WO-018`, `WO-029`).
pub fn build_sidebar_remote_thread_tree_with_unread<'a>(
    threads: &[&'a RemoteThreadSummary],
    host_id: &str,
    collapsed_parents: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> Vec<SidebarRemoteTreeNode<'a>> {
    let present_ids: BTreeSet<&str> = threads.iter().map(|t| t.thread_id.as_str()).collect();
    let mut children_by_parent: BTreeMap<&str, Vec<&'a RemoteThreadSummary>> = BTreeMap::new();
    let mut roots: Vec<&'a RemoteThreadSummary> = Vec::new();

    for &thread in threads {
        let is_detached =
            detached_threads.contains(&remote_thread_pref_key(host_id, &thread.thread_id));
        let parent_in_group = (!is_detached)
            .then(|| {
                thread
                    .parent_thread_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|pid| {
                        !pid.is_empty()
                            && *pid != thread.thread_id.as_str()
                            && present_ids.contains(pid)
                    })
            })
            .flatten();
        if let Some(pid) = parent_in_group {
            children_by_parent.entry(pid).or_default().push(thread);
        } else {
            roots.push(thread);
        }
    }
    for children in children_by_parent.values_mut() {
        children.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.thread_id.cmp(&b.thread_id))
        });
    }

    let mut out = Vec::with_capacity(threads.len());
    let mut visited: BTreeSet<&str> = BTreeSet::new();

    fn collect_stats<'a>(
        parent_id: &str,
        host_id: &str,
        children_by_parent: &BTreeMap<&str, Vec<&'a RemoteThreadSummary>>,
        already_visited: &BTreeSet<&'a str>,
        unread_threads: &BTreeMap<String, TurnOutcome>,
        counted: &mut BTreeSet<&'a str>,
    ) -> (usize, usize, usize, usize, usize, usize, usize) {
        let mut total = 0usize;
        let mut completed = 0usize;
        let mut running = 0usize;
        let mut pending = 0usize;
        let mut failed = 0usize;
        let mut unread = 0usize;
        let mut failed_unread = 0usize;
        if let Some(children) = children_by_parent.get(parent_id) {
            for child in children {
                let cid = child.thread_id.as_str();
                if already_visited.contains(cid) || !counted.insert(cid) {
                    continue;
                }
                total += 1;
                match classify_remote_descendant_progress(child) {
                    DescendantProgressBucket::Pending => pending += 1,
                    DescendantProgressBucket::Running => running += 1,
                    DescendantProgressBucket::Failed => failed += 1,
                    DescendantProgressBucket::Completed => completed += 1,
                    DescendantProgressBucket::Idle => {}
                }
                if let Some(outcome) = unread_threads
                    .get(&remote_thread_pref_key(host_id, cid))
                    .copied()
                {
                    unread += 1;
                    if outcome == TurnOutcome::Failed {
                        failed_unread += 1;
                    }
                }
                let (st, sc, sr, sp, sf, su, sfu) = collect_stats(
                    cid,
                    host_id,
                    children_by_parent,
                    already_visited,
                    unread_threads,
                    counted,
                );
                total += st;
                completed += sc;
                running += sr;
                pending += sp;
                failed += sf;
                unread += su;
                failed_unread += sfu;
            }
        }
        (total, completed, running, pending, failed, unread, failed_unread)
    }

    fn mark_visited<'a>(
        parent_id: &str,
        children_by_parent: &BTreeMap<&str, Vec<&'a RemoteThreadSummary>>,
        visited: &mut BTreeSet<&'a str>,
    ) {
        if let Some(children) = children_by_parent.get(parent_id) {
            for child in children {
                if visited.insert(child.thread_id.as_str()) {
                    mark_visited(child.thread_id.as_str(), children_by_parent, visited);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_subtree<'a>(
        thread: &'a RemoteThreadSummary,
        host_id: &str,
        depth: usize,
        is_last_sibling: bool,
        ancestor_continuations: &mut Vec<bool>,
        children_by_parent: &BTreeMap<&str, Vec<&'a RemoteThreadSummary>>,
        collapsed_parents: &BTreeSet<String>,
        unread_threads: &BTreeMap<String, TurnOutcome>,
        visited: &mut BTreeSet<&'a str>,
        out: &mut Vec<SidebarRemoteTreeNode<'a>>,
    ) {
        if !visited.insert(thread.thread_id.as_str()) {
            return;
        }
        let effective_children: Vec<&'a RemoteThreadSummary> = children_by_parent
            .get(thread.thread_id.as_str())
            .map(|kids| {
                kids.iter()
                    .copied()
                    .filter(|c| !visited.contains(c.thread_id.as_str()))
                    .collect()
            })
            .unwrap_or_default();

        let mut counted = BTreeSet::new();
        let (
            descendant_count,
            completed_descendant_count,
            running_descendant_count,
            pending_descendant_count,
            failed_descendant_count,
            unread_descendant_count,
            failed_unread_descendant_count,
        ) = collect_stats(
            thread.thread_id.as_str(),
            host_id,
            children_by_parent,
            visited,
            unread_threads,
            &mut counted,
        );
        let child_count = effective_children.len();
        let collapse_key = remote_parent_collapse_key(host_id, &thread.thread_id);
        let collapsed = child_count > 0 && collapsed_parents.contains(&collapse_key);

        out.push(SidebarRemoteTreeNode {
            remote: thread,
            depth,
            child_count,
            descendant_count,
            completed_descendant_count,
            running_descendant_count,
            pending_descendant_count,
            failed_descendant_count,
            unread_descendant_count,
            failed_unread_descendant_count,
            collapsed,
            is_last_sibling,
            ancestor_continuations: ancestor_continuations.clone(),
        });

        if collapsed {
            mark_visited(thread.thread_id.as_str(), children_by_parent, visited);
            return;
        }

        if depth >= 1 {
            ancestor_continuations.push(!is_last_sibling);
        }
        let len = effective_children.len();
        for (idx, child) in effective_children.into_iter().enumerate() {
            push_subtree(
                child,
                host_id,
                depth + 1,
                idx + 1 == len,
                ancestor_continuations,
                children_by_parent,
                collapsed_parents,
                unread_threads,
                visited,
                out,
            );
        }
        if depth >= 1 {
            ancestor_continuations.pop();
        }
    }

    let mut ancestor_continuations = Vec::new();
    let root_len = roots.len();
    for (idx, root) in roots.into_iter().enumerate() {
        push_subtree(
            root,
            host_id,
            0,
            idx + 1 == root_len,
            &mut ancestor_continuations,
            &children_by_parent,
            collapsed_parents,
            unread_threads,
            &mut visited,
            &mut out,
        );
    }

    if visited.len() < threads.len() {
        for &thread in threads {
            if !visited.contains(thread.thread_id.as_str()) {
                push_subtree(
                    thread,
                    host_id,
                    0,
                    true,
                    &mut ancestor_continuations,
                    &children_by_parent,
                    collapsed_parents,
                    unread_threads,
                    &mut visited,
                    &mut out,
                );
            }
        }
    }

    out
}

/// One root remote session and its visible descendants inside an expanded remote host group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarRemoteThreadFamily<'a> {
    pub root: SidebarRemoteTreeNode<'a>,
    pub descendants: Vec<SidebarRemoteTreeNode<'a>>,
    pub latest_activity_ms: i64,
}

/// Partitions flattened remote tree nodes into `(root, descendants)` families without changing
/// within-family display order.
pub fn group_sidebar_remote_thread_families<'a>(
    nodes: Vec<SidebarRemoteTreeNode<'a>>,
) -> Vec<(SidebarRemoteTreeNode<'a>, Vec<SidebarRemoteTreeNode<'a>>)> {
    let mut families: Vec<(SidebarRemoteTreeNode<'a>, Vec<SidebarRemoteTreeNode<'a>>)> = Vec::new();
    for node in nodes {
        if node.depth == 0 || families.is_empty() {
            families.push((node, Vec::new()));
        } else if let Some(current) = families.last_mut() {
            current.1.push(node);
        }
    }
    families
}

/// Organizes a remote host's threads into parent-child families sorted by subtree latest activity,
/// matching local workspace family grouping & collapse behavior (`WO-002`).
#[allow(dead_code)]
pub fn build_sidebar_remote_host_families<'a>(
    threads: &[&'a RemoteThreadSummary],
    host_id: &str,
    collapsed_parents: &BTreeSet<String>,
) -> Vec<SidebarRemoteThreadFamily<'a>> {
    build_sidebar_remote_host_families_with_detached(
        threads,
        host_id,
        collapsed_parents,
        &BTreeSet::new(),
    )
}

/// Organizes a remote host's threads into parent-child families while honoring `detached_threads` (`WO-018`).
pub fn build_sidebar_remote_host_families_with_detached<'a>(
    threads: &[&'a RemoteThreadSummary],
    host_id: &str,
    collapsed_parents: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
) -> Vec<SidebarRemoteThreadFamily<'a>> {
    build_sidebar_remote_host_families_with_unread(
        threads,
        host_id,
        collapsed_parents,
        detached_threads,
        &BTreeMap::new(),
    )
}

pub fn build_sidebar_remote_host_families_with_unread<'a>(
    threads: &[&'a RemoteThreadSummary],
    host_id: &str,
    collapsed_parents: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> Vec<SidebarRemoteThreadFamily<'a>> {
    if threads.is_empty() {
        return Vec::new();
    }
    let present_ids: BTreeSet<&str> = threads.iter().map(|t| t.thread_id.as_str()).collect();
    let mut children_by_parent: BTreeMap<&str, Vec<&RemoteThreadSummary>> = BTreeMap::new();
    for &rt in threads {
        if detached_threads.contains(&remote_thread_pref_key(host_id, &rt.thread_id)) {
            continue;
        }
        if let Some(pid) = rt
            .parent_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|pid| {
                !pid.is_empty() && *pid != rt.thread_id.as_str() && present_ids.contains(pid)
            })
        {
            children_by_parent.entry(pid).or_default().push(rt);
        }
    }

    let nodes = build_sidebar_remote_thread_tree_with_unread(
        threads,
        host_id,
        collapsed_parents,
        detached_threads,
        unread_threads,
    );
    let mut families: Vec<SidebarRemoteThreadFamily<'a>> =
        group_sidebar_remote_thread_families(nodes)
            .into_iter()
            .map(|(root, descendants)| {
                let (_, latest_activity_ms, _) = collect_remote_subtree_activity(
                    root.remote,
                    &children_by_parent,
                    unread_threads,
                );
                SidebarRemoteThreadFamily {
                    root,
                    descendants,
                    latest_activity_ms,
                }
            })
            .collect();
    families.sort_by(|a, b| {
        b.latest_activity_ms
            .cmp(&a.latest_activity_ms)
            .then_with(|| a.root.remote.thread_id.cmp(&b.root.remote.thread_id))
    });
    families
}

/// Resolves the active remote thread's parent + sibling/child family for the collapsed sidebar rail.
#[allow(dead_code)]
pub fn build_rail_remote_family<'a>(store: &'a WorkbenchStore) -> Vec<&'a RemoteThreadSummary> {
    build_rail_remote_family_with_detached(store, &BTreeSet::new())
}

/// Resolves the active remote thread's family for the collapsed sidebar rail while honoring
/// `detached_threads` (`WO-018`).
pub fn build_rail_remote_family_with_detached<'a>(
    store: &'a WorkbenchStore,
    detached_threads: &BTreeSet<String>,
) -> Vec<&'a RemoteThreadSummary> {
    let Some(active_remote) = store.active_remote_thread() else {
        return Vec::new();
    };
    let active_summary = &active_remote.summary;
    let host_threads: &[RemoteThreadSummary] = store
        .remote_host_states
        .get(&active_remote.host_id)
        .map_or(&[], |s| s.threads.as_slice());
    let active_detached = detached_threads.contains(&remote_thread_pref_key(
        &active_remote.host_id,
        &active_summary.thread_id,
    ));
    let parent = (!active_detached)
        .then(|| {
            active_summary
                .parent_thread_id
                .as_deref()
                .map(str::trim)
                .filter(|pid| !pid.is_empty() && *pid != active_summary.thread_id.as_str())
                .and_then(|pid| host_threads.iter().find(|t| t.thread_id == pid))
        })
        .flatten()
        .unwrap_or(active_summary);

    let mut items: Vec<&RemoteThreadSummary> = vec![parent];
    let mut children: Vec<&RemoteThreadSummary> = host_threads
        .iter()
        .filter(|t| {
            t.thread_id != parent.thread_id
                && !detached_threads
                    .contains(&remote_thread_pref_key(&active_remote.host_id, &t.thread_id))
                && t.parent_thread_id.as_deref().map(str::trim) == Some(parent.thread_id.as_str())
        })
        .collect();
    children.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.thread_id.cmp(&b.thread_id))
    });
    items.extend(children);
    if !items
        .iter()
        .any(|t| t.thread_id == active_summary.thread_id)
    {
        items.push(active_summary);
    }
    items
}

/// Deterministic collapse key for a remote shared workspace group (`WO-018`).
pub fn remote_workspace_collapse_key(host_id: &str, shared_workspace_id: &str) -> String {
    format!("remote_ws:{host_id}:{shared_workspace_id}")
}

/// One local root family shown either inside「置顶」or under its parent local workspace (`WO-018`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarLocalFamilyEntry<'a> {
    pub workspace_id: &'a str,
    pub workspace_name: &'a str,
    pub family: SidebarThreadFamily<'a>,
    pub activity: Option<ActiveSessionBadge>,
    pub latest_activity_ms: i64,
}

/// One remote root family shown either inside「置顶」or under its remote shared workspace (`WO-018`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarRemoteWorkspaceFamilyEntry<'a> {
    pub host_id: &'a str,
    pub host_display_name: String,
    pub peer_status: PeerConnectionStatus,
    pub transport: PeerTransportKind,
    pub shared_workspace_id: &'a str,
    pub family: SidebarRemoteThreadFamily<'a>,
    pub activity: Option<ActiveSessionBadge>,
}

/// Lightweight remote pending entry synthesized from synced `pending_interactions` when a paired
/// host has not loaded full threads yet (preserving zero-prefetch on boot).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarRemotePendingEntry {
    pub host_id: String,
    pub host_display_name: String,
    pub peer_status: PeerConnectionStatus,
    pub transport: PeerTransportKind,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub thread_title: String,
    pub harness: HarnessKind,
    pub first_interaction_id: String,
    pub first_summary: String,
    pub pending_count: usize,
    pub updated_at_ms: i64,
}

/// Unified entry inside the top「置顶」section combining pinned local and remote sessions (`WO-018`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarPinnedEntry<'a> {
    Local(SidebarLocalFamilyEntry<'a>),
    Remote(SidebarRemoteWorkspaceFamilyEntry<'a>),
    RemotePending(SidebarRemotePendingEntry),
}

impl<'a> SidebarPinnedEntry<'a> {
    pub fn sort_timestamp_ms(&self) -> i64 {
        match self {
            Self::Local(entry) => entry.latest_activity_ms,
            Self::Remote(entry) => entry.family.latest_activity_ms,
            Self::RemotePending(entry) => entry.updated_at_ms,
        }
    }

    fn sort_tiebreak_key(&self) -> (&str, &str) {
        match self {
            Self::Local(entry) => ("", entry.family.root.thread.id.as_str()),
            Self::Remote(entry) => (entry.host_id, entry.family.root.remote.thread_id.as_str()),
            Self::RemotePending(entry) => (entry.host_id.as_str(), entry.thread_id.as_str()),
        }
    }
}

/// One visible local workspace section, always retaining 0-thread empty workspaces (`WO-018`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarLocalWorkspaceSection<'a> {
    pub workspace: &'a WorkspaceProject,
    /// Non-pinned thread families belonging to this workspace, sorted by latest activity DESC.
    pub families: Vec<SidebarLocalFamilyEntry<'a>>,
    /// Total filtered threads in this workspace (including pinned ones surfaced in「置顶」).
    pub total_thread_count: usize,
    /// Number of filtered threads from this workspace currently surfaced in「置顶」.
    pub pinned_thread_count: usize,
    /// Number of root families from this workspace currently surfaced in「置顶」(`WO-112`).
    pub pinned_root_count: usize,
    /// Pref keys of unread threads belonging to this workspace (`WO-029`).
    pub unread_thread_keys: Vec<String>,
}

/// One visible remote shared workspace section grouped by `(host_id, shared_workspace_id)` (`WO-018`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarRemoteWorkspaceSection<'a> {
    pub host_id: &'a str,
    pub host_display_name: String,
    pub peer_status: PeerConnectionStatus,
    pub transport: PeerTransportKind,
    pub shared_workspace_id: String,
    /// Human-friendly remote workspace display name synced via `list_shared_workspaces`,
    /// falling back to `shared_workspace_id` when not yet synced.
    pub workspace_name: String,
    pub families: Vec<SidebarRemoteWorkspaceFamilyEntry<'a>>,
    pub pending_unloaded: Vec<SidebarRemotePendingEntry>,
    pub total_thread_count: usize,
    pub pinned_thread_count: usize,
    pub latest_activity_ms: i64,
    /// Pref keys of unread remote threads belonging to this shared workspace (`WO-029`).
    pub unread_thread_keys: Vec<String>,
}

/// Unified workspace section in the sidebar「工作区」area (`WO-018`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarWorkspaceSection<'a> {
    Local(SidebarLocalWorkspaceSection<'a>),
    Remote(SidebarRemoteWorkspaceSection<'a>),
}

/// Complete redesigned left-sidebar projection (`WO-018`):
///
/// 1. Honors `015` top host filter tabs (`Local` / `Remote(host_id)` / `All`);
/// 2. Surfaces pinned sessions (local & remote) in a dedicated top「置顶」section without duplication;
/// 3. Shows every visible workspace (including 0-thread empty local workspaces and remote shared
///    workspaces) with its unified parent-child session tree (`002`) and detached child promotion;
/// 4. Eliminates the redundant dual active/recent split — live state is expressed inline per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarProjection<'a> {
    pub effective_filter: SidebarHostFilter,
    pub pinned_entries: Vec<SidebarPinnedEntry<'a>>,
    pub workspaces: Vec<SidebarWorkspaceSection<'a>>,
}

fn collect_local_subtree_activity(
    root: &ThreadSummary,
    children_by_parent: &BTreeMap<&str, Vec<&ThreadSummary>>,
    store: &WorkbenchStore,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> (Option<ActiveSessionBadge>, i64) {
    let mut best = classify_local_thread_activity(root, store, unread_threads);
    let mut latest_ms = root.updated_at_ms;
    let mut stack = vec![root.id.as_str()];
    let mut seen = BTreeSet::new();
    seen.insert(root.id.as_str());

    while let Some(pid) = stack.pop() {
        if let Some(children) = children_by_parent.get(pid) {
            for &child in children {
                if !seen.insert(child.id.as_str()) {
                    continue;
                }
                latest_ms = latest_ms.max(child.updated_at_ms);
                if let Some(badge) = classify_local_thread_activity(child, store, unread_threads) {
                    best = Some(match best {
                        Some(cur) => cur.min(badge),
                        None => badge,
                    });
                }
                stack.push(child.id.as_str());
            }
        }
    }
    (best, latest_ms)
}

fn collect_remote_subtree_activity(
    root: &RemoteThreadSummary,
    children_by_parent: &BTreeMap<&str, Vec<&RemoteThreadSummary>>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> (Option<ActiveSessionBadge>, i64, Vec<String>) {
    let mut best = classify_remote_thread_activity(root, unread_threads);
    let mut latest_ms = root.updated_at_ms;
    let mut ids = vec![root.thread_id.clone()];
    let mut stack = vec![root.thread_id.as_str()];
    let mut seen = BTreeSet::new();
    seen.insert(root.thread_id.as_str());

    while let Some(pid) = stack.pop() {
        if let Some(children) = children_by_parent.get(pid) {
            for &child in children {
                if !seen.insert(child.thread_id.as_str()) {
                    continue;
                }
                ids.push(child.thread_id.clone());
                latest_ms = latest_ms.max(child.updated_at_ms);
                if let Some(badge) = classify_remote_thread_activity(child, unread_threads) {
                    best = Some(match best {
                        Some(cur) => cur.min(badge),
                        None => badge,
                    });
                }
                stack.push(child.thread_id.as_str());
            }
        }
    }
    (best, latest_ms, ids)
}

/// Partitions a slice of local threads into disjoint `(pinned_threads, normal_threads)` subsets
/// according to effective parent links (respecting `detached_threads`) so pinned subtrees move
/// cleanly into「置顶」with zero duplication.
fn partition_local_pinned_threads<'a>(
    threads: &[&'a ThreadSummary],
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
) -> (Vec<&'a ThreadSummary>, Vec<&'a ThreadSummary>) {
    if pinned_threads.is_empty() || threads.is_empty() {
        return (Vec::new(), threads.to_vec());
    }
    let present_ids: BTreeSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
    let mut effective_parent: BTreeMap<&str, &str> = BTreeMap::new();
    for &t in threads {
        if detached_threads.contains(&local_thread_pref_key(&t.id)) {
            continue;
        }
        if let Some(pid) = t
            .parent_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|pid| !pid.is_empty() && *pid != t.id.as_str() && present_ids.contains(pid))
        {
            effective_parent.insert(t.id.as_str(), pid);
        }
    }

    let mut pinned_subset = Vec::new();
    let mut normal_subset = Vec::new();
    for &t in threads {
        let mut cursor = Some(t.id.as_str());
        let mut seen = BTreeSet::new();
        let mut in_pinned = false;
        while let Some(id) = cursor {
            if !seen.insert(id) {
                break;
            }
            if pinned_threads.contains(&local_thread_pref_key(id)) {
                in_pinned = true;
                break;
            }
            cursor = effective_parent.get(id).copied();
        }
        if in_pinned {
            pinned_subset.push(t);
        } else {
            normal_subset.push(t);
        }
    }
    (pinned_subset, normal_subset)
}

/// Partitions a slice of remote threads into disjoint `(pinned_threads, normal_threads)` subsets
/// respecting `detached_threads` so pinned subtrees move into「置顶」without duplication.
fn partition_remote_pinned_threads<'a>(
    threads: &[&'a RemoteThreadSummary],
    host_id: &str,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
) -> (Vec<&'a RemoteThreadSummary>, Vec<&'a RemoteThreadSummary>) {
    if pinned_threads.is_empty() || threads.is_empty() {
        return (Vec::new(), threads.to_vec());
    }
    let present_ids: BTreeSet<&str> = threads.iter().map(|t| t.thread_id.as_str()).collect();
    let mut effective_parent: BTreeMap<&str, &str> = BTreeMap::new();
    for &rt in threads {
        if detached_threads.contains(&remote_thread_pref_key(host_id, &rt.thread_id)) {
            continue;
        }
        if let Some(pid) = rt
            .parent_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|pid| {
                !pid.is_empty() && *pid != rt.thread_id.as_str() && present_ids.contains(pid)
            })
        {
            effective_parent.insert(rt.thread_id.as_str(), pid);
        }
    }

    let mut pinned_subset = Vec::new();
    let mut normal_subset = Vec::new();
    for &rt in threads {
        let mut cursor = Some(rt.thread_id.as_str());
        let mut seen = BTreeSet::new();
        let mut in_pinned = false;
        while let Some(id) = cursor {
            if !seen.insert(id) {
                break;
            }
            if pinned_threads.contains(&remote_thread_pref_key(host_id, id)) {
                in_pinned = true;
                break;
            }
            cursor = effective_parent.get(id).copied();
        }
        if in_pinned {
            pinned_subset.push(rt);
        } else {
            normal_subset.push(rt);
        }
    }
    (pinned_subset, normal_subset)
}

fn build_local_workspace_family_entries<'a>(
    store: &'a WorkbenchStore,
    workspace: &'a WorkspaceProject,
    threads: &[&'a ThreadSummary],
    collapsed_parents: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> Vec<SidebarLocalFamilyEntry<'a>> {
    if threads.is_empty() {
        return Vec::new();
    }
    let present_ids: BTreeSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
    let mut children_by_parent: BTreeMap<&str, Vec<&ThreadSummary>> = BTreeMap::new();
    for &thread in threads {
        if detached_threads.contains(&local_thread_pref_key(&thread.id)) {
            continue;
        }
        if let Some(pid) = thread
            .parent_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|pid| !pid.is_empty() && *pid != thread.id.as_str() && present_ids.contains(pid))
        {
            children_by_parent.entry(pid).or_default().push(thread);
        }
    }

    let tree_nodes = build_sidebar_thread_tree_with_unread(
        threads,
        collapsed_parents,
        detached_threads,
        unread_threads,
    );
    let mut entries: Vec<SidebarLocalFamilyEntry<'a>> = group_sidebar_thread_families(tree_nodes)
        .into_iter()
        .map(|family| {
            let (mut activity, latest_activity_ms) = collect_local_subtree_activity(
                family.root.thread,
                &children_by_parent,
                store,
                unread_threads,
            );
            if family.root.pending_descendant_count > 0 {
                activity = Some(ActiveSessionBadge::PendingApproval);
            } else if family.root.running_descendant_count > 0 {
                activity = Some(match activity {
                    Some(cur) => cur.min(ActiveSessionBadge::Running),
                    None => ActiveSessionBadge::Running,
                });
            }
            SidebarLocalFamilyEntry {
                workspace_id: workspace.id.as_str(),
                workspace_name: workspace.name.as_str(),
                family,
                activity,
                latest_activity_ms,
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        b.latest_activity_ms
            .cmp(&a.latest_activity_ms)
            .then_with(|| a.family.root.thread.id.cmp(&b.family.root.thread.id))
    });
    entries
}

#[allow(clippy::too_many_arguments)]
fn build_remote_workspace_family_entries<'a>(
    host_id: &'a str,
    host_display_name: &str,
    peer_status: PeerConnectionStatus,
    transport: PeerTransportKind,
    shared_workspace_id: &'a str,
    threads: &[&'a RemoteThreadSummary],
    collapsed_parents: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> Vec<SidebarRemoteWorkspaceFamilyEntry<'a>> {
    if threads.is_empty() {
        return Vec::new();
    }
    let present_ids: BTreeSet<&str> = threads.iter().map(|t| t.thread_id.as_str()).collect();
    let mut children_by_parent: BTreeMap<&str, Vec<&RemoteThreadSummary>> = BTreeMap::new();
    for &rt in threads {
        if detached_threads.contains(&remote_thread_pref_key(host_id, &rt.thread_id)) {
            continue;
        }
        if let Some(pid) = rt
            .parent_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|pid| {
                !pid.is_empty() && *pid != rt.thread_id.as_str() && present_ids.contains(pid)
            })
        {
            children_by_parent.entry(pid).or_default().push(rt);
        }
    }

    build_sidebar_remote_host_families_with_unread(
        threads,
        host_id,
        collapsed_parents,
        detached_threads,
        unread_threads,
    )
    .into_iter()
    .map(|family| {
        let (mut activity, _, _) =
            collect_remote_subtree_activity(family.root.remote, &children_by_parent, unread_threads);
        if family.root.pending_descendant_count > 0 {
            activity = Some(ActiveSessionBadge::PendingApproval);
        } else if family.root.running_descendant_count > 0 {
            activity = Some(match activity {
                Some(cur) => cur.min(ActiveSessionBadge::Running),
                None => ActiveSessionBadge::Running,
            });
        }
        SidebarRemoteWorkspaceFamilyEntry {
            host_id,
            host_display_name: host_display_name.to_string(),
            peer_status,
            transport,
            shared_workspace_id,
            family,
            activity,
        }
    })
    .collect()
}

/// Projects the redesigned left sidebar (`WO-018`): top「置顶」section + unified「工作区」sections
/// scoped by the active `015` host tab (`Local` / `Remote(host_id)` / `All`).
pub fn build_sidebar_projection<'a>(
    store: &'a WorkbenchStore,
    collapsed_parents: &BTreeSet<String>,
    host_filter: &SidebarHostFilter,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    hidden_workspaces: &BTreeSet<String>,
) -> SidebarProjection<'a> {
    build_sidebar_projection_with_unread(
        store,
        collapsed_parents,
        host_filter,
        pinned_threads,
        detached_threads,
        hidden_workspaces,
        &BTreeMap::new(),
    )
}

/// Projects the left sidebar with independent turn unread marks (`WO-018`, `WO-029`).
pub fn build_sidebar_projection_with_unread<'a>(
    store: &'a WorkbenchStore,
    collapsed_parents: &BTreeSet<String>,
    host_filter: &SidebarHostFilter,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    hidden_workspaces: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
) -> SidebarProjection<'a> {
    let effective_filter = resolve_sidebar_host_filter(host_filter, &store.paired_peers);
    let include_local = matches!(
        effective_filter,
        SidebarHostFilter::Local | SidebarHostFilter::All
    );
    let mut pinned_entries: Vec<SidebarPinnedEntry<'a>> = Vec::new();
    let mut local_sections: Vec<SidebarWorkspaceSection<'a>> = Vec::new();
    let mut remote_sections: Vec<SidebarRemoteWorkspaceSection<'a>> = Vec::new();

    if include_local {
        let groups = sidebar_workspace_groups(store);
        for group in groups {
            if hidden_workspaces.contains(&group.workspace.id) {
                continue;
            }
            let group_threads: Vec<&ThreadSummary> =
                if store.filter.inbox_only && !detached_threads.is_empty() {
                    retain_active_threads_with_ancestors(
                        &group.threads,
                        |t| t.id.as_str(),
                        |t| {
                            if detached_threads.contains(&local_thread_pref_key(&t.id)) {
                                None
                            } else {
                                t.parent_thread_id.as_deref()
                            }
                        },
                        |t| is_local_thread_active_for_filter(t, store),
                        |_| true,
                    )
                } else {
                    group.threads
                };
            if store.filter.inbox_only && group_threads.is_empty() {
                continue;
            }
            let (pinned_subset, mut normal_subset) =
                partition_local_pinned_threads(&group_threads, pinned_threads, detached_threads);
            if store.filter.inbox_only && !pinned_subset.is_empty() {
                normal_subset = retain_active_threads_with_ancestors(
                    &normal_subset,
                    |t| t.id.as_str(),
                    |t| {
                        if detached_threads.contains(&local_thread_pref_key(&t.id)) {
                            None
                        } else {
                            t.parent_thread_id.as_deref()
                        }
                    },
                    |t| is_local_thread_active_for_filter(t, store),
                    |_| true,
                );
            }
            let total_thread_count = pinned_subset.len() + normal_subset.len();
            if store.filter.inbox_only && total_thread_count == 0 {
                continue;
            }
            let unread_thread_keys: Vec<String> = pinned_subset
                .iter()
                .chain(normal_subset.iter())
                .map(|t| local_thread_pref_key(&t.id))
                .filter(|k| unread_threads.contains_key(k))
                .collect();
            let pinned_thread_count = pinned_subset.len();

            let pinned_families = build_local_workspace_family_entries(
                store,
                group.workspace,
                &pinned_subset,
                collapsed_parents,
                detached_threads,
                unread_threads,
            );
            let pinned_root_count = pinned_families.len();
            for entry in pinned_families {
                pinned_entries.push(SidebarPinnedEntry::Local(entry));
            }

            let families = build_local_workspace_family_entries(
                store,
                group.workspace,
                &normal_subset,
                collapsed_parents,
                detached_threads,
                unread_threads,
            );
            local_sections.push(SidebarWorkspaceSection::Local(SidebarLocalWorkspaceSection {
                workspace: group.workspace,
                families,
                total_thread_count,
                pinned_thread_count,
                pinned_root_count,
                unread_thread_keys,
            }));
        }
    }

    let search_needle = store.filter.search_query.trim().to_lowercase();
    let include_remote_host = |host_id: &str| -> bool {
        match &effective_filter {
            SidebarHostFilter::Local => false,
            SidebarHostFilter::All => true,
            SidebarHostFilter::Remote(target) => target == host_id,
        }
    };

    for peer in &store.paired_peers {
        if peer.revoked || !include_remote_host(&peer.host_id) {
            continue;
        }
        let peer_status = store.peer_connection_status(peer);
        let transport = store.peer_transport_kind(peer);
        let host_display_name = store.peer_display_name(&peer.host_id);
        let host_state = store.remote_host_states.get(&peer.host_id);
        let ws_names: BTreeMap<&str, &str> = host_state
            .map(|hs| {
                hs.shared_workspaces
                    .iter()
                    .map(|sw| (sw.shared_workspace_id.as_str(), sw.name.as_str()))
                    .collect()
            })
            .unwrap_or_default();

        // Collect all candidate remote threads on this peer (loaded threads + currently active
        // remote thread if not already in `hs.threads`) before filtering so active-session
        // ancestor retention matches local workspaces identically (`WO-106`).
        let mut all_host_threads: Vec<&'a RemoteThreadSummary> = host_state
            .map(|hs| hs.threads.iter().collect())
            .unwrap_or_default();
        if let Some(active_remote) = store.active_remote_thread.as_ref()
            && active_remote.host_id == peer.host_id
            && !all_host_threads
                .iter()
                .any(|t| t.thread_id == active_remote.summary.thread_id)
        {
            all_host_threads.push(&active_remote.summary);
        }

        let mut all_by_ws: BTreeMap<&'a str, Vec<&'a RemoteThreadSummary>> = BTreeMap::new();
        for &rt in &all_host_threads {
            all_by_ws
                .entry(rt.shared_workspace_id.as_str())
                .or_default()
                .push(rt);
        }

        let matched_base_ids: BTreeSet<&'a str> = if search_needle.is_empty() {
            BTreeSet::new()
        } else {
            host_state
                .map(|hs| {
                    filter_remote_threads(&hs.threads, &store.filter.search_query)
                        .into_iter()
                        .map(|t| t.thread_id.as_str())
                        .collect()
                })
                .unwrap_or_default()
        };
        let host_matches_search = !search_needle.is_empty()
            && host_display_name.to_lowercase().contains(&search_needle);
        let remote_matches_search = |t: &RemoteThreadSummary| -> bool {
            search_needle.is_empty()
                || host_matches_search
                || matched_base_ids.contains(t.thread_id.as_str())
                || t.title.to_lowercase().contains(&search_needle)
                || t.shared_workspace_id
                    .to_lowercase()
                    .contains(&search_needle)
                || t.thread_id.to_lowercase().contains(&search_needle)
                || ws_names
                    .get(t.shared_workspace_id.as_str())
                    .is_some_and(|name| name.to_lowercase().contains(&search_needle))
        };

        let mut threads_by_ws: BTreeMap<&'a str, Vec<&'a RemoteThreadSummary>> = BTreeMap::new();
        let mut loaded_ids: BTreeSet<&'a str> = BTreeSet::new();
        for (ws_id, ws_all) in all_by_ws {
            let filtered: Vec<&'a RemoteThreadSummary> = if store.filter.inbox_only {
                retain_active_threads_with_ancestors(
                    &ws_all,
                    |t| t.thread_id.as_str(),
                    |t| {
                        if detached_threads
                            .contains(&remote_thread_pref_key(&peer.host_id, &t.thread_id))
                        {
                            None
                        } else {
                            t.parent_thread_id.as_deref()
                        }
                    },
                    |t| is_remote_thread_active_for_filter(t),
                    |t| remote_matches_search(t),
                )
            } else {
                ws_all
                    .into_iter()
                    .filter(|&t| remote_matches_search(t))
                    .collect()
            };
            if !filtered.is_empty() {
                for &rt in &filtered {
                    loaded_ids.insert(rt.thread_id.as_str());
                }
                threads_by_ws.insert(ws_id, filtered);
            }
        }

        // Collect synced unloaded remote pending interactions grouped by `shared_workspace_id`.
        let mut pending_by_ws: BTreeMap<String, Vec<SidebarRemotePendingEntry>> = BTreeMap::new();
        if let Some(host_state) = host_state {
            let mut pending_by_thread: BTreeMap<&str, SidebarRemotePendingEntry> = BTreeMap::new();
            for item in &host_state.pending_interactions {
                if loaded_ids.contains(item.thread_id.as_str()) {
                    continue;
                }
                if !search_needle.is_empty()
                    && !item.thread_title.to_lowercase().contains(&search_needle)
                    && !item.summary.to_lowercase().contains(&search_needle)
                    && !item
                        .shared_workspace_id
                        .to_lowercase()
                        .contains(&search_needle)
                    && !ws_names
                        .get(item.shared_workspace_id.as_str())
                        .is_some_and(|name| name.to_lowercase().contains(&search_needle))
                    && !host_display_name.to_lowercase().contains(&search_needle)
                {
                    continue;
                }
                pending_by_thread
                    .entry(item.thread_id.as_str())
                    .and_modify(|entry| {
                        entry.pending_count += 1;
                        if item.updated_at_ms > entry.updated_at_ms {
                            entry.updated_at_ms = item.updated_at_ms;
                            entry.first_interaction_id = item.interaction_id.clone();
                            entry.first_summary = item.summary.clone();
                        }
                    })
                    .or_insert_with(|| SidebarRemotePendingEntry {
                        host_id: peer.host_id.clone(),
                        host_display_name: host_display_name.clone(),
                        peer_status,
                        transport,
                        shared_workspace_id: item.shared_workspace_id.clone(),
                        thread_id: item.thread_id.clone(),
                        thread_title: item.thread_title.clone(),
                        harness: item.harness,
                        first_interaction_id: item.interaction_id.clone(),
                        first_summary: item.summary.clone(),
                        pending_count: 1,
                        updated_at_ms: item.updated_at_ms,
                    });
            }
            for entry in pending_by_thread.into_values() {
                pending_by_ws
                    .entry(entry.shared_workspace_id.clone())
                    .or_default()
                    .push(entry);
            }
        }

        let mut all_ws_ids: BTreeSet<String> = threads_by_ws
            .keys()
            .map(|s| (*s).to_string())
            .chain(pending_by_ws.keys().cloned())
            .collect();
        // Include synced authorized shared workspaces from the remote peer even when they currently
        // have 0 remote threads (`WO-018` R-018).
        if let Some(hs) = host_state {
            for sw in &hs.shared_workspaces {
                if sw.shared_workspace_id.trim().is_empty() {
                    continue;
                }
                let has_activity = threads_by_ws.contains_key(sw.shared_workspace_id.as_str())
                    || pending_by_ws.contains_key(&sw.shared_workspace_id);
                let ws_matches_search = !search_needle.is_empty()
                    && !store.filter.inbox_only
                    && (sw.name.to_lowercase().contains(&search_needle)
                        || sw
                            .shared_workspace_id
                            .to_lowercase()
                            .contains(&search_needle)
                        || host_display_name.to_lowercase().contains(&search_needle));
                if (!store.filter.inbox_only && search_needle.is_empty())
                    || has_activity
                    || ws_matches_search
                {
                    all_ws_ids.insert(sw.shared_workspace_id.clone());
                }
            }
        }

        for sw_id in all_ws_ids {
            let ws_threads = threads_by_ws
                .get(sw_id.as_str())
                .cloned()
                .unwrap_or_default();
            let ws_pending = pending_by_ws.remove(&sw_id).unwrap_or_default();
            let workspace_name = ws_names
                .get(sw_id.as_str())
                .map(|name| name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| sw_id.clone());

            let (pinned_subset, mut normal_subset) = partition_remote_pinned_threads(
                &ws_threads,
                &peer.host_id,
                pinned_threads,
                detached_threads,
            );
            if store.filter.inbox_only && !pinned_subset.is_empty() {
                normal_subset = retain_active_threads_with_ancestors(
                    &normal_subset,
                    |t| t.thread_id.as_str(),
                    |t| {
                        if detached_threads
                            .contains(&remote_thread_pref_key(&peer.host_id, &t.thread_id))
                        {
                            None
                        } else {
                            t.parent_thread_id.as_deref()
                        }
                    },
                    |t| is_remote_thread_active_for_filter(t),
                    |_| true,
                );
            }
            let total_thread_count =
                pinned_subset.len() + normal_subset.len() + ws_pending.len();
            let mut pinned_thread_count = pinned_subset.len();

            let sw_ref: &'a str = ws_threads
                .first()
                .map(|t| t.shared_workspace_id.as_str())
                .unwrap_or("");
            if !pinned_subset.is_empty() {
                for entry in build_remote_workspace_family_entries(
                    peer.host_id.as_str(),
                    &host_display_name,
                    peer_status,
                    transport,
                    sw_ref,
                    &pinned_subset,
                    collapsed_parents,
                    detached_threads,
                    unread_threads,
                ) {
                    pinned_entries.push(SidebarPinnedEntry::Remote(entry));
                }
            }

            let families = if normal_subset.is_empty() {
                Vec::new()
            } else {
                build_remote_workspace_family_entries(
                    peer.host_id.as_str(),
                    &host_display_name,
                    peer_status,
                    transport,
                    sw_ref,
                    &normal_subset,
                    collapsed_parents,
                    detached_threads,
                    unread_threads,
                )
            };

            let mut normal_pending = Vec::new();
            for item in ws_pending {
                if pinned_threads.contains(&remote_thread_pref_key(&item.host_id, &item.thread_id))
                {
                    pinned_thread_count += 1;
                    pinned_entries.push(SidebarPinnedEntry::RemotePending(item));
                } else {
                    normal_pending.push(item);
                }
            }
            normal_pending.sort_by(|a, b| {
                b.updated_at_ms
                    .cmp(&a.updated_at_ms)
                    .then_with(|| a.thread_id.cmp(&b.thread_id))
            });

            let latest_activity_ms = pinned_subset
                .iter()
                .chain(normal_subset.iter())
                .map(|t| t.updated_at_ms)
                .chain(normal_pending.iter().map(|p| p.updated_at_ms))
                .max()
                .unwrap_or(0);
            let unread_thread_keys: Vec<String> = pinned_subset
                .iter()
                .chain(normal_subset.iter())
                .map(|t| remote_thread_pref_key(&peer.host_id, &t.thread_id))
                .filter(|k| unread_threads.contains_key(k))
                .collect();

            remote_sections.push(SidebarRemoteWorkspaceSection {
                host_id: peer.host_id.as_str(),
                host_display_name: host_display_name.clone(),
                peer_status,
                transport,
                shared_workspace_id: sw_id,
                workspace_name,
                families,
                pending_unloaded: normal_pending,
                total_thread_count,
                pinned_thread_count,
                latest_activity_ms,
                unread_thread_keys,
            });
        }
    }

    pinned_entries.sort_by(|a, b| {
        b.sort_timestamp_ms()
            .cmp(&a.sort_timestamp_ms())
            .then_with(|| a.sort_tiebreak_key().cmp(&b.sort_tiebreak_key()))
    });

    remote_sections.sort_by(|a, b| {
        b.latest_activity_ms
            .cmp(&a.latest_activity_ms)
            .then_with(|| a.host_id.cmp(b.host_id))
            .then_with(|| a.workspace_name.cmp(&b.workspace_name))
            .then_with(|| a.shared_workspace_id.cmp(&b.shared_workspace_id))
    });

    let mut workspaces = local_sections;
    workspaces.extend(remote_sections.into_iter().map(SidebarWorkspaceSection::Remote));

    SidebarProjection {
        effective_filter,
        pinned_entries,
        workspaces,
    }
}

pub struct SidebarRenderProps<'a> {
    pub width: f32,
    pub store: &'a WorkbenchStore,
    pub local_connected: bool,
    pub default_new_thread_harness: HarnessKind,
    pub filter_open: bool,
    pub search_input: &'a Entity<InputState>,
    pub inline_workspace_path_open: bool,
    pub collapsed_workspaces: &'a BTreeSet<String>,
    pub expanded_workspace_threads: &'a HashSet<String>,
    pub loading_workspace_threads: &'a HashSet<String>,
    pub workspace_thread_counts: &'a BTreeMap<String, WorkspaceThreadCounts>,
    pub stashed_empty_draft_workspaces: &'a BTreeSet<String>,
    pub collapsed_parent_threads: &'a BTreeSet<String>,
    pub pinned_threads: &'a BTreeSet<String>,
    pub detached_threads: &'a BTreeSet<String>,
    pub hidden_workspaces: &'a BTreeSet<String>,
    pub unread_threads: &'a BTreeMap<String, TurnOutcome>,
    pub last_turn_outcomes: &'a BTreeMap<String, TurnOutcome>,
    pub peer_host_groups: &'a PeerHostGroupState,
    pub host_filter: &'a SidebarHostFilter,
    pub workspace_path_input: &'a Entity<InputState>,
    pub sidebar_scroll: &'a gpui::ScrollHandle,
    pub focus_rings: &'a crate::theme::FocusRingRegistry,
}

/// Keep the active family reachable while the full tree is temporarily folded.
/// When `hide_family` is `true` (`SessionNavMode::Tabs`, `WO-026`), the rail hides the
/// redundant family list and acts purely as a compact utility rail (New / Search / Settings).
pub(crate) fn render_rail(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    detached_threads: &BTreeSet<String>,
    hide_family: bool,
    focus: &crate::theme::FocusRingRegistry,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let button = |id: &'static str, icon: IconName, label: &'static str| {
        crate::theme::with_neutral_focus(
            div()
                .id(id)
                .size(px(34.))
                .flex_shrink_0()
                .rounded(theme.r_md)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(15.))
                        .text_color(theme.text_muted),
                ),
            &focus.handle(id, cx),
            theme,
        )
    };
    let active = store
        .active_thread()
        .filter(|_| store.active_remote_thread().is_none());
    let active_detached = active.is_some_and(|t| {
        detached_threads.contains(&local_thread_pref_key(&t.id))
    });
    let parent = (!active_detached)
        .then(|| {
            active
                .and_then(|t| t.parent_thread_id.as_deref())
                .and_then(|id| store.threads.iter().find(|t| t.id == id))
        })
        .flatten()
        .or(active);
    let mut family = div()
        .id("rail-family")
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(4.));
    if let Some(active_remote) = store.active_remote_thread() {
        let host_display = store.peer_display_name(&active_remote.host_id);
        for (index, remote) in
            build_rail_remote_family_with_detached(store, detached_threads)
                .into_iter()
                .enumerate()
        {
            let host_id = remote.host_id.clone();
            let thread_id = remote.thread_id.clone();
            let sw_id = remote.shared_workspace_id.clone();
            let selected = active_remote.host_id == remote.host_id
                && active_remote.summary.thread_id == remote.thread_id;
            let harness_icon = SidebarHarnessIcon::from_harness_and_model(remote.harness, None);
            let title = format!(
                "{} · {} · {} · {}",
                remote.title,
                harness_icon.label(),
                host_display,
                remote.state.label()
            );
            let cell: AnyElement = render_harness_icon(
                theme,
                harness_icon,
                if index == 0 { 16.0 } else { 14.0 },
            )
            .into_any_element();
            let key = format!("rail-remote-thread-{index}");
            let handle = focus.handle(&key, cx);
            family = family.child(crate::theme::with_neutral_focus(
                div()
                    .id(SharedString::from(key))
                    .relative()
                    .size(px(34.))
                    .flex_shrink_0()
                    .rounded(theme.r_md)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(theme.typo.caption_size))
                    .font_features(theme.tabular_nums())
                    .text_color(if selected {
                        theme.text
                    } else {
                        theme.text_muted
                    })
                    .when(selected, |el| {
                        el.bg(theme.active).child(selection_mark(theme))
                    })
                    .when(!selected, |el| el.hover(|s| s.bg(theme.hover)))
                    .tooltip(move |window, cx| Tooltip::new(title.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_remote_thread(
                            host_id.clone(),
                            thread_id.clone(),
                            Some(sw_id.clone()),
                            window,
                            cx,
                        )
                    }))
                    .child(cell)
                    .when_some(
                        tree_status(
                            &remote.state,
                            remote.pending_interaction_count > 0,
                            remote.delegation_phase,
                        )
                        .filter(|s| matches!(s, TreeStatus::Running | TreeStatus::Pending)),
                        |el, status| {
                            el.child(
                                div()
                                    .absolute()
                                    .top(px(4.))
                                    .right(px(4.))
                                    .child(render_tree_status(theme, status)),
                            )
                        },
                    ),
                &handle,
                theme,
            ));
        }
    } else if let Some(parent) = parent {
        let mut rail_children: Vec<&ThreadSummary> = store
            .threads
            .iter()
            .filter(|t| {
                t.id != parent.id
                    && !detached_threads.contains(&local_thread_pref_key(&t.id))
                    && t.parent_thread_id.as_deref() == Some(parent.id.as_str())
            })
            .collect();
        rail_children.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        for (index, thread) in std::iter::once(parent).chain(rail_children).enumerate() {
            let id = thread.id.clone();
            let selected = active.is_some_and(|t| t.id == id);
            let harness_icon = SidebarHarnessIcon::from_harness_and_model(
                thread.harness,
                thread.model_id.as_deref(),
            );
            let title = format!(
                "{} · {} · {}",
                thread.title,
                harness_icon.label(),
                local_sidebar_state(thread).label()
            );
            let cell: AnyElement = render_harness_icon(
                theme,
                harness_icon,
                if index == 0 { 16.0 } else { 14.0 },
            )
            .into_any_element();
            let key = format!("rail-thread-{index}");
            let handle = focus.handle(&key, cx);
            family = family.child(crate::theme::with_neutral_focus(
                div()
                    .id(SharedString::from(key))
                    .relative()
                    .size(px(34.))
                    .flex_shrink_0()
                    .rounded(theme.r_md)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(theme.typo.caption_size))
                    .font_features(theme.tabular_nums())
                    .text_color(if selected {
                        theme.text
                    } else {
                        theme.text_muted
                    })
                    .when(selected, |el| {
                        el.bg(theme.active).child(selection_mark(theme))
                    })
                    .when(!selected, |el| el.hover(|s| s.bg(theme.hover)))
                    .tooltip(move |window, cx| Tooltip::new(title.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_thread(id.clone(), None, window, cx)
                    }))
                    .child(cell)
                    .when_some(
                        local_tree_status(thread)
                            .filter(|s| matches!(s, TreeStatus::Running | TreeStatus::Pending)),
                        |el, status| {
                            el.child(
                                div()
                                    .absolute()
                                    .top(px(4.))
                                    .right(px(4.))
                                    .child(render_tree_status(theme, status)),
                            )
                        },
                    ),
                &handle,
                theme,
            ));
        }
    }
    div()
        .id("workbench-rail")
        .w(px(56.))
        .h_full()
        .pt(px(8.))
        .pb(px(10.))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(8.))
        .child(crate::theme::with_neutral_focus(
            div()
                .id("rail-new")
                .size(px(34.))
                .flex_shrink_0()
                .rounded(theme.r_md)
                .bg(theme.brand)
                .border_1()
                .border_color(theme.brand_press.opacity(0.35))
                .shadow(theme.sh_xs.clone())
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(theme.brand_hover))
                .active(|s| s.bg(theme.brand_press))
                .tooltip(|window, cx| {
                    Tooltip::new(crate::shortcut_label("新建会话 · Ctrl+N")).build(window, cx)
                })
                .on_click(
                    cx.listener(|this, _, window, cx| this.start_new_thread(None, window, cx)),
                )
                .child(
                    svg()
                        .path(IconName::Plus.path())
                        .size(px(16.))
                        .text_color(theme.brand_fg),
                ),
            &focus.handle("rail-new", cx),
            theme,
        ))
        .child(
            button("rail-search", IconName::Search, "筛选侧栏会话")
                .on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar_filter(window, cx))),
        )
        .child(div().w(px(24.)).h(px(1.)).bg(theme.line))
        .when(!hide_family, |rail| rail.child(family))
        .when(hide_family, |rail| rail.child(div().flex_1().min_h(px(0.))))
        .child(
            button(
                "rail-theme",
                if theme.mode == ThemeMode::Dark {
                    IconName::Sun
                } else {
                    IconName::Moon
                },
                "切换明暗",
            )
            .on_click(cx.listener(|this, _, window, cx| this.toggle_theme(window, cx))),
        )
        .child(
            button("rail-settings", IconName::Settings, "设置")
                .on_click(cx.listener(|this, _, _, cx| this.open_settings(None, cx))),
        )
        .into_any_element()
}

fn selection_mark(theme: &GpuiTheme) -> impl IntoElement {
    div()
        .absolute()
        .left(px(0.))
        .top(px(8.))
        .bottom(px(8.))
        .w(px(3.))
        .rounded_full()
        .bg(theme.brand)
}

pub(crate) fn render_pending_panel(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    expanded: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let projection = build_needs_you_projection(store, expanded);
    div()
        .id("shell-pending-panel")
        .size_full()
        .flex()
        .flex_col()
        .border_l_1()
        .border_color(theme.line)
        .child(
            div()
                .h(px(48.))
                .px(px(14.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(theme.line)
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child("待处理")
                .child(
                    div()
                        .id("pending-filter-tree")
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_muted)
                        .hover(|s| s.bg(theme.hover))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_inbox_filter(cx)))
                        .child(if store.filter.inbox_only {
                            "显示全部会话"
                        } else {
                            "侧栏仅显示活跃会话"
                        }),
                )
                .child(
                    div()
                        .id("close-pending")
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(theme.r_control)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.close_right_panel(window, cx)),
                        )
                        .child(
                            svg()
                                .path(IconName::X.path())
                                .size(px(16.))
                                .text_color(theme.text_muted),
                        ),
                ),
        )
        .child(
            div()
                .id("shell-pending-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .p(px(14.))
                .when(projection.is_hidden(), |body| {
                    let message = if projection.uncertain_remote_hosts.is_empty() {
                        "暂无待处理事项"
                    } else {
                        "已同步的会话暂无待办，部分远端主机尚未同步"
                    };
                    body.child(
                        div()
                            .text_color(theme.text_muted)
                            .text_size(px(theme.typo.caption_size))
                            .child(message),
                    )
                })
                .when(!projection.is_hidden(), |body| {
                    body.child(render_needs_you_section(theme, store, &projection, cx))
                }),
        )
        .into_any_element()
}

pub fn render_sidebar(
    theme: &GpuiTheme,
    props: SidebarRenderProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let focus = props.focus_rings;
    let theme_icon = match theme.mode {
        ThemeMode::Dark => IconName::Sun,
        ThemeMode::Light => IconName::Moon,
    };
    let footer_button = |id: &'static str, icon: IconName, label: &'static str| {
        crate::theme::with_neutral_focus(
            div()
                .id(id)
                .size(px(28.))
                .flex_shrink_0()
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_color(theme.text_muted)
                .hover(|s| s.bg(theme.ghost_hover()).text_color(theme.text))
                .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(15.))
                        .text_color(theme.text_muted),
                ),
            &focus.handle(id, cx),
            theme,
        )
    };
    let import_sessions = footer_button(
        "btn-sidebar-import-sessions",
        IconName::Inbox,
        "扫描并导入本地会话",
    );
    let toggle_theme = footer_button("btn-toggle-theme", theme_icon, "切换明暗主题");
    let settings = footer_button("btn-sidebar-nav-settings", IconName::Settings, "设置");
    let default_engine_label = props.default_new_thread_harness.label();
    let filter_active =
        props.filter_open || !props.store.filter.search_query.trim().is_empty();
    let inbox_active = props.store.filter.inbox_only;
    let footer_status = format_sidebar_footer_status(props.store, props.local_connected);
    div()
        .id("workbench-sidebar")
        .w(px(props.width))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .px(px(10.))
        .pt(px(8.))
        .pb(px(10.))
        .overflow_hidden()
        // WO-018: Top primary action area — prominent brand-accent "新建会话" CTA + lightweight utility bar.
        .child(
            div()
                .id("sidebar-top-actions")
                .flex()
                .flex_col()
                .gap(px(6.))
                .mb(px(8.))
                .flex_shrink_0()
                // Row 1: High-contrast prominent primary "新建会话" CTA split button
                .child(
                    div()
                        .id("sidebar-new-thread-cta")
                        .w_full()
                        .h(px(36.))
                        .rounded(px(9.))
                        .bg(theme.brand)
                        .border_1()
                        .border_color(theme.brand_press.opacity(0.35))
                        .shadow(theme.sh_xs.clone())
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .child(crate::theme::with_neutral_focus(
                            div()
                                .id("btn-new-thread")
                                .flex_1()
                                .min_w(px(0.))
                                .h_full()
                                .px(px(10.))
                                .flex()
                                .items_center()
                                .gap(px(7.))
                                .text_size(theme.fonts.caption())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.brand_fg)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.brand_hover))
                                .active(|s| s.bg(theme.brand_press))
                                .tooltip(move |window, cx| {
                                    Tooltip::new(format!(
                                        "新建会话（当前默认引擎：{default_engine_label}）· {}",
                                        crate::shortcut_label("Ctrl+N")
                                    ))
                                    .build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.start_new_thread(None, window, cx)
                                }))
                                .child(
                                    svg()
                                        .path(IconName::Plus.path())
                                        .size(px(15.5))
                                        .text_color(theme.brand_fg)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .truncate()
                                        .child("新建会话"),
                                )
                                .child(
                                    div()
                                        .px(px(5.))
                                        .h(px(20.))
                                        .rounded(px(5.))
                                        .bg(theme.brand_fg.opacity(0.14))
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .text_size(theme.fonts.micro_label())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.brand_fg)
                                        .child(default_engine_label),
                                ),
                            &focus.handle("btn-new-thread", cx),
                            theme,
                        ))
                        .child(
                            div()
                                .w(px(1.))
                                .h(px(18.))
                                .bg(theme.brand_fg.opacity(0.24))
                                .flex_shrink_0(),
                        )
                        .child(crate::theme::with_neutral_focus(
                            div()
                                .id("btn-new-thread-picker")
                                .w(px(28.))
                                .h_full()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.brand_hover))
                                .active(|s| s.bg(theme.brand_press))
                                .tooltip(|window, cx| {
                                    Tooltip::new(crate::shortcut_label(
                                        "选择引擎新建 · Ctrl+Shift+N",
                                    ))
                                    .build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_new_thread_menu(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::ChevronDown.path())
                                        .size(px(13.))
                                        .text_color(theme.brand_fg),
                                ),
                            &focus.handle("btn-new-thread-picker", cx),
                            theme,
                        )),
                )
                // Row 2 (WO-106): Search bar (in-place input when active), Add Workspace icon, Active-only filter
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(if filter_active {
                            let has_text = !props.store.filter.search_query.trim().is_empty();
                            div()
                                .id("sidebar-inline-filter-bar")
                                .flex_1()
                                .min_w(px(0.))
                                .h(px(28.))
                                .px(px(8.))
                                .rounded(px(7.))
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.brand)
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    svg()
                                        .path(IconName::Search.path())
                                        .size(px(13.5))
                                        .flex_shrink_0()
                                        .text_color(theme.brand),
                                )
                                .child(
                                    div().flex_1().min_w(px(0.)).child(
                                        Input::new(props.search_input)
                                            .appearance(false)
                                            .bordered(false)
                                            .text_size(theme.fonts.meta()),
                                    ),
                                )
                                .child(
                                    div()
                                        .id("btn-sidebar-filter-clear-query")
                                        .size(px(18.))
                                        .flex_shrink_0()
                                        .rounded(theme.r_chip)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(if has_text {
                                                "清空搜索关键词"
                                            } else {
                                                "关闭搜索"
                                            })
                                            .build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if has_text {
                                                this.clear_sidebar_search(window, cx);
                                            } else {
                                                this.close_sidebar_filter(window, cx);
                                            }
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::X.path())
                                                .size(px(12.))
                                                .text_color(theme.text_muted),
                                        ),
                                )
                                .into_any_element()
                        } else {
                            crate::theme::with_neutral_focus(
                                div()
                                    .id("btn-sidebar-search")
                                    .flex_1()
                                    .min_w(px(0.))
                                    .h(px(28.))
                                    .px(px(8.))
                                    .rounded(px(7.))
                                    .bg(theme.subtle_fill())
                                    .border_1()
                                    .border_color(theme.line)
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .cursor_pointer()
                                    .text_size(theme.fonts.meta())
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .hover(|s| s.bg(theme.ghost_hover()).text_color(theme.text))
                                    .active(|s| s.bg(theme.active))
                                    .tooltip(|window, cx| {
                                        Tooltip::new(crate::shortcut_label(
                                            "搜索当前侧栏会话（全局搜索请用 Ctrl+K）",
                                        ))
                                        .build(window, cx)
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_sidebar_filter(window, cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::Search.path())
                                            .size(px(13.5))
                                            .text_color(theme.text_muted)
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .truncate()
                                            .child("搜索会话…"),
                                    ),
                                &focus.handle("btn-sidebar-search", cx),
                                theme,
                            )
                            .into_any_element()
                        })
                        .child(crate::theme::with_neutral_focus(
                            div()
                                .id("btn-sidebar-add-workspace")
                                .size(px(28.))
                                .flex_shrink_0()
                                .rounded(px(7.))
                                .border_1()
                                .border_color(theme.line)
                                .bg(theme.subtle_fill())
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.ghost_hover()))
                                .active(|s| s.bg(theme.active))
                                .tooltip(|window, cx| Tooltip::new("添加工作区").build(window, cx))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_add_workspace_menu(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::FolderPlus.path())
                                        .size(px(13.5))
                                        .text_color(theme.text_muted),
                                ),
                            &focus.handle("btn-sidebar-add-workspace", cx),
                            theme,
                        ))
                        .child(crate::theme::with_neutral_focus(
                            div()
                                .id("btn-sidebar-pending-toggle")
                                .size(px(28.))
                                .flex_shrink_0()
                                .rounded(px(7.))
                                .border_1()
                                .border_color(if inbox_active {
                                    theme.signal_pending
                                } else {
                                    theme.line
                                })
                                .bg(if inbox_active {
                                    theme.signal_pending.opacity(0.14)
                                } else {
                                    theme.subtle_fill()
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.ghost_hover()))
                                .active(|s| s.bg(theme.active))
                                .tooltip(move |window, cx| {
                                    Tooltip::new(if inbox_active {
                                        "当前仅显示活跃会话（点击恢复全部）"
                                    } else {
                                        "仅筛选活跃会话"
                                    })
                                    .build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_sidebar_inbox_filter(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::ShieldCheck.path())
                                        .size(px(13.5))
                                        .text_color(if inbox_active {
                                            theme.signal_pending_ink
                                        } else {
                                            theme.text_muted
                                        }),
                                ),
                            &focus.handle("btn-sidebar-pending-toggle", cx),
                            theme,
                        )),
                ),
        )
        // WO-015: Top host switcher tab bar (strict order: 本机 · ● 远程1 · ● 远程2 · ... · 全部).
        // Hidden cleanly when no remote hosts are paired.
        .when(!props.store.paired_peers.is_empty(), |col| {
            col.child(render_sidebar_host_tabs(
                theme,
                props.store,
                props.peer_host_groups,
                props.host_filter,
                cx,
            ))
        })
        .child(
            div()
                .id("sidebar-scroll-body")
                .track_scroll(props.sidebar_scroll)
                .flex_1()
                .min_h(px(0.))
                .pr(px(2.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .child(render_threads_body(theme, &props, window, cx)),
        )
        .child(
            div()
                .pt(px(8.))
                .border_t_1()
                .border_color(theme.line)
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(2.))
                .child(
                    div()
                        .id("btn-sidebar-footer-host-status")
                        .flex_1()
                        .min_w(px(0.))
                        .h(px(28.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.ghost_hover()).text_color(theme.text))
                        .flex()
                        .items_center()
                        .px(px(6.))
                        .gap(px(7.))
                        .text_size(theme.fonts.meta())
                        .line_height(px(16.))
                        .text_color(theme.text_muted)
                        .tooltip(|window, cx| {
                            Tooltip::new("管理远程主机与配对").build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_peer_manager_modal(window, cx);
                        }))
                        .child(
                            div()
                                .size(px(6.))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(if props.local_connected {
                                    theme.good
                                } else {
                                    theme.text_faint
                                }),
                        )
                        .child(div().flex_1().min_w(px(0.)).truncate().child(footer_status)),
                )
                .child(import_sessions.on_click(cx.listener(|this, _, window, cx| {
                    this.open_import_sessions_modal(None, window, cx);
                })))
                .child(
                    toggle_theme
                        .on_click(cx.listener(|this, _, window, cx| this.toggle_theme(window, cx))),
                )
                .child(
                    settings.on_click(cx.listener(|this, _, _, cx| this.open_settings(None, cx))),
                ),
        )
}

fn render_remote_host_dot(
    theme: &GpuiTheme,
    accent: gpui::Hsla,
    status: PeerConnectionStatus,
    revoked: bool,
) -> AnyElement {
    if revoked || status == PeerConnectionStatus::Offline {
        div()
            .size(px(7.))
            .rounded_full()
            .border(px(1.5))
            .border_color(accent.opacity(0.75))
            .flex_shrink_0()
            .into_any_element()
    } else if status == PeerConnectionStatus::Reconnecting {
        div()
            .size(px(8.))
            .rounded_full()
            .border(px(1.5))
            .border_color(theme.signal_pending)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(div().size(px(4.)).rounded_full().bg(accent))
            .into_any_element()
    } else {
        div()
            .size(px(6.5))
            .rounded_full()
            .bg(accent)
            .flex_shrink_0()
            .into_any_element()
    }
}

/// Compact remote host pill (`● HostName`) tinted with the host's stable accent color (`WO-015`).
fn render_remote_host_chip(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    host_id: &str,
    host_display_name: &str,
    peer_status: PeerConnectionStatus,
) -> impl IntoElement {
    let accent = remote_host_accent_color(host_id, &store.paired_peers, theme.mode);
    let revoked = store
        .paired_peers
        .iter()
        .find(|p| p.host_id == host_id)
        .is_some_and(|p| p.revoked);
    let short_name = format_short_host_tag(host_display_name);
    div()
        .px(px(5.))
        .h(px(20.))
        .max_w(px(96.))
        .rounded(px(5.))
        .bg(accent.opacity(0.13))
        .border_1()
        .border_color(accent.opacity(0.32))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .flex_shrink_0()
        .child(render_remote_host_dot(theme, accent, peer_status, revoked))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(theme.fonts.micro_label())
                .line_height(px(14.))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(accent)
                .truncate()
                .child(short_name),
        )
}

/// Renders the top host switcher tab bar when paired remote hosts exist (`WO-015`).
///
/// Order is strictly: `本机` · `● 远程1` · `● 远程2` · ... · `全部`.
fn render_sidebar_host_tabs(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    peer_host_groups: &PeerHostGroupState,
    host_filter: &SidebarHostFilter,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let tabs = build_sidebar_host_tabs(store, host_filter);
    if tabs.is_empty() {
        return div().into_any_element();
    }

    div()
        .id("sidebar-host-tab-bar")
        .mb(px(8.))
        .flex_shrink_0()
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .child(
            div()
                .id("sidebar-host-tabs-scroll")
                .flex_1()
                .min_w(px(0.))
                .overflow_x_scroll()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.))
                .children(tabs.into_iter().enumerate().map(|(idx, tab)| {
                    let filter_click = tab.filter.clone();
                    let remote_accent = tab.filter.remote_host_id().map(|hid| {
                        remote_host_accent_color(hid, &store.paired_peers, theme.mode)
                    });
                    let underline_color = remote_accent.unwrap_or(theme.brand);
                    let tip = match &tab.filter {
                        SidebarHostFilter::Local => "仅显示本机会话".to_string(),
                        SidebarHostFilter::All => "统一显示本机与全部远程主机会话".to_string(),
                        SidebarHostFilter::Remote(hid) => {
                            let status_label = if tab.revoked {
                                "已吊销"
                            } else {
                                tab.peer_status.map_or("待同步", PeerConnectionStatus::label)
                            };
                            let transport_label =
                                tab.transport.map_or("直连", PeerTransportKind::label);
                            match peer_host_groups.last_success_label(hid) {
                                Some(ts) => format!(
                                    "{} · {} ({}) · 同步 {}",
                                    tab.full_label, status_label, transport_label, ts
                                ),
                                None => format!(
                                    "{} · {} ({})",
                                    tab.full_label, status_label, transport_label
                                ),
                            }
                        }
                    };
                    let status_suffix = if tab.revoked {
                        Some("已吊销")
                    } else if tab.peer_status == Some(PeerConnectionStatus::Offline) {
                        Some("离线")
                    } else if tab.peer_status == Some(PeerConnectionStatus::Reconnecting) {
                        Some("重连")
                    } else {
                        None
                    };

                    div()
                        .id(SharedString::from(format!("sidebar-host-tab-{idx}")))
                        .relative()
                        .h(px(32.))
                        .px(px(8.))
                        .flex_shrink_0()
                        .rounded_t(px(6.))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .text_size(theme.fonts.meta())
                        .line_height(px(18.))
                        .text_color(if tab.selected {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .when(tab.selected, |el| {
                            el.font_weight(gpui::FontWeight::SEMIBOLD)
                        })
                        .when(!tab.selected, |el| {
                            el.hover(|s| s.bg(theme.ghost_hover()).text_color(theme.text))
                        })
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_sidebar_host_filter(filter_click.clone(), cx);
                        }))
                        .when_some(
                            remote_accent.zip(tab.peer_status),
                            |el, (accent, peer_status)| {
                                el.child(render_remote_host_dot(
                                    theme,
                                    accent,
                                    peer_status,
                                    tab.revoked,
                                ))
                            },
                        )
                        .child(tab.label)
                        .when_some(status_suffix, |el, suffix| {
                            el.child(
                                div()
                                    .text_size(theme.fonts.micro_label())
                                    .text_color(if tab.revoked {
                                        theme.signal_error_ink
                                    } else if tab.peer_status
                                        == Some(PeerConnectionStatus::Reconnecting)
                                    {
                                        theme.signal_pending_ink
                                    } else {
                                        theme.text_faint
                                    })
                                    .child(suffix),
                            )
                        })
                        .when(tab.selected, |el| {
                            el.child(
                                div()
                                    .absolute()
                                    .left(px(4.))
                                    .right(px(4.))
                                    .bottom(px(0.))
                                    .h(px(2.))
                                    .rounded_full()
                                    .bg(underline_color),
                            )
                        })
                })),
        )
        .child(
            div()
                .id("btn-sidebar-host-tabs-manage")
                .size(px(26.))
                .mb(px(2.))
                .flex_shrink_0()
                .rounded(px(6.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(theme.ghost_hover()))
                .active(|s| s.bg(theme.active))
                .tooltip(|window, cx| Tooltip::new("管理远程主机与配对").build(window, cx))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_peer_manager_modal(window, cx);
                }))
                .child(
                    svg()
                        .path(IconName::Globe.path())
                        .size(px(13.5))
                        .text_color(theme.text_muted),
                ),
        )
        .into_any_element()
}

/// Renders the restrained remote host status header & offline/error/loading cards when a single
/// remote host tab is selected (`WO-015`).
fn render_remote_host_status_banner(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    peer: &workbench_core::peer::PairedPeerRecord,
    peer_host_groups: &PeerHostGroupState,
    has_visible_threads: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let host_id = peer.host_id.clone();
    let host_refresh = host_id.clone();
    let host_retry = host_id.clone();
    let status = store.peer_connection_status(peer);
    let accent = remote_host_accent_color(&host_id, &store.paired_peers, theme.mode);
    let host_state = store.remote_host_states.get(&host_id);
    let loading = host_state.is_some_and(|s| s.loading);
    let last_error = host_state.and_then(|s| s.last_error.clone());
    let last_sync = peer_host_groups.last_success_label(&host_id);
    let transport_label = store
        .remote_host_states
        .get(&host_id)
        .and_then(|s| s.active_transport.map(|t| t.label()))
        .unwrap_or_else(|| workbench_core::model::infer_peer_transport_kind(peer).label());
    let shared_ws_count = host_state
        .map(|s| {
            s.shared_workspaces
                .iter()
                .map(|w| w.shared_workspace_id.as_str())
                .chain(s.threads.iter().map(|t| t.shared_workspace_id.as_str()))
                .chain(
                    s.pending_interactions
                        .iter()
                        .map(|p| p.shared_workspace_id.as_str()),
                )
                .collect::<BTreeSet<_>>()
                .len()
        })
        .unwrap_or(0);
    let pending_truth = remote_host_pending_truth_label(store, peer);
    let status_text = if peer.revoked {
        "已吊销".to_string()
    } else {
        let mut parts = vec![status.label().to_string(), transport_label.to_string()];
        if shared_ws_count > 0 {
            parts.push(format!("{shared_ws_count}工作区"));
        }
        if let Some(pending) = pending_truth
            && status == PeerConnectionStatus::Online
        {
            parts.push(pending);
        }
        if let Some(ts) = last_sync {
            parts.push(format!("同步 {ts}"));
        }
        parts.join(" · ")
    };
    let show_state_notice = !peer.revoked
        && last_error.is_none()
        && !loading
        && matches!(
            status,
            PeerConnectionStatus::Offline
                | PeerConnectionStatus::Reconnecting
                | PeerConnectionStatus::Idle
        );

    div()
        .id("sidebar-remote-host-banner")
        .flex()
        .flex_col()
        .gap(px(5.))
        .mb(px(2.))
        .child(
            div()
                .px(px(8.))
                .py(px(5.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(render_remote_host_dot(theme, accent, status, peer.revoked))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(peer.display_name.clone()),
                        )
                        .child(
                            div()
                                .text_size(theme.fonts.micro_label())
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(status_text),
                        ),
                )
                .when(!peer.revoked && !loading, |row| {
                    row.child(
                        div()
                            .id("btn-remote-banner-refresh")
                            .size(px(24.))
                            .rounded(theme.r_chip)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .tooltip(|window, cx| {
                                Tooltip::new("刷新该远程主机会话列表").build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.refresh_remote_host_threads(host_refresh.clone(), cx);
                            }))
                            .child(
                                svg()
                                    .path(IconName::RotateCcw.path())
                                    .size(px(12.))
                                    .text_color(theme.text_muted),
                            ),
                    )
                })
                .child(
                    div()
                        .id("btn-remote-banner-manage")
                        .size(px(24.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .tooltip(|window, cx| {
                            Tooltip::new("管理远程主机与配对").build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_peer_manager_modal(window, cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::Settings.path())
                                .size(px(12.))
                                .text_color(theme.text_muted),
                        ),
                ),
        )
        .when(peer.revoked, |col| {
            col.child(
                div()
                    .px(px(8.))
                    .py(px(7.))
                    .rounded(theme.r_control)
                    .bg(theme.signal_error.opacity(0.08))
                    .border_1()
                    .border_color(theme.signal_error.opacity(0.35))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.signal_error_ink)
                            .child("该远程主机已吊销，不展示历史缓存。"),
                    )
                    .child(
                        div()
                            .id("btn-manage-revoked-host-banner")
                            .h(px(26.))
                            .px(px(8.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_settings(
                                    Some(crate::settings::SettingsSection::Peers),
                                    cx,
                                );
                            }))
                            .child("打开多主机管理"),
                    ),
            )
        })
        .when(!peer.revoked && loading && !has_visible_threads, |col| {
            col.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .h(px(24.))
                            .w_full()
                            .rounded(theme.r_chip)
                            .bg(theme.inset),
                    )
                    .child(
                        div()
                            .h(px(24.))
                            .w(gpui::relative(0.76))
                            .rounded(theme.r_chip)
                            .bg(theme.inset),
                    ),
            )
        })
        .when_some(last_error.filter(|_| !peer.revoked), |col, err| {
            let retry_id = host_retry.clone();
            col.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(theme.r_control)
                    .bg(theme.signal_error.opacity(0.09))
                    .border_1()
                    .border_color(theme.signal_error.opacity(0.35))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.signal_error_ink)
                            .truncate()
                            .child(if has_visible_threads {
                                format!("旧缓存 · {err}")
                            } else {
                                err
                            }),
                    )
                    .child(
                        div()
                            .id("btn-retry-remote-banner")
                            .px(px(7.))
                            .h(px(24.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.refresh_remote_host_threads(retry_id.clone(), cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text)
                                    .child("重连"),
                            ),
                    ),
            )
        })
        .when(show_state_notice, |col| {
            let (notice_text, action_label) = match status {
                PeerConnectionStatus::Reconnecting => ("正在尝试重新连接该远程主机…", "立即重试"),
                PeerConnectionStatus::Offline => ("该远程主机当前离线，点击重连以拉取最新会话。", "重连"),
                _ => ("尚未同步该远程主机会话，点击拉取远端工作区与会话。", "拉取"),
            };
            let retry_id = host_retry.clone();
            col.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child(notice_text),
                    )
                    .child(
                        div()
                            .id("btn-sync-remote-banner")
                            .px(px(7.))
                            .h(px(24.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.refresh_remote_host_threads(retry_id.clone(), cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text)
                                    .child(action_label),
                            ),
                    ),
            )
        })
        .into_any_element()
}

/// Renders a compact notice in the「全部」view when one or more non-revoked remote hosts are
/// offline, reconnecting, or have sync errors (`WO-015`).
fn render_all_hosts_status_strip(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    cx: &mut Context<WorkbenchShell>,
) -> Option<AnyElement> {
    let troubled: Vec<(&workbench_core::peer::PairedPeerRecord, PeerConnectionStatus)> = store
        .paired_peers
        .iter()
        .filter(|peer| !peer.revoked)
        .filter_map(|peer| {
            let status = store.peer_connection_status(peer);
            let host_state = store.remote_host_states.get(&peer.host_id);
            let loading = host_state.is_some_and(|s| s.loading);
            let has_error = host_state.is_some_and(|s| s.last_error.is_some());
            if !loading && (status != PeerConnectionStatus::Online || has_error) {
                Some((peer, status))
            } else {
                None
            }
        })
        .collect();
    if troubled.is_empty() {
        return None;
    }

    let retry_hosts: Vec<String> = troubled.iter().map(|(p, _)| p.host_id.clone()).collect();
    let summary = if troubled.len() == 1 {
        let (peer, status) = troubled[0];
        format!("{} · {}", format_short_host_tag(&peer.display_name), status.label())
    } else {
        format!("{} 台远程主机未就绪", troubled.len())
    };
    let first_accent =
        remote_host_accent_color(&troubled[0].0.host_id, &store.paired_peers, theme.mode);
    let first_status = troubled[0].1;

    Some(
        div()
            .id("sidebar-all-hosts-status-strip")
            .px(px(8.))
            .py(px(5.))
            .mb(px(2.))
            .rounded(theme.r_control)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(render_remote_host_dot(
                theme,
                first_accent,
                first_status,
                false,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(theme.fonts.micro_label())
                    .text_color(theme.text_muted)
                    .truncate()
                    .child(summary),
            )
            .child(
                div()
                    .id("btn-all-hosts-retry-sync")
                    .px(px(6.))
                    .h(px(22.))
                    .rounded(theme.r_chip)
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .hover(|s| s.bg(theme.hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        for hid in &retry_hosts {
                            this.refresh_remote_host_threads(hid.clone(), cx);
                        }
                    }))
                    .child(
                        div()
                            .text_size(theme.fonts.micro_label())
                            .text_color(theme.text)
                            .child("重试"),
                    ),
            )
            .into_any_element(),
    )
}

fn render_threads_body(
    theme: &GpuiTheme,
    props: &SidebarRenderProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let store = props.store;
    let sidebar_width = props.width;
    let collapsed_workspaces = props.collapsed_workspaces;
    let expanded_workspace_threads = props.expanded_workspace_threads;
    let loading_workspace_threads = props.loading_workspace_threads;
    let workspace_thread_counts = props.workspace_thread_counts;
    let stashed_empty_draft_workspaces = props.stashed_empty_draft_workspaces;
    let collapsed_parents = props.collapsed_parent_threads;
    let pinned_threads = props.pinned_threads;
    let detached_threads = props.detached_threads;
    let hidden_workspaces = props.hidden_workspaces;
    let unread_threads = props.unread_threads;
    let last_turn_outcomes = props.last_turn_outcomes;
    let peer_host_groups = props.peer_host_groups;
    let inline_workspace_path_open = props.inline_workspace_path_open;
    let workspace_path_input = props.workspace_path_input;
    let SidebarProjection {
        effective_filter,
        pinned_entries,
        workspaces,
    } = build_sidebar_projection_with_unread(
        store,
        collapsed_parents,
        props.host_filter,
        pinned_threads,
        detached_threads,
        hidden_workspaces,
        unread_threads,
    );
    let pinned_count = pinned_entries.len();
    let has_pinned = !pinned_entries.is_empty();
    let workspace_count = workspaces.len();
    let has_workspaces = !workspaces.is_empty();
    let has_visible_threads = has_pinned
        || workspaces.iter().any(|ws| match ws {
            SidebarWorkspaceSection::Local(l) => !l.families.is_empty(),
            SidebarWorkspaceSection::Remote(r) => {
                !r.families.is_empty() || !r.pending_unloaded.is_empty()
            }
        });

    let selected_remote_peer = effective_filter
        .remote_host_id()
        .and_then(|hid| store.paired_peers.iter().find(|p| p.host_id == hid));
    let selected_remote_suppresses_empty_notice = selected_remote_peer.is_some_and(|peer| {
        if peer.revoked {
            return true;
        }
        let status = store.peer_connection_status(peer);
        let host_state = store.remote_host_states.get(&peer.host_id);
        let loading = host_state.is_some_and(|s| s.loading);
        let has_error = host_state.is_some_and(|s| s.last_error.is_some());
        loading || has_error || status != PeerConnectionStatus::Online
    });
    let show_empty_notice =
        !has_pinned && !has_workspaces && !selected_remote_suppresses_empty_notice;

    let remote_load_more_hosts: Vec<(String, String, Option<String>, bool)> = store
        .paired_peers
        .iter()
        .filter(|peer| !peer.revoked)
        .filter(|peer| match &effective_filter {
            SidebarHostFilter::Local => false,
            SidebarHostFilter::All => true,
            SidebarHostFilter::Remote(target) => target == &peer.host_id,
        })
        .filter_map(|peer| {
            let st = store.remote_host_states.get(&peer.host_id)?;
            st.has_more.then(|| {
                (
                    peer.host_id.clone(),
                    peer.display_name.clone(),
                    st.next_cursor.clone(),
                    st.loading,
                )
            })
        })
        .collect();
    let all_hosts_status_strip = if effective_filter.is_all() {
        render_all_hosts_status_strip(theme, store, cx)
    } else {
        None
    };
    let workspaces_heading = if selected_remote_peer.is_some() {
        "共享工作区"
    } else {
        "工作区"
    };
    let can_add_local_workspace = matches!(
        effective_filter,
        SidebarHostFilter::Local | SidebarHostFilter::All
    );

    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(4.))
        // Manual path entry is mounted on demand via the top utility bar or workspace picker.
        .when(inline_workspace_path_open, |inline_box| {
            let input = workspace_path_input.read(cx);
            let path_focused = input.focus_handle(cx).is_focused(window);
            let has_path = !input.value().trim().is_empty();
            inline_box.child(
                div()
                    .p(px(6.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(if path_focused {
                        theme.line_strong
                    } else {
                        theme.line
                    })
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .h(px(34.))
                            .px(px(7.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .text_size(px(theme.typo.ui_size))
                            .child(
                                Input::new(workspace_path_input)
                                    .appearance(false)
                                    .bordered(false)
                                    .text_size(px(theme.typo.ui_size)),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-add-local-workspace")
                            .h(px(34.))
                            .px(px(9.))
                            .rounded(theme.r_chip)
                            .bg(if has_path { theme.ink } else { theme.raised })
                            .border_1()
                            .border_color(if has_path { theme.ink } else { theme.line })
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .when(has_path, |btn| {
                                btn.cursor_pointer()
                                    .hover(|s| s.opacity(0.9))
                                    .active(|s| s.bg(theme.active))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_local_workspace(window, cx);
                                    }))
                            })
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(if has_path {
                                        theme.ink_fg
                                    } else {
                                        theme.text_ghost
                                    })
                                    .child("打开"),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-close-inline-path")
                            .size(px(20.))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_inline_workspace_path_input(window, cx)
                            }))
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(14.))
                                    .text_color(theme.text_muted),
                            ),
                    ),
            )
        })
        // Single remote host status header / offline & reconnect card (`WO-015`)
        .when_some(selected_remote_peer, |col, peer| {
            col.child(render_remote_host_status_banner(
                theme,
                store,
                peer,
                peer_host_groups,
                has_visible_threads || has_workspaces,
                cx,
            ))
        })
        // All-hosts offline/error summary strip (`WO-015`)
        .when_some(all_hosts_status_strip, |col, strip| col.child(strip))
        .when(store.filter.inbox_only, |col| {
            col.child(
                div()
                    .id("clear-pending-filter")
                    .px(px(8.))
                    .py(px(4.))
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_muted)
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme.text))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_inbox_filter(cx)))
                    .child("仅活跃会话 · 显示全部会话"),
            )
        })
        .when(show_empty_notice, |inner| {
            if let Some(peer) = selected_remote_peer {
                let host_refresh = peer.host_id.clone();
                inner.child(
                    div()
                        .px(px(12.))
                        .py(px(18.))
                        .rounded(theme.r_shell)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_muted)
                                .child(if store.filter.is_active() {
                                    "该远程主机没有匹配当前筛选条件的会话"
                                } else {
                                    "该远程主机共享工作区暂无会话"
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .when(store.filter.is_active(), |row| {
                                    row.child(
                                        div()
                                            .id("btn-clear-remote-empty-filters")
                                            .px(px(10.))
                                            .h(px(26.))
                                            .rounded(theme.r_control)
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line)
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .hover(|s| s.bg(theme.hover))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.clear_sidebar_filters(window, cx);
                                            }))
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text)
                                                    .child("清除筛选"),
                                            ),
                                    )
                                })
                                .child(
                                    div()
                                        .id("btn-refresh-remote-empty")
                                        .px(px(10.))
                                        .h(px(26.))
                                        .rounded(theme.r_control)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.line)
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.refresh_remote_host_threads(
                                                host_refresh.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text)
                                                .child("刷新列表"),
                                        ),
                                ),
                        ),
                )
            } else {
                inner.child(render_empty_filter_notice(theme, store, cx))
            }
        })
        // WO-018 Section 1: Dedicated Pinned section (shown only when >= 1 pinned session exists)
        .when(has_pinned, |col| {
            col.child(
                div()
                    .id("sidebar-pinned-section")
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .id("sidebar-pinned-group-header")
                            .px(px(6.))
                            .pt(px(4.))
                            .pb(px(3.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                svg()
                                    .path(IconName::Pin.path())
                                    .size(px(12.))
                                    .text_color(theme.brand)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text_muted)
                                    .child("置顶"),
                            )
                            .child(
                                div()
                                    .min_w(px(20.))
                                    .h(px(18.))
                                    .px(px(5.))
                                    .rounded(px(5.))
                                    .bg(theme.subtle_fill())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.micro_label())
                                    .text_color(theme.text_faint)
                                    .child(pinned_count.to_string()),
                            ),
                    )
                    .children(pinned_entries.into_iter().enumerate().map(|(idx, entry)| {
                        match entry {
                            SidebarPinnedEntry::Local(local) => render_local_thread_family(
                                theme,
                                store,
                                local,
                                sidebar_width,
                                pinned_threads,
                                detached_threads,
                                unread_threads,
                                last_turn_outcomes,
                                true,
                                cx,
                            ),
                            SidebarPinnedEntry::Remote(remote) => {
                                let host_idx = store
                                    .paired_peers
                                    .iter()
                                    .position(|p| p.host_id == remote.host_id)
                                    .unwrap_or(0);
                                render_remote_host_family(
                                    theme,
                                    store,
                                    remote.host_id,
                                    &remote.host_display_name,
                                    remote.peer_status,
                                    remote.transport,
                                    host_idx,
                                    idx,
                                    remote.family,
                                    remote.activity,
                                    sidebar_width,
                                    pinned_threads,
                                    detached_threads,
                                    unread_threads,
                                    last_turn_outcomes,
                                    true,
                                    true,
                                    cx,
                                )
                            }
                            SidebarPinnedEntry::RemotePending(pending) => {
                                render_remote_pending_row(theme, store, pending, idx, true, true, cx)
                            }
                        }
                    })),
            )
        })
        // Hairline separator between「置顶」and「工作区」
        .when(has_pinned && has_workspaces, |col| {
            col.child(div().h(px(1.)).mx(px(6.)).my(px(6.)).bg(theme.line))
        })
        // WO-018 Section 2: Unified Workspaces & Session Trees (always surfaces empty workspaces)
        .when(has_workspaces, |col| {
            col.child(
                div()
                    .id("sidebar-workspaces-section")
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("sidebar-workspaces-group-header")
                            .h(px(28.))
                            .pl(px(8.))
                            .pr(px(4.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text_ghost)
                                    .child(workspaces_heading),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_ghost)
                                    .child(workspace_count.to_string()),
                            )
                            .child(div().flex_1())
                            .when(can_add_local_workspace, |row| {
                                row.child(
                                    div()
                                        .id("btn-workspaces-header-add")
                                        .size(px(22.))
                                        .rounded(px(5.))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(theme.active))
                                        .active(|s| s.bg(theme.active))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("添加工作区").build(window, cx)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_add_workspace_menu(cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::Plus.path())
                                                .size(px(14.))
                                                .text_color(theme.text_ghost),
                                        ),
                                )
                            }),
                    )
                    .children(workspaces.into_iter().enumerate().map(|(ws_idx, section)| {
                        match section {
                            SidebarWorkspaceSection::Local(local_ws) => {
                                render_local_workspace_section(
                                    theme,
                                    store,
                                    local_ws,
                                    ws_idx,
                                    sidebar_width,
                                    collapsed_workspaces,
                                    expanded_workspace_threads,
                                    loading_workspace_threads,
                                    workspace_thread_counts,
                                    stashed_empty_draft_workspaces,
                                    pinned_threads,
                                    detached_threads,
                                    unread_threads,
                                    last_turn_outcomes,
                                    cx,
                                )
                            }
                            SidebarWorkspaceSection::Remote(remote_ws) => {
                                render_remote_workspace_section(
                                    theme,
                                    store,
                                    remote_ws,
                                    ws_idx,
                                    sidebar_width,
                                    collapsed_workspaces,
                                    pinned_threads,
                                    detached_threads,
                                    unread_threads,
                                    last_turn_outcomes,
                                    cx,
                                )
                            }
                        }
                    })),
            )
        })
        .children(remote_load_more_hosts.into_iter().enumerate().map(
            |(idx, (host_more, display_name, cursor_arg, loading))| {
                let label = if loading {
                    "加载中…".to_string()
                } else if effective_filter.is_all() {
                    format!("加载更多 {} 会话", format_short_host_tag(&display_name))
                } else {
                    "加载更多会话".to_string()
                };
                div()
                    .id(SharedString::from(format!(
                        "btn-load-more-remote-host-{idx}"
                    )))
                    .mt(px(4.))
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_more_remote_host_threads(
                            host_more.clone(),
                            cursor_arg.clone(),
                            cx,
                        );
                    }))
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(label),
                    )
            },
        ))
}

#[allow(clippy::too_many_arguments)]
fn render_local_workspace_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    section: SidebarLocalWorkspaceSection<'_>,
    ws_idx: usize,
    sidebar_width: f32,
    collapsed_workspaces: &BTreeSet<String>,
    expanded_workspace_threads: &HashSet<String>,
    loading_workspace_threads: &HashSet<String>,
    workspace_thread_counts: &BTreeMap<String, WorkspaceThreadCounts>,
    stashed_empty_draft_workspaces: &BTreeSet<String>,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let ws = section.workspace;
    let ws_id = ws.id.clone();
    let ws_id_new = ws.id.clone();
    let ws_id_empty_new = ws.id.clone();
    let is_uncategorized = workbench_core::model::is_uncategorized_workspace_id(&ws.id);
    let display_name = if is_uncategorized {
        workbench_core::model::UNCATEGORIZED_WORKSPACE_NAME
    } else {
        ws.name.as_str()
    };
    let ws_id_remove = ws.id.clone();
    let ws_id_ctx = ws.id.clone();
    let ws_name_ctx = display_name.to_string();
    let ws_path_ctx = ws.path.clone();
    let ws_path_open = ws.path.clone();
    let ws_path_tooltip = if is_uncategorized {
        format!("{display_name}（默认工作区）\n{}", ws.path)
    } else {
        format!("{display_name}\n{}", ws.path)
    };
    let is_ws_collapsed = collapsed_workspaces.contains(&ws.id);
    let has_stashed_draft = stashed_empty_draft_workspaces.contains(&ws.id);
    let bypass_truncation = !store.filter.search_query.trim().is_empty() || store.filter.inbox_only;
    let db_counts = (!bypass_truncation)
        .then(|| workspace_thread_counts.get(&ws.id).copied())
        .flatten();
    let display_total_threads = db_counts.map_or(section.total_thread_count, |counts| {
        section.total_thread_count.max(counts.total_threads)
    });
    let is_ws_expanded = expanded_workspace_threads.contains(&ws.id);
    let is_ws_loading = loading_workspace_threads.contains(&ws.id);
    let protected_roots: Vec<bool> = section
        .families
        .iter()
        .map(|entry| is_local_family_protected(entry, store))
        .collect();
    let unloaded_sqlite_roots = if bypass_truncation {
        0
    } else {
        compute_unloaded_workspace_roots(
            section.families.len(),
            section.pinned_root_count,
            db_counts.map(|counts| counts.root_threads),
        )
    };
    let roots_slice = select_visible_workspace_roots(
        &protected_roots,
        unloaded_sqlite_roots,
        is_ws_expanded,
        bypass_truncation,
    );
    let show_toggle_row =
        !bypass_truncation && (roots_slice.hidden_count > 0 || roots_slice.can_collapse || is_ws_loading);
    let unread_keys = section.unread_thread_keys;
    let unread_count = unread_keys.len();
    let group_name = SharedString::from(format!("ws-hdr-{}", ws.id));
    let folder_icon = local_workspace_row_icon(&ws.id, is_ws_collapsed);
    let chevron_icon = if is_ws_collapsed {
        IconName::ChevronRight
    } else {
        IconName::ChevronDown
    };

    div()
        .id(SharedString::from(format!("ws-section-{}", ws.id)))
        .when(ws_idx > 0, |el| {
            el.mt(px(10.))
                .pt(px(10.))
                .border_t_1()
                .border_color(theme.line)
        })
        .when(ws_idx == 0, |el| el.mt(px(2.)))
        .flex()
        .flex_col()
        .child(
            div()
                .id(SharedString::from(format!("ws-row-{}", ws.id)))
                .group(group_name.clone())
                .relative()
                .w_full()
                .h(px(30.))
                .pl(px(8.))
                .pr(px(4.))
                .rounded(px(6.))
                .flex_shrink_0()
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .text_size(theme.fonts.meta())
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text_faint)
                .hover(|s| s.bg(theme.hover).text_color(theme.text_muted))
                .tooltip(move |window, cx| Tooltip::new(ws_path_tooltip.clone()).build(window, cx))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        this.open_workspace_context_menu(
                            ws_id_ctx.clone(),
                            ws_name_ctx.clone(),
                            ws_path_ctx.clone(),
                            event.position,
                            cx,
                        );
                        cx.stop_propagation();
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_workspace_collapsed(ws_id.clone(), cx);
                }))
                .child(
                    svg()
                        .path(folder_icon.path())
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(theme.text_ghost),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .child(display_name.to_string()),
                )
                .when(is_uncategorized, |row| {
                    row.child(
                        div()
                            .h(px(16.))
                            .px(px(5.))
                            .rounded(px(4.))
                            .bg(theme.subtle_fill())
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .text_size(theme.fonts.micro_label())
                            .text_color(theme.text_ghost)
                            .child("默认"),
                    )
                })
                .when(has_stashed_draft, |row| {
                    row.child(div().size(px(5.)).rounded_full().bg(theme.brand).flex_shrink_0())
                })
                .when(is_ws_collapsed && unread_count > 0, |row| {
                    row.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(v7_blue_tint(theme.mode)),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.micro_label())
                                    .text_color(theme.text_ghost)
                                    .child(unread_count.to_string()),
                            ),
                    )
                })
                .child(
                    div()
                        .h(px(18.))
                        .px(px(5.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_ghost)
                        .child(display_total_threads.to_string()),
                )
                .child(
                    div()
                        .w(px(16.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(chevron_icon.path())
                                .size(px(11.))
                                .text_color(theme.text_ghost),
                        ),
                )
                // Hover-only quick action capsule (`+` New Thread, Mark All Read, Open Folder, Remove)
                .child(
                    div()
                        .absolute()
                        .right(px(22.))
                        .top_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .opacity(0.)
                        .group_hover(group_name, |s| s.opacity(1.))
                        .child(
                            div()
                                .h(px(22.))
                                .px(px(2.))
                                .rounded(px(5.))
                                .bg(theme.raised)
                                .border_1()
                                .border_color(theme.line_strong)
                                .shadow(theme.sh_xs.clone())
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(1.))
                                .when(unread_count > 0, |pill| {
                                    let keys = unread_keys.clone();
                                    let tip = format!("全部标为已读（{unread_count}）");
                                    pill.child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "btn-ws-mark-read-{}",
                                                ws.id
                                            )))
                                            .size(px(20.))
                                            .rounded(px(4.))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .hover(|s| s.bg(theme.hover))
                                            .active(|s| s.bg(theme.active))
                                            .tooltip(move |window, cx| {
                                                Tooltip::new(tip.clone()).build(window, cx)
                                            })
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.mark_threads_read(keys.clone(), true, cx);
                                                cx.stop_propagation();
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::CheckCheck.path())
                                                    .size(px(13.))
                                                    .text_color(v7_blue_tint(theme.mode)),
                                            ),
                                    )
                                })
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-ws-new-{ws_id_new}")))
                                        .size(px(20.))
                                        .rounded(px(4.))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(theme.active))
                                        .active(|s| s.bg(theme.active))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("在该工作区新建会话").build(window, cx)
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.start_new_thread(
                                                Some(ws_id_new.clone()),
                                                window,
                                                cx,
                                            );
                                            cx.stop_propagation();
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::Plus.path())
                                                .size(px(13.))
                                                .text_color(theme.text),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-ws-open-{}", ws.id)))
                                        .size(px(20.))
                                        .rounded(px(4.))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("在文件管理器中打开目录").build(window, cx)
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(
                                            move |this, event: &gpui::ClickEvent, _, cx| {
                                                this.open_workspace_location(
                                                    &ws_path_open,
                                                    cfg!(unix) && event.modifiers().shift,
                                                    cx,
                                                );
                                                cx.stop_propagation();
                                            },
                                        ))
                                        .child(
                                            svg()
                                                .path(IconName::FolderOpen.path())
                                                .size(px(12.))
                                                .text_color(theme.text_muted),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-ws-remove-{}",
                                            ws.id
                                        )))
                                        .size(px(20.))
                                        .rounded(px(4.))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(theme.close_hover_bg()))
                                        .active(|s| s.bg(theme.active))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("从侧栏移除该工作区（保留历史会话）")
                                                .build(window, cx)
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.hide_workspace_from_sidebar(
                                                ws_id_remove.clone(),
                                                cx,
                                            );
                                            cx.stop_propagation();
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::X.path())
                                                .size(px(12.))
                                                .text_color(theme.text_muted),
                                        ),
                                ),
                        ),
                ),
        )
        .when(!is_ws_collapsed, |ws_col| {
            if !roots_slice.visible_indices.is_empty() || show_toggle_row {
                let mut family_slots: Vec<Option<SidebarLocalFamilyEntry<'_>>> =
                    section.families.into_iter().map(Some).collect();
                let visible_families: Vec<SidebarLocalFamilyEntry<'_>> = roots_slice
                    .visible_indices
                    .into_iter()
                    .filter_map(|idx| family_slots.get_mut(idx).and_then(Option::take))
                    .collect();
                ws_col.child(
                    div()
                        .pt(px(2.))
                        .flex()
                        .flex_col()
                        .children(visible_families.into_iter().map(|entry| {
                            render_local_thread_family(
                                theme,
                                store,
                                entry,
                                sidebar_width,
                                pinned_threads,
                                detached_threads,
                                unread_threads,
                                last_turn_outcomes,
                                false,
                                cx,
                            )
                        }))
                        .when(show_toggle_row, |col| {
                            col.child(render_workspace_roots_toggle_row(
                                theme,
                                ws.id.clone(),
                                roots_slice.hidden_count,
                                roots_slice.workspace_total_roots,
                                is_ws_expanded,
                                is_ws_loading,
                                cx,
                            ))
                        }),
                )
            } else if section.pinned_thread_count > 0 {
                ws_col.child(
                    div()
                        .pl(px(26.))
                        .py(px(4.))
                        .text_size(theme.fonts.micro_label())
                        .text_color(theme.text_ghost)
                        .child("本工作区会话已置顶"),
                )
            } else {
                ws_col.child(
                    div()
                        .id(SharedString::from(format!(
                            "btn-ws-empty-new-{ws_id_empty_new}"
                        )))
                        .ml(px(20.))
                        .px(px(8.))
                        .h(px(28.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .hover(|s| s.bg(theme.hover).text_color(theme.text_muted))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_new_thread(Some(ws_id_empty_new.clone()), window, cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::Plus.path())
                                .size(px(12.))
                                .text_color(theme.text_faint)
                                .flex_shrink_0(),
                        )
                        .child("暂无会话 · 点击新建"),
                )
            }
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_remote_workspace_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    section: SidebarRemoteWorkspaceSection<'_>,
    ws_idx: usize,
    sidebar_width: f32,
    collapsed_workspaces: &BTreeSet<String>,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let collapse_key = remote_workspace_collapse_key(section.host_id, &section.shared_workspace_id);
    let is_ws_collapsed = collapsed_workspaces.contains(&collapse_key);
    let accent = remote_host_accent_color(section.host_id, &store.paired_peers, theme.mode);
    let unread_keys = section.unread_thread_keys;
    let unread_count = unread_keys.len();
    let host_idx = store
        .paired_peers
        .iter()
        .position(|p| p.host_id == section.host_id)
        .unwrap_or(0);
    let remote_group = SharedString::from(format!("remote-ws-hdr-{host_idx}-{ws_idx}"));
    let folder_icon = if is_ws_collapsed {
        IconName::Folder
    } else {
        IconName::FolderOpen
    };
    let chevron_icon = if is_ws_collapsed {
        IconName::ChevronRight
    } else {
        IconName::ChevronDown
    };
    let tooltip = if section.workspace_name != section.shared_workspace_id {
        format!(
            "远端共享工作区：{} ({})\n主机：{} ({} · {})",
            section.workspace_name,
            section.shared_workspace_id,
            section.host_display_name,
            section.peer_status.label(),
            section.transport.label()
        )
    } else {
        format!(
            "远端共享工作区：{}\n主机：{} ({} · {})",
            section.shared_workspace_id,
            section.host_display_name,
            section.peer_status.label(),
            section.transport.label()
        )
    };
    let has_rows = !section.families.is_empty() || !section.pending_unloaded.is_empty();
    let new_remote_host_id = section.host_id.to_string();
    let new_remote_sw_id = section.shared_workspace_id.clone();
    let new_remote_ws_name = section.workspace_name.clone();
    let empty_new_host_id = section.host_id.to_string();
    let empty_new_sw_id = section.shared_workspace_id.clone();
    let empty_new_ws_name = section.workspace_name.clone();

    div()
        .id(SharedString::from(format!(
            "remote-ws-section-{host_idx}-{ws_idx}"
        )))
        .when(ws_idx > 0, |el| {
            el.mt(px(10.))
                .pt(px(10.))
                .border_t_1()
                .border_color(theme.line)
        })
        .when(ws_idx == 0, |el| el.mt(px(2.)))
        .flex()
        .flex_col()
        .child(
            div()
                .id(SharedString::from(format!(
                    "remote-ws-row-{host_idx}-{ws_idx}"
                )))
                .group(remote_group.clone())
                .relative()
                .w_full()
                .h(px(30.))
                .pl(px(8.))
                .pr(px(4.))
                .rounded(px(6.))
                .flex_shrink_0()
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .text_size(theme.fonts.meta())
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text_faint)
                .hover(|s| s.bg(theme.hover).text_color(theme.text_muted))
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_workspace_collapsed(collapse_key.clone(), cx);
                }))
                .child(
                    svg()
                        .path(folder_icon.path())
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(accent),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .child(section.workspace_name.clone()),
                )
                .when(is_ws_collapsed && unread_count > 0, |row| {
                    row.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(v7_blue_tint(theme.mode)),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.micro_label())
                                    .text_color(theme.text_ghost)
                                    .child(unread_count.to_string()),
                            ),
                    )
                })
                .child(render_remote_host_chip(
                    theme,
                    store,
                    section.host_id,
                    &section.host_display_name,
                    section.peer_status,
                ))
                .child(
                    div()
                        .h(px(18.))
                        .px(px(5.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_ghost)
                        .child(section.total_thread_count.to_string()),
                )
                .child(
                    div()
                        .w(px(16.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(chevron_icon.path())
                                .size(px(11.))
                                .text_color(theme.text_ghost),
                        ),
                )
                .child({
                    let keys = unread_keys.clone();
                    let tip = format!("全部标为已读（{unread_count}）");
                    div()
                        .absolute()
                        .right(px(22.))
                        .top_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .opacity(0.)
                        .group_hover(remote_group, |s| s.opacity(1.))
                        .child(
                            div()
                                .h(px(22.))
                                .px(px(2.))
                                .rounded(px(5.))
                                .bg(theme.raised)
                                .border_1()
                                .border_color(theme.line_strong)
                                .shadow(theme.sh_xs.clone())
                                .flex()
                                .items_center()
                                .gap(px(2.))
                                .when(unread_count > 0, |capsule| {
                                    capsule.child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "btn-remote-ws-mark-read-{host_idx}-{ws_idx}"
                                            )))
                                            .size(px(20.))
                                            .rounded(px(4.))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .hover(|s| s.bg(theme.hover))
                                            .active(|s| s.bg(theme.active))
                                            .tooltip(move |window, cx| {
                                                Tooltip::new(tip.clone()).build(window, cx)
                                            })
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.mark_threads_read(keys.clone(), true, cx);
                                                cx.stop_propagation();
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::CheckCheck.path())
                                                    .size(px(13.))
                                                    .text_color(v7_blue_tint(theme.mode)),
                                            ),
                                    )
                                })
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-remote-ws-new-{host_idx}-{ws_idx}"
                                        )))
                                        .size(px(20.))
                                        .rounded(px(4.))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(|s| s.bg(theme.active))
                                        .active(|s| s.bg(theme.active))
                                        .tooltip(|window, cx| {
                                            Tooltip::new("在该远端工作区新建会话").build(window, cx)
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.start_remote_new_thread(
                                                new_remote_host_id.clone(),
                                                new_remote_sw_id.clone(),
                                                Some(new_remote_ws_name.clone()),
                                                window,
                                                cx,
                                            );
                                            cx.stop_propagation();
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::Plus.path())
                                                .size(px(13.))
                                                .text_color(theme.text),
                                        ),
                                ),
                        )
                }),
        )
        .when(!is_ws_collapsed, |ws_col| {
            if has_rows {
                ws_col.child(
                    div()
                        .pt(px(2.))
                        .flex()
                        .flex_col()
                        .children(section.pending_unloaded.into_iter().enumerate().map(
                            |(pidx, pending)| {
                                render_remote_pending_row(
                                    theme,
                                    store,
                                    pending,
                                    ws_idx * 100 + pidx,
                                    false,
                                    false,
                                    cx,
                                )
                            },
                        ))
                        .children(section.families.into_iter().enumerate().map(
                            |(fidx, entry)| {
                                render_remote_host_family(
                                    theme,
                                    store,
                                    entry.host_id,
                                    &entry.host_display_name,
                                    entry.peer_status,
                                    entry.transport,
                                    host_idx,
                                    ws_idx * 100 + fidx,
                                    entry.family,
                                    entry.activity,
                                    sidebar_width,
                                    pinned_threads,
                                    detached_threads,
                                    unread_threads,
                                    last_turn_outcomes,
                                    false,
                                    false,
                                    cx,
                                )
                            },
                        )),
                )
            } else if section.pinned_thread_count > 0 {
                ws_col.child(
                    div()
                        .pl(px(24.))
                        .py(px(4.))
                        .text_size(theme.fonts.micro_label())
                        .text_color(theme.text_faint)
                        .child("该共享工作区会话已置顶"),
                )
            } else {
                ws_col.child(
                    div()
                        .id(SharedString::from(format!(
                            "btn-remote-ws-empty-new-{host_idx}-{ws_idx}"
                        )))
                        .mx(px(8.))
                        .mt(px(2.))
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .text_size(theme.fonts.micro_label())
                        .text_color(theme.text_faint)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_remote_new_thread(
                                empty_new_host_id.clone(),
                                empty_new_sw_id.clone(),
                                Some(empty_new_ws_name.clone()),
                                window,
                                cx,
                            );
                        }))
                        .child(
                            svg()
                                .path(IconName::Plus.path())
                                .size(px(12.))
                                .text_color(theme.text_faint),
                        )
                        .child("新建远端会话"),
                )
            }
        })
        .into_any_element()
}

/// Compact Scheme A hover action overlay (`WO-133`) anchored inside the metadata zone
/// (`.absolute().right_0()`, flush against the left edge of the dedicated status column so
/// status glyphs are never occluded).
///
/// Renders at most 2 compact actions with a soft left `linear_gradient` fade over the title tail:
/// - More actions (`IconName::Ellipsis`) opening the full thread context menu (pin/unpin,
///   detach/reattach, reference, fork, rename, archive, unread toggles).
/// - Pin / Unpin (`IconName::Pin` / `IconName::PinOff`) aligned in-place with the resting pin mark.
#[allow(clippy::too_many_arguments)]
fn render_thread_hover_actions(
    theme: &GpuiTheme,
    id_suffix: &str,
    group_name: SharedString,
    pref_key: String,
    context_ref: ThreadReference,
    is_pinned: bool,
    row_hover_bg: gpui::Hsla,
    btn_hover_bg: gpui::Hsla,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let pin_key = pref_key;
    let pin_icon = if is_pinned {
        IconName::PinOff
    } else {
        IconName::Pin
    };
    let pin_tip = if is_pinned { "取消置顶" } else { "置顶会话" };

    div()
        .absolute()
        .right_0()
        .top_0()
        .bottom_0()
        .flex()
        .flex_row()
        .items_center()
        .opacity(0.)
        .group_hover(group_name, |s| s.opacity(1.))
        .child(
            div()
                .w(px(20.))
                .h_full()
                .flex_shrink_0()
                .bg(gpui::linear_gradient(
                    90.,
                    gpui::linear_color_stop(row_hover_bg.opacity(0.), 0.),
                    gpui::linear_color_stop(row_hover_bg, 1.),
                )),
        )
        .child(
            div()
                .h_full()
                .bg(row_hover_bg)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(1.))
                .child(
                    div()
                        .id(SharedString::from(format!("btn-row-more-{id_suffix}")))
                        .size(px(20.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(move |s| s.bg(btn_hover_bg))
                        .active(|s| s.bg(theme.active))
                        .tooltip(|window, cx| Tooltip::new("更多操作").build(window, cx))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                            this.open_thread_context_menu(
                                context_ref.clone(),
                                event.position(),
                                cx,
                            );
                            cx.stop_propagation();
                        }))
                        .child(
                            svg()
                                .path(IconName::Ellipsis.path())
                                .size(px(13.))
                                .text_color(theme.text_muted),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("btn-row-pin-{id_suffix}")))
                        .size(px(20.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(move |s| s.bg(btn_hover_bg))
                        .active(|s| s.bg(theme.active))
                        .tooltip(move |window, cx| Tooltip::new(pin_tip).build(window, cx))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_thread_pinned(pin_key.clone(), cx);
                            cx.stop_propagation();
                        }))
                        .child(
                            svg()
                                .path(pin_icon.path())
                                .size(px(12.))
                                .text_color(if is_pinned {
                                    theme.brand
                                } else {
                                    theme.text_muted
                                }),
                        ),
                ),
        )
        .into_any_element()
}

/// Scheme A metadata + in-place hover swap slot (`WO-133`).
///
/// Resting metadata (family chip, resting pin mark) stays in normal flow and fades to `opacity(0.)`
/// on `group_hover` so title truncation never shifts, while `render_thread_hover_actions` fades in
/// flush to the right edge of this `.relative()` slot without ever encroaching on the status column.
#[allow(clippy::too_many_arguments)]
fn render_thread_meta_and_hover_zone(
    theme: &GpuiTheme,
    id_suffix: &str,
    row_group: SharedString,
    pref_key: String,
    context_ref: ThreadReference,
    is_pinned: bool,
    row_hover_bg: gpui::Hsla,
    btn_hover_bg: gpui::Hsla,
    rest_children: Vec<AnyElement>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let has_rest = !rest_children.is_empty();
    div()
        .relative()
        .flex_shrink_0()
        .min_h(px(22.))
        .flex()
        .flex_row()
        .items_center()
        .when(has_rest, |zone| {
            zone.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .group_hover(row_group.clone(), |s| s.opacity(0.))
                    .children(rest_children),
            )
        })
        .child(render_thread_hover_actions(
            theme,
            id_suffix,
            row_group,
            pref_key,
            context_ref,
            is_pinned,
            row_hover_bg,
            btn_hover_bg,
            cx,
        ))
        .into_any_element()
}

/// Scheme A dedicated trailing status column (`WO-133`).
///
/// Strictly separated from the metadata/hover slot with fixed `14px` width (`min_w(14px)` when
/// multi-pending count widens it) so status indicators vertically align across rows and are never
/// covered by hover actions.
fn render_dedicated_status_column(
    row_group: SharedString,
    trailing_status: Option<AnyElement>,
    is_hover_only_done: bool,
    is_wide_pending: bool,
) -> AnyElement {
    div()
        .when(!is_wide_pending, |el| el.w(px(14.)))
        .when(is_wide_pending, |el| el.min_w(px(14.)))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .when_some(trailing_status, |el, slot| {
            if is_hover_only_done {
                el.child(
                    div()
                        .opacity(0.)
                        .group_hover(row_group, |s| s.opacity(0.8))
                        .child(slot),
                )
            } else {
                el.child(slot)
            }
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_remote_host_family(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    host_id: &str,
    host_display_name: &str,
    peer_status: PeerConnectionStatus,
    transport: PeerTransportKind,
    host_idx: usize,
    family_idx: usize,
    family: SidebarRemoteThreadFamily<'_>,
    activity: Option<ActiveSessionBadge>,
    sidebar_width: f32,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
    show_host_chip: bool,
    in_pinned_section: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let child_id_prefix = if in_pinned_section {
        format!("pinned-remote-child-{host_idx}-{family_idx}")
    } else {
        format!("remote-host-child-{host_idx}-{family_idx}")
    };
    let parent_expand_key = remote_thread_pref_key(host_id, &family.root.remote.thread_id);
    let expanded_all = is_parent_children_expanded(&parent_expand_key, cx);
    let desc_meta: Vec<(usize, bool)> = family
        .descendants
        .iter()
        .map(|child| {
            let is_selected = store.active_remote_thread.as_ref().is_some_and(|v| {
                v.host_id == child.remote.host_id
                    && v.summary.thread_id == child.remote.thread_id
            });
            (
                child.depth,
                is_remote_child_protected(child.remote, unread_threads, is_selected),
            )
        })
        .collect();
    let visible_slice = select_visible_children(&desc_meta, expanded_all);

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .child(render_remote_host_root_row(
            theme,
            store,
            host_id,
            host_display_name,
            peer_status,
            transport,
            host_idx,
            family_idx,
            &family.root,
            activity,
            sidebar_width,
            pinned_threads,
            detached_threads,
            unread_threads,
            last_turn_outcomes,
            show_host_chip,
            in_pinned_section,
            cx,
        ))
        .when(!family.descendants.is_empty(), |col| {
            let hidden_count = visible_slice.hidden_count;
            let can_collapse = visible_slice.can_collapse;
            let fold_id = SharedString::from(format!("btn-fold-kids-{child_id_prefix}"));
            let fold_key = parent_expand_key.clone();
            col.child(
                div()
                    .ml(px(34.))
                    .mt(px(2.))
                    .mb(px(4.))
                    .border_l_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .children(visible_slice.visible_indices.into_iter().map(|cidx| {
                        render_remote_child_row(
                            theme,
                            store,
                            &child_id_prefix,
                            host_id,
                            host_display_name,
                            peer_status,
                            &family.descendants[cidx],
                            cidx,
                            pinned_threads,
                            detached_threads,
                            unread_threads,
                            last_turn_outcomes,
                            cx,
                        )
                    }))
                    .when(hidden_count > 0 || can_collapse, |kids| {
                        kids.child(render_children_fold_row(
                            theme,
                            fold_id,
                            fold_key,
                            hidden_count,
                            cx,
                        ))
                    }),
            )
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_remote_host_root_row(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    host_id_str: &str,
    host_display_name: &str,
    peer_status: PeerConnectionStatus,
    transport: PeerTransportKind,
    host_idx: usize,
    family_idx: usize,
    node: &SidebarRemoteTreeNode<'_>,
    activity: Option<ActiveSessionBadge>,
    sidebar_width: f32,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
    show_host_chip: bool,
    in_pinned_section: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let remote = node.remote;
    let host_id = remote.host_id.clone();
    let thread_id = remote.thread_id.clone();
    let sw_id = remote.shared_workspace_id.clone();
    let host_down = host_id.clone();
    let tid_down = thread_id.clone();
    let sw_down = sw_id.clone();
    let host_click = host_id.clone();
    let tid_click = thread_id.clone();
    let sw_click = sw_id.clone();
    let is_selected = store.active_remote_thread.as_ref().is_some_and(|v| {
        v.host_id == remote.host_id && v.summary.thread_id == remote.thread_id
    });
    let pref_key = remote_thread_pref_key(&remote.host_id, &remote.thread_id);
    let is_pinned = pinned_threads.contains(&pref_key);
    let has_parent = remote
        .parent_thread_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|p| !p.is_empty() && p != remote.thread_id.as_str());
    let is_detached = detached_threads.contains(&pref_key);
    let own_unread = unread_threads.get(&pref_key).copied();
    let own_last_outcome = last_turn_outcomes.get(&pref_key).copied();
    let is_offline = matches!(
        peer_status,
        PeerConnectionStatus::Offline | PeerConnectionStatus::Revoked
    );

    let thread_ref = remote.to_reference();
    let ctx_ref = thread_ref.clone();
    let more_ctx_ref = thread_ref.clone();
    let drag_theme = theme.clone();
    let drag_host_label = host_display_name.to_string();
    let weak_shell = cx.weak_entity();
    let harness_icon = SidebarHarnessIcon::from_harness_and_model(remote.harness, None);
    let collapsed_with_children = node.collapsed && node.child_count > 0;
    let collapsed_chip = collapsed_with_children
        .then(|| ParentChipModel::from_remote_node(node, sidebar_width))
        .flatten();
    // WO-026 §4.2: when collapsed with children, the Scheme A pill owns descendant signals and
    // row trailing shows ONLY this parent's own status.
    let (trailing_pending, trailing_pending_count, trailing_running) = if collapsed_with_children {
        let own_act = classify_remote_thread_activity(remote, unread_threads);
        (
            own_act == Some(ActiveSessionBadge::PendingApproval),
            remote.pending_interaction_count.max(1),
            own_act == Some(ActiveSessionBadge::Running),
        )
    } else {
        (
            activity == Some(ActiveSessionBadge::PendingApproval),
            remote.pending_interaction_count + node.pending_descendant_count,
            activity == Some(ActiveSessionBadge::Running),
        )
    };
    let status_line =
        format_remote_sidebar_status_tooltip(remote, own_last_outcome, own_unread);
    let mut tooltip = format!(
        "{} · {}\n{status_line}\n远端主机：{} ({} · {}) · {}",
        remote.title,
        harness_icon.label(),
        host_display_name,
        peer_status.label(),
        transport.label(),
        remote.shared_workspace_id,
    );
    if node.descendant_count > 0 {
        tooltip.push_str(&format!(
            "\n子会话：共 {} 个 · 运行中 {} · 待审批 {} · 失败 {} · 已完成 {}",
            node.descendant_count,
            node.running_descendant_count,
            node.pending_descendant_count,
            node.failed_descendant_count,
            node.completed_descendant_count
        ));
        if node.unread_descendant_count > 0 {
            if node.failed_unread_descendant_count > 0 {
                tooltip.push_str(&format!(
                    "\n未读 {}（失败 {}）",
                    node.unread_descendant_count, node.failed_unread_descendant_count
                ));
            } else {
                tooltip.push_str(&format!("\n未读 {}", node.unread_descendant_count));
            }
        }
    }
    if has_parent && is_detached {
        tooltip.push_str("\n已独立为顶级会话 · 右键或点击更多可恢复归属父会话");
    }
    let row_status = resolve_row_status(
        trailing_pending,
        trailing_pending_count,
        trailing_running,
        own_unread,
        own_last_outcome == Some(TurnOutcome::Failed)
            || remote.delegation_phase == Some(DelegationPhase::Failed),
        remote.state == ThreadRunState::Completed
            || remote.delegation_phase == Some(DelegationPhase::Succeeded),
        false,
    );
    let title_bold = is_selected || row_title_needs_attention(row_status, own_unread);
    let row_scope = if in_pinned_section { "pin" } else { "ws" };
    let id_suffix = format!("rem-{row_scope}-{host_idx}-{family_idx}-{}", remote.thread_id);
    let row_group = SharedString::from(format!("thr-grp-{id_suffix}"));
    let badge_ring = if is_selected {
        theme.raised
    } else {
        theme.panel
    };
    let collapse_key_for_chip = remote_parent_collapse_key(host_id_str, &remote.thread_id);
    let chip_tip = format_parent_chip_tooltip(
        if node.collapsed {
            "展开远端子会话"
        } else {
            "折叠远端子会话"
        },
        node.descendant_count.max(node.child_count),
        node.running_descendant_count,
        node.pending_descendant_count,
        node.failed_descendant_count,
        node.completed_descendant_count,
        node.unread_descendant_count,
        node.failed_unread_descendant_count,
    );

    let lead_icon: AnyElement = {
        let chevron_slot: AnyElement = if node.child_count > 0 {
            let collapse_key = collapse_key_for_chip.clone();
            let tip = chip_tip.clone();
            let chevron = if node.collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            };
            div()
                .id(SharedString::from(format!(
                    "btn-toggle-remote-host-children-{row_scope}-{host_idx}-{family_idx}-{}",
                    remote.thread_id
                )))
                .w(px(SIDEBAR_L2_CHEVRON_GUTTER_PX))
                .h(px(22.))
                .rounded(px(4.))
                .flex_shrink_0()
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(theme.active))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_parent_thread_collapsed(collapse_key.clone(), cx);
                    cx.stop_propagation();
                }))
                .child(
                    svg()
                        .path(chevron.path())
                        .size(px(12.))
                        .text_color(theme.text_ghost),
                )
                .into_any_element()
        } else {
            div()
                .w(px(SIDEBAR_L2_CHEVRON_GUTTER_PX))
                .h(px(22.))
                .flex_shrink_0()
                .into_any_element()
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .flex_shrink_0()
            .child(chevron_slot)
            .child(render_harness_icon_with_offline(
                theme,
                harness_icon,
                16.0,
                is_offline,
            ))
            .into_any_element()
    };

    let trailing_status = render_status_slot(theme, row_status, is_offline);
    let is_wide_pending = matches!(row_status, SidebarRowStatus::Pending { count } if count > 1);
    let row_hover_bg = if is_selected {
        theme.raised
    } else {
        theme.hover
    };
    let btn_hover_bg = if is_selected {
        theme.hover
    } else {
        theme.active
    };
    let cleaned_title = strip_sidebar_markdown_bold(&remote.title);
    let show_expanded_family_chip = node.child_count > 0 && collapsed_chip.is_none();
    let mut meta_rest_children: Vec<AnyElement> = Vec::new();
    if let Some(chip_model) = collapsed_chip {
        let key = collapse_key_for_chip.clone();
        let tip = chip_tip.clone();
        meta_rest_children.push(
            div()
                .id(SharedString::from(format!(
                    "chip-remote-children-{row_scope}-{host_idx}-{family_idx}-{}",
                    remote.thread_id
                )))
                .flex_shrink_0()
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_parent_thread_collapsed(key.clone(), cx);
                    cx.stop_propagation();
                }))
                .child(render_parent_child_chip(
                    theme,
                    &chip_model,
                    false,
                    false,
                    badge_ring,
                    is_offline,
                ))
                .into_any_element(),
        );
    } else if show_expanded_family_chip {
        let key = collapse_key_for_chip.clone();
        let tip = chip_tip.clone();
        let total = node.descendant_count.max(node.child_count);
        meta_rest_children.push(
            div()
                .id(SharedString::from(format!(
                    "chip-remote-family-{row_scope}-{host_idx}-{family_idx}-{}",
                    remote.thread_id
                )))
                .flex_shrink_0()
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_parent_thread_collapsed(key.clone(), cx);
                    cx.stop_propagation();
                }))
                .child(render_expanded_family_chip(theme, total, is_offline))
                .into_any_element(),
        );
    }
    if is_pinned && in_pinned_section {
        meta_rest_children.push(
            svg()
                .path(IconName::Pin.path())
                .size(px(11.))
                .flex_shrink_0()
                .text_color(theme.brand)
                .into_any_element(),
        );
    }
    let meta_zone = render_thread_meta_and_hover_zone(
        theme,
        &id_suffix,
        row_group.clone(),
        pref_key,
        more_ctx_ref,
        is_pinned,
        row_hover_bg,
        btn_hover_bg,
        meta_rest_children,
        cx,
    );
    let status_col = render_dedicated_status_column(
        row_group.clone(),
        trailing_status,
        false,
        is_wide_pending,
    );

    div()
        .id(SharedString::from(format!(
            "remote-thread-row-{row_scope}-{host_idx}-{family_idx}-{}",
            remote.thread_id
        )))
        .group(row_group)
        .relative()
        .w_full()
        .flex_shrink_0()
        .pl(px(4.))
        .pr(px(6.))
        .mt(px(1.))
        .py(if in_pinned_section { px(5.) } else { px(0.) })
        .min_h(px(32.))
        .rounded(px(6.))
        .border_1()
        .border_color(if is_selected {
            theme.line
        } else {
            theme.panel.opacity(0.0)
        })
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(2.))
        .cursor_pointer()
        .text_size(theme.fonts.ui_sm())
        .line_height(px(20.))
        .text_color(if is_offline {
            theme.text_ghost
        } else if title_bold {
            theme.text
        } else {
            theme.text_muted
        })
        .font_weight(if title_bold {
            gpui::FontWeight::SEMIBOLD
        } else {
            gpui::FontWeight::MEDIUM
        })
        .when(is_selected, |row| {
            row.bg(theme.raised).shadow(theme.sh_xs.clone())
        })
        .when(!is_selected, |row| {
            row.hover(|s| s.bg(theme.hover).text_color(theme.text))
        })
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.begin_remote_sidebar_row_press(
                    host_down.clone(),
                    tid_down.clone(),
                    sw_down.clone(),
                    event.position,
                    cx,
                );
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.open_thread_context_menu(ctx_ref.clone(), event.position, cx);
                cx.stop_propagation();
            }),
        )
        .on_drag(
            DraggedThreadRef(thread_ref),
            move |dragged, _cursor_offset, _window, cx| {
                let _ = weak_shell.update(cx, |this, _| {
                    this.mark_sidebar_drag_started();
                });
                let host_label = drag_host_label.clone();
                cx.new(|_| {
                    ThreadDragPreview::with_host_label(
                        dragged.0.clone(),
                        Some(host_label),
                        drag_theme.clone(),
                    )
                })
            },
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            if !this.should_suppress_remote_sidebar_row_click(&host_click, &tid_click) {
                this.open_remote_thread(
                    host_click.clone(),
                    tid_click.clone(),
                    Some(sw_click.clone()),
                    window,
                    cx,
                );
            }
        }))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(lead_icon)
                .when(has_parent && is_detached, |row| {
                    row.child(
                        svg()
                            .path(IconName::Unlink.path())
                            .size(px(11.))
                            .flex_shrink_0()
                            .text_color(theme.text_faint),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .line_clamp(1)
                        .child(cleaned_title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(meta_zone)
                        .child(status_col),
                ),
        )
        .when(show_host_chip, |col| {
            col.child(
                div()
                    .pl(px(26.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .child(render_remote_peer_micro_badge(
                        theme,
                        store,
                        host_id_str,
                        host_display_name,
                        peer_status,
                        transport,
                    )),
            )
        })
        .into_any_element()
}

fn render_needs_you_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    projection: &NeedsYouProjection,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let uncertain_count = projection.uncertain_remote_hosts.len();
    let total = projection.total_count;

    div()
        .id("sidebar-needs-you-section")
        .p(px(6.))
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .shadow(theme.sh_floating.clone())
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(div().h(px(1.)).bg(theme.glass_edge))
        .child(
            div()
                .px(px(4.))
                .h(px(22.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    svg()
                        .path(IconName::Hand.path())
                        .size(px(12.))
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .truncate()
                        .child("需要你"),
                )
                .when(uncertain_count > 0, |row| {
                    row.child(
                        div()
                            .px(px(5.))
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
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .child(format!("{uncertain_count}台未同步")),
                            ),
                    )
                })
                .child(inbox_count_pill(theme, total, false)),
        )
        .child(
            div()
                .id("sidebar-needs-you-list")
                .flex()
                .flex_col()
                .gap(px(3.))
                .when(projection.expanded && projection.visible_items.len() > NEEDS_YOU_PINNED_LIMIT, |list| {
                    list.max_h(px(208.)).overflow_y_scroll()
                })
                .children(projection.visible_items.iter().enumerate().map(|(ix, entry)| {
                    let kind_glyph = match entry.kind {
                        PendingInteractionKind::Approval => "!",
                        PendingInteractionKind::Question => "?",
                    };
                    let kind_label = match entry.kind {
                        PendingInteractionKind::Approval => "待审批",
                        PendingInteractionKind::Question => "待回答",
                    };
                    let (host_tag, is_selected) = match &entry.source {
                        NeedsYouSource::Local { thread_id, .. } => (
                            None,
                            store.active_remote_thread.is_none()
                                && store.active_thread_id.as_deref() == Some(thread_id.as_str())
                                && store.focused_interaction_id.as_deref()
                                    == Some(entry.interaction_id.as_str()),
                        ),
                        NeedsYouSource::Remote {
                            host_id,
                            host_display_name,
                            thread_id,
                            ..
                        } => (
                            Some(format!("@{}", format_short_host_tag(host_display_name))),
                            store.active_remote_thread.as_ref().is_some_and(|v| {
                                v.host_id == *host_id && v.summary.thread_id == *thread_id
                            }) && store.focused_interaction_id.as_deref()
                                == Some(entry.interaction_id.as_str()),
                        ),
                    };
                    let source_click = entry.source.clone();
                    let iid_click = entry.interaction_id.clone();

                    div()
                        .id(SharedString::from(format!(
                            "needs-you-item-{ix}-{}",
                            entry.interaction_id
                        )))
                        .px(px(7.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .border_1()
                        .border_color(if is_selected {
                            theme.line_strong
                        } else {
                            theme.panel.opacity(0.0)
                        })
                        .when(is_selected, |el| el.bg(theme.active))
                        .when(!is_selected, |el| el.hover(|s| s.bg(theme.hover)))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, window, cx| match &source_click {
                            NeedsYouSource::Local { thread_id, .. } => {
                                this.select_thread(
                                    thread_id.clone(),
                                    Some(iid_click.clone()),
                                    window,
                                    cx,
                                );
                            }
                            NeedsYouSource::Remote {
                                host_id,
                                shared_workspace_id,
                                thread_id,
                                ..
                            } => {
                                this.open_remote_thread_at_interaction(
                                    host_id.clone(),
                                    thread_id.clone(),
                                    Some(shared_workspace_id.clone()),
                                    Some(iid_click.clone()),
                                    window,
                                    cx,
                                );
                            }
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.raised)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(theme.text_muted)
                                        .child(kind_glyph),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(entry.thread_title.clone()),
                                )
                                .when(!entry.summary.trim().is_empty(), |col| {
                                    col.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .child(entry.summary.clone()),
                                    )
                                }),
                        )
                        .when_some(host_tag, |row, tag| {
                            row.child(
                                div()
                                    .px(px(5.))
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
                                            .text_size(px(theme.typo.caption_size))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text_muted)
                                            .child(tag),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.raised)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child(kind_label),
                                ),
                        )
                })),
        )
        .when(projection.has_overflow, |col| {
            let expanded = projection.expanded;
            col.child(
                div()
                    .id(if expanded {
                        "btn-needs-you-collapse"
                    } else {
                        "btn-needs-you-expand-all"
                    })
                    .h(px(24.))
                    .px(px(8.))
                    .rounded(theme.r_control)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_needs_you_expanded(cx);
                    }))
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(if expanded {
                                "收起（仅置顶 3 条）".to_string()
                            } else {
                                format!("查看全部待处理（{total}）→")
                            }),
                    ),
            )
        })
}

fn render_highlighted_text(
    theme: &GpuiTheme,
    text: &str,
    highlights: &[SearchHighlightSpan],
) -> AnyElement {
    if highlights.is_empty() {
        return text.to_string().into_any_element();
    }
    let style = HighlightStyle {
        color: Some(theme.text),
        background_color: Some(theme.search_match_highlight()),
        font_weight: Some(gpui::FontWeight::SEMIBOLD),
        ..Default::default()
    };
    let ranges: Vec<(std::ops::Range<usize>, HighlightStyle)> = highlights
        .iter()
        .filter(|span| {
            span.start < span.end
                && span.end <= text.len()
                && text.is_char_boundary(span.start)
                && text.is_char_boundary(span.end)
        })
        .map(|span| (span.as_range(), style))
        .collect();
    if ranges.is_empty() {
        return text.to_string().into_any_element();
    }
    StyledText::new(text.to_string())
        .with_highlights(ranges)
        .into_any_element()
}

fn render_expanded_family_chip(theme: &GpuiTheme, count: usize, offline: bool) -> AnyElement {
    let text_color = if offline {
        theme.text_ghost
    } else {
        theme.text_faint
    };
    div()
        .h(px(18.))
        .px(px(6.))
        .rounded(px(9.))
        .border_1()
        .border_color(theme.line)
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .font(theme.fonts.mono_font.clone())
        .font_features(theme.tabular_nums())
        .text_size(theme.fonts.meta())
        .line_height(px(14.))
        .text_color(text_color)
        .hover(|s| s.border_color(theme.line_strong).text_color(theme.text))
        .child(
            svg()
                .path(IconName::GitBranch.path())
                .size(px(11.))
                .flex_shrink_0()
                .text_color(theme.text_ghost),
        )
        .child(count.to_string())
        .into_any_element()
}

fn render_workspace_roots_toggle_row(
    theme: &GpuiTheme,
    workspace_id: String,
    hidden_count: usize,
    workspace_total_roots: usize,
    is_expanded: bool,
    is_loading: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let expanding = !is_expanded || hidden_count > 0;
    let icon = if expanding {
        IconName::ChevronDown
    } else {
        IconName::ChevronUp
    };
    let label = if is_loading {
        "正在加载全部会话…".to_string()
    } else if expanding {
        format!("加载更多（还有 {hidden_count} 条）")
    } else {
        format!("收起（仅显示 {WORKSPACE_DEFAULT_VISIBLE_ROOTS} 条）")
    };
    let trailing_total = (!is_loading && expanding && workspace_total_roots > 0)
        .then(|| format!("共 {workspace_total_roots} 条"));
    let ws_id_click = workspace_id.clone();

    div()
        .id(SharedString::from(format!(
            "btn-ws-toggle-roots-{workspace_id}"
        )))
        .w_full()
        .h(px(26.))
        .pl(px(8.))
        .pr(px(6.))
        .mt(px(2.))
        .rounded(px(6.))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .text_size(theme.fonts.caption())
        .text_color(theme.text_faint)
        .hover(|s| s.bg(theme.hover).text_color(theme.text_muted))
        .active(|s| s.bg(theme.active))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.toggle_workspace_threads_expanded(ws_id_click.clone(), cx);
        }))
        .child(
            svg()
                .path(icon.path())
                .size(px(12.))
                .flex_shrink_0()
                .text_color(theme.text_ghost),
        )
        .child(div().flex_1().min_w(px(0.)).truncate().child(label))
        .when_some(trailing_total, |row, total_label| {
            row.child(
                div()
                    .flex_shrink_0()
                    .font(theme.fonts.mono_font.clone())
                    .font_features(theme.tabular_nums())
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_ghost)
                    .child(total_label),
            )
        })
        .into_any_element()
}

fn render_children_fold_row(
    theme: &GpuiTheme,
    element_id: SharedString,
    parent_expand_key: String,
    hidden_count: usize,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let expanding = hidden_count > 0;
    let icon = if expanding {
        IconName::ChevronDown
    } else {
        IconName::ChevronUp
    };
    let label = if expanding {
        format!("展开其余 {hidden_count} 条")
    } else {
        format!("收起至最近 {SIDEBAR_RECENT_CHILDREN_LIMIT} 条")
    };
    div()
        .id(element_id)
        .relative()
        .w_full()
        .h(px(26.))
        .pl(px(10.))
        .pr(px(6.))
        .rounded_r(px(6.))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .text_size(theme.fonts.meta())
        .text_color(theme.text_ghost)
        .hover(|s| s.bg(theme.hover).text_color(theme.text_muted))
        .on_click(cx.listener(move |_, _, _, cx| {
            toggle_parent_children_expanded(parent_expand_key.clone(), cx);
        }))
        .child(
            svg()
                .path(icon.path())
                .size(px(10.))
                .flex_shrink_0()
                .text_color(theme.text_ghost),
        )
        .child(div().flex_1().min_w(px(0.)).truncate().child(label))
        .when(expanding, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .font(theme.fonts.mono_font.clone())
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_ghost)
                    .child("已完成"),
            )
        })
        .into_any_element()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeStatus {
    Pending,
    Running,
    Done,
    Error,
}

fn local_tree_status(thread: &ThreadSummary) -> Option<TreeStatus> {
    // Fresh dispatches already have a Running snapshot. Idle + Dispatching is stale.
    let phase = thread.delegation_phase.filter(|phase| {
        *phase != DelegationPhase::Dispatching || thread.state != ThreadRunState::Idle
    });
    tree_status(
        local_sidebar_state(thread),
        thread.has_pending_interactions(),
        phase,
    )
}

fn tree_status(
    state: &ThreadRunState,
    has_pending: bool,
    phase: Option<DelegationPhase>,
) -> Option<TreeStatus> {
    if has_pending || *state == ThreadRunState::NeedsAttention {
        return Some(TreeStatus::Pending);
    }
    if state.is_running() {
        return Some(TreeStatus::Running);
    }
    match phase {
        Some(DelegationPhase::Failed) => Some(TreeStatus::Error),
        Some(DelegationPhase::Cancelled) => None,
        Some(DelegationPhase::Succeeded) => Some(TreeStatus::Done),
        _ if *state == ThreadRunState::Completed => Some(TreeStatus::Done),
        Some(
            DelegationPhase::Registered | DelegationPhase::Dispatching | DelegationPhase::Accepted,
        ) => Some(TreeStatus::Running),
        None | Some(DelegationPhase::UnknownDispatch) => None,
    }
}

fn render_tree_status(theme: &GpuiTheme, status: TreeStatus) -> AnyElement {
    match status {
        // B2: Distinct non-color-only shapes — Pending diamond/shield, Running ring+core,
        // Done check, Error alert.
        TreeStatus::Pending => div()
            .size(px(7.))
            .rounded(px(2.))
            .bg(theme.signal_pending)
            .into_any_element(),
        TreeStatus::Running => div()
            .size(px(10.))
            .rounded_full()
            .border(px(1.5))
            .border_color(theme.brand)
            .flex()
            .items_center()
            .justify_center()
            .child(div().size(px(4.)).rounded_full().bg(theme.brand))
            .into_any_element(),
        TreeStatus::Done => svg()
            .path(IconName::Check.path())
            .size(px(12.))
            .text_color(theme.text_muted)
            .into_any_element(),
        TreeStatus::Error => svg()
            .path(IconName::CircleAlert.path())
            .size(px(12.))
            .text_color(theme.bad)
            .into_any_element(),
    }
}

fn render_harness_icon_with_offline(
    theme: &GpuiTheme,
    icon: SidebarHarnessIcon,
    size_px: f32,
    offline: bool,
) -> AnyElement {
    if offline {
        return svg()
            .data(icon.svg_bytes())
            .size(px(size_px))
            .flex_shrink_0()
            .text_color(theme.text_ghost)
            .into_any_element();
    }
    if icon == SidebarHarnessIcon::AgyGemini {
        return img(agy_harness_icon_image())
            .size(px(size_px))
            .flex_shrink_0()
            .object_fit(ObjectFit::Contain)
            .into_any_element();
    }
    svg()
        .data(icon.svg_bytes())
        .size(px(size_px))
        .flex_shrink_0()
        .text_color(icon.color(theme.mode))
        .into_any_element()
}

pub(crate) fn render_harness_icon(
    theme: &GpuiTheme,
    icon: SidebarHarnessIcon,
    size_px: f32,
) -> AnyElement {
    render_harness_icon_with_offline(theme, icon, size_px, false)
}

pub(crate) fn render_engine_badge(theme: &GpuiTheme, harness: HarnessKind) -> impl IntoElement {
    render_harness_icon(
        theme,
        SidebarHarnessIcon::from_harness_and_model(harness, None),
        15.0,
    )
}

fn render_remote_peer_micro_badge(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    host_id: &str,
    host_display_name: &str,
    peer_status: PeerConnectionStatus,
    transport: PeerTransportKind,
) -> impl IntoElement {
    let accent = remote_host_accent_color(host_id, &store.paired_peers, theme.mode);
    let label = format_remote_peer_micro_label(host_display_name, peer_status, transport);
    let revoked = store
        .paired_peers
        .iter()
        .find(|p| p.host_id == host_id)
        .is_some_and(|p| p.revoked);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .min_w(px(0.))
        .child(
            div()
                .px(px(5.))
                .h(px(18.))
                .rounded(px(4.))
                .bg(accent.opacity(0.13))
                .border_1()
                .border_color(accent.opacity(0.32))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .min_w(px(0.))
                .child(render_remote_host_dot(theme, accent, peer_status, revoked))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.micro_label())
                        .line_height(px(14.))
                        .text_color(accent)
                        .truncate()
                        .child(label),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_local_thread_family(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    entry: SidebarLocalFamilyEntry<'_>,
    sidebar_width: f32,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
    in_pinned_section: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let parent_expand_key = local_thread_pref_key(&entry.family.root.thread.id);
    let expanded_all = is_parent_children_expanded(&parent_expand_key, cx);
    let desc_meta: Vec<(usize, bool)> = entry
        .family
        .descendants
        .iter()
        .map(|node| {
            let is_selected = store.active_remote_thread.is_none()
                && store.active_thread_id.as_deref() == Some(node.thread.id.as_str());
            (
                node.depth,
                is_local_child_protected(node.thread, store, unread_threads, is_selected),
            )
        })
        .collect();
    let visible_slice = select_visible_children(&desc_meta, expanded_all);

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .child(render_local_root_row(
            theme,
            store,
            &entry.family.root,
            entry.workspace_name,
            entry.activity,
            sidebar_width,
            pinned_threads,
            detached_threads,
            unread_threads,
            last_turn_outcomes,
            in_pinned_section,
            cx,
        ))
        .when(!entry.family.descendants.is_empty(), |col| {
            let hidden_count = visible_slice.hidden_count;
            let can_collapse = visible_slice.can_collapse;
            let scope = if in_pinned_section { "pin" } else { "ws" };
            let fold_id = SharedString::from(format!(
                "btn-fold-local-kids-{scope}-{}",
                entry.family.root.thread.id
            ));
            let fold_key = parent_expand_key.clone();
            col.child(
                div()
                    .ml(px(34.))
                    .mt(px(2.))
                    .mb(px(4.))
                    .border_l_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .children(visible_slice.visible_indices.into_iter().map(|idx| {
                        let node = &entry.family.descendants[idx];
                        render_local_child_row(
                            theme,
                            store,
                            node,
                            pinned_threads,
                            detached_threads,
                            unread_threads,
                            last_turn_outcomes,
                            cx,
                        )
                    }))
                    .when(hidden_count > 0 || can_collapse, |kids| {
                        kids.child(render_children_fold_row(
                            theme,
                            fold_id,
                            fold_key,
                            hidden_count,
                            cx,
                        ))
                    }),
            )
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_local_root_row(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    node: &SidebarTreeNode<'_>,
    workspace_name: &str,
    activity: Option<ActiveSessionBadge>,
    sidebar_width: f32,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
    in_pinned_section: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let thread = node.thread;
    let thread_id = thread.id.clone();
    let thread_id_down = thread.id.clone();
    let is_selected = store.active_remote_thread.is_none()
        && store.active_thread_id.as_deref() == Some(thread.id.as_str());
    let pref_key = local_thread_pref_key(&thread.id);
    let is_pinned = pinned_threads.contains(&pref_key);
    let has_parent = thread
        .parent_thread_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|p| !p.is_empty() && p != thread.id.as_str());
    let is_detached = detached_threads.contains(&pref_key);
    let own_unread = unread_threads.get(&pref_key).copied();
    let own_last_outcome = last_turn_outcomes.get(&pref_key).copied();

    let search = store.effective_search_result_for(thread);
    let search_result = search.as_ref();
    let focus_id = if store.filter.inbox_only {
        thread.first_pending_interaction().map(|p| p.id.clone())
    } else {
        None
    };
    let focus_id_down = focus_id.clone();
    let click_body_hit = if focus_id.is_none() {
        search_result.and_then(|res| res.body_hit.clone())
    } else {
        None
    };
    let highlights = search_result.map_or(&[][..], |res| res.title_highlights.as_slice());
    let harness_icon =
        SidebarHarnessIcon::from_harness_and_model(thread.harness, thread.model_id.as_deref());
    let collapsed_with_children = node.collapsed && node.child_count > 0;
    let collapsed_chip = collapsed_with_children
        .then(|| ParentChipModel::from_local_node(node, sidebar_width))
        .flatten();
    // WO-026 §4.2: when collapsed with children, the Scheme A pill owns descendant signals and
    // row trailing shows ONLY this parent's own status.
    let (trailing_pending, trailing_pending_count, trailing_running) = if collapsed_with_children {
        let own_act = classify_local_thread_activity(thread, store, unread_threads);
        (
            own_act == Some(ActiveSessionBadge::PendingApproval),
            thread.pending_interactions.len().max(1),
            own_act == Some(ActiveSessionBadge::Running),
        )
    } else {
        (
            activity == Some(ActiveSessionBadge::PendingApproval),
            thread.pending_interactions.len() + node.pending_descendant_count,
            activity == Some(ActiveSessionBadge::Running),
        )
    };
    let status_line =
        format_local_sidebar_status_tooltip(thread, store, own_last_outcome, own_unread);
    let mut tooltip = format!(
        "{} · {}\n{status_line}",
        thread.title,
        harness_icon.label(),
    );
    if store.workspaces.len() > 1 || in_pinned_section {
        tooltip.push_str(&format!("\n工作区：{workspace_name}"));
    }
    if node.descendant_count > 0 {
        tooltip.push_str(&format!(
            "\n子会话：共 {} 个 · 运行中 {} · 待审批 {} · 失败 {} · 已完成 {}",
            node.descendant_count,
            node.running_descendant_count,
            node.pending_descendant_count,
            node.failed_descendant_count,
            node.completed_descendant_count
        ));
        if node.unread_descendant_count > 0 {
            if node.failed_unread_descendant_count > 0 {
                tooltip.push_str(&format!(
                    "\n未读 {}（失败 {}）",
                    node.unread_descendant_count, node.failed_unread_descendant_count
                ));
            } else {
                tooltip.push_str(&format!("\n未读 {}", node.unread_descendant_count));
            }
        }
    }
    if has_parent && is_detached {
        tooltip.push_str("\n已独立为顶级会话 · 右键或点击更多可恢复归属父会话");
    }
    if let Some(hit) = &click_body_hit {
        tooltip.push_str(&format!("\n{}", hit.snippet));
    }
    if let Some(wt) = store.thread_worktree_for(&thread.id) {
        tooltip.push_str(&format!("\n{} · {}", wt.branch, wt.path));
    }

    let row_status = resolve_row_status(
        trailing_pending,
        trailing_pending_count,
        trailing_running,
        own_unread,
        own_last_outcome == Some(TurnOutcome::Failed)
            || thread.delegation_phase == Some(DelegationPhase::Failed),
        thread.state == ThreadRunState::Completed
            || thread.delegation_phase == Some(DelegationPhase::Succeeded),
        false,
    );
    let title_bold = is_selected || row_title_needs_attention(row_status, own_unread);

    let thread_ref = thread.to_reference();
    let ctx_ref = thread_ref.clone();
    let more_ctx_ref = thread_ref.clone();
    let drag_theme = theme.clone();
    let weak_shell = cx.weak_entity();
    let row_scope = if in_pinned_section { "pin" } else { "ws" };
    let id_suffix = format!("loc-{row_scope}-{}", thread.id);
    let row_group = SharedString::from(format!("thr-grp-{id_suffix}"));
    let show_workspace_subline = in_pinned_section && store.workspaces.len() > 1;
    let badge_ring = if is_selected {
        theme.raised
    } else {
        theme.panel
    };
    let chip_tip = format_parent_chip_tooltip(
        if node.collapsed {
            "展开子会话"
        } else {
            "折叠子会话"
        },
        node.descendant_count.max(node.child_count),
        node.running_descendant_count,
        node.pending_descendant_count,
        node.failed_descendant_count,
        node.completed_descendant_count,
        node.unread_descendant_count,
        node.failed_unread_descendant_count,
    );

    let lead_icon: AnyElement = {
        let chevron_slot: AnyElement = if node.child_count > 0 {
            let id = thread.id.clone();
            let tip = chip_tip.clone();
            let chevron = if node.collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            };
            div()
                .id(SharedString::from(format!(
                    "btn-toggle-children-{row_scope}-{id}"
                )))
                .w(px(SIDEBAR_L2_CHEVRON_GUTTER_PX))
                .h(px(22.))
                .rounded(px(4.))
                .flex_shrink_0()
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(theme.active))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_parent_thread_collapsed(id.clone(), cx);
                    cx.stop_propagation();
                }))
                .child(
                    svg()
                        .path(chevron.path())
                        .size(px(12.))
                        .text_color(theme.text_ghost),
                )
                .into_any_element()
        } else {
            div()
                .w(px(SIDEBAR_L2_CHEVRON_GUTTER_PX))
                .h(px(22.))
                .flex_shrink_0()
                .into_any_element()
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .flex_shrink_0()
            .child(chevron_slot)
            .child(render_harness_icon(theme, harness_icon, 16.0))
            .into_any_element()
    };

    let trailing_status = render_status_slot(theme, row_status, false);
    let is_wide_pending = matches!(row_status, SidebarRowStatus::Pending { count } if count > 1);
    let row_hover_bg = if is_selected {
        theme.raised
    } else {
        theme.hover
    };
    let btn_hover_bg = if is_selected {
        theme.hover
    } else {
        theme.active
    };
    let (cleaned_title, cleaned_highlights) =
        strip_sidebar_markdown_bold_with_highlights(&thread.title, highlights);
    let show_expanded_family_chip = node.child_count > 0 && collapsed_chip.is_none();
    let mut meta_rest_children: Vec<AnyElement> = Vec::new();
    if let Some(chip_model) = collapsed_chip {
        let id = thread.id.clone();
        let tip = chip_tip.clone();
        meta_rest_children.push(
            div()
                .id(SharedString::from(format!(
                    "chip-local-children-{row_scope}-{id}"
                )))
                .flex_shrink_0()
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_parent_thread_collapsed(id.clone(), cx);
                    cx.stop_propagation();
                }))
                .child(render_parent_child_chip(
                    theme,
                    &chip_model,
                    false,
                    false,
                    badge_ring,
                    false,
                ))
                .into_any_element(),
        );
    } else if show_expanded_family_chip {
        let id = thread.id.clone();
        let tip = chip_tip.clone();
        let total = node.descendant_count.max(node.child_count);
        meta_rest_children.push(
            div()
                .id(SharedString::from(format!(
                    "chip-local-family-{row_scope}-{id}"
                )))
                .flex_shrink_0()
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_parent_thread_collapsed(id.clone(), cx);
                    cx.stop_propagation();
                }))
                .child(render_expanded_family_chip(theme, total, false))
                .into_any_element(),
        );
    }
    if is_pinned && in_pinned_section {
        meta_rest_children.push(
            svg()
                .path(IconName::Pin.path())
                .size(px(11.))
                .flex_shrink_0()
                .text_color(theme.brand)
                .into_any_element(),
        );
    }
    let meta_zone = render_thread_meta_and_hover_zone(
        theme,
        &id_suffix,
        row_group.clone(),
        pref_key,
        more_ctx_ref,
        is_pinned,
        row_hover_bg,
        btn_hover_bg,
        meta_rest_children,
        cx,
    );
    let status_col = render_dedicated_status_column(
        row_group.clone(),
        trailing_status,
        false,
        is_wide_pending,
    );

    div()
        .id(SharedString::from(format!(
            "thread-row-{row_scope}-{}",
            thread.id
        )))
        .group(row_group)
        .relative()
        .w_full()
        .min_h(px(32.))
        .flex_shrink_0()
        .pl(px(4.))
        .pr(px(6.))
        .mt(px(1.))
        .py(if show_workspace_subline {
            px(5.)
        } else {
            px(0.)
        })
        .rounded(px(6.))
        .border_1()
        .border_color(if is_selected {
            theme.line
        } else {
            theme.panel.opacity(0.0)
        })
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(2.))
        .cursor_pointer()
        .text_size(theme.fonts.ui_sm())
        .line_height(px(20.))
        .text_color(if title_bold {
            theme.text
        } else {
            theme.text_muted
        })
        .font_weight(if title_bold {
            gpui::FontWeight::SEMIBOLD
        } else {
            gpui::FontWeight::MEDIUM
        })
        .when(is_selected, |row| {
            row.bg(theme.raised).shadow(theme.sh_xs.clone())
        })
        .when(!is_selected, |row| {
            row.hover(|s| s.bg(theme.hover).text_color(theme.text))
        })
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.begin_sidebar_row_press(
                    thread_id_down.clone(),
                    focus_id_down.clone(),
                    event.position,
                    cx,
                );
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.open_thread_context_menu(ctx_ref.clone(), event.position, cx);
                cx.stop_propagation();
            }),
        )
        .on_drag(
            DraggedThreadRef(thread_ref),
            move |dragged, _cursor_offset, _window, cx| {
                let _ = weak_shell.update(cx, |this, _| {
                    this.mark_sidebar_drag_started();
                });
                cx.new(|_| ThreadDragPreview::new(dragged.0.clone(), drag_theme.clone()))
            },
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            if !this.should_suppress_sidebar_row_click(&thread_id) {
                if let Some(hit) = click_body_hit.clone() {
                    this.select_thread_at_search_hit(thread_id.clone(), hit, window, cx);
                } else {
                    this.select_thread(thread_id.clone(), focus_id.clone(), window, cx);
                }
            }
        }))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(lead_icon)
                .when(has_parent && is_detached, |row| {
                    row.child(
                        svg()
                            .path(IconName::Unlink.path())
                            .size(px(11.))
                            .flex_shrink_0()
                            .text_color(theme.text_faint),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .line_clamp(1)
                        .child(render_highlighted_text(
                            theme,
                            &cleaned_title,
                            &cleaned_highlights,
                        )),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(meta_zone)
                        .child(status_col),
                ),
        )
        .when(show_workspace_subline, |col| {
            col.child(
                div()
                    .pl(px(26.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        svg()
                            .path(IconName::Folder.path())
                            .size(px(10.5))
                            .flex_shrink_0()
                            .text_color(theme.text_faint),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(theme.fonts.micro_label())
                            .line_height(px(14.))
                            .text_color(theme.text_faint)
                            .truncate()
                            .child(workspace_name.to_string()),
                    ),
            )
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_local_child_row(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    node: &SidebarTreeNode<'_>,
    pinned_threads: &BTreeSet<String>,
    _detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let thread = node.thread;
    let thread_id = thread.id.clone();
    let thread_id_down = thread.id.clone();
    let is_selected = store.active_remote_thread.is_none()
        && store.active_thread_id.as_deref() == Some(thread.id.as_str());
    let pref_key = local_thread_pref_key(&thread.id);
    let is_pinned = pinned_threads.contains(&pref_key);
    let own_unread = unread_threads.get(&pref_key).copied();
    let own_last_outcome = last_turn_outcomes.get(&pref_key).copied();
    let id_suffix = format!("loc-child-{}", thread.id);
    let row_group = SharedString::from(format!("thr-grp-{id_suffix}"));

    let search = store.effective_search_result_for(thread);
    let search_result = search.as_ref();
    let focus_id = if store.filter.inbox_only {
        thread.first_pending_interaction().map(|p| p.id.clone())
    } else {
        None
    };
    let focus_id_down = focus_id.clone();
    let click_body_hit = if focus_id.is_none() {
        search_result.and_then(|res| res.body_hit.clone())
    } else {
        None
    };
    let highlights = search_result.map_or(&[][..], |res| res.title_highlights.as_slice());
    let harness_icon =
        SidebarHarnessIcon::from_harness_and_model(thread.harness, thread.model_id.as_deref());
    let own_activity = classify_local_thread_activity(thread, store, unread_threads);
    let row_status = resolve_row_status(
        own_activity == Some(ActiveSessionBadge::PendingApproval),
        thread.pending_interactions.len().max(1),
        own_activity == Some(ActiveSessionBadge::Running),
        own_unread,
        own_last_outcome == Some(TurnOutcome::Failed)
            || thread.delegation_phase == Some(DelegationPhase::Failed),
        thread.state == ThreadRunState::Completed
            || thread.delegation_phase == Some(DelegationPhase::Succeeded),
        true,
    );
    let child_text_color = if is_selected || own_unread.is_some() {
        theme.text
    } else if matches!(
        row_status,
        SidebarRowStatus::Running | SidebarRowStatus::Pending { .. }
    ) {
        theme.text_muted
    } else {
        theme.text_faint
    };
    let status_line =
        format_local_sidebar_status_tooltip(thread, store, own_last_outcome, own_unread);
    let (cleaned_title, cleaned_highlights) =
        strip_sidebar_markdown_bold_with_highlights(&thread.title, highlights);

    let mut tooltip = format!(
        "{} · {}\n{status_line}",
        cleaned_title,
        harness_icon.label(),
    );
    if let Some(hit) = &click_body_hit {
        tooltip.push_str(&format!("\n{}", hit.snippet));
    }
    if let Some(wt) = store.thread_worktree_for(&thread.id) {
        tooltip.push_str(&format!("\n{} · {}", wt.branch, wt.path));
    }

    let thread_ref = thread.to_reference();
    let ctx_ref = thread_ref.clone();
    let more_ctx_ref = thread_ref.clone();
    let drag_theme = theme.clone();
    let weak_shell = cx.weak_entity();
    let trailing_status = render_status_slot(theme, row_status, false);
    let is_hover_only_done = row_status == SidebarRowStatus::ReadDoneChild;
    let is_wide_pending = matches!(row_status, SidebarRowStatus::Pending { count } if count > 1);
    let row_hover_bg = if is_selected {
        theme.active
    } else {
        theme.hover
    };
    let btn_hover_bg = if is_selected {
        theme.raised
    } else {
        theme.active
    };
    let geometry = compute_descendant_row_geometry(node.depth, &node.ancestor_continuations);

    let chevron_slot: AnyElement = if node.child_count > 0 {
        let id = thread.id.clone();
        let chevron = if node.collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };
        let show_collapsed_unread_badge = node.collapsed && node.unread_descendant_count > 0;
        let badge_color = if node.failed_unread_descendant_count > 0 {
            theme.bad
        } else {
            v7_blue_tint(theme.mode)
        };
        let badge_ring = if is_selected {
            theme.active
        } else {
            theme.panel
        };
        div()
            .id(SharedString::from(format!("btn-toggle-children-{id}")))
            .relative()
            .size(px(DESCENDANT_CHEVRON_SLOT_PX))
            .flex_shrink_0()
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .hover(|s| s.bg(theme.active))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_parent_thread_collapsed(id.clone(), cx);
                cx.stop_propagation();
            }))
            .child(
                svg()
                    .path(chevron.path())
                    .size(px(10.))
                    .text_color(theme.text_ghost),
            )
            .when(show_collapsed_unread_badge, |btn| {
                btn.child(
                    div()
                        .absolute()
                        .top(px(-1.))
                        .right(px(-1.))
                        .size(px(7.))
                        .rounded_full()
                        .bg(badge_color)
                        .border(px(1.5))
                        .border_color(badge_ring),
                )
            })
            .into_any_element()
    } else {
        div()
            .size(px(DESCENDANT_CHEVRON_SLOT_PX))
            .flex_shrink_0()
            .into_any_element()
    };

    let mut meta_rest_children: Vec<AnyElement> = Vec::new();
    if is_pinned {
        meta_rest_children.push(
            svg()
                .path(IconName::Pin.path())
                .size(px(10.5))
                .flex_shrink_0()
                .text_color(theme.brand)
                .into_any_element(),
        );
    }
    let meta_zone = render_thread_meta_and_hover_zone(
        theme,
        &id_suffix,
        row_group.clone(),
        pref_key,
        more_ctx_ref,
        is_pinned,
        row_hover_bg,
        btn_hover_bg,
        meta_rest_children,
        cx,
    );
    let status_col = render_dedicated_status_column(
        row_group.clone(),
        trailing_status,
        is_hover_only_done,
        is_wide_pending,
    );

    let row_card = div()
        .id(SharedString::from(format!("thread-row-child-{}", thread.id)))
        .group(row_group)
        .relative()
        .w_full()
        .min_w(px(0.))
        .h(px(26.))
        .pl(px(DESCENDANT_ROW_PL_PX))
        .pr(px(6.))
        .rounded_r(px(6.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(DESCENDANT_ROW_GAP_PX))
        .cursor_pointer()
        .text_size(theme.fonts.caption())
        .line_height(px(18.))
        .text_color(child_text_color)
        .when(is_selected, |row| {
            row.bg(theme.active).child(
                div()
                    .absolute()
                    .left(px(-1.))
                    .top(px(5.))
                    .bottom(px(5.))
                    .w(px(2.))
                    .rounded(px(1.))
                    .bg(theme.brand),
            )
        })
        .when(!is_selected, |row| {
            row.hover(|s| s.bg(theme.hover).text_color(theme.text_muted))
        })
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.begin_sidebar_row_press(
                    thread_id_down.clone(),
                    focus_id_down.clone(),
                    event.position,
                    cx,
                );
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.open_thread_context_menu(ctx_ref.clone(), event.position, cx);
                cx.stop_propagation();
            }),
        )
        .on_drag(
            DraggedThreadRef(thread_ref),
            move |dragged, _cursor_offset, _window, cx| {
                let _ = weak_shell.update(cx, |this, _| {
                    this.mark_sidebar_drag_started();
                });
                cx.new(|_| ThreadDragPreview::new(dragged.0.clone(), drag_theme.clone()))
            },
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            if !this.should_suppress_sidebar_row_click(&thread_id) {
                if let Some(hit) = click_body_hit.clone() {
                    this.select_thread_at_search_hit(thread_id.clone(), hit, window, cx);
                } else {
                    this.select_thread(thread_id.clone(), focus_id.clone(), window, cx);
                }
            }
        }))
        .child(chevron_slot)
        .child(render_harness_icon(
            theme,
            harness_icon,
            DESCENDANT_ICON_SIZE_PX,
        ))
        .when_some(geometry.depth_badge.clone(), |row, badge| {
            row.child(render_descendant_depth_badge(theme, badge, false))
        })
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .line_clamp(1)
                .child(render_highlighted_text(
                    theme,
                    &cleaned_title,
                    &cleaned_highlights,
                )),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .child(meta_zone)
                .child(status_col),
        )
        .into_any_element();

    wrap_descendant_row_with_guides(theme, &geometry, row_card)
}

fn render_descendant_depth_badge(theme: &GpuiTheme, label: String, offline: bool) -> AnyElement {
    div()
        .h(px(18.))
        .px(px(4.))
        .rounded(px(4.))
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .font(theme.fonts.mono_font.clone())
        .font_features(theme.tabular_nums())
        .text_size(theme.fonts.meta())
        .line_height(px(16.))
        .text_color(if offline {
            theme.text_ghost
        } else {
            theme.text_faint
        })
        .child(label)
        .into_any_element()
}

fn wrap_descendant_row_with_guides(
    theme: &GpuiTheme,
    geometry: &DescendantRowGeometry,
    row_card: AnyElement,
) -> AnyElement {
    if geometry.extra_indent_px <= 0.0 {
        return row_card;
    }
    let line_color = theme.line;
    div()
        .relative()
        .w_full()
        .pl(px(geometry.extra_indent_px))
        .children(
            geometry
                .continuation_rail_xs
                .iter()
                .copied()
                .map(move |rail_x| {
                    div()
                        .absolute()
                        .left(px(rail_x))
                        .top(px(0.))
                        .bottom(px(0.))
                        .w(px(1.))
                        .bg(line_color)
                }),
        )
        .child(
            div()
                .w_full()
                .border_l_1()
                .border_color(line_color)
                .child(row_card),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_remote_child_row(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    id_prefix: &str,
    host_id_str: &str,
    host_display_name: &str,
    peer_status: PeerConnectionStatus,
    node: &SidebarRemoteTreeNode<'_>,
    child_idx: usize,
    pinned_threads: &BTreeSet<String>,
    _detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let remote = node.remote;
    let host_id = remote.host_id.clone();
    let thread_id = remote.thread_id.clone();
    let sw_id = remote.shared_workspace_id.clone();
    let host_down = host_id.clone();
    let tid_down = thread_id.clone();
    let sw_down = sw_id.clone();
    let host_click = host_id.clone();
    let tid_click = thread_id.clone();
    let sw_click = sw_id.clone();
    let is_selected = store.active_remote_thread.as_ref().is_some_and(|v| {
        v.host_id == remote.host_id && v.summary.thread_id == remote.thread_id
    });
    let pref_key = remote_thread_pref_key(&remote.host_id, &remote.thread_id);
    let is_pinned = pinned_threads.contains(&pref_key);
    let own_unread = unread_threads.get(&pref_key).copied();
    let own_last_outcome = last_turn_outcomes.get(&pref_key).copied();
    let is_offline = matches!(
        peer_status,
        PeerConnectionStatus::Offline | PeerConnectionStatus::Revoked
    );
    let id_suffix = format!("{id_prefix}-{child_idx}-{}", remote.thread_id);
    let row_group = SharedString::from(format!("thr-grp-{id_suffix}"));

    let harness_icon = SidebarHarnessIcon::from_harness_and_model(remote.harness, None);
    let own_activity = classify_remote_thread_activity(remote, unread_threads);
    let row_status = resolve_row_status(
        own_activity == Some(ActiveSessionBadge::PendingApproval),
        remote.pending_interaction_count.max(1),
        own_activity == Some(ActiveSessionBadge::Running),
        own_unread,
        own_last_outcome == Some(TurnOutcome::Failed)
            || remote.delegation_phase == Some(DelegationPhase::Failed),
        remote.state == ThreadRunState::Completed
            || remote.delegation_phase == Some(DelegationPhase::Succeeded),
        true,
    );
    let child_text_color = if is_offline {
        theme.text_ghost
    } else if is_selected || own_unread.is_some() {
        theme.text
    } else if matches!(
        row_status,
        SidebarRowStatus::Running | SidebarRowStatus::Pending { .. }
    ) {
        theme.text_muted
    } else {
        theme.text_faint
    };
    let status_line =
        format_remote_sidebar_status_tooltip(remote, own_last_outcome, own_unread);
    let cleaned_title = strip_sidebar_markdown_bold(&remote.title);
    let mut tooltip = format!(
        "{} · {}\n{status_line}\n远端主机：{} ({})",
        cleaned_title,
        harness_icon.label(),
        host_display_name,
        peer_status.label()
    );
    if node.descendant_count > 0 {
        tooltip.push_str(&format!(
            "\n子会话：{}/{} 已完成",
            node.completed_descendant_count, node.descendant_count
        ));
    }

    let thread_ref = remote.to_reference();
    let ctx_ref = thread_ref.clone();
    let more_ctx_ref = thread_ref.clone();
    let drag_theme = theme.clone();
    let drag_host_label = host_display_name.to_string();
    let weak_shell = cx.weak_entity();
    let trailing_status = render_status_slot(theme, row_status, is_offline);
    let is_hover_only_done = row_status == SidebarRowStatus::ReadDoneChild;
    let is_wide_pending = matches!(row_status, SidebarRowStatus::Pending { count } if count > 1);
    let row_hover_bg = if is_selected {
        theme.active
    } else {
        theme.hover
    };
    let btn_hover_bg = if is_selected {
        theme.raised
    } else {
        theme.active
    };
    let geometry = compute_descendant_row_geometry(node.depth, &node.ancestor_continuations);

    let chevron_slot: AnyElement = if node.child_count > 0 {
        let collapse_key = remote_parent_collapse_key(host_id_str, &remote.thread_id);
        let chevron = if node.collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };
        let show_collapsed_unread_badge = node.collapsed && node.unread_descendant_count > 0;
        let badge_color = if is_offline {
            theme.text_ghost
        } else if node.failed_unread_descendant_count > 0 {
            theme.bad
        } else {
            v7_blue_tint(theme.mode)
        };
        let badge_ring = if is_selected {
            theme.active
        } else {
            theme.panel
        };
        div()
            .id(SharedString::from(format!(
                "btn-toggle-{id_prefix}-{child_idx}-{}",
                remote.thread_id
            )))
            .relative()
            .size(px(DESCENDANT_CHEVRON_SLOT_PX))
            .flex_shrink_0()
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .hover(|s| s.bg(theme.active))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_parent_thread_collapsed(collapse_key.clone(), cx);
                cx.stop_propagation();
            }))
            .child(
                svg()
                    .path(chevron.path())
                    .size(px(10.))
                    .text_color(theme.text_ghost),
            )
            .when(show_collapsed_unread_badge, |btn| {
                btn.child(
                    div()
                        .absolute()
                        .top(px(-1.))
                        .right(px(-1.))
                        .size(px(7.))
                        .rounded_full()
                        .bg(badge_color)
                        .border(px(1.5))
                        .border_color(badge_ring),
                )
            })
            .into_any_element()
    } else {
        div()
            .size(px(DESCENDANT_CHEVRON_SLOT_PX))
            .flex_shrink_0()
            .into_any_element()
    };

    let mut meta_rest_children: Vec<AnyElement> = Vec::new();
    if is_pinned {
        meta_rest_children.push(
            svg()
                .path(IconName::Pin.path())
                .size(px(10.5))
                .flex_shrink_0()
                .text_color(theme.brand)
                .into_any_element(),
        );
    }
    let meta_zone = render_thread_meta_and_hover_zone(
        theme,
        &id_suffix,
        row_group.clone(),
        pref_key,
        more_ctx_ref,
        is_pinned,
        row_hover_bg,
        btn_hover_bg,
        meta_rest_children,
        cx,
    );
    let status_col = render_dedicated_status_column(
        row_group.clone(),
        trailing_status,
        is_hover_only_done,
        is_wide_pending,
    );

    let row_card = div()
        .id(SharedString::from(format!(
            "{id_prefix}-row-{child_idx}-{}",
            remote.thread_id
        )))
        .group(row_group)
        .relative()
        .w_full()
        .min_w(px(0.))
        .h(px(26.))
        .pl(px(DESCENDANT_ROW_PL_PX))
        .pr(px(6.))
        .rounded_r(px(6.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(DESCENDANT_ROW_GAP_PX))
        .cursor_pointer()
        .text_size(theme.fonts.caption())
        .line_height(px(18.))
        .text_color(child_text_color)
        .when(is_selected, |row| {
            row.bg(theme.active).child(
                div()
                    .absolute()
                    .left(px(-1.))
                    .top(px(5.))
                    .bottom(px(5.))
                    .w(px(2.))
                    .rounded(px(1.))
                    .bg(theme.brand),
            )
        })
        .when(!is_selected, |row| {
            row.hover(|s| s.bg(theme.hover).text_color(theme.text_muted))
        })
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.begin_remote_sidebar_row_press(
                    host_down.clone(),
                    tid_down.clone(),
                    sw_down.clone(),
                    event.position,
                    cx,
                );
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.open_thread_context_menu(ctx_ref.clone(), event.position, cx);
                cx.stop_propagation();
            }),
        )
        .on_drag(
            DraggedThreadRef(thread_ref),
            move |dragged, _cursor_offset, _window, cx| {
                let _ = weak_shell.update(cx, |this, _| {
                    this.mark_sidebar_drag_started();
                });
                let host_label = drag_host_label.clone();
                cx.new(|_| {
                    ThreadDragPreview::with_host_label(
                        dragged.0.clone(),
                        Some(host_label),
                        drag_theme.clone(),
                    )
                })
            },
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            if !this.should_suppress_remote_sidebar_row_click(&host_click, &tid_click) {
                this.open_remote_thread(
                    host_click.clone(),
                    tid_click.clone(),
                    Some(sw_click.clone()),
                    window,
                    cx,
                );
            }
        }))
        .child(chevron_slot)
        .child(render_harness_icon_with_offline(
            theme,
            harness_icon,
            DESCENDANT_ICON_SIZE_PX,
            is_offline,
        ))
        .when_some(geometry.depth_badge.clone(), |row, badge| {
            row.child(render_descendant_depth_badge(theme, badge, is_offline))
        })
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .line_clamp(1)
                .child(cleaned_title),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .child(meta_zone)
                .child(status_col),
        )
        .into_any_element();

    wrap_descendant_row_with_guides(theme, &geometry, row_card)
}

#[allow(clippy::too_many_arguments)]
fn render_remote_pending_row(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    entry: SidebarRemotePendingEntry,
    row_idx: usize,
    show_host_chip: bool,
    is_pinned: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let host_id = entry.host_id.clone();
    let thread_id = entry.thread_id.clone();
    let sw_id = entry.shared_workspace_id.clone();
    let iid = entry.first_interaction_id.clone();
    let is_selected = store.active_remote_thread.as_ref().is_some_and(|v| {
        v.host_id == entry.host_id && v.summary.thread_id == entry.thread_id
    });
    let pref_key = remote_thread_pref_key(&entry.host_id, &entry.thread_id);
    let ctx_ref = ThreadReference::remote(
        entry.host_id.clone(),
        entry.thread_id.clone(),
        entry.thread_title.clone(),
        entry.harness,
    );
    let more_ctx_ref = ctx_ref.clone();
    let row_scope = if is_pinned { "pin" } else { "ws" };
    let id_suffix = format!("rem-pend-{row_scope}-{row_idx}-{}", entry.thread_id);
    let row_group = SharedString::from(format!("thr-grp-{id_suffix}"));
    let row_hover_bg = if is_selected {
        theme.raised
    } else {
        theme.ghost_hover()
    };
    let btn_hover_bg = if is_selected {
        theme.hover
    } else {
        theme.active
    };
    let tooltip = format!(
        "{}\n远端主机：{} ({} · {})\n{}",
        entry.thread_title,
        entry.host_display_name,
        entry.peer_status.label(),
        entry.transport.label(),
        entry.first_summary
    );
    let mut meta_rest_children: Vec<AnyElement> = Vec::new();
    if is_pinned {
        meta_rest_children.push(
            svg()
                .path(IconName::Pin.path())
                .size(px(11.))
                .flex_shrink_0()
                .text_color(theme.brand)
                .into_any_element(),
        );
    }
    let meta_zone = render_thread_meta_and_hover_zone(
        theme,
        &id_suffix,
        row_group.clone(),
        pref_key,
        more_ctx_ref,
        is_pinned,
        row_hover_bg,
        btn_hover_bg,
        meta_rest_children,
        cx,
    );
    let pending_status_slot = div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .child(
            svg()
                .path(IconName::ShieldCheck.path())
                .size(px(13.5))
                .text_color(theme.signal_pending_ink),
        )
        .when(entry.pending_count > 1, |el| {
            el.child(
                div()
                    .font(theme.fonts.mono_font.clone())
                    .font_features(theme.tabular_nums())
                    .text_size(theme.fonts.micro_label())
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.signal_pending_ink)
                    .child(entry.pending_count.to_string()),
            )
        })
        .into_any_element();
    let status_col = render_dedicated_status_column(
        row_group.clone(),
        Some(pending_status_slot),
        false,
        entry.pending_count > 1,
    );

    div()
        .id(SharedString::from(format!(
            "remote-pending-row-{row_scope}-{row_idx}-{}",
            entry.thread_id
        )))
        .group(row_group)
        .relative()
        .w_full()
        .flex_shrink_0()
        .px(px(8.))
        .py(if show_host_chip { px(5.) } else { px(0.) })
        .min_h(px(34.))
        .rounded(px(7.))
        .border_1()
        .border_color(if is_selected {
            theme.line_strong
        } else {
            theme.panel.opacity(0.0)
        })
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(2.))
        .cursor_pointer()
        .text_size(theme.fonts.caption())
        .line_height(px(20.))
        .text_color(if is_selected {
            theme.text
        } else {
            theme.text_muted
        })
        .when(is_selected, |row| {
            row.bg(theme.raised)
                .shadow(theme.sh_xs.clone())
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(selection_mark(theme))
        })
        .when(!is_selected, |row| {
            row.hover(|s| s.bg(theme.ghost_hover()).text_color(theme.text))
        })
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.open_thread_context_menu(ctx_ref.clone(), event.position, cx);
                cx.stop_propagation();
            }),
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            this.open_remote_thread_at_interaction(
                host_id.clone(),
                thread_id.clone(),
                Some(sw_id.clone()),
                Some(iid.clone()),
                window,
                cx,
            );
        }))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(render_harness_icon(
                    theme,
                    SidebarHarnessIcon::from_harness_and_model(entry.harness, None),
                    15.0,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .line_clamp(1)
                        .child(entry.thread_title.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(meta_zone)
                        .child(status_col),
                ),
        )
        .when(show_host_chip, |col| {
            col.child(div().pl(px(21.)).child(render_remote_peer_micro_badge(
                theme,
                store,
                &entry.host_id,
                &entry.host_display_name,
                entry.peer_status,
                entry.transport,
            )))
        })
        .into_any_element()
}

/// Renders the lightweight floating right-click context menu for a sidebar thread row (`M4-07`, `WO-018`, `WO-029`).
#[allow(clippy::too_many_arguments)]
pub fn render_thread_context_menu(
    theme: &GpuiTheme,
    menu: &ThreadContextMenuState,
    pinned_threads: &BTreeSet<String>,
    detached_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const MENU_W: f32 = 224.0;
    let is_local = !menu.reference.is_remote();
    let pref_key = thread_reference_pref_key(&menu.reference);
    let is_pinned = pinned_threads.contains(&pref_key);
    let is_detached = detached_threads.contains(&pref_key);
    let is_unread = unread_threads.contains_key(&pref_key);
    let show_detach_action = menu.has_parent_thread;
    let has_unread_descendants = !menu.unread_descendant_keys.is_empty();
    let mut menu_h: f32 = 192.0;
    if has_unread_descendants {
        menu_h += 34.0;
    }
    if show_detach_action {
        menu_h += 34.0;
    }
    if is_local {
        menu_h += 74.0;
    }
    let clamped_x = menu.x.clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
    let clamped_y = menu.y.clamp(8.0, (viewport_height - menu_h - 8.0).max(8.0));
    let unread_toggle_key = pref_key.clone();
    let unread_desc_keys = menu.unread_descendant_keys.clone();
    let pin_key = pref_key.clone();
    let detach_key = pref_key;
    let attach_ref = menu.reference.clone();
    let fork_tid = menu.reference.thread_id.clone();
    let fork_remote_host = menu.reference.is_remote().then(|| menu.reference.host_id.clone()).flatten();
    let rename_tid = menu.reference.thread_id.clone();
    let rename_title = menu.reference.title.clone();
    let archive_tid = menu.reference.thread_id.clone();
    let archive_title = menu.reference.title.clone();
    let danger_sig = theme.signal(SignalPriority::Error);

    div()
        .id("thread-context-menu-backdrop")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_thread_context_menu(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, _, cx| {
                this.dismiss_thread_context_menu(cx);
            }),
        )
        .child(
            div()
                .id("thread-context-menu-card")
                .absolute()
                .left(px(clamped_x))
                .top(px(clamped_y))
                .w(px(MENU_W))
                .p(px(5.))
                .rounded(theme.r_shell)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_floating.clone())
                .flex()
                .flex_col()
                .gap(px(3.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .px(px(8.))
                        .py(px(3.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .px(px(5.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .child(menu.reference.harness.label()),
                                ),
                        )
                        .when_some(
                            menu.reference
                                .host_id
                                .as_deref()
                                .filter(|_| menu.reference.is_remote()),
                            |row, host_id| {
                                row.child(
                                    div()
                                        .px(px(5.))
                                        .h(px(24.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line)
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_muted)
                                                .child(format!(
                                                    "@{}",
                                                    format_short_host_tag(host_id)
                                                )),
                                        ),
                                )
                            },
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(menu.reference.title.clone()),
                        ),
                )
                .child(
                    div()
                        .id("btn-ctx-toggle-unread")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_thread_unread_manual(unread_toggle_key.clone(), cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            svg()
                                .path(if is_unread {
                                    IconName::CircleCheck.path()
                                } else {
                                    IconName::Circle.path()
                                })
                                .size(px(12.5))
                                .text_color(if is_unread {
                                    theme.text_faint
                                } else {
                                    v7_blue_tint(theme.mode)
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(if is_unread {
                                    "标为已读"
                                } else {
                                    "标为未读"
                                }),
                        ),
                )
                .when(has_unread_descendants, |card| {
                    let count = unread_desc_keys.len();
                    let keys = unread_desc_keys.clone();
                    card.child(
                        div()
                            .id("btn-ctx-mark-children-read")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.mark_threads_read(keys.clone(), true, cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(IconName::CheckCheck.path())
                                    .size(px(12.5))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(format!("子会话全部标为已读（{count}）")),
                            ),
                    )
                })
                .child(div().h(px(1.)).mx(px(6.)).my(px(2.)).bg(theme.line))
                .child(
                    div()
                        .id("btn-ctx-pin-thread")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_thread_pinned(pin_key.clone(), cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            svg()
                                .path(if is_pinned {
                                    IconName::PinOff.path()
                                } else {
                                    IconName::Pin.path()
                                })
                                .size(px(13.))
                                .text_color(if is_pinned {
                                    theme.brand
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(if is_pinned { "取消置顶" } else { "置顶会话" }),
                        ),
                )
                .when(show_detach_action, |card| {
                    card.child(
                        div()
                            .id("btn-ctx-detach-thread")
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_thread_detached(detach_key.clone(), cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(if is_detached {
                                        IconName::Link.path()
                                    } else {
                                        IconName::Unlink.path()
                                    })
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(if is_detached {
                                        "恢复归属父会话"
                                    } else {
                                        "独立出会话树"
                                    }),
                            ),
                    )
                })
                .child(div().h(px(1.)).mx(px(6.)).my(px(2.)).bg(theme.line))
                .child(
                    div()
                        .id("btn-ctx-reference-thread")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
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
                        .id("btn-ctx-fork-thread")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.fork_thread(
                                fork_tid.clone(),
                                None,
                                fork_remote_host.clone(),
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
                .when(is_local, |card| {
                    card.child(div().h(px(1.)).mx(px(6.)).my(px(2.)).bg(theme.line))
                        .child(
                            div()
                                .id("btn-ctx-rename-thread")
                                .h(px(30.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_rename_thread_modal(
                                        rename_tid.clone(),
                                        rename_title.clone(),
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
                                        .path(IconName::Pencil.path())
                                        .size(px(13.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("重命名"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-ctx-archive-thread")
                                .h(px(30.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(move |s| s.bg(danger_sig.bg))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_archive_thread_confirm(
                                        archive_tid.clone(),
                                        archive_title.clone(),
                                        cx,
                                    );
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.))
                                .child(
                                    svg()
                                        .path(IconName::Inbox.path())
                                        .size(px(13.))
                                        .text_color(danger_sig.ink),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(danger_sig.ink)
                                        .child("归档…"),
                                ),
                        )
                }),
        )
}

/// Renders the centered modal dialog for manually renaming a local thread (`WO-007`).
pub fn render_rename_thread_modal(
    theme: &GpuiTheme,
    modal: &RenameThreadModalState,
    rename_input: &Entity<InputState>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let can_save = !rename_input.read(cx).value().trim().is_empty();

    div()
        .id("rename-thread-modal-backdrop")
        .absolute()
        .inset_0()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .capture_action(cx.listener(|this, _: &gpui_component::input::Escape, _, cx| {
            if !this.is_any_input_composing(cx) {
                this.dismiss_rename_thread_modal(cx);
                cx.stop_propagation();
            }
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_rename_thread_modal(cx);
            }),
        )
        .child(
            div()
                .id("rename-thread-modal-card")
                .w(px(400.))
                .max_w(px(420.))
                .p(px(16.))
                .rounded(theme.r_shell)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_floating.clone())
                .flex()
                .flex_col()
                .gap(px(12.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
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
                                .gap(px(8.))
                                .child(
                                    svg()
                                        .path(IconName::Pencil.path())
                                        .size(px(15.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.prose_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("重命名会话"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-rename-modal-close")
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dismiss_rename_thread_modal(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(13.))
                                        .text_color(theme.text_muted),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .truncate()
                        .child(format!("原标题：{}", modal.original_title)),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(34.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line_strong)
                        .flex()
                        .items_center()
                        .text_size(px(theme.typo.ui_size))
                        .child(
                            Input::new(rename_input)
                                .appearance(false)
                                .bordered(false)
                                .text_size(px(theme.typo.ui_size)),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("按 Enter 确认保存，Esc 取消；修改标题后不会被自动标题覆盖。"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("btn-rename-modal-cancel")
                                .h(px(30.))
                                .px(px(12.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dismiss_rename_thread_modal(cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("取消"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-rename-modal-confirm")
                                .h(px(30.))
                                .px(px(14.))
                                .rounded(theme.r_control)
                                .bg(if can_save { theme.ink } else { theme.inset })
                                .when(can_save, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .active(|s| s.bg(theme.press_ink_bg()))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_rename_thread(cx);
                                        }))
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    svg()
                                        .path(IconName::Check.path())
                                        .size(px(12.5))
                                        .text_color(if can_save {
                                            theme.ink_fg
                                        } else {
                                            theme.text_ghost
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(if can_save {
                                            theme.ink_fg
                                        } else {
                                            theme.text_ghost
                                        })
                                        .child("保存"),
                                ),
                        ),
                ),
        )
}

/// Renders the centered secondary confirmation dialog before cascadingly archiving a thread (`WO-007`).
pub fn render_archive_thread_confirm_modal(
    theme: &GpuiTheme,
    confirm: &ArchiveThreadConfirmState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let danger_sig = theme.signal(SignalPriority::Error);
    let warn_sig = theme.signal(SignalPriority::Pending);
    let confirm_label = if confirm.descendant_count > 0 {
        format!("确认归档（含 {} 个子会话）", confirm.descendant_count)
    } else {
        "确认归档".to_string()
    };

    div()
        .id("archive-thread-confirm-backdrop")
        .absolute()
        .inset_0()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_archive_thread_confirm(cx);
            }),
        )
        .child(
            div()
                .id("archive-thread-confirm-card")
                .w(px(420.))
                .max_w(px(440.))
                .p(px(16.))
                .rounded(theme.r_shell)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_floating.clone())
                .flex()
                .flex_col()
                .gap(px(12.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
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
                                .gap(px(8.))
                                .child(
                                    svg()
                                        .path(IconName::Inbox.path())
                                        .size(px(15.))
                                        .text_color(danger_sig.ink),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.prose_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("归档会话"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-archive-modal-close")
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dismiss_archive_thread_confirm(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(13.))
                                        .text_color(theme.text_muted),
                                ),
                        ),
                )
                .child(
                    div()
                        .p(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("待归档会话"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(confirm.title.clone()),
                        ),
                )
                .when(confirm.descendant_count > 0, |card| {
                    card.child(
                        div()
                            .p(px(10.))
                            .rounded(theme.r_control)
                            .bg(warn_sig.bg)
                            .border_1()
                            .border_color(warn_sig.border)
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(8.))
                            .child(
                                svg()
                                    .path(IconName::CircleAlert.path())
                                    .size(px(14.))
                                    .mt(px(1.))
                                    .flex_shrink_0()
                                    .text_color(warn_sig.ink),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(warn_sig.ink)
                                    .child(format!(
                                        "将同时归档其下的 {} 个子会话（包含所有嵌套子/孙会话）。",
                                        confirm.descendant_count
                                    )),
                            ),
                    )
                })
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("归档后该会话将从主侧栏活跃列表和顶部标签中隐藏，历史记录仍完整保留，可随时在「设置 → 已归档」中查看或恢复。"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("btn-archive-modal-cancel")
                                .h(px(30.))
                                .px(px(12.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dismiss_archive_thread_confirm(cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("取消"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-archive-modal-confirm")
                                .h(px(30.))
                                .px(px(14.))
                                .rounded(theme.r_control)
                                .bg(danger_sig.bg)
                                .border_1()
                                .border_color(danger_sig.border)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.9))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_archive_thread(window, cx);
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    svg()
                                        .path(IconName::Inbox.path())
                                        .size(px(12.5))
                                        .text_color(danger_sig.ink),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(danger_sig.ink)
                                        .child(confirm_label),
                                ),
                        ),
                ),
        )
}

fn render_empty_filter_notice(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let hint = if store.filter.inbox_only && !store.filter.search_query.trim().is_empty() {
        "没有匹配该关键词的活跃会话"
    } else if store.filter.inbox_only {
        "当前没有活跃会话（运行中或待审批）"
    } else if !store.filter.is_active() {
        "暂无可见工作区，点击下方添加本地目录即可开始"
    } else {
        "没有找到匹配该关键词的工作区或会话"
    };

    div()
        .px(px(12.))
        .py(px(18.))
        .rounded(theme.r_shell)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .text_color(theme.text_muted)
                .child(hint),
        )
        .when(!store.filter.is_active(), |box_el| {
            box_el.child(
                div()
                    .id("btn-empty-add-workspace")
                    .px(px(10.))
                    .h(px(28.))
                    .rounded(theme.r_control)
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.line_strong)
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_add_workspace_menu(cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::FolderPlus.path())
                            .size(px(13.))
                            .text_color(theme.text),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child("添加工作区"),
                    ),
            )
        })
        .when(store.filter.is_active(), |box_el| {
            box_el.child(
                div()
                    .id("btn-clear-all-filters")
                    .px(px(10.))
                    .h(px(26.))
                    .rounded(theme.r_control)
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_sidebar_filters(window, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text)
                            .child("清除筛选"),
                    ),
            )
        })
}

/// Lightweight floating chooser triggered by sidebar "添加工作区" / `+` buttons (`WO-113`),
/// offering local folder selection alongside "不使用工作区" (归入「未分类」).
pub fn render_add_workspace_menu(
    theme: &GpuiTheme,
    left_x: f32,
    top_y: f32,
    width: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id("add-workspace-menu-backdrop")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_add_workspace_menu(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, _, cx| {
                this.dismiss_add_workspace_menu(cx);
            }),
        )
        .child(
            div()
                .id("add-workspace-menu-card")
                .absolute()
                .left(px(left_x))
                .top(px(top_y))
                .w(px(width))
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
                        .child("新建工作区"),
                )
                .child(
                    div()
                        .id("btn-add-ws-pick-local")
                        .h(px(32.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss_add_workspace_menu(cx);
                            this.prompt_open_local_workspace(window, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            svg()
                                .path(IconName::FolderPlus.path())
                                .size(px(14.))
                                .flex_shrink_0()
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("选择本地文件夹…"),
                        ),
                )
                .child(
                    div()
                        .id("btn-add-ws-uncategorized")
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.select_uncategorized_workspace(window, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(8.))
                        .child(
                            div().pt(px(2.)).flex_shrink_0().child(
                                svg()
                                    .path(IconName::Inbox.path())
                                    .size(px(14.))
                                    .text_color(theme.text_muted),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("不使用工作区"),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .child("新建会话归入「未分类」"),
                                ),
                        ),
                ),
        )
}

/// Engine selection remains available via Ctrl+Shift+N.
pub fn render_new_thread_harness_menu(
    theme: &GpuiTheme,
    left_x: f32,
    top_y: f32,
    width: f32,
    default_harness: HarnessKind,
    is_remote_view: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let header_label = if is_remote_view {
        "选择引擎新建本机会话"
    } else {
        "选择引擎新建会话"
    };

    div()
        .id("new-thread-harness-menu-backdrop")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_new_thread_harness_menu(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, _, cx| {
                this.dismiss_new_thread_harness_menu(cx);
            }),
        )
        .child(
            div()
                .id("new-thread-harness-menu-card")
                .absolute()
                .left(px(left_x))
                .top(px(top_y))
                .w(px(width))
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
                        .text_color(theme.text_faint)
                        .child(header_label),
                )
                .children([HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy].into_iter().map(
                    |harness| {
                        let is_default = harness == default_harness;
                        div()
                            .id(SharedString::from(format!(
                                "btn-new-thread-menu-{}",
                                harness.code()
                            )))
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.start_new_thread_with_harness(None, harness, window, cx);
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
                                    .gap(px(7.))
                                    .child(render_engine_badge(theme, harness))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.ui_sm_size))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child(harness.label()),
                                    ),
                            )
                            .when(is_default, |row| {
                                row.child(
                                    div()
                                        .px(px(5.))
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
                                                .text_color(theme.text_faint)
                                                .child("默认"),
                                        ),
                                )
                            })
                    },
                ))
                .child(div().my(px(2.)).h(px(1.)).bg(theme.line))
                .child(
                    div()
                        .id("btn-new-thread-menu-import-sessions")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss_new_thread_harness_menu(cx);
                            this.open_import_sessions_modal(None, window, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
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
                                .child("扫描并导入本地会话…"),
                        ),
                ),
        )
}

/// Renders the right-click context menu for a permanent workspace row (`V4-17`, `WO-018`).
pub fn render_workspace_context_menu(
    theme: &GpuiTheme,
    menu: &WorkspaceContextMenuState,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const MENU_W: f32 = 224.0;
    const MENU_H: f32 = 216.0;
    let clamped_x = menu.x.clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
    let clamped_y = menu.y.clamp(8.0, (viewport_height - MENU_H - 8.0).max(8.0));
    let ws_id_new = menu.workspace_id.clone();
    let ws_id_remove = menu.workspace_id.clone();
    let ws_path_explorer = menu.workspace_path.clone();
    let ws_path_import = menu.workspace_path.clone();
    let danger_sig = theme.signal(SignalPriority::Error);

    div()
        .id("workspace-context-menu-backdrop")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_workspace_context_menu(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, _, cx| {
                this.dismiss_workspace_context_menu(cx);
            }),
        )
        .child(
            div()
                .id("workspace-context-menu-card")
                .absolute()
                .left(px(clamped_x))
                .top(px(clamped_y))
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
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(menu.workspace_name.clone()),
                )
                .child(
                    div()
                        .id("btn-ws-ctx-new-thread")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.dismiss_workspace_context_menu(cx);
                            this.start_new_thread(Some(ws_id_new.clone()), window, cx);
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
                                .child("新建会话"),
                        ),
                )
                .child(
                    div()
                        .id("btn-ws-ctx-import-sessions")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.dismiss_workspace_context_menu(cx);
                            this.open_import_sessions_modal(
                                Some(ws_path_import.clone()),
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
                                .path(IconName::Inbox.path())
                                .size(px(13.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("导入本工作区会话…"),
                        ),
                )
                .child(
                    div()
                        .id("btn-ws-ctx-open-explorer")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                            this.dismiss_workspace_context_menu(cx);
                            this.open_workspace_location(
                                &ws_path_explorer,
                                cfg!(unix) && event.modifiers().shift,
                                cx,
                            );
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            svg()
                                .path(IconName::FolderOpen.path())
                                .size(px(13.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("在资源管理器中打开"),
                        ),
                )
                .child(
                    div()
                        .id("btn-ws-ctx-manage-workspaces")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dismiss_workspace_context_menu(cx);
                            this.open_settings(Some(SettingsSection::Workspaces), cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            svg()
                                .path(IconName::Settings.path())
                                .size(px(13.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("在设置中管理工作区…"),
                        ),
                )
                .child(div().h(px(1.)).mx(px(6.)).my(px(2.)).bg(theme.line))
                .child(
                    div()
                        .id("btn-ws-ctx-remove-workspace")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(move |s| s.bg(danger_sig.bg))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.hide_workspace_from_sidebar(ws_id_remove.clone(), cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            svg()
                                .path(IconName::X.path())
                                .size(px(13.))
                                .text_color(danger_sig.ink),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(danger_sig.ink)
                                .child("从侧栏移除工作区"),
                        ),
                ),
        )
}

fn inbox_count_pill(theme: &GpuiTheme, count: usize, emphasized: bool) -> impl IntoElement {
    let has_items = count > 0;
    let (bg, fg, border) = if has_items && emphasized {
        (theme.active, theme.text, theme.line_strong)
    } else {
        (theme.raised, theme.text_muted, theme.line)
    };

    div()
        .px(px(6.))
        .min_w(px(24.))
        .h(px(24.))
        .rounded(theme.r_chip)
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(
            div()
                .font_features(theme.tabular_nums())
                .text_size(px(theme.typo.caption_size))
                .font_weight(if has_items {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(fg)
                .child(count.to_string()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{PendingInteractionRef, TurnMetrics, WorkbenchStore};

    fn make_thread(
        id: &str,
        parent: Option<&str>,
        phase: Option<DelegationPhase>,
    ) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            workspace_id: "ws-1".into(),
            title: format!("Thread {id}"),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 1_700_000_000_000,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: 0,
            earliest_loaded_seq: None,
            latest_loaded_seq: None,
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: false,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: parent.map(str::to_string),
            delegation_request_id: parent.map(|p| format!("dlg-{p}-{id}")),
            delegation_phase: phase,
            permission_mode: None,
        }
    }

    #[test]
    fn sidebar_parent_child_tree_builds_nesting_and_toggles_collapse() {
        let parent = make_thread("thr-p", None, None);
        let child_1 = make_thread("thr-c1", Some("thr-p"), Some(DelegationPhase::Accepted));
        let grand = make_thread("thr-g1", Some("thr-c1"), Some(DelegationPhase::Succeeded));
        let child_2 = make_thread("thr-c2", Some("thr-p"), Some(DelegationPhase::UnknownDispatch));
        let orphan = make_thread("thr-orphan", Some("thr-missing"), Some(DelegationPhase::Failed));
        let refs = vec![&parent, &child_1, &grand, &child_2, &orphan];

        // Expanded: parent(0) -> c1(1) -> g1(2), c2(1), orphan(0).
        let expanded = build_sidebar_thread_tree(&refs, &BTreeSet::new());
        let shape: Vec<(&str, usize, usize, usize, bool, bool, Vec<bool>)> = expanded
            .iter()
            .map(|n| {
                (
                    n.thread.id.as_str(),
                    n.depth,
                    n.child_count,
                    n.descendant_count,
                    n.collapsed,
                    n.is_last_sibling,
                    n.ancestor_continuations.clone(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                ("thr-p", 0, 2, 3, false, false, vec![]),
                ("thr-c1", 1, 1, 1, false, false, vec![]),
                ("thr-g1", 2, 0, 0, false, true, vec![true]),
                ("thr-c2", 1, 0, 0, false, true, vec![]),
                ("thr-orphan", 0, 0, 0, false, true, vec![]),
            ]
        );

        // Collapsing parent hides c1, g1, c2 while preserving child_count=2, descendant_count=3 and orphan root.
        let mut collapsed_set = BTreeSet::new();
        collapsed_set.insert("thr-p".to_string());
        let collapsed = build_sidebar_thread_tree(&refs, &collapsed_set);
        let collapsed_ids: Vec<(&str, usize, usize, bool)> = collapsed
            .iter()
            .map(|n| {
                (
                    n.thread.id.as_str(),
                    n.child_count,
                    n.descendant_count,
                    n.collapsed,
                )
            })
            .collect();
        assert_eq!(
            collapsed_ids,
            vec![("thr-p", 2, 3, true), ("thr-orphan", 0, 0, false)]
        );
    }

    #[test]
    fn sidebar_tree_computes_five_level_topology_metadata_and_continuations() {
        let root_a = make_thread("root-a", None, None);
        let child_a1 = make_thread("child-a1", Some("root-a"), Some(DelegationPhase::Accepted));
        let grand_a1a = make_thread("grand-a1a", Some("child-a1"), Some(DelegationPhase::Accepted));
        let great_a1a1 = make_thread(
            "great-a1a1",
            Some("grand-a1a"),
            Some(DelegationPhase::Accepted),
        );
        let mut deep_a1a1x = make_thread(
            "deep-a1a1x",
            Some("great-a1a1"),
            Some(DelegationPhase::Accepted),
        );
        deep_a1a1x.state = ThreadRunState::Running {
            action_summary: "运行深度子代理".into(),
        };
        let l5_a1a1x1 = make_thread(
            "l5-a1a1x1",
            Some("deep-a1a1x"),
            Some(DelegationPhase::Accepted),
        );
        let deep_a1a1y = make_thread(
            "deep-a1a1y",
            Some("great-a1a1"),
            Some(DelegationPhase::Succeeded),
        );
        let mut great_a1a2 = make_thread(
            "great-a1a2",
            Some("grand-a1a"),
            Some(DelegationPhase::Accepted),
        );
        great_a1a2.pending_interactions.push(PendingInteractionRef {
            id: "int-deep-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "审批命令".into(),
        });
        let grand_a1b = make_thread("grand-a1b", Some("child-a1"), Some(DelegationPhase::Succeeded));
        let great_a1b1 = make_thread(
            "great-a1b1",
            Some("grand-a1b"),
            Some(DelegationPhase::Succeeded),
        );
        let child_a2 = make_thread("child-a2", Some("root-a"), Some(DelegationPhase::Succeeded));
        let grand_a2a = make_thread("grand-a2a", Some("child-a2"), Some(DelegationPhase::Succeeded));
        let root_b = make_thread("root-b", None, None);

        let refs = vec![
            &root_a,
            &child_a1,
            &grand_a1a,
            &great_a1a1,
            &deep_a1a1x,
            &l5_a1a1x1,
            &deep_a1a1y,
            &great_a1a2,
            &grand_a1b,
            &great_a1b1,
            &child_a2,
            &grand_a2a,
            &root_b,
        ];

        let nodes = build_sidebar_thread_tree(&refs, &BTreeSet::new());
        let snapshot: Vec<(&str, usize, usize, usize, usize, usize, bool, Vec<bool>)> = nodes
            .iter()
            .map(|n| {
                (
                    n.thread.id.as_str(),
                    n.depth,
                    n.child_count,
                    n.descendant_count,
                    n.running_descendant_count,
                    n.pending_descendant_count,
                    n.is_last_sibling,
                    n.ancestor_continuations.clone(),
                )
            })
            .collect();

        assert_eq!(
            snapshot,
            vec![
                ("root-a", 0, 2, 11, 1, 1, false, vec![]),
                ("child-a1", 1, 2, 8, 1, 1, false, vec![]),
                ("grand-a1a", 2, 2, 5, 1, 1, false, vec![true]),
                ("great-a1a1", 3, 2, 3, 1, 0, false, vec![true, true]),
                ("deep-a1a1x", 4, 1, 1, 0, 0, false, vec![true, true, true]),
                // depth=5 leaf beneath non-last depth=4 parent preserves all 4 ancestor continuations
                ("l5-a1a1x1", 5, 0, 0, 0, 0, true, vec![true, true, true, true]),
                ("deep-a1a1y", 4, 0, 0, 0, 0, true, vec![true, true, true]),
                ("great-a1a2", 3, 0, 0, 0, 0, true, vec![true, true]),
                ("grand-a1b", 2, 1, 1, 0, 0, true, vec![true]),
                // grand-a1b is last child of child-a1 => ancestor level 2 stops continuing (false)
                ("great-a1b1", 3, 0, 0, 0, 0, true, vec![true, false]),
                ("child-a2", 1, 1, 1, 0, 0, true, vec![]),
                // child-a2 is last child of root-a => ancestor level 1 stops continuing (false)
                ("grand-a2a", 2, 0, 0, 0, 0, true, vec![false]),
                ("root-b", 0, 0, 0, 0, 0, true, vec![]),
            ]
        );
        let l5_guide = compute_tree_guide_layout(nodes[5].depth, &nodes[5].ancestor_continuations);
        assert_eq!(
            l5_guide.ancestor_rails,
            vec![
                (15.0, 1, true),
                (31.0, 2, true),
                (47.0, 3, true),
                (63.0, 4, true),
            ]
        );
    }

    #[test]
    fn sidebar_tree_collapsing_intermediate_and_root_preserves_descendant_metrics() {
        let root_a = make_thread("root-a", None, None);
        let child_a1 = make_thread("child-a1", Some("root-a"), Some(DelegationPhase::Accepted));
        let grand_a1a = make_thread("grand-a1a", Some("child-a1"), Some(DelegationPhase::Accepted));
        let great_a1a1 = make_thread(
            "great-a1a1",
            Some("grand-a1a"),
            Some(DelegationPhase::Accepted),
        );
        let mut deep_a1a1x = make_thread(
            "deep-a1a1x",
            Some("great-a1a1"),
            Some(DelegationPhase::Accepted),
        );
        deep_a1a1x.state = ThreadRunState::Running {
            action_summary: "运行中".into(),
        };
        let grand_a1b = make_thread("grand-a1b", Some("child-a1"), Some(DelegationPhase::Succeeded));
        let great_a1b1 = make_thread(
            "great-a1b1",
            Some("grand-a1b"),
            Some(DelegationPhase::Succeeded),
        );
        let root_b = make_thread("root-b", None, None);
        let refs = vec![
            &root_a,
            &child_a1,
            &grand_a1a,
            &great_a1a1,
            &deep_a1a1x,
            &grand_a1b,
            &great_a1b1,
            &root_b,
        ];

        // Collapse only intermediate grandchild `grand-a1a` (depth=2).
        let mut collapsed_mid = BTreeSet::new();
        collapsed_mid.insert("grand-a1a".to_string());
        let mid_nodes = build_sidebar_thread_tree(&refs, &collapsed_mid);
        let mid_shape: Vec<(&str, usize, usize, usize, usize, bool, Vec<bool>)> = mid_nodes
            .iter()
            .map(|n| {
                (
                    n.thread.id.as_str(),
                    n.depth,
                    n.child_count,
                    n.descendant_count,
                    n.running_descendant_count,
                    n.collapsed,
                    n.ancestor_continuations.clone(),
                )
            })
            .collect();
        assert_eq!(
            mid_shape,
            vec![
                ("root-a", 0, 1, 6, 1, false, vec![]),
                ("child-a1", 1, 2, 5, 1, false, vec![]),
                ("grand-a1a", 2, 1, 2, 1, true, vec![false]),
                ("grand-a1b", 2, 1, 1, 0, false, vec![false]),
                ("great-a1b1", 3, 0, 0, 0, false, vec![false, false]),
                ("root-b", 0, 0, 0, 0, false, vec![]),
            ]
        );
        assert_eq!(
            ParentChipModel::from_local_node(&mid_nodes[2], 256.0),
            Some(ParentChipModel {
                pending: 0,
                running: 1,
                failed: 0,
                total: 2,
                unread: 0,
                failed_unread: 0,
                tier: ChipTier::Single,
            })
        );

        // Collapse root-a: hides entire 5-level subtree while keeping descendant & running counts.
        let mut collapsed_root = BTreeSet::new();
        collapsed_root.insert("root-a".to_string());
        let root_nodes = build_sidebar_thread_tree(&refs, &collapsed_root);
        assert_eq!(root_nodes.len(), 2);
        assert_eq!(root_nodes[0].thread.id, "root-a");
        assert!(root_nodes[0].collapsed);
        assert_eq!(root_nodes[0].child_count, 1);
        assert_eq!(root_nodes[0].descendant_count, 6);
        assert_eq!(root_nodes[0].running_descendant_count, 1);
        assert_eq!(root_nodes[1].thread.id, "root-b");
        assert_eq!(root_nodes[1].depth, 0);
        assert!(root_nodes[1].is_last_sibling);
        assert!(root_nodes[1].ancestor_continuations.is_empty());
    }

    #[test]
    fn sidebar_tree_handles_orphans_self_parent_and_cycles() {
        // Orphan whose parent is missing becomes depth 0, while its own children stay nested beneath it.
        let orphan_parent = make_thread("orphan-p", Some("missing-root"), None);
        let orphan_child = make_thread("orphan-c", Some("orphan-p"), None);
        let orphan_grand = make_thread("orphan-g", Some("orphan-c"), None);
        let self_parent = make_thread("self-p", Some("self-p"), None);
        let blank_parent = make_thread("blank-p", Some("   "), None);

        let nodes = build_sidebar_thread_tree(
            &[
                &orphan_parent,
                &orphan_child,
                &orphan_grand,
                &self_parent,
                &blank_parent,
            ],
            &BTreeSet::new(),
        );
        let shape: Vec<(&str, usize, usize, usize, bool, Vec<bool>)> = nodes
            .iter()
            .map(|n| {
                (
                    n.thread.id.as_str(),
                    n.depth,
                    n.child_count,
                    n.descendant_count,
                    n.is_last_sibling,
                    n.ancestor_continuations.clone(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                ("orphan-p", 0, 1, 2, false, vec![]),
                ("orphan-c", 1, 1, 1, true, vec![]),
                ("orphan-g", 2, 0, 0, true, vec![false]),
                ("self-p", 0, 0, 0, false, vec![]),
                ("blank-p", 0, 0, 0, true, vec![]),
            ]
        );

        // Pure 2-node cycle emits both nodes without infinite recursion and keeps invariants valid.
        let a = make_thread("thr-a", Some("thr-b"), None);
        let b = make_thread("thr-b", Some("thr-a"), None);
        let cycle_nodes = build_sidebar_thread_tree(&[&a, &b], &BTreeSet::new());
        assert_eq!(cycle_nodes.len(), 2);
        assert_eq!(cycle_nodes[0].depth, 0);
        assert_eq!(cycle_nodes[0].child_count, 1);
        assert_eq!(cycle_nodes[0].descendant_count, 1);
        assert_eq!(cycle_nodes[1].depth, 1);
        assert_eq!(cycle_nodes[1].child_count, 0);
        assert_eq!(cycle_nodes[1].descendant_count, 0);
    }

    #[test]
    fn sidebar_tree_guide_layout_and_badge_formatting_protect_compact_widths() {
        let g0 = compute_tree_guide_layout(0, &[]);
        assert_eq!(g0.indent_px, 0.0);
        assert!(!g0.compact_overflow);

        let g1 = compute_tree_guide_layout(1, &[]);
        let g2 = compute_tree_guide_layout(2, &[true]);
        let g3 = compute_tree_guide_layout(3, &[true, false]);
        assert_eq!(g1.indent_px, 16.0);
        assert_eq!((g1.branch_rail_x, g1.branch_arm_px), (15.0, 8.0));
        assert_eq!(g2.indent_px, 32.0);
        assert_eq!(g3.indent_px, 48.0);
        assert!(!g1.compact_overflow && !g2.compact_overflow && !g3.compact_overflow);
        assert_eq!(g3.ancestor_rails, vec![(15.0, 1, true), (31.0, 2, false)]);

        // Depths 4+ clamp indentation at 64 DIP: x=40 strictly reflects depth-3 ancestor,
        // while depth >= 4 ancestor continuations fold onto their true x=56 rail without ghost lines.
        let g4 = compute_tree_guide_layout(4, &[true, false, true]);
        let g5 = compute_tree_guide_layout(5, &[false, true, false, true]);
        let g5_no_deep = compute_tree_guide_layout(5, &[false, true, true, false]);
        let g6 = compute_tree_guide_layout(6, &[true, false, false, false, true]);
        assert!(g4.compact_overflow && g5.compact_overflow && g5_no_deep.compact_overflow && g6.compact_overflow);
        assert_eq!(g4.indent_px, TREE_DEEP_INDENT_PX);
        assert_eq!(g5.indent_px, TREE_DEEP_INDENT_PX);
        assert_eq!(g6.indent_px, TREE_DEEP_INDENT_PX);
        assert_eq!(
            g4.ancestor_rails,
            vec![(15.0, 1, true), (31.0, 2, false), (47.0, 3, true)]
        );
        assert_eq!(
            g5.ancestor_rails,
            vec![
                (15.0, 1, false),
                (31.0, 2, true),
                (47.0, 3, false),
                (63.0, 4, true),
            ]
        );
        assert_eq!(
            g5_no_deep.ancestor_rails,
            vec![(15.0, 1, false), (31.0, 2, true), (47.0, 3, true)]
        );
        assert_eq!(
            g6.ancestor_rails,
            vec![
                (15.0, 1, true),
                (31.0, 2, false),
                (47.0, 3, false),
                (63.0, 4, true),
            ]
        );

        // Parent downward stems for depths 0..=3 align strictly inside/beneath their parent card.
        assert!(child_branch_rail_x(0) > g0.indent_px);
        assert!(child_branch_rail_x(1) > g1.indent_px);
        assert!(child_branch_rail_x(2) > g2.indent_px);
        assert!(child_branch_rail_x(3) > g3.indent_px);

        // Scheme A ParentChipModel prioritizes Pending > Running > Failed > Idle across width tiers.
        assert_eq!(parent_chip_tier(220.0), ChipTier::Minimal);
        assert_eq!(parent_chip_tier(239.0), ChipTier::Minimal);
        assert_eq!(parent_chip_tier(240.0), ChipTier::Single);
        assert_eq!(parent_chip_tier(299.0), ChipTier::Single);
        assert_eq!(parent_chip_tier(300.0), ChipTier::Full);

        let root = make_thread("r", None, None);
        let pending_collapsed = SidebarTreeNode {
            thread: &root,
            depth: 0,
            child_count: 2,
            descendant_count: 5,
            completed_descendant_count: 2,
            running_descendant_count: 2,
            pending_descendant_count: 1,
            failed_descendant_count: 1,
            unread_descendant_count: 1,
            failed_unread_descendant_count: 0,
            collapsed: true,
            is_last_sibling: true,
            ancestor_continuations: vec![],
        };
        let chip_pending = ParentChipModel::from_local_node(&pending_collapsed, 320.0).unwrap();
        assert_eq!(chip_pending.primary(), ParentChipPrimary::Pending);
        assert_eq!(chip_pending.tier, ChipTier::Full);

        let running_only = SidebarTreeNode {
            pending_descendant_count: 0,
            ..pending_collapsed.clone()
        };
        assert_eq!(
            ParentChipModel::from_local_node(&running_only, 256.0)
                .unwrap()
                .primary(),
            ParentChipPrimary::Running
        );

        let failed_only = SidebarTreeNode {
            pending_descendant_count: 0,
            running_descendant_count: 0,
            ..pending_collapsed.clone()
        };
        assert_eq!(
            ParentChipModel::from_local_node(&failed_only, 230.0)
                .unwrap()
                .primary(),
            ParentChipPrimary::Failed
        );

        let idle_collapsed = SidebarTreeNode {
            running_descendant_count: 0,
            pending_descendant_count: 0,
            failed_descendant_count: 0,
            ..pending_collapsed
        };
        assert_eq!(
            ParentChipModel::from_local_node(&idle_collapsed, 256.0)
                .unwrap()
                .primary(),
            ParentChipPrimary::Idle
        );
    }

    #[test]
    fn wo_073_completed_child_with_stale_delegation_does_not_light_up_parent() {
        let store = WorkbenchStore::empty_state();
        let workspace = WorkspaceProject::from_local_path("ws-1", r"D:\wo-073");
        let parent = make_thread("parent", None, None);
        let unread = BTreeMap::new();
        for phase in [DelegationPhase::Dispatching, DelegationPhase::Accepted] {
            let mut child = make_thread("child", Some("parent"), Some(phase));
            child.state = ThreadRunState::Completed;
            assert!(!local_thread_is_running(&child, &store));
            assert_eq!(
                classify_local_thread_activity(&child, &store, &unread),
                None
            );
            assert_eq!(local_tree_status(&child), Some(TreeStatus::Done));
            let families = build_local_workspace_family_entries(
                &store,
                &workspace,
                &[&parent, &child],
                &BTreeSet::new(),
                &BTreeSet::new(),
                &unread,
            );
            assert_eq!(families[0].activity, None);
            assert_eq!(families[0].family.root.running_descendant_count, 0);
        }
    }

    #[test]
    fn wo_073_idle_dispatch_is_stale_but_live_dispatch_and_idle_acceptance_are_active() {
        let store = WorkbenchStore::empty_state();
        let mut child = make_thread("child", Some("parent"), Some(DelegationPhase::Dispatching));
        assert!(!local_thread_is_running(&child, &store));
        assert_eq!(local_tree_status(&child), None);
        child.state = ThreadRunState::Running {
            action_summary: "dispatch".into(),
        };
        assert!(local_thread_is_running(&child, &store));
        assert_eq!(local_tree_status(&child), Some(TreeStatus::Running));
        child.state = ThreadRunState::Idle;
        for phase in [DelegationPhase::Registered, DelegationPhase::Accepted] {
            child.delegation_phase = Some(phase);
            assert!(local_thread_is_running(&child, &store));
            assert_eq!(local_tree_status(&child), Some(TreeStatus::Running));
        }
    }

    #[test]
    fn wo_065_stale_running_child_does_not_mark_the_family_running() {
        let store = WorkbenchStore::empty_state();
        let workspace = WorkspaceProject::from_local_path("ws-1", r"D:\wo-065");
        let parent = make_thread("parent", None, None);
        for phase in [
            DelegationPhase::Succeeded,
            DelegationPhase::Failed,
            DelegationPhase::Cancelled,
            DelegationPhase::UnknownDispatch,
        ] {
            let mut child = make_thread("child", Some("parent"), Some(phase));
            child.state = ThreadRunState::Running {
                action_summary: "stale".into(),
            };
            let unread = BTreeMap::new();
            assert_eq!(
                classify_local_thread_activity(&child, &store, &unread),
                None
            );
            let families = build_local_workspace_family_entries(
                &store,
                &workspace,
                &[&parent, &child],
                &BTreeSet::new(),
                &BTreeSet::new(),
                &unread,
            );
            assert_eq!(families[0].activity, None);
            assert_eq!(families[0].family.root.running_descendant_count, 0);
            let tip = format_local_sidebar_status_tooltip(&child, &store, None, None);
            assert!(!tip.contains("运行中"));
        }
    }

    #[test]
    fn sidebar_tree_aggregates_five_state_descendant_counts_and_scheme_a_chip() {
        let root = make_thread("root-ac1", None, None);

        // 1. Running child (L1)
        let mut c1 = make_thread("c1-run", Some("root-ac1"), Some(DelegationPhase::Accepted));
        c1.state = ThreadRunState::Running {
            action_summary: "实现嵌套容器".into(),
        };

        // 2. Pending grandchild (L2): pending wins over running
        let mut g1 = make_thread("g1-pend", Some("c1-run"), Some(DelegationPhase::Accepted));
        g1.state = ThreadRunState::Running {
            action_summary: "等待审批".into(),
        };
        g1.pending_interactions.push(PendingInteractionRef {
            id: "int-ac1-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "确认亮色对比度".into(),
        });

        // 3. Running great-grandchild (L3)
        let mut gg1 = make_thread("gg1-run", Some("g1-pend"), Some(DelegationPhase::Accepted));
        gg1.state = ThreadRunState::Running {
            action_summary: "窄栏检查".into(),
        };

        // 4. Completed grandchild (L2) via ThreadRunState::Completed
        let mut g2 = make_thread("g2-done", Some("c1-run"), None);
        g2.state = ThreadRunState::Completed;

        // 5. Completed child (L1) via DelegationPhase::Succeeded
        let c2 = make_thread("c2-succeeded", Some("root-ac1"), Some(DelegationPhase::Succeeded));

        // 6. Cancelled child (L1) -> Idle
        let c3 = make_thread("c3-cancelled", Some("root-ac1"), Some(DelegationPhase::Cancelled));

        // 7. Failed child (L1) -> Failed bucket (`WO-026` §4.6)
        let c4 = make_thread("c4-failed", Some("root-ac1"), Some(DelegationPhase::Failed));

        assert_eq!(classify_descendant_progress(&g1), DescendantProgressBucket::Pending);
        assert_eq!(classify_descendant_progress(&c1), DescendantProgressBucket::Running);
        assert_eq!(classify_descendant_progress(&c4), DescendantProgressBucket::Failed);
        assert_eq!(classify_descendant_progress(&g2), DescendantProgressBucket::Completed);
        assert_eq!(classify_descendant_progress(&c2), DescendantProgressBucket::Completed);
        assert_eq!(classify_descendant_progress(&c3), DescendantProgressBucket::Idle);

        let refs = vec![&root, &c1, &g1, &gg1, &g2, &c2, &c3, &c4];
        let expanded = build_sidebar_thread_tree(&refs, &BTreeSet::new());
        let r = &expanded[0];
        assert_eq!(r.descendant_count, 7);
        assert_eq!(r.completed_descendant_count, 2);
        assert_eq!(r.running_descendant_count, 2);
        assert_eq!(r.pending_descendant_count, 1);
        assert_eq!(r.failed_descendant_count, 1);
        assert!(
            r.completed_descendant_count
                + r.running_descendant_count
                + r.pending_descendant_count
                + r.failed_descendant_count
                <= r.descendant_count
        );

        let mut collapsed_set = BTreeSet::new();
        collapsed_set.insert("root-ac1".to_string());
        let collapsed = build_sidebar_thread_tree(&refs, &collapsed_set);
        assert_eq!(collapsed.len(), 1);
        assert_eq!(collapsed[0].failed_descendant_count, 1);
        assert_eq!(
            ParentChipModel::from_local_node(&collapsed[0], 256.0)
                .unwrap()
                .primary(),
            ParentChipPrimary::Pending
        );

        // Source guard: green progress bar and dead helpers are removed (`WO-026` §3).
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(!prod_src.contains("show_progress"));
        assert!(!prod_src.contains("compute_progress_segments"));
        assert!(!prod_src.contains("format_ac1_fold_pill"));
    }

    #[test]
    fn sidebar_thread_families_isolate_subtrees_and_well_guides_protect_narrow_widths() {
        let root_a = make_thread("root-a", None, None);
        let a_l1 = make_thread("a-l1", Some("root-a"), Some(DelegationPhase::Accepted));
        let a_l2 = make_thread("a-l2", Some("a-l1"), Some(DelegationPhase::Accepted));
        let a_l3 = make_thread("a-l3", Some("a-l2"), Some(DelegationPhase::Succeeded));
        let root_leaf = make_thread("root-leaf", None, None);
        let root_collapsed = make_thread("root-collapsed", None, None);
        let collapsed_c1 = make_thread(
            "collapsed-c1",
            Some("root-collapsed"),
            Some(DelegationPhase::Succeeded),
        );
        let root_d = make_thread("root-d", None, None);
        let d_c1 = make_thread("d-c1", Some("root-d"), Some(DelegationPhase::Accepted));

        let mut collapsed_set = BTreeSet::new();
        collapsed_set.insert("root-collapsed".to_string());

        let nodes = build_sidebar_thread_tree(
            &[
                &root_a,
                &a_l1,
                &a_l2,
                &a_l3,
                &root_leaf,
                &root_collapsed,
                &collapsed_c1,
                &root_d,
                &d_c1,
            ],
            &collapsed_set,
        );
        let families = group_sidebar_thread_families(nodes);
        assert_eq!(families.len(), 4);

        // Family 0: expanded 3-level delegation well
        assert_eq!(families[0].root.thread.id, "root-a");
        assert!(families[0].has_open_well());
        assert!(!families[0].is_collapsed_parent());
        let fam0_kids: Vec<&str> = families[0]
            .descendants
            .iter()
            .map(|n| n.thread.id.as_str())
            .collect();
        assert_eq!(fam0_kids, vec!["a-l1", "a-l2", "a-l3"]);

        // Family 1: standalone sibling root cleanly outside Family 0's well
        assert_eq!(families[1].root.thread.id, "root-leaf");
        assert!(!families[1].has_open_well());
        assert!(!families[1].is_collapsed_parent());
        assert!(families[1].descendants.is_empty());

        // Family 2: collapsed parent keeps accurate 1/1 ratio without open well
        assert_eq!(families[2].root.thread.id, "root-collapsed");
        assert!(!families[2].has_open_well());
        assert!(families[2].is_collapsed_parent());
        assert_eq!(families[2].root.completed_descendant_count, 1);
        assert_eq!(families[2].root.descendant_count, 1);

        // Family 3: second independent expanded family
        assert_eq!(families[3].root.thread.id, "root-d");
        assert!(families[3].has_open_well());
        assert_eq!(families[3].descendants.len(), 1);
        assert_eq!(families[3].descendants[0].thread.id, "d-c1");

        assert_eq!(compute_well_guide_layout(1, &[]).indent_px, 16.);
        assert_eq!(
            compute_well_guide_layout(2, &[true]).ancestor_rails,
            vec![(15., 1, true)]
        );
        let deep = compute_well_guide_layout(5, &[false, true, false, true]);
        assert!(deep.compact_overflow);
        assert_eq!(deep.indent_px, 64.);
        assert_eq!(
            deep.ancestor_rails,
            vec![
                (15., 1, false),
                (31., 2, true),
                (47., 3, false),
                (63., 4, true)
            ]
        );
    }

    #[test]
    fn sidebar_ac1_redesign_removes_raw_worktree_path_row() {
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(
            !prod_src.contains(".child(wt.path.clone())"),
            "AC-1 sidebar must not render standalone raw disk worktree path rows"
        );
        assert!(!prod_src.contains("render_ac1_segmented_progress_bar"));
        assert!(!prod_src.contains(".child(badge.label())"));
        assert!(!prod_src.contains(".child(thread.harness.label())"));
        assert!(prod_src.contains("render_engine_badge"));
        assert!(
            prod_src.contains("group_sidebar_thread_families"),
            "The workspace tree must keep parent and child sessions together"
        );
    }

    #[test]
    fn sidebar_status_prioritizes_real_requests_and_never_labels_unknown_dispatch() {
        use DelegationPhase::*;
        use TreeStatus::*;
        let idle = ThreadRunState::Idle;
        assert_eq!(tree_status(&idle, false, Some(UnknownDispatch)), None);
        assert_eq!(
            tree_status(&idle, true, Some(UnknownDispatch)),
            Some(Pending)
        );
        assert_eq!(tree_status(&idle, false, Some(Accepted)), Some(Running));
        assert_eq!(tree_status(&idle, false, Some(Succeeded)), Some(Done));
        assert_eq!(
            tree_status(&idle, false, Some(DelegationPhase::Failed)),
            Some(Error)
        );
        assert_eq!(
            tree_status(&ThreadRunState::Completed, false, None),
            Some(Done)
        );
        assert_eq!(
            tree_status(&ThreadRunState::NeedsAttention, false, None),
            Some(Pending)
        );
    }
    #[test]
    fn drag_threshold_tracker_separates_gentle_click_from_intentional_drag() {
        let mut tracker = ThreadDragThresholdTracker::default();

        // 1. Clean click (0px travel): click allowed, no recovery needed on mouse_up.
        tracker.begin_press("thr-1".into(), None, 40.0, 100.0);
        assert!(!tracker.record_move(41.0, 101.0));
        assert!(!tracker.has_exceeded_threshold());
        assert!(!tracker.should_suppress_click("thr-1"));
        assert_eq!(tracker.finish_mouse_up(), None);

        // 2. Slight jitter (3px < 6px threshold) where GPUI started a drag at 2px:
        //    on_click is suppressed while active, but mouse_up recovers the gentle click.
        tracker.begin_press("thr-2".into(), Some("int-1".into()), 40.0, 100.0);
        assert!(!tracker.record_move(43.0, 100.0));
        tracker.mark_gpui_drag_started();
        assert!(!tracker.has_exceeded_threshold());
        assert!(tracker.should_suppress_click("thr-2"));
        assert_eq!(
            tracker.finish_mouse_up(),
            Some(("thr-2".into(), Some("int-1".into())))
        );

        // 3. Intentional drag (>= 6px threshold): click suppressed AND mouse_up NEVER switches thread!
        tracker.begin_press("thr-3".into(), None, 40.0, 100.0);
        assert!(tracker.record_move(46.0, 100.0));
        tracker.mark_gpui_drag_started();
        assert!(tracker.has_exceeded_threshold());
        assert!(tracker.should_suppress_click("thr-3"));
        assert_eq!(tracker.finish_mouse_up(), None);

        // 4. Dropped onto composer: NEVER switches active thread on mouse_up.
        tracker.begin_press("thr-4".into(), None, 40.0, 100.0);
        tracker.record_move(43.0, 100.0);
        tracker.mark_gpui_drag_started();
        tracker.mark_dropped();
        assert!(tracker.should_suppress_click("thr-4"));
        assert_eq!(tracker.finish_mouse_up(), None);
    }

    #[test]
    fn context_menu_and_drag_attach_dedup_and_preserve_active_thread() {
        let mut store = WorkbenchStore::with_demo_data();
        let active_before = store.active_thread_id.clone();
        let target = store.threads[1].to_reference();

        let p1 = store
            .attach_draft_reference(active_before.as_deref(), target.clone())
            .expect("first attach succeeds");
        assert_eq!(p1.version, 1);
        assert_eq!(p1.references.len(), 1);
        assert_eq!(store.active_thread_id, active_before);

        // Re-attaching via drag or right-click deduplicates cleanly.
        assert!(
            store
                .attach_draft_reference(active_before.as_deref(), target.clone())
                .is_none()
        );
        assert_eq!(store.draft_version_for(active_before.as_deref()), 1);

        let p2 = store
            .remove_draft_reference(active_before.as_deref(), &target.uri)
            .expect("remove succeeds");
        assert_eq!(p2.version, 2);
        assert!(p2.references.is_empty());
    }

    #[test]
    fn sidebar_host_groups_default_collapsed_and_trigger_on_demand_load_only_on_expand() {
        let mut groups = PeerHostGroupState::new();
        // Local host defaults to expanded; all paired remote hosts default to collapsed (zero prefetch).
        assert!(!groups.local_collapsed);
        assert!(!groups.is_remote_expanded("wb-office"));
        assert!(groups.expanded_remote_host_ids().is_empty());

        // Clicking a remote host header expands it and returns `true` (on-demand LoadRemoteHostThreads).
        assert!(groups.toggle_remote_host("wb-office"));
        assert!(groups.is_remote_expanded("wb-office"));
        assert_eq!(groups.expanded_remote_host_ids(), vec!["wb-office".to_string()]);

        // Clicking again collapses it and returns `false` (no load).
        assert!(!groups.toggle_remote_host("wb-office"));
        assert!(!groups.is_remote_expanded("wb-office"));

        // Local host group toggles independently.
        assert!(!groups.toggle_local());
        assert!(groups.local_collapsed);
        assert!(groups.toggle_local());
        assert!(!groups.local_collapsed);

        // Search filtering over remote host threads matches title & shared_workspace_id.
        let r1 = RemoteThreadSummary {
            host_id: "wb-office".into(),
            shared_workspace_id: "sws-backend".into(),
            thread_id: "rthr-1".into(),
            title: "修复 mTLS 证书校验".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 1000,
            total_transcript_items: 4,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let r2 = RemoteThreadSummary {
            shared_workspace_id: "sws-frontend".into(),
            thread_id: "rthr-2".into(),
            title: "调整左栏折叠动画".into(),
            ..r1.clone()
        };
        let all = vec![r1, r2];
        assert_eq!(filter_remote_threads(&all, "").len(), 2);
        let matched = filter_remote_threads(&all, "mtls");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].thread_id, "rthr-1");
        let matched_ws = filter_remote_threads(&all, "sws-frontend");
        assert_eq!(matched_ws.len(), 1);
        assert_eq!(matched_ws[0].thread_id, "rthr-2");

        // Pairing countdown & fingerprint formatting helpers.
        let (label, expired) = peer_panel::format_pairing_countdown(65_000, 10_000);
        assert!(!expired);
        assert_eq!(label, "剩余 55s");
        let (exp_label, is_exp) = peer_panel::format_pairing_countdown(10_000, 10_001);
        assert!(is_exp);
        assert_eq!(exp_label, "已过期");
        let short_fp = peer_panel::format_short_fingerprint(&"a1b2c3d4".repeat(8));
        assert!(short_fp.contains('…'));
        assert!(short_fp.starts_with("a1b2c3d4a1b2"));
    }

    #[test]
    fn remote_thread_row_drag_threshold_suppresses_click_and_preserves_gentle_click() {
        let mut tracker = ThreadDragThresholdTracker::default();

        // 1. Intentional drag >= 6 DIP across remote thread row suppresses open_remote_thread.
        tracker.begin_remote_press("wb-home".into(), "rthr-9".into(), "sws-1".into(), 20.0, 50.0);
        assert!(tracker.record_move(28.0, 50.0));
        tracker.mark_gpui_drag_started();
        assert!(tracker.should_suppress_remote_click("wb-home", "rthr-9"));
        assert_eq!(tracker.finish_mouse_up_target(), None);

        // 2. Gentle shaky click (< 6 DIP, not dropped) recovers the remote click target cleanly.
        tracker.begin_remote_press("wb-home".into(), "rthr-10".into(), "sws-1".into(), 20.0, 50.0);
        assert!(!tracker.record_move(23.0, 51.0));
        tracker.mark_gpui_drag_started();
        assert!(tracker.should_suppress_remote_click("wb-home", "rthr-10"));
        assert_eq!(
            tracker.finish_mouse_up_target(),
            Some(SidebarRowPressTarget::Remote {
                host_id: "wb-home".into(),
                thread_id: "rthr-10".into(),
                shared_workspace_id: "sws-1".into(),
            })
        );
    }

    #[test]
    fn wo_049_inline_activity_badges_and_independent_parent_folding_work_without_active_recent_split()
    {
        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![WorkspaceProject::from_local_path(
            "ws-1",
            r"D:\WorkSpace\gpui-harness-workbench",
        )];
        store.active_workspace_id = "ws-1".into();

        // Parent A: idle root whose child #1 awaits approval -> inline PendingApproval badge.
        let mut p_a = make_thread("thr-a", None, None);
        p_a.title = "字阶角色化与布局回归".into();
        p_a.updated_at_ms = 5_000;
        let mut a_c1 = make_thread("thr-a-1", Some("thr-a"), Some(DelegationPhase::Accepted));
        a_c1.title = "字阶写入".into();
        a_c1.state = ThreadRunState::NeedsAttention;
        a_c1.updated_at_ms = 5_100;
        a_c1.pending_interactions.push(PendingInteractionRef {
            id: "int-a-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "允许写入 theme.rs".into(),
        });
        let mut a_c2 = make_thread("thr-a-2", Some("thr-a"), Some(DelegationPhase::Succeeded));
        a_c2.harness = HarnessKind::Agy;
        a_c2.state = ThreadRunState::Completed;
        a_c2.updated_at_ms = 5_050;

        // Parent B: running root + running child -> inline Running badge.
        let mut p_b = make_thread("thr-b", None, None);
        p_b.title = "Linux wgpu 毛玻璃适配".into();
        p_b.harness = HarnessKind::Agy;
        p_b.state = ThreadRunState::Running {
            action_summary: "采集帧耗时".into(),
        };
        p_b.turn_metrics.elapsed_secs = Some(78);
        p_b.updated_at_ms = 6_000;
        let mut b_c1 = make_thread("thr-b-1", Some("thr-b"), Some(DelegationPhase::Accepted));
        b_c1.harness = HarnessKind::Pi;
        b_c1.state = ThreadRunState::Running {
            action_summary: "验证渲染管线".into(),
        };
        b_c1.updated_at_ms = 6_100;

        // Parent C: completed with unread turn result (`WO-029`, decoupled from has_unread_changes).
        let mut p_c = make_thread("thr-c", None, None);
        p_c.title = "SQLite 索引压测".into();
        p_c.harness = HarnessKind::Pi;
        p_c.state = ThreadRunState::Completed;
        p_c.has_unread_changes = true;
        p_c.updated_at_ms = 7_000;

        // Parent D: idle root with running child.
        let mut p_d = make_thread("thr-d", None, None);
        p_d.updated_at_ms = 4_000;
        let mut d_c1 = make_thread("thr-d-1", Some("thr-d"), Some(DelegationPhase::Accepted));
        d_c1.state = ThreadRunState::Running {
            action_summary: "后台扫描".into(),
        };
        d_c1.updated_at_ms = 4_500;

        // Completed/idle sessions remain in the exact same workspace tree without redundant split.
        let mut r1 = make_thread("thr-r1", None, None);
        r1.state = ThreadRunState::Completed;
        r1.updated_at_ms = 3_000;
        let mut r2 = make_thread("thr-r2", None, None);
        r2.state = ThreadRunState::Idle;
        r2.updated_at_ms = 2_000;

        store.threads = vec![p_a, a_c1, a_c2, p_b, b_c1, p_c, p_d, d_c1, r1, r2];

        let mut unread = BTreeMap::new();
        unread.insert(local_thread_pref_key("thr-c"), TurnOutcome::Done);
        let proj = build_sidebar_projection_with_unread(
            &store,
            &BTreeSet::new(),
            &SidebarHostFilter::Local,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &unread,
        );
        assert!(proj.pinned_entries.is_empty());
        assert_eq!(proj.workspaces.len(), 1);
        let SidebarWorkspaceSection::Local(ws) = &proj.workspaces[0] else {
            panic!("expected local workspace section");
        };
        assert_eq!(ws.total_thread_count, 10);
        // All 6 root families sit together in one unified workspace list sorted by latest activity DESC.
        let summary: Vec<(&str, Option<ActiveSessionBadge>, usize)> = ws
            .families
            .iter()
            .map(|f| {
                (
                    f.family.root.thread.id.as_str(),
                    f.activity,
                    f.family.descendants.len(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("thr-c", Some(ActiveSessionBadge::UnreadDone), 0),
                ("thr-b", Some(ActiveSessionBadge::Running), 1),
                ("thr-a", Some(ActiveSessionBadge::PendingApproval), 2),
                ("thr-d", Some(ActiveSessionBadge::Running), 1),
                ("thr-r1", None, 0),
                ("thr-r2", None, 0),
            ]
        );

        // Independently collapse Parent A and Parent D while keeping Parent B expanded:
        // both collapsed parents keep accurate inline urgency badges.
        let mut collapsed = BTreeSet::new();
        collapsed.insert("thr-a".to_string());
        collapsed.insert("thr-d".to_string());
        let proj_collapsed = build_sidebar_projection_with_unread(
            &store,
            &collapsed,
            &SidebarHostFilter::Local,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &unread,
        );
        let SidebarWorkspaceSection::Local(ws_c) = &proj_collapsed.workspaces[0] else {
            panic!("expected local workspace section");
        };
        let collapsed_summary: Vec<(&str, Option<ActiveSessionBadge>, usize, bool)> = ws_c
            .families
            .iter()
            .map(|f| {
                (
                    f.family.root.thread.id.as_str(),
                    f.activity,
                    f.family.descendants.len(),
                    f.family.root.collapsed,
                )
            })
            .collect();
        assert_eq!(
            collapsed_summary,
            vec![
                ("thr-c", Some(ActiveSessionBadge::UnreadDone), 0, false),
                ("thr-b", Some(ActiveSessionBadge::Running), 1, false),
                ("thr-a", Some(ActiveSessionBadge::PendingApproval), 0, true),
                ("thr-d", Some(ActiveSessionBadge::Running), 0, true),
                ("thr-r1", None, 0, false),
                ("thr-r2", None, 0, false),
            ]
        );

        // Compact tabular elapsed formatter matches v7.2 format and never fabricates values.
        assert_eq!(format_compact_elapsed(&TurnMetrics::empty()), None);
        assert_eq!(
            format_compact_elapsed(&TurnMetrics {
                elapsed_secs: Some(8),
                ..TurnMetrics::empty()
            }),
            Some("08s".to_string())
        );
        assert_eq!(
            format_compact_elapsed(&TurnMetrics {
                elapsed_secs: Some(78),
                ..TurnMetrics::empty()
            }),
            Some("1m18s".to_string())
        );
    }

    #[test]
    fn wo_049_remote_peer_shared_workspaces_and_pending_items_project_cleanly_without_revoked_leak()
    {
        use workbench_core::model::RemoteHostSidebarState;
        use workbench_core::peer::{PairedPeerRecord, RemotePendingInteraction};

        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![WorkspaceProject::from_local_path(
            "ws-1",
            r"D:\WorkSpace\gpui-harness-workbench",
        )];
        store.paired_peers = vec![
            PairedPeerRecord {
                host_id: "ubuntu-lab".into(),
                display_name: "Ubuntu-Lab".into(),
                cert_sha256: "a".repeat(64),
                endpoints: vec!["100.64.0.12:7443".into()],
                relay_url: None,
                paired_at_ms: 1000,
                revoked: false,
                updated_at_ms: 1000,
            },
            PairedPeerRecord {
                host_id: "revoked-box".into(),
                display_name: "Revoked-Box".into(),
                cert_sha256: "b".repeat(64),
                endpoints: vec!["100.64.0.99:7443".into()],
                relay_url: None,
                paired_at_ms: 1000,
                revoked: true,
                updated_at_ms: 1000,
            },
        ];

        let remote_root = RemoteThreadSummary {
            host_id: "ubuntu-lab".into(),
            shared_workspace_id: "sws-bench".into(),
            thread_id: "r-lab-root".into(),
            title: "打包与 Vulkan 实测".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Running {
                action_summary: "采集 Vulkan 帧时间".into(),
            },
            updated_label: "刚刚".into(),
            updated_at_ms: 8_000,
            total_transcript_items: 12,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let remote_child = RemoteThreadSummary {
            thread_id: "r-lab-child".into(),
            title: "帧耗时采样分析".into(),
            harness: HarnessKind::Agy,
            parent_thread_id: Some("r-lab-root".into()),
            delegation_phase: Some(DelegationPhase::Accepted),
            updated_at_ms: 8_100,
            ..remote_root.clone()
        };
        let remote_idle = RemoteThreadSummary {
            thread_id: "r-lab-old".into(),
            title: "历史构建归档".into(),
            state: ThreadRunState::Completed,
            updated_at_ms: 1_000,
            ..remote_root.clone()
        };
        let remote_pending_unloaded = RemotePendingInteraction {
            host_id: "ubuntu-lab".into(),
            shared_workspace_id: "sws-bench".into(),
            thread_id: "r-lab-pending".into(),
            thread_title: "审批远端脚本执行".into(),
            harness: HarnessKind::Codex,
            interaction_id: "rint-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "运行 build-linux.sh".into(),
            updated_at_ms: 9_000,
        };

        store.remote_host_states.insert(
            "ubuntu-lab".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Online,
                active_transport: Some(PeerTransportKind::TailscaleDirect),
                threads: vec![remote_root, remote_child, remote_idle],
                pending_interactions: vec![remote_pending_unloaded],
                ..Default::default()
            },
        );
        // Revoked host threads must never leak into any sidebar section.
        store.remote_host_states.insert(
            "revoked-box".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Revoked,
                threads: vec![RemoteThreadSummary {
                    host_id: "revoked-box".into(),
                    shared_workspace_id: "sws-x".into(),
                    thread_id: "r-revoked".into(),
                    title: "已吊销会话".into(),
                    harness: HarnessKind::Codex,
                    model_id: None,
                    thinking_level: None,
                    state: ThreadRunState::Running {
                        action_summary: "x".into(),
                    },
                    updated_label: "刚刚".into(),
                    updated_at_ms: 10_000,
                    total_transcript_items: 1,
                    parent_thread_id: None,
                    delegation_request_id: None,
                    delegation_phase: None,
                    pending_interaction_count: 1,
                }],
                ..Default::default()
            },
        );

        let proj = build_sidebar_projection(
            &store,
            &BTreeSet::new(),
            &SidebarHostFilter::All,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        // 1 local empty workspace + 1 online remote shared workspace (`sws-bench`); zero revoked hosts.
        assert_eq!(proj.workspaces.len(), 2);
        let SidebarWorkspaceSection::Remote(rem_ws) = &proj.workspaces[1] else {
            panic!("expected remote shared workspace section");
        };
        assert_eq!(rem_ws.host_id, "ubuntu-lab");
        assert_eq!(rem_ws.shared_workspace_id, "sws-bench");
        assert_eq!(rem_ws.total_thread_count, 4);
        assert_eq!(rem_ws.pending_unloaded.len(), 1);
        assert_eq!(rem_ws.pending_unloaded[0].thread_id, "r-lab-pending");
        assert_eq!(rem_ws.families.len(), 2);
        assert_eq!(rem_ws.families[0].family.root.remote.thread_id, "r-lab-root");
        assert_eq!(rem_ws.families[0].activity, Some(ActiveSessionBadge::Running));
        assert_eq!(rem_ws.families[0].family.descendants.len(), 1);
        assert_eq!(
            rem_ws.families[0].family.descendants[0].remote.thread_id,
            "r-lab-child"
        );
        assert_eq!(rem_ws.families[1].family.root.remote.thread_id, "r-lab-old");
        assert_eq!(rem_ws.families[1].activity, None);

        // Collapsing the remote parent hides descendants while preserving descendant count & badge.
        let mut collapsed = BTreeSet::new();
        collapsed.insert(remote_parent_collapse_key("ubuntu-lab", "r-lab-root"));
        let proj_collapsed = build_sidebar_projection(
            &store,
            &collapsed,
            &SidebarHostFilter::Remote("ubuntu-lab".into()),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        assert_eq!(proj_collapsed.workspaces.len(), 1);
        let SidebarWorkspaceSection::Remote(rem_c) = &proj_collapsed.workspaces[0] else {
            panic!("expected remote workspace");
        };
        assert!(rem_c.families[0].family.root.collapsed);
        assert!(rem_c.families[0].family.descendants.is_empty());
        assert_eq!(rem_c.families[0].family.root.descendant_count, 1);

        // Micro-badge & footer formatting reflect real peer status cleanly.
        assert_eq!(
            format_remote_peer_micro_label(
                "Ubuntu-Lab",
                PeerConnectionStatus::Online,
                PeerTransportKind::TailscaleDirect
            ),
            "Ubuntu-Lab · 在线"
        );
        assert_eq!(
            format_remote_peer_micro_label(
                "Ubuntu-Lab",
                PeerConnectionStatus::Online,
                PeerTransportKind::Relay
            ),
            "Ubuntu-Lab · Relay"
        );
        assert_eq!(
            format_remote_peer_micro_label(
                "Ubuntu-Lab",
                PeerConnectionStatus::Offline,
                PeerTransportKind::Direct
            ),
            "Ubuntu-Lab · 离线"
        );
        assert_eq!(
            format_sidebar_footer_status(&store, true),
            "本机 · Ubuntu-Lab 在线"
        );
        assert_eq!(format_sidebar_footer_status(&store, false), "本机 · 离线");
        store.remote_host_states.clear();
        assert_eq!(
            format_sidebar_footer_status(&store, true),
            "本机 · 已连接"
        );
    }

    #[test]
    fn wo_049_harness_icons_cover_all_four_engines_in_dark_and_light_and_satisfy_wo_003() {
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(HarnessKind::Codex, None),
            SidebarHarnessIcon::Codex
        );
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(HarnessKind::Agy, Some("gemini-3.1-pro")),
            SidebarHarnessIcon::AgyGemini
        );
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(HarnessKind::Pi, Some("claude-sonnet-4")),
            SidebarHarnessIcon::Claude
        );
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(
                HarnessKind::Pi,
                Some("anthropic/Claude-Opus")
            ),
            SidebarHarnessIcon::Claude
        );
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(HarnessKind::Pi, Some("gpt-5.3")),
            SidebarHarnessIcon::Pi
        );
        assert_eq!(
            SidebarHarnessIcon::from_harness_and_model(HarnessKind::Pi, None),
            SidebarHarnessIcon::Pi
        );

        let all = [
            SidebarHarnessIcon::Codex,
            SidebarHarnessIcon::AgyGemini,
            SidebarHarnessIcon::Claude,
            SidebarHarnessIcon::Pi,
        ];
        for icon in all {
            assert!(!icon.label().is_empty());
            let markup = std::str::from_utf8(icon.svg_bytes()).expect("valid utf8 svg");
            assert!(markup.starts_with("<svg "));
            let expected_viewbox = match icon {
                SidebarHarnessIcon::Pi => "viewBox=\"0 0 800 800\"",
                _ => "viewBox=\"0 0 24 24\"",
            };
            assert!(
                markup.contains(expected_viewbox),
                "{icon:?} SVG must contain {expected_viewbox}"
            );
            assert!(markup.ends_with("</svg>"));
            // Dark and light polarity colors must differ for balanced contrast.
            assert_ne!(icon.color(ThemeMode::Dark), icon.color(ThemeMode::Light));
        }

        // All four icons must have distinct accent hues within each polarity.
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            for i in 0..all.len() {
                for j in (i + 1)..all.len() {
                    assert_ne!(
                        all[i].color(mode),
                        all[j].color(mode),
                        "{:?} and {:?} must have distinct colors in {:?}",
                        all[i],
                        all[j],
                        mode
                    );
                }
            }
        }

        // Verify WO-018 production code preserves wo_003 semantic font rules & eliminates active/recent split.
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(prod_src.contains("build_sidebar_projection"));
        assert!(prod_src.contains("sidebar-pinned-section"));
        assert!(prod_src.contains("sidebar-workspaces-section"));
        assert!(!prod_src.contains("sidebar-active-section"));
        assert!(!prod_src.contains("sidebar-recent-section"));
        assert!(prod_src.contains("HARNESS_SVG_CODEX"));
        assert!(prod_src.contains("HARNESS_SVG_AGY"));
        assert!(prod_src.contains("HARNESS_SVG_CLAUDE"));
        assert!(prod_src.contains("HARNESS_SVG_PI"));
        for forbidden in [".text_xs(", ".text_sm(", ".text_2xs(", ".text_3xs(", ".small()", ".xsmall()"] {
            assert!(
                !prod_src.contains(forbidden),
                "sidebar/mod.rs production code must not use {forbidden}"
            );
        }
    }

    #[test]
    fn wo_002_remote_host_group_builds_multilevel_parent_child_tree_collapse_and_ordering() {
        use workbench_core::delegation::DelegationPhase;
        use workbench_core::peer::RemoteThreadSummary;

        let make_remote = |id: &str,
                           parent: Option<&str>,
                           updated_at_ms: i64,
                           state: ThreadRunState,
                           phase: Option<DelegationPhase>| RemoteThreadSummary {
            host_id: "ubuntu-lab".into(),
            shared_workspace_id: "sws-demo".into(),
            thread_id: id.into(),
            title: format!("Title {id}"),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state,
            updated_label: "刚刚".into(),
            updated_at_ms,
            total_transcript_items: 4,
            parent_thread_id: parent.map(str::to_string),
            delegation_request_id: parent.map(|p| format!("dlg-{p}-{id}")),
            delegation_phase: phase,
            pending_interaction_count: 0,
        };

        // Non-active (completed/idle) remote threads stay inside the expanded remote host group.
        // Note: `r-grandchild` (t=5000) is newer than unrelated root `r-other` (t=4000) and its
        // ancestor `r-root` (t=1000). Tree grouping must keep the whole family together and bubble
        // `r-root` ahead of `r-other` by subtree latest activity (5000 > 4000), matching local.
        let r_grandchild = make_remote(
            "r-grandchild",
            Some("r-child-1"),
            5_000,
            ThreadRunState::Completed,
            Some(DelegationPhase::Succeeded),
        );
        let r_other = make_remote("r-other", None, 4_000, ThreadRunState::Completed, None);
        let r_great_grandchild = make_remote(
            "r-great-grandchild",
            Some("r-grandchild"),
            3_500,
            ThreadRunState::Idle,
            None,
        );
        let r_child_1 = make_remote(
            "r-child-1",
            Some("r-root"),
            3_000,
            ThreadRunState::Completed,
            Some(DelegationPhase::Succeeded),
        );
        let r_child_2 = make_remote(
            "r-child-2",
            Some("r-root"),
            2_000,
            ThreadRunState::Idle,
            None,
        );
        let r_root = make_remote("r-root", None, 1_000, ThreadRunState::Completed, None);
        let r_orphan = make_remote(
            "r-orphan",
            Some("r-missing-archived-parent"),
            500,
            ThreadRunState::Completed,
            None,
        );

        // Pass siblings in scrambled/pagination order (`r_child_2` t=2000 before `r_child_1` t=3000)
        // to verify deterministic `updated_at_ms DESC, thread_id ASC` sibling sorting.
        let all = vec![
            &r_grandchild,
            &r_other,
            &r_great_grandchild,
            &r_child_2,
            &r_child_1,
            &r_root,
            &r_orphan,
        ];

        // 1. Expanded: 3 root families sorted by subtree latest activity: r-root (5000), r-other (4000), r-orphan (500).
        let families = build_sidebar_remote_host_families(&all, "ubuntu-lab", &BTreeSet::new());
        assert_eq!(families.len(), 3);
        assert_eq!(families[0].root.remote.thread_id, "r-root");
        assert_eq!(families[0].latest_activity_ms, 5_000);
        assert_eq!(families[0].root.child_count, 2);
        assert_eq!(families[0].root.descendant_count, 4);
        assert_eq!(families[0].root.completed_descendant_count, 2);
        assert!(!families[0].root.collapsed);

        let desc_summary: Vec<(&str, usize, bool, Vec<bool>)> = families[0]
            .descendants
            .iter()
            .map(|n| {
                (
                    n.remote.thread_id.as_str(),
                    n.depth,
                    n.is_last_sibling,
                    n.ancestor_continuations.clone(),
                )
            })
            .collect();
        assert_eq!(
            desc_summary,
            vec![
                ("r-child-1", 1, false, vec![]),
                ("r-grandchild", 2, true, vec![true]),
                ("r-great-grandchild", 3, true, vec![true, false]),
                ("r-child-2", 1, true, vec![]),
            ]
        );
        assert_eq!(families[1].root.remote.thread_id, "r-other");
        assert!(families[1].descendants.is_empty());
        // Orphan whose parent is absent remains visible as a depth-0 root rather than disappearing.
        assert_eq!(families[2].root.remote.thread_id, "r-orphan");
        assert_eq!(families[2].root.depth, 0);

        // 2. Collapsing a mid-level remote child hides only its subtree while sibling stays visible.
        let mut collapsed = BTreeSet::new();
        collapsed.insert(remote_parent_collapse_key("ubuntu-lab", "r-child-1"));
        let mid_collapsed = build_sidebar_remote_host_families(&all, "ubuntu-lab", &collapsed);
        let mid_ids: Vec<&str> = mid_collapsed[0]
            .descendants
            .iter()
            .map(|n| n.remote.thread_id.as_str())
            .collect();
        assert_eq!(mid_ids, vec!["r-child-1", "r-child-2"]);
        assert!(mid_collapsed[0].descendants[0].collapsed);
        assert_eq!(mid_collapsed[0].descendants[0].descendant_count, 2);
        assert_eq!(mid_collapsed[0].root.descendant_count, 4);

        // 3. Collapsing the remote root hides all descendants while preserving accurate counts.
        collapsed.insert(remote_parent_collapse_key("ubuntu-lab", "r-root"));
        let root_collapsed = build_sidebar_remote_host_families(&all, "ubuntu-lab", &collapsed);
        assert!(root_collapsed[0].root.collapsed);
        assert!(root_collapsed[0].descendants.is_empty());
        assert_eq!(root_collapsed[0].root.descendant_count, 4);
        assert_eq!(root_collapsed[0].latest_activity_ms, 5_000);

        // 4. Verify production code renders remote tree families (never flat).
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(prod_src.contains("build_sidebar_remote_host_families_with_detached("));
        assert!(prod_src.contains("render_remote_host_family("));
        assert!(prod_src.contains("render_remote_child_row("));
        assert!(!prod_src.contains("fn render_remote_thread_row("));
    }

    #[test]
    fn wo_002_rail_remote_family_resolves_parent_and_children_for_active_remote_thread() {
        use workbench_core::model::{RemoteHostSidebarState, TranscriptPage};
        use workbench_core::peer::RemoteThreadSummary;

        let mut store = WorkbenchStore::empty_state();
        assert!(build_rail_remote_family(&store).is_empty());

        let root = RemoteThreadSummary {
            host_id: "ubuntu-lab".into(),
            shared_workspace_id: "sws-demo".into(),
            thread_id: "r-root".into(),
            title: "远端主会话".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 1000,
            total_transcript_items: 2,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let child1 = RemoteThreadSummary {
            thread_id: "r-child-1".into(),
            title: "远端子会话 1".into(),
            parent_thread_id: Some("r-root".into()),
            updated_at_ms: 1100,
            ..root.clone()
        };
        let child2 = RemoteThreadSummary {
            thread_id: "r-child-2".into(),
            title: "远端子会话 2".into(),
            parent_thread_id: Some("r-root".into()),
            updated_at_ms: 1200,
            ..root.clone()
        };
        store.remote_host_states.insert(
            "ubuntu-lab".into(),
            RemoteHostSidebarState {
                threads: vec![root.clone(), child1.clone(), child2.clone()],
                ..Default::default()
            },
        );

        let empty_page = |tid: &str| TranscriptPage {
            thread_id: tid.to_string(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        };

        // Opening child1 -> rail resolves [r-root, r-child-2 (t=1200), r-child-1 (t=1100)]
        // in deterministic `updated_at_ms DESC` sibling order matching the sidebar tree.
        store.apply_remote_thread_opened(
            "ubuntu-lab".into(),
            child1.clone(),
            empty_page("r-child-1"),
            1,
        );
        let ids: Vec<&str> = build_rail_remote_family(&store)
            .into_iter()
            .map(|t| t.thread_id.as_str())
            .collect();
        assert_eq!(ids, vec!["r-root", "r-child-2", "r-child-1"]);

        // Opening root -> rail resolves the same family [r-root, r-child-2, r-child-1].
        store.apply_remote_thread_opened(
            "ubuntu-lab".into(),
            root.clone(),
            empty_page("r-root"),
            2,
        );
        let ids_root: Vec<&str> = build_rail_remote_family(&store)
            .into_iter()
            .map(|t| t.thread_id.as_str())
            .collect();
        assert_eq!(ids_root, vec!["r-root", "r-child-2", "r-child-1"]);

        // If host threads aren't cached yet, rail still returns the active remote thread itself.
        store.remote_host_states.clear();
        let ids_fallback: Vec<&str> = build_rail_remote_family(&store)
            .into_iter()
            .map(|t| t.thread_id.as_str())
            .collect();
        assert_eq!(ids_fallback, vec!["r-root"]);
    }

    #[test]
    fn wo_015_host_tabs_strict_order_hidden_without_peers_and_removed_fallback() {
        use workbench_core::model::RemoteHostSidebarState;
        use workbench_core::peer::PairedPeerRecord;

        let mut store = WorkbenchStore::empty_state();
        // 1. No paired peers -> top host tab bar is completely hidden, and any remote/all filter
        // falls back cleanly to Local.
        assert!(build_sidebar_host_tabs(&store, &SidebarHostFilter::Local).is_empty());
        assert_eq!(
            resolve_sidebar_host_filter(&SidebarHostFilter::All, &store.paired_peers),
            SidebarHostFilter::Local
        );
        assert_eq!(
            resolve_sidebar_host_filter(
                &SidebarHostFilter::Remote("chaos".into()),
                &store.paired_peers
            ),
            SidebarHostFilter::Local
        );

        let make_peer = |id: &str, name: &str, revoked: bool| PairedPeerRecord {
            host_id: id.into(),
            display_name: name.into(),
            cert_sha256: "a".repeat(64),
            endpoints: vec!["100.64.0.10:7443".into()],
            relay_url: None,
            paired_at_ms: 1000,
            revoked,
            updated_at_ms: 1000,
        };
        store.paired_peers = vec![
            make_peer("host-chaos", "Chaos", false),
            make_peer("host-eva", "EVA", false),
            make_peer("host-mac", "Mac-Mini", true),
        ];
        store.remote_host_states.insert(
            "host-chaos".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Online,
                active_transport: Some(PeerTransportKind::TailscaleDirect),
                ..Default::default()
            },
        );
        store.remote_host_states.insert(
            "host-eva".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Offline,
                ..Default::default()
            },
        );

        // 2. Strict tab ordering: 本机 -> 远程1 -> 远程2 -> 远程3 -> 全部
        let tabs = build_sidebar_host_tabs(&store, &SidebarHostFilter::Remote("host-eva".into()));
        let labels: Vec<&str> = tabs.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, vec!["本机", "Chaos", "EVA", "Mac-Mini", "全部"]);
        assert_eq!(tabs[0].filter, SidebarHostFilter::Local);
        assert_eq!(tabs[1].filter, SidebarHostFilter::Remote("host-chaos".into()));
        assert_eq!(tabs[2].filter, SidebarHostFilter::Remote("host-eva".into()));
        assert_eq!(tabs[3].filter, SidebarHostFilter::Remote("host-mac".into()));
        assert_eq!(tabs[4].filter, SidebarHostFilter::All);

        assert!(!tabs[0].selected);
        assert!(!tabs[1].selected);
        assert!(tabs[2].selected);
        assert!(!tabs[3].selected);
        assert!(!tabs[4].selected);
        assert_eq!(tabs[1].peer_status, Some(PeerConnectionStatus::Online));
        assert_eq!(tabs[2].peer_status, Some(PeerConnectionStatus::Offline));
        assert!(tabs[3].revoked);
        assert!(tabs[0].color_index.is_none());
        assert!(tabs[4].color_index.is_none());
        assert!(tabs[1].color_index.is_some());
        assert!(tabs[2].color_index.is_some());

        // 3. Removing the selected remote host reconciles filter back to Local.
        store.paired_peers.retain(|p| p.host_id != "host-eva");
        assert_eq!(
            resolve_sidebar_host_filter(
                &SidebarHostFilter::Remote("host-eva".into()),
                &store.paired_peers
            ),
            SidebarHostFilter::Local
        );
        let tabs_after =
            build_sidebar_host_tabs(&store, &SidebarHostFilter::Remote("host-eva".into()));
        assert_eq!(
            tabs_after.iter().map(|t| t.label.as_str()).collect::<Vec<_>>(),
            vec!["本机", "Chaos", "Mac-Mini", "全部"]
        );
        assert!(tabs_after[0].selected);
    }

    #[test]
    fn wo_015_remote_host_palette_is_stable_collision_free_and_theme_aware() {
        use workbench_core::peer::PairedPeerRecord;

        // Same host_id always maps to the exact same base palette slot.
        let base_a = remote_host_color_index("host-chaos-01");
        assert_eq!(base_a, remote_host_color_index("host-chaos-01"));
        assert!(base_a < REMOTE_HOST_PALETTE_LEN);

        // Up to REMOTE_HOST_PALETTE_LEN paired peers are guaranteed distinct color slots even when
        // two host IDs share the same raw hash bucket.
        let mut peers: Vec<PairedPeerRecord> = (0..REMOTE_HOST_PALETTE_LEN)
            .map(|i| PairedPeerRecord {
                host_id: format!("peer-node-{i}"),
                display_name: format!("Remote-{i}"),
                cert_sha256: "b".repeat(64),
                endpoints: vec![],
                relay_url: None,
                paired_at_ms: 1000 + i as i64,
                revoked: false,
                updated_at_ms: 1000 + i as i64,
            })
            .collect();

        let slots: BTreeSet<usize> = peers
            .iter()
            .map(|p| remote_host_color_index_for_peers(&p.host_id, &peers))
            .collect();
        assert_eq!(
            slots.len(),
            REMOTE_HOST_PALETTE_LEN,
            "all {REMOTE_HOST_PALETTE_LEN} remote hosts must receive distinct accent slots"
        );

        // Force a raw hash collision between the first two peers to verify linear probing avoids it.
        let target_bucket = remote_host_color_index("alpha-host");
        let colliding_id = (0..200)
            .map(|i| format!("beta-host-{i}"))
            .find(|cand| remote_host_color_index(cand) == target_bucket)
            .expect("should find a colliding host_id within 200 candidates");
        peers[0].host_id = "alpha-host".into();
        peers[1].host_id = colliding_id.clone();
        let slot_0 = remote_host_color_index_for_peers("alpha-host", &peers);
        let slot_1 = remote_host_color_index_for_peers(&colliding_id, &peers);
        assert_ne!(slot_0, slot_1);

        // Dark and Light theme polarity colors must differ for contrast balance.
        let dark = remote_host_accent_color("alpha-host", &peers, ThemeMode::Dark);
        let light = remote_host_accent_color("alpha-host", &peers, ThemeMode::Light);
        assert_ne!(dark, light);
    }

    #[test]
    fn wo_015_unified_projection_isolates_local_single_remote_and_merges_all_with_parent_child_trees()
    {
        use workbench_core::model::RemoteHostSidebarState;
        use workbench_core::peer::{PairedPeerRecord, RemotePendingInteraction};

        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![
            WorkspaceProject::from_local_path("ws-1", r"/workspace/main"),
            WorkspaceProject::from_local_path("ws-empty", r"/workspace/empty"),
        ];

        // Local threads: 1 active parent + child, 1 recent idle root
        let mut local_active = make_thread("loc-active", None, None);
        local_active.state = ThreadRunState::Running {
            action_summary: "运行本机测试".into(),
        };
        local_active.updated_at_ms = 5_000;
        let mut local_child = make_thread("loc-child", Some("loc-active"), None);
        local_child.state = ThreadRunState::Completed;
        local_child.updated_at_ms = 5_100;
        let mut local_recent = make_thread("loc-recent", None, None);
        local_recent.state = ThreadRunState::Completed;
        local_recent.updated_at_ms = 3_000;
        store.threads = vec![local_active, local_child, local_recent];

        let make_peer = |id: &str, name: &str, revoked: bool| PairedPeerRecord {
            host_id: id.into(),
            display_name: name.into(),
            cert_sha256: "c".repeat(64),
            endpoints: vec!["100.64.0.20:7443".into()],
            relay_url: None,
            paired_at_ms: 1000,
            revoked,
            updated_at_ms: 1000,
        };
        store.paired_peers = vec![
            make_peer("chaos", "Chaos", false),
            make_peer("eva", "EVA", false),
            make_peer("revoked-host", "OldBox", true),
        ];

        let make_remote = |host: &str,
                           id: &str,
                           parent: Option<&str>,
                           state: ThreadRunState,
                           updated_at_ms: i64| RemoteThreadSummary {
            host_id: host.into(),
            shared_workspace_id: format!("sws-{host}"),
            thread_id: id.into(),
            title: format!("{host} {id}"),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state,
            updated_label: "刚刚".into(),
            updated_at_ms,
            total_transcript_items: 4,
            parent_thread_id: parent.map(str::to_string),
            delegation_request_id: parent.map(|p| format!("dlg-{p}-{id}")),
            delegation_phase: None,
            pending_interaction_count: 0,
        };

        // Chaos has: 1 active parent + child, and 1 recent 2-level parent -> child family
        store.remote_host_states.insert(
            "chaos".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Online,
                active_transport: Some(PeerTransportKind::TailscaleDirect),
                threads: vec![
                    make_remote(
                        "chaos",
                        "c-active-root",
                        None,
                        ThreadRunState::Running {
                            action_summary: "远端构建".into(),
                        },
                        6_000,
                    ),
                    make_remote(
                        "chaos",
                        "c-active-child",
                        Some("c-active-root"),
                        ThreadRunState::Completed,
                        6_100,
                    ),
                    make_remote(
                        "chaos",
                        "c-recent-root",
                        None,
                        ThreadRunState::Completed,
                        2_000,
                    ),
                    make_remote(
                        "chaos",
                        "c-recent-child",
                        Some("c-recent-root"),
                        ThreadRunState::Completed,
                        4_000,
                    ),
                ],
                ..Default::default()
            },
        );

        // EVA has: 1 unloaded pending interaction + 1 recent thread
        store.remote_host_states.insert(
            "eva".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Online,
                active_transport: Some(PeerTransportKind::Relay),
                threads: vec![make_remote(
                    "eva",
                    "e-recent",
                    None,
                    ThreadRunState::Idle,
                    2_500,
                )],
                pending_interactions: vec![RemotePendingInteraction {
                    host_id: "eva".into(),
                    shared_workspace_id: "sws-eva".into(),
                    thread_id: "e-pending".into(),
                    thread_title: "审批 EVA 部署".into(),
                    harness: HarnessKind::Agy,
                    interaction_id: "eva-int-1".into(),
                    kind: PendingInteractionKind::Approval,
                    summary: "运行 deploy.sh".into(),
                    updated_at_ms: 9_000,
                }],
                ..Default::default()
            },
        );

        // Revoked host must never leak into any view.
        store.remote_host_states.insert(
            "revoked-host".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Revoked,
                threads: vec![make_remote(
                    "revoked-host",
                    "rev-1",
                    None,
                    ThreadRunState::Completed,
                    9_999,
                )],
                ..Default::default()
            },
        );

        // 1. Local view: strictly local workspaces (both non-empty & 0-thread empty), zero remote items.
        let empty_set = BTreeSet::new();
        let local_proj = build_sidebar_projection(
            &store,
            &empty_set,
            &SidebarHostFilter::Local,
            &empty_set,
            &empty_set,
            &empty_set,
        );
        assert_eq!(local_proj.effective_filter, SidebarHostFilter::Local);
        assert!(local_proj.pinned_entries.is_empty());
        assert_eq!(local_proj.workspaces.len(), 2);
        match &local_proj.workspaces[0] {
            SidebarWorkspaceSection::Local(ws) => {
                assert_eq!(ws.workspace.id, "ws-1");
                assert_eq!(ws.total_thread_count, 3);
                let root_ids: Vec<&str> = ws
                    .families
                    .iter()
                    .map(|f| f.family.root.thread.id.as_str())
                    .collect();
                assert_eq!(root_ids, vec!["loc-active", "loc-recent"]);
                assert_eq!(ws.families[0].activity, Some(ActiveSessionBadge::Running));
                assert_eq!(ws.families[0].family.descendants.len(), 1);
                assert_eq!(ws.families[1].activity, None);
            }
            other => panic!("expected local workspace 0, got {other:?}"),
        }
        match &local_proj.workspaces[1] {
            SidebarWorkspaceSection::Local(ws) => {
                assert_eq!(ws.workspace.id, "ws-empty");
                assert_eq!(ws.total_thread_count, 0);
                assert!(ws.families.is_empty());
            }
            other => panic!("expected empty local workspace 1, got {other:?}"),
        }

        // 2. Single remote host view (Chaos): only Chaos shared workspace with multi-level parent-child trees,
        // zero local workspaces, zero EVA threads, zero revoked hosts.
        let chaos_proj = build_sidebar_projection(
            &store,
            &empty_set,
            &SidebarHostFilter::Remote("chaos".into()),
            &empty_set,
            &empty_set,
            &empty_set,
        );
        assert_eq!(
            chaos_proj.effective_filter,
            SidebarHostFilter::Remote("chaos".into())
        );
        assert_eq!(chaos_proj.workspaces.len(), 1);
        match &chaos_proj.workspaces[0] {
            SidebarWorkspaceSection::Remote(rem) => {
                assert_eq!(rem.host_id, "chaos");
                assert_eq!(rem.shared_workspace_id, "sws-chaos");
                assert_eq!(rem.families.len(), 2);
                assert_eq!(rem.families[0].family.root.remote.thread_id, "c-active-root");
                assert_eq!(rem.families[0].activity, Some(ActiveSessionBadge::Running));
                assert_eq!(rem.families[0].family.descendants.len(), 1);
                assert_eq!(rem.families[1].family.root.remote.thread_id, "c-recent-root");
                assert_eq!(rem.families[1].activity, None);
                assert_eq!(rem.families[1].family.descendants.len(), 1);
                assert_eq!(rem.families[1].family.latest_activity_ms, 4_000);
            }
            other => panic!("expected Chaos remote workspace, got {other:?}"),
        }

        // Independent collapse on remote parent works cleanly inside unified workspace view.
        let mut collapsed = BTreeSet::new();
        collapsed.insert(remote_parent_collapse_key("chaos", "c-recent-root"));
        let chaos_collapsed = build_sidebar_projection(
            &store,
            &collapsed,
            &SidebarHostFilter::Remote("chaos".into()),
            &empty_set,
            &empty_set,
            &empty_set,
        );
        match &chaos_collapsed.workspaces[0] {
            SidebarWorkspaceSection::Remote(rem) => {
                assert!(rem.families[1].family.root.collapsed);
                assert!(rem.families[1].family.descendants.is_empty());
                assert_eq!(rem.families[1].family.root.descendant_count, 1);
            }
            other => panic!("expected collapsed Chaos remote workspace, got {other:?}"),
        }

        // 3. All view: surfaces local workspaces + non-revoked remote shared workspaces (EVA + Chaos), never revoked.
        let all_proj = build_sidebar_projection(
            &store,
            &empty_set,
            &SidebarHostFilter::All,
            &empty_set,
            &empty_set,
            &empty_set,
        );
        assert_eq!(all_proj.effective_filter, SidebarHostFilter::All);
        assert_eq!(all_proj.workspaces.len(), 4);
        let ws_labels: Vec<(&str, &str)> = all_proj
            .workspaces
            .iter()
            .map(|ws| match ws {
                SidebarWorkspaceSection::Local(l) => ("local", l.workspace.id.as_str()),
                SidebarWorkspaceSection::Remote(r) => (r.host_id, r.shared_workspace_id.as_str()),
            })
            .collect();
        // Local workspaces first (ws-1, ws-empty), then remote shared workspaces sorted by latest_activity_ms DESC (EVA 9000 > Chaos 6100).
        assert_eq!(
            ws_labels,
            vec![
                ("local", "ws-1"),
                ("local", "ws-empty"),
                ("eva", "sws-eva"),
                ("chaos", "sws-chaos"),
            ]
        );
        match &all_proj.workspaces[2] {
            SidebarWorkspaceSection::Remote(eva_ws) => {
                assert_eq!(eva_ws.pending_unloaded.len(), 1);
                assert_eq!(eva_ws.pending_unloaded[0].thread_id, "e-pending");
                assert_eq!(eva_ws.families.len(), 1);
                assert_eq!(eva_ws.families[0].family.root.remote.thread_id, "e-recent");
            }
            other => panic!("expected EVA workspace, got {other:?}"),
        }

        // 4. Verify production code preserves 015 top host tabs and removes legacy split sections.
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(prod_src.contains("render_sidebar_host_tabs("));
        assert!(prod_src.contains("build_sidebar_projection_with_unread("));
        assert!(prod_src.contains("render_remote_host_chip("));
        assert!(!prod_src.contains("fn render_remote_host_group("));
    }

    #[test]
    fn wo_018_all_added_workspaces_including_empty_stay_visible_and_no_active_recent_split() {
        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![
            WorkspaceProject::from_local_path("ws-active", r"/workspace/active-app"),
            WorkspaceProject::from_local_path("ws-empty-1", r"/workspace/brand-new-empty"),
            WorkspaceProject::from_local_path("ws-empty-2", r"/workspace/another-empty"),
        ];
        let mut t1 = make_thread("thr-1", None, None);
        t1.workspace_id = "ws-active".into();
        t1.state = ThreadRunState::Running {
            action_summary: "编译中".into(),
        };
        let mut t2 = make_thread("thr-2", None, None);
        t2.workspace_id = "ws-active".into();
        t2.state = ThreadRunState::Completed;
        store.threads = vec![t1, t2];

        let empty = BTreeSet::new();
        // 1. In-memory mode: all 3 workspaces (including both 0-thread empty workspaces) are visible.
        let proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &empty,
        );
        let ids: Vec<(&str, usize)> = proj
            .workspaces
            .iter()
            .map(|w| match w {
                SidebarWorkspaceSection::Local(l) => (l.workspace.id.as_str(), l.total_thread_count),
                SidebarWorkspaceSection::Remote(_) => panic!("unexpected remote"),
            })
            .collect();
        assert_eq!(ids, vec![("ws-active", 2), ("ws-empty-1", 0), ("ws-empty-2", 0)]);

        // 2. SQLite persistence mode (`sqlite_search_result_ids = Some(...)` with empty query):
        // empty workspaces still stay visible.
        store.sqlite_search_result_ids = Some(vec!["thr-1".into(), "thr-2".into()]);
        let sqlite_proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &empty,
        );
        assert_eq!(sqlite_proj.workspaces.len(), 3);

        // 3. Hiding a workspace removes it from sidebar without mutating store; unhiding restores it.
        let mut hidden = BTreeSet::new();
        hidden.insert("ws-empty-2".to_string());
        let after_hide = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &hidden,
        );
        assert_eq!(after_hide.workspaces.len(), 2);
        assert!(after_hide.workspaces.iter().all(|w| match w {
            SidebarWorkspaceSection::Local(l) => l.workspace.id != "ws-empty-2",
            SidebarWorkspaceSection::Remote(_) => true,
        }));

        // 4. Verify production UI invariants: no redundant「进行中」/「最近」split, prominent CTA & add-workspace entry,
        //    and every `svg()` call sets explicit `.text_color(`.
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(!prod_src.contains("进行中"));
        assert!(!prod_src.contains(".child(\"最近\")"));
        assert!(prod_src.contains("sidebar-new-thread-cta"));
        assert!(prod_src.contains(".bg(theme.brand)"));
        assert!(prod_src.contains("theme.brand_fg"));
        assert!(prod_src.contains("btn-sidebar-add-workspace"));
        assert!(prod_src.contains("btn-ctx-pin-thread"));
        assert!(prod_src.contains("btn-ctx-detach-thread"));
        assert!(prod_src.contains("btn-ws-ctx-remove-workspace"));

        // Verify every `svg()` block in sidebar/mod.rs production code explicitly sets `.text_color(`.
        let mut search_from = 0usize;
        let mut svg_count = 0usize;
        while let Some(rel) = prod_src[search_from..].find("svg()") {
            let start = search_from + rel;
            let rest = &prod_src[start + 5..];
            let next_boundary = rest
                .find("svg()")
                .into_iter()
                .chain(rest.find("div()"))
                .min()
                .unwrap_or(rest.len())
                .min(600);
            let mut end = (start + 5 + next_boundary).min(prod_src.len());
            while end < prod_src.len() && !prod_src.is_char_boundary(end) {
                end += 1;
            }
            let window = &prod_src[start..end];
            assert!(
                window.contains(".text_color("),
                "svg() near byte {start} must explicitly set `.text_color(...)`: {window}"
            );
            svg_count += 1;
            search_from = start + 5;
        }
        assert!(svg_count >= 15, "expected to verify all sidebar svg() icons");
    }

    #[test]
    fn wo_018_pinned_local_and_remote_threads_surface_in_pinned_section_without_duplication() {
        use workbench_core::model::RemoteHostSidebarState;
        use workbench_core::peer::{PairedPeerRecord, RemotePendingInteraction};

        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![
            WorkspaceProject::from_local_path("ws-1", r"/workspace/one"),
            WorkspaceProject::from_local_path("ws-2", r"/workspace/two"),
        ];
        let mut p1 = make_thread("loc-p1", None, None);
        p1.workspace_id = "ws-1".into();
        p1.updated_at_ms = 5_000;
        let mut c1 = make_thread("loc-c1", Some("loc-p1"), Some(DelegationPhase::Accepted));
        c1.workspace_id = "ws-1".into();
        c1.updated_at_ms = 5_100;
        let mut p2 = make_thread("loc-p2", None, None);
        p2.workspace_id = "ws-2".into();
        p2.updated_at_ms = 4_000;
        let mut c2a = make_thread("loc-c2a", Some("loc-p2"), Some(DelegationPhase::Accepted));
        c2a.workspace_id = "ws-2".into();
        c2a.updated_at_ms = 4_200;
        let mut c2b = make_thread("loc-c2b", Some("loc-p2"), Some(DelegationPhase::Succeeded));
        c2b.workspace_id = "ws-2".into();
        c2b.updated_at_ms = 4_100;
        store.threads = vec![p1, c1, p2, c2a, c2b];

        store.paired_peers = vec![PairedPeerRecord {
            host_id: "chaos".into(),
            display_name: "Chaos".into(),
            cert_sha256: "d".repeat(64),
            endpoints: vec!["100.64.0.30:7443".into()],
            relay_url: None,
            paired_at_ms: 1000,
            revoked: false,
            updated_at_ms: 1000,
        }];
        store.remote_host_states.insert(
            "chaos".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Online,
                active_transport: Some(PeerTransportKind::Direct),
                threads: vec![
                    RemoteThreadSummary {
                        host_id: "chaos".into(),
                        shared_workspace_id: "sws-api".into(),
                        thread_id: "r-1".into(),
                        title: "Remote Pinned".into(),
                        harness: HarnessKind::Codex,
                        model_id: None,
                        thinking_level: None,
                        state: ThreadRunState::Completed,
                        updated_label: "刚刚".into(),
                        updated_at_ms: 6_000,
                        total_transcript_items: 3,
                        parent_thread_id: None,
                        delegation_request_id: None,
                        delegation_phase: None,
                        pending_interaction_count: 0,
                    },
                    RemoteThreadSummary {
                        host_id: "chaos".into(),
                        shared_workspace_id: "sws-api".into(),
                        thread_id: "r-2".into(),
                        title: "Remote Normal".into(),
                        harness: HarnessKind::Pi,
                        model_id: None,
                        thinking_level: None,
                        state: ThreadRunState::Idle,
                        updated_label: "刚刚".into(),
                        updated_at_ms: 3_000,
                        total_transcript_items: 2,
                        parent_thread_id: None,
                        delegation_request_id: None,
                        delegation_phase: None,
                        pending_interaction_count: 0,
                    },
                ],
                pending_interactions: vec![RemotePendingInteraction {
                    host_id: "chaos".into(),
                    shared_workspace_id: "sws-api".into(),
                    thread_id: "r-pend".into(),
                    thread_title: "Remote Pending Pinned".into(),
                    harness: HarnessKind::Agy,
                    interaction_id: "int-r-1".into(),
                    kind: PendingInteractionKind::Approval,
                    summary: "Approve".into(),
                    updated_at_ms: 7_000,
                }],
                ..Default::default()
            },
        );

        let empty = BTreeSet::new();
        // Pin: local parent `loc-p1` (moves whole ws-1 family), local child `loc-c2a` (moves only child),
        // remote thread `r-1`, and unloaded remote pending `r-pend`.
        let mut pinned = BTreeSet::new();
        pinned.insert(local_thread_pref_key("loc-p1"));
        pinned.insert(local_thread_pref_key("loc-c2a"));
        pinned.insert(remote_thread_pref_key("chaos", "r-1"));
        pinned.insert(remote_thread_pref_key("chaos", "r-pend"));

        // 1. All view: 4 pinned entries sorted by latest_activity_ms DESC, zero duplicates in workspaces!
        let all_proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::All,
            &pinned,
            &empty,
            &empty,
        );
        let pinned_ids: Vec<&str> = all_proj
            .pinned_entries
            .iter()
            .map(|e| match e {
                SidebarPinnedEntry::Local(l) => l.family.root.thread.id.as_str(),
                SidebarPinnedEntry::Remote(r) => r.family.root.remote.thread_id.as_str(),
                SidebarPinnedEntry::RemotePending(p) => p.thread_id.as_str(),
            })
            .collect();
        assert_eq!(pinned_ids, vec!["r-pend", "r-1", "loc-p1", "loc-c2a"]);

        // Pinned `loc-p1` retains its child `loc-c1` inside Pinned.
        match &all_proj.pinned_entries[2] {
            SidebarPinnedEntry::Local(l) => {
                assert_eq!(l.family.descendants.len(), 1);
                assert_eq!(l.family.descendants[0].thread.id, "loc-c1");
            }
            other => panic!("expected pinned loc-p1 family, got {other:?}"),
        }

        // Workspace ws-1 stays visible (never vanishes!) with 0 remaining families and pinned_thread_count=2.
        match &all_proj.workspaces[0] {
            SidebarWorkspaceSection::Local(ws1) => {
                assert_eq!(ws1.workspace.id, "ws-1");
                assert!(ws1.families.is_empty());
                assert_eq!(ws1.total_thread_count, 2);
                assert_eq!(ws1.pinned_thread_count, 2);
            }
            other => panic!("expected ws-1, got {other:?}"),
        }

        // Workspace ws-2 keeps `loc-p2` -> [`loc-c2b`] without duplicating pinned `loc-c2a`.
        match &all_proj.workspaces[1] {
            SidebarWorkspaceSection::Local(ws2) => {
                assert_eq!(ws2.workspace.id, "ws-2");
                assert_eq!(ws2.families.len(), 1);
                assert_eq!(ws2.families[0].family.root.thread.id, "loc-p2");
                assert_eq!(ws2.families[0].family.descendants.len(), 1);
                assert_eq!(ws2.families[0].family.descendants[0].thread.id, "loc-c2b");
                assert_eq!(ws2.total_thread_count, 3);
                assert_eq!(ws2.pinned_thread_count, 1);
            }
            other => panic!("expected ws-2, got {other:?}"),
        }

        // Remote workspace `sws-api` keeps only unpinned `r-2` and zero pending_unloaded duplicates.
        match &all_proj.workspaces[2] {
            SidebarWorkspaceSection::Remote(rem) => {
                assert_eq!(rem.shared_workspace_id, "sws-api");
                assert!(rem.pending_unloaded.is_empty());
                assert_eq!(rem.families.len(), 1);
                assert_eq!(rem.families[0].family.root.remote.thread_id, "r-2");
                assert_eq!(rem.total_thread_count, 3);
                assert_eq!(rem.pinned_thread_count, 2);
            }
            other => panic!("expected sws-api, got {other:?}"),
        }

        // 2. Local tab only surfaces local pinned entries (`loc-p1`, `loc-c2a`), never remote ones.
        let local_proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &pinned,
            &empty,
            &empty,
        );
        assert_eq!(local_proj.pinned_entries.len(), 2);
        assert!(local_proj
            .pinned_entries
            .iter()
            .all(|e| matches!(e, SidebarPinnedEntry::Local(_))));
    }

    #[test]
    fn wo_018_detach_and_reattach_local_and_remote_children_preserve_audit_fields() {
        use workbench_core::model::{RemoteHostSidebarState, TranscriptPage};
        use workbench_core::peer::PairedPeerRecord;

        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![WorkspaceProject::from_local_path("ws-1", r"/workspace/tree")];

        // Local hierarchy: parent -> child1 -> grand1, and parent -> child2
        let mut parent = make_thread("loc-p", None, None);
        parent.updated_at_ms = 1_000;
        let mut child1 = make_thread("loc-c1", Some("loc-p"), Some(DelegationPhase::Accepted));
        child1.updated_at_ms = 3_000;
        let mut grand1 = make_thread("loc-g1", Some("loc-c1"), Some(DelegationPhase::Succeeded));
        grand1.updated_at_ms = 3_500;
        let mut child2 = make_thread("loc-c2", Some("loc-p"), Some(DelegationPhase::Succeeded));
        child2.updated_at_ms = 2_000;
        store.threads = vec![parent, child1, grand1, child2];

        // Remote hierarchy on `chaos`: r-p -> r-c1 -> r-g1
        store.paired_peers = vec![PairedPeerRecord {
            host_id: "chaos".into(),
            display_name: "Chaos".into(),
            cert_sha256: "e".repeat(64),
            endpoints: vec!["100.64.0.40:7443".into()],
            relay_url: None,
            paired_at_ms: 1000,
            revoked: false,
            updated_at_ms: 1000,
        }];
        let r_p = RemoteThreadSummary {
            host_id: "chaos".into(),
            shared_workspace_id: "sws-tree".into(),
            thread_id: "r-p".into(),
            title: "Remote Parent".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 1_000,
            total_transcript_items: 4,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let r_c1 = RemoteThreadSummary {
            thread_id: "r-c1".into(),
            title: "Remote Child 1".into(),
            parent_thread_id: Some("r-p".into()),
            delegation_request_id: Some("dlg-r-c1".into()),
            delegation_phase: Some(DelegationPhase::Accepted),
            updated_at_ms: 4_000,
            ..r_p.clone()
        };
        let r_g1 = RemoteThreadSummary {
            thread_id: "r-g1".into(),
            title: "Remote Grand 1".into(),
            parent_thread_id: Some("r-c1".into()),
            delegation_request_id: Some("dlg-r-g1".into()),
            delegation_phase: Some(DelegationPhase::Succeeded),
            updated_at_ms: 4_500,
            ..r_p.clone()
        };
        store.remote_host_states.insert(
            "chaos".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Online,
                active_transport: Some(PeerTransportKind::Direct),
                threads: vec![r_p.clone(), r_c1.clone(), r_g1.clone()],
                ..Default::default()
            },
        );

        let empty = BTreeSet::new();

        // 1. Before detach: local has 1 root (`loc-p`, 3 descendants); remote has 1 root (`r-p`, 2 descendants).
        let before = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::All,
            &empty,
            &empty,
            &empty,
        );
        let SidebarWorkspaceSection::Local(ws_b) = &before.workspaces[0] else {
            panic!("expected local ws");
        };
        assert_eq!(ws_b.families.len(), 1);
        assert_eq!(ws_b.families[0].family.root.descendant_count, 3);
        let SidebarWorkspaceSection::Remote(rem_b) = &before.workspaces[1] else {
            panic!("expected remote ws");
        };
        assert_eq!(rem_b.families.len(), 1);
        assert_eq!(rem_b.families[0].family.root.descendant_count, 2);

        // 2. Detach both `loc-c1` and `remote:chaos:r-c1`, AND pin `loc-p`:
        //    - `loc-c1` becomes a depth-0 root in `ws-1` taking `loc-g1` at depth 1 (NOT pulled into pinned `loc-p`!).
        //    - `loc-p` moves to Pinned with only `loc-c2` beneath it (descendant_count=1).
        //    - `r-c1` becomes a depth-0 root in `sws-tree` taking `r-g1` at depth 1, while `r-p` becomes a leaf!
        let mut detached = BTreeSet::new();
        detached.insert(local_thread_pref_key("loc-c1"));
        detached.insert(remote_thread_pref_key("chaos", "r-c1"));
        let mut pinned = BTreeSet::new();
        pinned.insert(local_thread_pref_key("loc-p"));

        let after_detach = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::All,
            &pinned,
            &detached,
            &empty,
        );
        assert_eq!(after_detach.pinned_entries.len(), 1);
        match &after_detach.pinned_entries[0] {
            SidebarPinnedEntry::Local(p) => {
                assert_eq!(p.family.root.thread.id, "loc-p");
                assert_eq!(p.family.root.child_count, 1);
                assert_eq!(p.family.root.descendant_count, 1);
                assert_eq!(p.family.descendants[0].thread.id, "loc-c2");
            }
            other => panic!("expected pinned loc-p, got {other:?}"),
        }
        let SidebarWorkspaceSection::Local(ws_d) = &after_detach.workspaces[0] else {
            panic!("expected local ws");
        };
        assert_eq!(ws_d.families.len(), 1);
        assert_eq!(ws_d.families[0].family.root.thread.id, "loc-c1");
        assert_eq!(ws_d.families[0].family.root.depth, 0);
        assert_eq!(ws_d.families[0].family.descendants.len(), 1);
        assert_eq!(ws_d.families[0].family.descendants[0].thread.id, "loc-g1");
        assert_eq!(ws_d.families[0].family.descendants[0].depth, 1);

        let SidebarWorkspaceSection::Remote(rem_d) = &after_detach.workspaces[1] else {
            panic!("expected remote ws");
        };
        assert_eq!(rem_d.families.len(), 2);
        // `r-c1` (grandchild t=4500) sorts ahead of `r-p` (t=1000)
        assert_eq!(rem_d.families[0].family.root.remote.thread_id, "r-c1");
        assert_eq!(rem_d.families[0].family.root.depth, 0);
        assert_eq!(rem_d.families[0].family.descendants.len(), 1);
        assert_eq!(
            rem_d.families[0].family.descendants[0].remote.thread_id,
            "r-g1"
        );
        assert_eq!(rem_d.families[1].family.root.remote.thread_id, "r-p");
        assert_eq!(rem_d.families[1].family.root.child_count, 0);
        assert!(rem_d.families[1].family.descendants.is_empty());

        // Rail also honors detached remote child (does not pull in detached parent `r-p`).
        store.apply_remote_thread_opened(
            "chaos".into(),
            r_c1.clone(),
            TranscriptPage {
                thread_id: "r-c1".into(),
                items: Vec::new(),
                earliest_seq: None,
                latest_seq: None,
                total_items: 0,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            },
            1,
        );
        let rail_detached: Vec<&str> = build_rail_remote_family_with_detached(&store, &detached)
            .into_iter()
            .map(|t| t.thread_id.as_str())
            .collect();
        assert_eq!(rail_detached, vec!["r-c1", "r-g1"]);

        // Underlying audit fields (`parent_thread_id` & `delegation_request_id`) are completely untouched!
        let local_c1_record = store.threads.iter().find(|t| t.id == "loc-c1").unwrap();
        assert_eq!(local_c1_record.parent_thread_id.as_deref(), Some("loc-p"));
        assert_eq!(
            local_c1_record.delegation_request_id.as_deref(),
            Some("dlg-loc-p-loc-c1")
        );
        let remote_c1_record = store.remote_host_states["chaos"]
            .threads
            .iter()
            .find(|t| t.thread_id == "r-c1")
            .unwrap();
        assert_eq!(remote_c1_record.parent_thread_id.as_deref(), Some("r-p"));
        assert_eq!(
            remote_c1_record.delegation_request_id.as_deref(),
            Some("dlg-r-c1")
        );

        // 3. Reattach both -> immediately nests back beneath original parents cleanly!
        detached.clear();
        let after_reattach = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::All,
            &empty,
            &detached,
            &empty,
        );
        let SidebarWorkspaceSection::Local(ws_r) = &after_reattach.workspaces[0] else {
            panic!("expected local ws");
        };
        assert_eq!(ws_r.families.len(), 1);
        assert_eq!(ws_r.families[0].family.root.thread.id, "loc-p");
        assert_eq!(ws_r.families[0].family.root.descendant_count, 3);
        let SidebarWorkspaceSection::Remote(rem_r) = &after_reattach.workspaces[1] else {
            panic!("expected remote ws");
        };
        assert_eq!(rem_r.families.len(), 1);
        assert_eq!(rem_r.families[0].family.root.remote.thread_id, "r-p");
        assert_eq!(rem_r.families[0].family.root.descendant_count, 2);
    }

    #[test]
    fn wo_018_r018_pinned_local_thread_beyond_page_one_survives_restart_and_search_reset() {
        use workbench_core::model::{ArchivedThreadRecord, InitialStoreSnapshot, ThreadSearchPage};

        let mut store = WorkbenchStore::empty_state();
        let ws1 = WorkspaceProject::from_local_path("ws-1", r"/workspace/alpha");
        let ws2 = WorkspaceProject::from_local_path("ws-2", r"/workspace/older-ws");

        // Page 0 contains only the latest 50 threads (all in ws-1); older pinned root `thr-old-55`
        // and its active child `thr-old-56` live in ws-2 outside page 0!
        let mut page0_threads = Vec::with_capacity(50);
        for i in 0..50 {
            let mut t = make_thread(&format!("thr-recent-{i:02}"), None, None);
            t.workspace_id = "ws-1".into();
            t.updated_at_ms = 200_000 - (i as i64) * 100;
            page0_threads.push(t);
        }

        let mut old_pinned = make_thread("thr-old-55", None, None);
        old_pinned.workspace_id = "ws-2".into();
        old_pinned.title = "老版本发布核查（已置顶）".into();
        old_pinned.updated_at_ms = 10_000;

        let mut old_pinned_child = make_thread(
            "thr-old-56",
            Some("thr-old-55"),
            Some(DelegationPhase::Succeeded),
        );
        old_pinned_child.workspace_id = "ws-2".into();
        old_pinned_child.title = "子代理日志汇总".into();
        old_pinned_child.updated_at_ms = 10_500;

        let mut archived_pinned = make_thread("thr-archived-99", None, None);
        archived_pinned.workspace_id = "ws-2".into();
        archived_pinned.updated_at_ms = 5_000;

        let mut pinned_pref_keys = BTreeSet::new();
        pinned_pref_keys.insert(local_thread_pref_key("thr-old-55"));
        pinned_pref_keys.insert(local_thread_pref_key("thr-archived-99"));

        let mut pinned_ids = BTreeSet::new();
        pinned_ids.insert("thr-old-55".to_string());
        pinned_ids.insert("thr-archived-99".to_string());
        store.set_pinned_sidebar_thread_ids(pinned_ids);
        store.apply_archived_threads_loaded(vec![ArchivedThreadRecord {
            thread: archived_pinned.clone(),
            workspace_name: "older-ws".into(),
            workspace_path: r"/workspace/older-ws".into(),
            archived_at_ms: 99_000,
            archived_label: "1 天前".into(),
            parent_title: None,
            archived_descendant_count: 0,
            hierarchy_depth: 0,
        }]);

        // 1. Cold-start snapshot loads page 0 (50/55 threads), missing `thr-old-55`.
        store.apply_initial_snapshot(InitialStoreSnapshot {
            projects: vec![ws1, ws2],
            threads_page: ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 50,
                total_matches: 55,
                has_more: true,
                threads: page0_threads.clone(),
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
            long_session_policy: Default::default(),
            long_session_enabled_threads: Vec::new(),
        });

        // 2. Hydration delivers `thr-old-55` + active child `thr-old-56` (and ignores archived `thr-archived-99`).
        store.apply_hydrated_pinned_threads(vec![
            old_pinned.clone(),
            old_pinned_child.clone(),
            archived_pinned,
        ]);

        let empty = BTreeSet::new();
        let proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &pinned_pref_keys,
            &empty,
            &empty,
        );
        assert_eq!(proj.pinned_entries.len(), 1);
        match &proj.pinned_entries[0] {
            SidebarPinnedEntry::Local(entry) => {
                assert_eq!(entry.family.root.thread.id, "thr-old-55");
                assert_eq!(entry.family.descendants.len(), 1);
                assert_eq!(entry.family.descendants[0].thread.id, "thr-old-56");
            }
            other => panic!("expected pinned local family, got {other:?}"),
        }
        // ws-2 reflects total_thread_count=2, pinned_thread_count=2, zero duplicates in normal list!
        match &proj.workspaces[1] {
            SidebarWorkspaceSection::Local(ws2_sec) => {
                assert_eq!(ws2_sec.workspace.id, "ws-2");
                assert_eq!(ws2_sec.total_thread_count, 2);
                assert_eq!(ws2_sec.pinned_thread_count, 2);
                assert!(ws2_sec.families.is_empty());
            }
            other => panic!("expected ws-2 local section, got {other:?}"),
        }

        // 3. Search for non-matching query hides pinned entry cleanly, then clearing search restores it!
        store.filter.search_query = "no-such-match".into();
        store.apply_search_page(
            ThreadSearchPage {
                query: "no-such-match".into(),
                inbox_only: false,
                page: 0,
                page_size: 50,
                total_matches: 0,
                has_more: false,
                threads: Vec::new(),
                results: Vec::new(),
            },
            false,
        );
        let proj_searching = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &pinned_pref_keys,
            &empty,
            &empty,
        );
        assert!(proj_searching.pinned_entries.is_empty());

        store.filter.search_query.clear();
        store.apply_search_page(
            ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 50,
                total_matches: 55,
                has_more: true,
                threads: page0_threads,
                results: Vec::new(),
            },
            false,
        );
        let proj_restored = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &pinned_pref_keys,
            &empty,
            &empty,
        );
        assert_eq!(proj_restored.pinned_entries.len(), 1);
        match &proj_restored.pinned_entries[0] {
            SidebarPinnedEntry::Local(entry) => {
                assert_eq!(entry.family.root.thread.id, "thr-old-55");
                assert_eq!(entry.family.descendants.len(), 1);
            }
            other => panic!("expected restored pinned local family, got {other:?}"),
        }
    }

    #[test]
    fn wo_018_r018_remote_empty_shared_workspaces_visible_with_search_inbox_and_revoked_guards() {
        use workbench_core::model::RemoteHostSidebarState;
        use workbench_core::peer::{PairedPeerRecord, RemoteSharedWorkspaceInfo};

        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![WorkspaceProject::from_local_path("ws-local", r"/workspace/local")];
        store.paired_peers = vec![
            PairedPeerRecord {
                host_id: "chaos".into(),
                display_name: "Chaos-Workstation".into(),
                cert_sha256: "a".repeat(64),
                endpoints: vec!["100.64.0.10:7443".into()],
                relay_url: None,
                paired_at_ms: 1_000,
                revoked: false,
                updated_at_ms: 1_000,
            },
            PairedPeerRecord {
                host_id: "revoked-host".into(),
                display_name: "Revoked-Box".into(),
                cert_sha256: "b".repeat(64),
                endpoints: vec!["100.64.0.11:7443".into()],
                relay_url: None,
                paired_at_ms: 1_000,
                revoked: true,
                updated_at_ms: 2_000,
            },
        ];

        store.remote_host_states.insert(
            "chaos".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Online,
                active_transport: Some(PeerTransportKind::Direct),
                shared_workspaces: vec![
                    RemoteSharedWorkspaceInfo {
                        shared_workspace_id: "sws-empty-alpha".into(),
                        name: "Empty Alpha Repo".into(),
                    },
                    RemoteSharedWorkspaceInfo {
                        shared_workspace_id: "sws-active-api".into(),
                        name: "Payments API".into(),
                    },
                ],
                threads: vec![RemoteThreadSummary {
                    host_id: "chaos".into(),
                    shared_workspace_id: "sws-active-api".into(),
                    thread_id: "r-pay-1".into(),
                    title: "Fix invoice rounding".into(),
                    harness: HarnessKind::Codex,
                    model_id: None,
                    thinking_level: None,
                    state: ThreadRunState::Completed,
                    updated_label: "刚刚".into(),
                    updated_at_ms: 5_000,
                    total_transcript_items: 4,
                    parent_thread_id: None,
                    delegation_request_id: None,
                    delegation_phase: None,
                    pending_interaction_count: 0,
                }],
                ..Default::default()
            },
        );
        // Even if stale shared_workspaces existed on a revoked peer, projection must never expose it.
        store.remote_host_states.insert(
            "revoked-host".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Revoked,
                shared_workspaces: vec![RemoteSharedWorkspaceInfo {
                    shared_workspace_id: "sws-secret".into(),
                    name: "Revoked Secret".into(),
                }],
                ..Default::default()
            },
        );

        let empty = BTreeSet::new();

        // 1. Remote host tab surfaces BOTH active (`Payments API`) and 0-thread empty (`Empty Alpha Repo`).
        let remote_proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Remote("chaos".into()),
            &empty,
            &empty,
            &empty,
        );
        assert_eq!(remote_proj.workspaces.len(), 2);
        match &remote_proj.workspaces[0] {
            SidebarWorkspaceSection::Remote(ws) => {
                assert_eq!(ws.shared_workspace_id, "sws-active-api");
                assert_eq!(ws.workspace_name, "Payments API");
                assert_eq!(ws.total_thread_count, 1);
                assert_eq!(ws.families.len(), 1);
            }
            other => panic!("expected active remote ws first, got {other:?}"),
        }
        match &remote_proj.workspaces[1] {
            SidebarWorkspaceSection::Remote(ws) => {
                assert_eq!(ws.shared_workspace_id, "sws-empty-alpha");
                assert_eq!(ws.workspace_name, "Empty Alpha Repo");
                assert_eq!(ws.total_thread_count, 0);
                assert!(ws.families.is_empty());
                assert!(ws.pending_unloaded.is_empty());
            }
            other => panic!("expected empty remote ws second, got {other:?}"),
        }

        // 2. All tab includes local empty ws + chaos active & empty shared ws, never revoked-host.
        let all_proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::All,
            &empty,
            &empty,
            &empty,
        );
        assert_eq!(all_proj.workspaces.len(), 3);
        assert!(all_proj.workspaces.iter().all(|w| match w {
            SidebarWorkspaceSection::Local(_) => true,
            SidebarWorkspaceSection::Remote(r) => r.host_id == "chaos",
        }));

        // 3. Local tab never exposes remote empty shared workspaces.
        let local_proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &empty,
        );
        assert_eq!(local_proj.workspaces.len(), 1);
        assert!(matches!(
            local_proj.workspaces[0],
            SidebarWorkspaceSection::Local(_)
        ));

        // 4. Search by workspace friendly name matches empty remote shared workspace cleanly.
        store.filter.search_query = "alpha".into();
        let search_empty = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Remote("chaos".into()),
            &empty,
            &empty,
            &empty,
        );
        assert_eq!(search_empty.workspaces.len(), 1);
        match &search_empty.workspaces[0] {
            SidebarWorkspaceSection::Remote(ws) => {
                assert_eq!(ws.shared_workspace_id, "sws-empty-alpha");
                assert_eq!(ws.workspace_name, "Empty Alpha Repo");
            }
            other => panic!("expected matched empty remote ws, got {other:?}"),
        }

        // 5. Search by workspace name matches active workspace + its threads.
        store.filter.search_query = "payments".into();
        let search_active = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Remote("chaos".into()),
            &empty,
            &empty,
            &empty,
        );
        assert_eq!(search_active.workspaces.len(), 1);
        match &search_active.workspaces[0] {
            SidebarWorkspaceSection::Remote(ws) => {
                assert_eq!(ws.shared_workspace_id, "sws-active-api");
                assert_eq!(ws.families.len(), 1);
            }
            other => panic!("expected matched active remote ws, got {other:?}"),
        }

        // 6. Inbox-only filter hides 0-thread empty shared workspaces cleanly.
        store.filter.search_query.clear();
        store.filter.inbox_only = true;
        let inbox_proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Remote("chaos".into()),
            &empty,
            &empty,
            &empty,
        );
        assert!(inbox_proj.workspaces.is_empty());
    }

    #[test]
    fn wo_024_sidebar_icons_embedded_in_workbench_icons_and_manual_path_button_removed() {
        use gpui::AssetSource as _;
        use std::collections::BTreeSet;

        // 1. Verify key sidebar hover/menu/toolbar icons actually load non-empty SVG bytes from WorkbenchIcons.
        let required_icons = [
            IconName::Pin,
            IconName::PinOff,
            IconName::Link,
            IconName::Unlink,
            IconName::Plus,
            IconName::Folder,
            IconName::FolderOpen,
            IconName::FolderPlus,
            IconName::Search,
            IconName::ShieldCheck,
            IconName::X,
            IconName::ChevronDown,
            IconName::ChevronRight,
            IconName::GitCompare,
            IconName::Pencil,
            IconName::Inbox,
            IconName::Settings,
            IconName::Globe,
            IconName::RotateCcw,
            IconName::Hand,
            IconName::Check,
            IconName::CircleAlert,
            IconName::CircleCheck,
            IconName::CircleX,
            IconName::Sun,
            IconName::Moon,
        ];
        for icon in required_icons {
            let path = icon.path();
            let loaded = crate::WorkbenchIcons
                .load(path.as_ref())
                .expect("WorkbenchIcons::load should not error")
                .unwrap_or_else(|| panic!("WorkbenchIcons missing embedded asset for {path}"));
            let svg_str = std::str::from_utf8(loaded.as_ref())
                .unwrap_or_else(|_| panic!("asset {path} must be valid UTF-8 SVG"));
            assert!(
                svg_str.contains("<svg") && svg_str.contains("</svg>"),
                "asset {path} must contain valid SVG markup"
            );
        }

        // 2. Static audit: every `IconName::Variant` referenced in `sidebar/mod.rs` production code
        //    must be listed in `main.rs`'s `icon_assets!(WorkbenchIcons, [...])`.
        let main_src = include_str!("../main.rs");
        let allowlist_body = main_src
            .split("icon_assets!(")
            .nth(1)
            .and_then(|s| s.split('[').nth(1))
            .and_then(|s| s.split(']').next())
            .expect("main.rs must define icon_assets!(WorkbenchIcons, [...])");
        let embedded_variants: BTreeSet<&str> = allowlist_body
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();

        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");

        let mut rest = prod_src;
        let mut checked_variants = BTreeSet::new();
        while let Some(idx) = rest.find("IconName::") {
            let after = &rest[idx + "IconName::".len()..];
            let end = after
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(after.len());
            let variant = &after[..end];
            if !variant.is_empty() {
                assert!(
                    embedded_variants.contains(variant),
                    "sidebar/mod.rs uses IconName::{variant} which is missing from WorkbenchIcons in main.rs"
                );
                checked_variants.insert(variant);
            }
            rest = &after[end..];
        }
        assert!(
            checked_variants.contains("Pin")
                && checked_variants.contains("PinOff")
                && checked_variants.contains("Link")
                && checked_variants.contains("Unlink"),
            "expected hover action icons to be verified"
        );

        // 3. Manual workspace path button must be removed from the sidebar top toolbar.
        assert!(!prod_src.contains("btn-sidebar-manual-path"));
        assert!(!prod_src.contains("手动输入本地工作区路径"));
        assert!(prod_src.contains("btn-sidebar-add-workspace"));
        assert!(prod_src.contains("btn-sidebar-search"));
        assert!(prod_src.contains("btn-sidebar-pending-toggle"));
    }

    #[test]
    fn wo_029_sidebar_removes_inline_times_uses_gpu_glint_and_projects_turn_unread() {
        // 1. Source invariants: GPU timed transformation capped at 24fps, zero `.repeat()` view repaint loops.
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(
            !prod_src.contains(".repeat(") && !prod_src.contains(".repeat_synced("),
            "WO-029: sidebar must not use view-repainting .repeat() loops"
        );
        assert!(
            prod_src.contains("with_timed_transformation")
                && prod_src.contains("with_max_fps(24.)"),
            "WO-029: render_doing_glint must use GPU with_timed_transformation capped at 24fps"
        );

        // 2. Tooltip relocates elapsed & updated labels cleanly.
        let store = WorkbenchStore::empty_state();
        let mut running = make_thread("t-run", None, None);
        running.state = ThreadRunState::Running {
            action_summary: "编译测试".into(),
        };
        running.turn_metrics.elapsed_secs = Some(78);
        let run_tip = format_local_sidebar_status_tooltip(&running, &store, None, None);
        assert!(run_tip.contains("运行中"));
        assert!(run_tip.contains("编译测试"));
        assert!(run_tip.contains("已运行 1m18s"));

        let mut done = make_thread("t-done", None, None);
        done.state = ThreadRunState::Completed;
        done.updated_label = "3分钟".into();
        done.turn_metrics.elapsed_secs = Some(42);
        let done_tip =
            format_local_sidebar_status_tooltip(&done, &store, Some(TurnOutcome::Done), None);
        assert_eq!(done_tip, "已完成 · 最近更新 3分钟 · 上轮用时 42s");

        // 3. Status priority & title boldness matrix (including running + unread exception).
        assert_eq!(
            resolve_row_status(true, 2, true, Some(TurnOutcome::Failed), true, false, false),
            SidebarRowStatus::Pending { count: 2 }
        );
        assert_eq!(
            resolve_row_status(false, 0, true, Some(TurnOutcome::Done), false, false, false),
            SidebarRowStatus::Running
        );
        assert!(row_title_needs_attention(
            SidebarRowStatus::Running,
            Some(TurnOutcome::Done)
        ));
        assert!(!row_title_needs_attention(SidebarRowStatus::Running, None));
        assert_eq!(
            resolve_row_status(false, 0, false, Some(TurnOutcome::Failed), false, false, false),
            SidebarRowStatus::UnreadFailed
        );
        assert_eq!(
            resolve_row_status(false, 0, false, Some(TurnOutcome::Done), false, true, false),
            SidebarRowStatus::UnreadDone
        );
        assert_eq!(
            resolve_row_status(false, 0, false, None, true, false, false),
            SidebarRowStatus::ReadFailed
        );
        assert_eq!(
            resolve_row_status(false, 0, false, None, false, true, false),
            SidebarRowStatus::Idle
        );
        assert_eq!(
            resolve_row_status(false, 0, false, None, false, true, true),
            SidebarRowStatus::ReadDoneChild
        );

        // 4. `has_unread_changes` no longer drives sidebar unread badge; `unread_threads` does.
        let mut root = make_thread("root-u", None, None);
        root.has_unread_changes = true;
        root.state = ThreadRunState::Completed;
        let mut child_ok = make_thread("child-ok", Some("root-u"), Some(DelegationPhase::Succeeded));
        child_ok.state = ThreadRunState::Completed;
        let mut child_fail = make_thread("child-fail", Some("root-u"), Some(DelegationPhase::Failed));
        child_fail.state = ThreadRunState::Idle;

        assert_eq!(
            classify_local_thread_activity(&root, &store, &BTreeMap::new()),
            None
        );

        let mut unread = BTreeMap::new();
        unread.insert(local_thread_pref_key("child-ok"), TurnOutcome::Done);
        unread.insert(local_thread_pref_key("child-fail"), TurnOutcome::Failed);
        let collapsed = BTreeSet::from(["root-u".to_string()]);
        let tree = build_sidebar_thread_tree_with_unread(
            &[&root, &child_ok, &child_fail],
            &collapsed,
            &BTreeSet::new(),
            &unread,
        );
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].unread_descendant_count, 2);
        assert_eq!(tree[0].failed_unread_descendant_count, 1);
    }

    #[test]
    fn wo_062_strips_markdown_bold_and_remaps_search_highlights() {
        use workbench_core::model::SearchHighlightSpan;

        assert_eq!(
            strip_sidebar_markdown_bold("你是工单 **WO-054**（全仓品牌焕新）"),
            "你是工单 WO-054（全仓品牌焕新）"
        );
        assert_eq!(
            strip_sidebar_markdown_bold("**Alpha** 与 **Beta** 审查"),
            "Alpha 与 Beta 审查"
        );
        assert_eq!(strip_sidebar_markdown_bold("纯文本标题"), "纯文本标题");
        assert_eq!(strip_sidebar_markdown_bold(""), "");

        let raw = "你是工单 **WO-054** 首席工程师";
        let needle = "WO-054";
        let start = raw.find(needle).expect("needle present");
        let end = start + needle.len();
        let (cleaned, mapped) = strip_sidebar_markdown_bold_with_highlights(
            raw,
            &[SearchHighlightSpan::new(start, end)],
        );
        assert_eq!(cleaned, "你是工单 WO-054 首席工程师");
        assert_eq!(mapped.len(), 1);
        assert_eq!(&cleaned[mapped[0].as_range()], "WO-054");

        // Highlight covering delimiter itself drops safely if empty, or maps cleanly onto inner text.
        let (_, mapped_with_stars) = strip_sidebar_markdown_bold_with_highlights(
            raw,
            &[SearchHighlightSpan::new(start - 2, end + 2)],
        );
        assert_eq!(mapped_with_stars.len(), 1);
        assert_eq!(&cleaned[mapped_with_stars[0].as_range()], "WO-054");
    }

    #[test]
    fn wo_062_smart_folds_long_child_lists_and_never_folds_running_pending_or_unread() {
        use workbench_core::model::{PendingInteractionKind, PendingInteractionRef};

        // 1. <= 5 children are never folded.
        let five_calm = vec![(1, false); 5];
        let s5 = select_visible_children(&five_calm, false);
        assert_eq!(s5.visible_indices, vec![0, 1, 2, 3, 4]);
        assert_eq!(s5.hidden_count, 0);
        assert!(!s5.can_collapse);

        // 2. 8 calm children fold tail 3 by default and expose collapse toggle when expanded.
        let eight_calm = vec![(1, false); 8];
        let s8_folded = select_visible_children(&eight_calm, false);
        assert_eq!(s8_folded.visible_indices, vec![0, 1, 2, 3, 4]);
        assert_eq!(s8_folded.hidden_count, 3);
        assert!(!s8_folded.can_collapse);

        let s8_expanded = select_visible_children(&eight_calm, true);
        assert_eq!(s8_expanded.visible_indices, vec![0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(s8_expanded.hidden_count, 0);
        assert!(s8_expanded.can_collapse);

        // 3. Real ThreadSummary list (10 children): #0..#4 recent, #5 done (folded),
        //    #6 running (protected), #7 pending approval (protected), #8 unread (protected), #9 done (folded).
        let store = WorkbenchStore::empty_state();
        let mut kids: Vec<ThreadSummary> = (0..10)
            .map(|i| {
                let mut t = make_thread(
                    &format!("kid-{i}"),
                    Some("parent-root"),
                    Some(DelegationPhase::Succeeded),
                );
                t.state = ThreadRunState::Completed;
                t
            })
            .collect();
        kids[6].state = ThreadRunState::Running {
            action_summary: "运行中任务".into(),
        };
        kids[6].delegation_phase = Some(DelegationPhase::Accepted);
        kids[7].pending_interactions.push(PendingInteractionRef {
            id: "pend-7".into(),
            kind: PendingInteractionKind::Approval,
            summary: "等待审批".into(),
        });

        let mut unread = BTreeMap::new();
        unread.insert(local_thread_pref_key("kid-8"), TurnOutcome::Done);

        let meta: Vec<(usize, bool)> = kids
            .iter()
            .map(|t| (1usize, is_local_child_protected(t, &store, &unread, false)))
            .collect();
        let folded = select_visible_children(&meta, false);
        assert_eq!(folded.visible_indices, vec![0, 1, 2, 3, 4, 6, 7, 8]);
        assert_eq!(folded.hidden_count, 2);
        assert!(!folded.can_collapse);

        // 4. Deep subtree: a protected grandchild (depth=2) keeps its entire branch visible.
        let nested = vec![
            (1, false), // branch 0
            (1, false), // branch 1
            (1, false), // branch 2
            (1, false), // branch 3
            (1, false), // branch 4
            (1, false), // branch 5 (calm -> folded)
            (1, false), // branch 6 parent
            (2, true),  // branch 6 protected grandchild -> keeps both idx 6 & 7
            (1, false), // branch 7 (calm -> folded)
        ];
        let nested_slice = select_visible_children(&nested, false);
        assert_eq!(nested_slice.visible_indices, vec![0, 1, 2, 3, 4, 6, 7]);
        assert_eq!(nested_slice.hidden_count, 2);
    }

    #[test]
    fn wo_062_b4_running_indicator_hierarchy_constants_and_wo_003_guard() {
        // 1. Scheme B4 exact geometry, phase offsets, easing, and stepped Reduce Motion poses.
        assert_eq!(RUNNING_B4.max_fps, 24.0);
        assert_eq!(RUNNING_B4.bars.len(), 3);
        assert_eq!(RUNNING_B4.reduce_motion.len(), 3);
        assert_eq!(
            RUNNING_B4.bars.iter().map(|b| b.x).collect::<Vec<_>>(),
            vec![1.0, 5.0, 9.0]
        );
        // Integer-pixel coordinates with strictly equal 2px gaps and 1px outer margins in 12×12.
        for bar in RUNNING_B4.bars {
            assert_eq!(bar.x.fract(), 0.0);
        }
        let gap_01 = RUNNING_B4.bars[1].x - (RUNNING_B4.bars[0].x + RUNNING_B4.bars[0].w);
        let gap_12 = RUNNING_B4.bars[2].x - (RUNNING_B4.bars[1].x + RUNNING_B4.bars[1].w);
        assert_eq!(gap_01, 2.0);
        assert_eq!(gap_12, 2.0);
        assert_eq!(gap_01, gap_12);
        assert_eq!(RUNNING_B4.bars[0].x, 1.0);
        assert_eq!(12.0 - (RUNNING_B4.bars[2].x + RUNNING_B4.bars[2].w), 1.0);
        assert_eq!(
            RUNNING_B4.bars.iter().map(|b| b.phase).collect::<Vec<_>>(),
            vec![0.24, 0.12, 0.0]
        );
        for bar in RUNNING_B4.bars {
            assert_eq!(bar.w, 2.0);
            assert_eq!(bar.h, 10.0);
            assert_eq!(bar.period_ms, 1500);
            assert!(bar.alternate);
            assert_eq!(bar.from, RunningBarPose::new(0.66, 0.0, 0.3));
            assert_eq!(bar.to, RunningBarPose::new(0.8, 0.0, 1.0));
            assert_eq!(
                bar.ease,
                (
                    SpriteEasing::Quadratic,
                    SpriteEasing::Quadratic,
                    SpriteEasing::Quadratic
                )
            );
        }
        assert!(RUNNING_B4.reduce_motion[0].sy < RUNNING_B4.reduce_motion[1].sy);
        assert!(RUNNING_B4.reduce_motion[1].sy < RUNNING_B4.reduce_motion[2].sy);
        assert!(RUNNING_B4.reduce_motion[0].alpha < RUNNING_B4.reduce_motion[1].alpha);
        assert!(RUNNING_B4.reduce_motion[1].alpha < RUNNING_B4.reduce_motion[2].alpha);

        // 2. Hierarchy alignment & folding constants.
        assert_eq!(SIDEBAR_L2_CHEVRON_GUTTER_PX, 16.0);
        assert_eq!(SIDEBAR_RECENT_CHILDREN_LIMIT, 5);

        // 3. Static wo_003 font floor & GPU phase-locked animation checks on sidebar/mod.rs prod source.
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(prod_src.contains("with_phase("));
        assert!(prod_src.contains("with_timed_transformation"));
        assert!(prod_src.contains("with_max_fps(24.)"));
        assert!(!prod_src.contains(".repeat(") && !prod_src.contains(".repeat_synced("));
        for forbidden in [".text_xs(", ".text_sm(", ".text_size(rems(", ".text_size(relative("] {
            assert!(
                !prod_src.contains(forbidden),
                "WO-062 sidebar/mod.rs must not use forbidden sub-15px helper `{forbidden}`"
            );
        }
        let mut cursor = 0usize;
        while let Some(rel) = prod_src[cursor..].find(".text_size(px(") {
            let start = cursor + rel + ".text_size(px(".len();
            let rest = prod_src[start..].trim_start();
            let num_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_digit() || *b == b'.' || *b == b'_')
                .count();
            if num_len > 0 && rest.as_bytes()[0].is_ascii_digit() {
                let cleaned: String = rest[..num_len].chars().filter(|&c| c != '_').collect();
                if let Ok(val) = cleaned.parse::<f32>() {
                    assert!(
                        val >= 15.0,
                        "WO-062 violates wo_003: found .text_size(px({cleaned})) in sidebar/mod.rs"
                    );
                }
            }
            cursor = start;
        }
    }

    #[test]
    fn wo_094_reawakened_succeeded_child_shows_running_and_recovers_after_turn_ends() {
        use workbench_core::model::{
            SequencedTranscriptItem, SubmitOrigin, ThreadSearchPage, TranscriptItem,
        };

        let mut store = WorkbenchStore::empty_state();
        let workspace = WorkspaceProject::from_local_path("ws-1", r"D:\wo-094");
        store.workspaces = vec![workspace.clone()];
        store.active_workspace_id = workspace.id.clone();

        let mut parent = make_thread("parent-094", None, None);
        parent.updated_at_ms = 1_000;
        let mut child = make_thread(
            "child-094",
            Some("parent-094"),
            Some(DelegationPhase::Succeeded),
        );
        child.state = ThreadRunState::Completed;
        child.updated_at_ms = 2_000;
        store.threads = vec![parent, child.clone()];

        // Before reawakening: settled child is Completed (not Running).
        assert!(!local_thread_is_running(&store.threads[1], &store));
        assert_eq!(
            classify_descendant_progress(&store.threads[1]),
            DescendantProgressBucket::Completed
        );

        // User sends a follow-up prompt to the settled child; Core returns Running + immutable
        // SQLite `delegation_phase = Some(DelegationPhase::Succeeded)`.
        let mut reawakened_meta = child.clone();
        reawakened_meta.state = ThreadRunState::Running {
            action_summary: "重新唤醒执行中".into(),
        };
        reawakened_meta.updated_at_ms = 9_000;
        let user_item = SequencedTranscriptItem {
            item_seq: 11,
            item: TranscriptItem::user("u-094", "继续补充一下", "刚刚"),
        };
        let origin = SubmitOrigin::user(Some("child-094"), 0);
        store.apply_prompt_submitted(reawakened_meta.clone(), user_item, false, &origin);

        // Even after SQLite refreshes re-emit the immutable `Succeeded` phase, live turn stays Running.
        store.apply_search_page(
            ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 50,
                total_matches: 2,
                has_more: false,
                threads: vec![store.threads[0].clone(), reawakened_meta.clone()],
                results: Vec::new(),
            },
            false,
        );
        store.apply_hydrated_pinned_threads(vec![reawakened_meta]);

        let p_ref = store.threads.iter().find(|t| t.id == "parent-094").unwrap();
        let c_ref = store.threads.iter().find(|t| t.id == "child-094").unwrap();
        let unread = BTreeMap::new();
        assert!(local_thread_is_running(c_ref, &store));
        assert!(local_sidebar_state(c_ref).is_running());
        assert_eq!(local_tree_status(c_ref), Some(TreeStatus::Running));
        assert_eq!(
            classify_descendant_progress(c_ref),
            DescendantProgressBucket::Running
        );
        assert_eq!(
            classify_local_thread_activity(c_ref, &store, &unread),
            Some(ActiveSessionBadge::Running)
        );
        let families = build_local_workspace_family_entries(
            &store,
            &workspace,
            &[p_ref, c_ref],
            &BTreeSet::new(),
            &BTreeSet::new(),
            &unread,
        );
        assert_eq!(families[0].activity, Some(ActiveSessionBadge::Running));
        assert_eq!(families[0].family.root.running_descendant_count, 1);

        // Once the follow-up turn finishes (`Completed`), running state clears cleanly.
        store.apply_thread_state_updated(
            "child-094",
            ThreadRunState::Completed,
            TurnMetrics::empty(),
        );
        let c_done = store.threads.iter().find(|t| t.id == "child-094").unwrap();
        assert!(!local_thread_is_running(c_done, &store));
        assert_eq!(local_sidebar_state(c_done), &ThreadRunState::Completed);
        assert_eq!(local_tree_status(c_done), Some(TreeStatus::Done));
        assert_eq!(
            classify_descendant_progress(c_done),
            DescendantProgressBucket::Completed
        );

        // Stopping / transitioning to Idle also clears running cleanly.
        store.apply_thread_state_updated("child-094", ThreadRunState::Idle, TurnMetrics::empty());
        let c_idle = store.threads.iter().find(|t| t.id == "child-094").unwrap();
        assert!(!local_thread_is_running(c_idle, &store));
        assert_eq!(local_sidebar_state(c_idle), &ThreadRunState::Idle);
        assert_eq!(
            classify_descendant_progress(c_idle),
            DescendantProgressBucket::Idle
        );
    }

    #[test]
    fn wo_094_local_children_sort_by_recent_activity_desc_and_reawakened_child_bubbles_to_top() {
        use workbench_core::model::{SequencedTranscriptItem, SubmitOrigin, TranscriptItem};

        let mut store = WorkbenchStore::empty_state();
        let workspace = WorkspaceProject::from_local_path("ws-1", r"D:\wo-094-sort");
        store.workspaces = vec![workspace.clone()];
        store.active_workspace_id = workspace.id.clone();

        let mut parent = make_thread("p-sort", None, None);
        parent.updated_at_ms = 1_000;
        let mut c_old = make_thread("c-old", Some("p-sort"), Some(DelegationPhase::Succeeded));
        c_old.updated_at_ms = 2_000;
        let mut c_tie_b = make_thread("c-tie-b", Some("p-sort"), Some(DelegationPhase::Succeeded));
        c_tie_b.updated_at_ms = 5_000;
        let mut c_tie_a = make_thread("c-tie-a", Some("p-sort"), Some(DelegationPhase::Succeeded));
        c_tie_a.updated_at_ms = 5_000;
        let mut c_mid = make_thread("c-mid", Some("p-sort"), Some(DelegationPhase::Succeeded));
        c_mid.updated_at_ms = 3_000;

        // Deliberately pass children in ascending/scrambled order.
        store.threads = vec![parent, c_old.clone(), c_tie_b, c_mid, c_tie_a];
        let refs: Vec<&ThreadSummary> = store.threads.iter().collect();
        let tree = build_sidebar_thread_tree(&refs, &BTreeSet::new());
        let child_ids: Vec<&str> = tree
            .iter()
            .filter(|n| n.depth == 1)
            .map(|n| n.thread.id.as_str())
            .collect();
        // `updated_at_ms` DESC, tie-broken by `id` ASC.
        assert_eq!(child_ids, vec!["c-tie-a", "c-tie-b", "c-mid", "c-old"]);

        // Reawaken `c-old` with a newer `updated_at_ms`: it immediately bubbles to top.
        let mut woken = c_old;
        woken.state = ThreadRunState::Running {
            action_summary: "重新唤醒".into(),
        };
        woken.updated_at_ms = 9_000;
        store.apply_prompt_submitted(
            woken,
            SequencedTranscriptItem {
                item_seq: 1,
                item: TranscriptItem::user("u-sort-1", "唤醒旧子会话", "刚刚"),
            },
            false,
            &SubmitOrigin::user(Some("c-old"), 0),
        );
        let refs_after: Vec<&ThreadSummary> = store.threads.iter().collect();
        let tree_after = build_sidebar_thread_tree(&refs_after, &BTreeSet::new());
        let child_ids_after: Vec<&str> = tree_after
            .iter()
            .filter(|n| n.depth == 1)
            .map(|n| n.thread.id.as_str())
            .collect();
        assert_eq!(
            child_ids_after,
            vec!["c-old", "c-tie-a", "c-tie-b", "c-mid"]
        );
    }

    #[test]
    fn wo_094_child_rows_and_rail_remove_hash_ordinal_prefix() {
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(!prod_src.contains("compute_local_sibling_ordinals"));
        assert!(!prod_src.contains("sibling_ordinal"));
        assert!(!prod_src.contains("format!(\"#{"));
    }

    #[test]
    fn wo_097_descendant_tree_geometry_aligns_siblings_and_steps_strictly_by_depth() {
        let mut root = make_thread("r-097", None, None);
        root.updated_at_ms = 6_000;
        let mut c1_leaf = make_thread("c1-leaf", Some("r-097"), Some(DelegationPhase::Succeeded));
        c1_leaf.updated_at_ms = 5_000;
        let mut c2_parent =
            make_thread("c2-parent", Some("r-097"), Some(DelegationPhase::Accepted));
        c2_parent.updated_at_ms = 4_000;
        let mut gc1_parent = make_thread(
            "gc1-parent",
            Some("c2-parent"),
            Some(DelegationPhase::Accepted),
        );
        gc1_parent.updated_at_ms = 3_900;
        let mut ggc1_cont = make_thread(
            "ggc1-cont",
            Some("gc1-parent"),
            Some(DelegationPhase::Accepted),
        );
        ggc1_cont.updated_at_ms = 3_800;
        let mut d4_node = make_thread(
            "d4-node",
            Some("ggc1-cont"),
            Some(DelegationPhase::Accepted),
        );
        d4_node.updated_at_ms = 3_700;
        let mut d5_node =
            make_thread("d5-node", Some("d4-node"), Some(DelegationPhase::Succeeded));
        d5_node.updated_at_ms = 3_600;
        let mut gc2_leaf = make_thread(
            "gc2-leaf",
            Some("c2-parent"),
            Some(DelegationPhase::Succeeded),
        );
        gc2_leaf.updated_at_ms = 3_500;
        let mut gc3_last_parent = make_thread(
            "gc3-last-parent",
            Some("c2-parent"),
            Some(DelegationPhase::Accepted),
        );
        gc3_last_parent.updated_at_ms = 3_400;
        let mut ggc2_no_ghost = make_thread(
            "ggc2-no-ghost",
            Some("gc3-last-parent"),
            Some(DelegationPhase::Succeeded),
        );
        ggc2_no_ghost.updated_at_ms = 3_300;
        let mut c3_leaf = make_thread("c3-leaf", Some("r-097"), Some(DelegationPhase::Succeeded));
        c3_leaf.updated_at_ms = 1_000;

        let tree = build_sidebar_thread_tree(
            &[
                &root,
                &c1_leaf,
                &c2_parent,
                &gc1_parent,
                &ggc1_cont,
                &d4_node,
                &d5_node,
                &gc2_leaf,
                &gc3_last_parent,
                &ggc2_no_ghost,
                &c3_leaf,
            ],
            &BTreeSet::new(),
        );
        let find_node = |id: &str| {
            tree.iter()
                .find(|n| n.thread.id == id)
                .unwrap_or_else(|| panic!("missing node {id}"))
        };

        // 1. Same depth: parent (`child_count > 0`) and leaf (`child_count == 0`) share exact `icon_x` & `title_x`.
        let n_c1_leaf = find_node("c1-leaf");
        let n_c2_parent = find_node("c2-parent");
        assert_eq!(n_c1_leaf.depth, 1);
        assert_eq!(n_c2_parent.depth, 1);
        assert_eq!(n_c1_leaf.child_count, 0);
        assert!(n_c2_parent.child_count > 0);
        let g_c1_leaf =
            compute_descendant_row_geometry(n_c1_leaf.depth, &n_c1_leaf.ancestor_continuations);
        let g_c2_parent =
            compute_descendant_row_geometry(n_c2_parent.depth, &n_c2_parent.ancestor_continuations);
        assert_eq!(g_c1_leaf.icon_x, g_c2_parent.icon_x);
        assert_eq!(g_c1_leaf.title_x, g_c2_parent.title_x);
        assert_eq!(g_c1_leaf.chevron_center_x, 11.0);
        assert_eq!(g_c1_leaf.icon_x, 22.0);
        assert_eq!(g_c1_leaf.title_x, 38.0);
        assert_eq!(g_c1_leaf.extra_indent_px, 0.0);
        assert_eq!(g_c1_leaf.branch_rail_x, None);
        assert!(g_c1_leaf.continuation_rail_xs.is_empty());
        assert_eq!(g_c1_leaf.depth_badge, None);

        let n_gc1_parent = find_node("gc1-parent");
        let n_gc2_leaf = find_node("gc2-leaf");
        assert_eq!(n_gc1_parent.depth, 2);
        assert_eq!(n_gc2_leaf.depth, 2);
        assert!(n_gc1_parent.child_count > 0);
        assert_eq!(n_gc2_leaf.child_count, 0);
        let g_gc1_parent = compute_descendant_row_geometry(
            n_gc1_parent.depth,
            &n_gc1_parent.ancestor_continuations,
        );
        let g_gc2_leaf =
            compute_descendant_row_geometry(n_gc2_leaf.depth, &n_gc2_leaf.ancestor_continuations);
        assert_eq!(g_gc1_parent.icon_x, g_gc2_leaf.icon_x);
        assert_eq!(g_gc1_parent.title_x, g_gc2_leaf.title_x);
        assert_eq!(g_gc1_parent.extra_indent_px, 18.0);
        assert_eq!(g_gc1_parent.branch_rail_x, Some(18.0));
        assert_eq!(g_gc1_parent.icon_x, 40.0);
        assert_eq!(g_gc1_parent.title_x, 56.0);
        assert_eq!(g_gc1_parent.depth_badge, None);

        // 2. Strictly monotonic depth progression (`depth 1 < depth 2 < depth 3`, step >= 16px, specifically 18px).
        let n_ggc1 = find_node("ggc1-cont");
        let n_ggc2 = find_node("ggc2-no-ghost");
        assert_eq!(n_ggc1.depth, 3);
        assert_eq!(n_ggc2.depth, 3);
        let g_ggc1 = compute_descendant_row_geometry(n_ggc1.depth, &n_ggc1.ancestor_continuations);
        let g_ggc2 = compute_descendant_row_geometry(n_ggc2.depth, &n_ggc2.ancestor_continuations);

        assert!(g_gc1_parent.icon_x > g_c2_parent.icon_x);
        assert!(g_gc1_parent.title_x > g_c2_parent.title_x);
        assert!(g_ggc1.icon_x > g_gc1_parent.icon_x);
        assert!(g_ggc1.title_x > g_gc1_parent.title_x);
        let step_1_to_2 = g_gc1_parent.icon_x - g_c2_parent.icon_x;
        let step_2_to_3 = g_ggc1.icon_x - g_gc1_parent.icon_x;
        assert!(step_1_to_2 >= 16.0);
        assert!(step_2_to_3 >= 16.0);
        assert_eq!(step_1_to_2, DESCENDANT_INDENT_STEP_PX);
        assert_eq!(step_2_to_3, DESCENDANT_INDENT_STEP_PX);
        assert_eq!(g_ggc1.extra_indent_px, 36.0);
        assert_eq!(g_ggc1.branch_rail_x, Some(36.0));
        assert_eq!(g_ggc1.icon_x, 58.0);
        assert_eq!(g_ggc1.title_x, 74.0);
        assert_eq!(g_ggc1.depth_badge, None);

        // 3. Multi-level ancestor continuation rails at depth 3: present when depth-2 ancestor continues, absent (no ghost rail) when false.
        assert_eq!(n_ggc1.ancestor_continuations, vec![true, true]);
        assert_eq!(g_ggc1.continuation_rail_xs, vec![18.0]);
        assert_eq!(n_ggc2.ancestor_continuations, vec![true, false]);
        assert!(g_ggc2.continuation_rail_xs.is_empty());

        // 4. Depth >= 4 caps indent at TREE_MAX_FULL_DEPTH * 18px = 54px and emits `L{depth}` badge.
        let n_d4 = find_node("d4-node");
        let n_d5 = find_node("d5-node");
        let g_d4 = compute_descendant_row_geometry(n_d4.depth, &n_d4.ancestor_continuations);
        let g_d5 = compute_descendant_row_geometry(n_d5.depth, &n_d5.ancestor_continuations);
        assert_eq!(g_d4.extra_indent_px, 54.0);
        assert_eq!(g_d4.branch_rail_x, Some(54.0));
        assert_eq!(g_d4.icon_x, 76.0);
        assert_eq!(g_d4.title_x, 92.0);
        assert_eq!(g_d4.continuation_rail_xs, vec![18.0]);
        assert_eq!(g_d4.depth_badge.as_deref(), Some("L4"));

        assert_eq!(g_d5.extra_indent_px, g_d4.extra_indent_px);
        assert_eq!(g_d5.icon_x, g_d4.icon_x);
        assert_eq!(g_d5.title_x, g_d4.title_x);
        assert_eq!(g_d5.depth_badge.as_deref(), Some("L5"));

        // Depth 4 with both depth-2 and depth-3 ancestors continuing emits both continuation rails.
        let g_d4_both = compute_descendant_row_geometry(4, &[true, true, true]);
        assert_eq!(g_d4_both.continuation_rail_xs, vec![18.0, 36.0]);
        assert_eq!(g_d4_both.branch_rail_x, Some(54.0));
        assert_eq!(g_d4_both.depth_badge.as_deref(), Some("L4"));

        // 5. Source guard: both local and remote descendant renderers share the unified geometry & guide helpers.
        let src = include_str!("mod.rs");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert_eq!(
            prod_src.matches("compute_descendant_row_geometry(").count(),
            3,
            "expected definition plus local & remote descendant row callers"
        );
        assert_eq!(
            prod_src.matches("wrap_descendant_row_with_guides(").count(),
            3,
            "expected definition plus local & remote descendant row callers"
        );
        assert!(!prod_src.contains(") * 14.0;"));
    }

    #[test]
    fn wo_098_parent_chip_unread_read_counts_tooltip_and_no_redundant_dot() {
        let all_read = ParentChipModel::from_counts(0, 0, 0, 5, 0, 0, ChipTier::Single).unwrap();
        assert_eq!(all_read.read_count(), 5);
        assert_eq!(all_read.format_unread_read_counts(), (0, 5));

        let mixed = ParentChipModel::from_counts(1, 1, 0, 5, 2, 0, ChipTier::Full).unwrap();
        assert_eq!(mixed.read_count(), 3);
        assert_eq!(mixed.format_unread_read_counts(), (2, 3));

        let all_unread = ParentChipModel::from_counts(0, 0, 1, 3, 3, 1, ChipTier::Minimal).unwrap();
        assert_eq!(all_unread.read_count(), 0);
        assert_eq!(all_unread.format_unread_read_counts(), (3, 0));

        // Defensive clamp: unread exceeding total never underflows read_count.
        let clamped = ParentChipModel::from_counts(0, 0, 0, 2, 5, 0, ChipTier::Single).unwrap();
        assert_eq!(clamped.read_count(), 0);
        assert_eq!(clamped.format_unread_read_counts(), (5, 0));

        // Tooltip clearly surfaces `未读 {unread} · 已读 {read}` alongside runtime detail counts.
        let tip_all_read = format_parent_chip_tooltip("展开子会话", 5, 1, 0, 0, 4, 0, 0);
        assert!(tip_all_read.contains("未读 0 · 已读 5"));
        assert!(tip_all_read.contains("运行中 1 · 待审批 0 · 失败 0 · 已完成 4"));

        let tip_failed = format_parent_chip_tooltip("展开远端子会话", 5, 0, 1, 1, 3, 2, 1);
        assert!(tip_failed.contains("未读 2 · 已读 3"));
        assert!(tip_failed.contains("失败 1"));
        assert!(tip_failed.contains("运行中 0 · 待审批 1 · 失败 1 · 已完成 3"));

        // Source guard on `render_parent_child_chip`: renders `{unread}/{read}`, keeps chevron,
        // removes the redundant 7px top-right dot.
        let src = include_str!("mod.rs").replace("\r\n", "\n");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        let chip_fn_start = prod_src
            .find("pub(crate) fn render_parent_child_chip(")
            .expect("render_parent_child_chip must exist");
        let chip_fn_end = prod_src[chip_fn_start..]
            .find("\nfn format_parent_chip_tooltip(")
            .map(|off| chip_fn_start + off)
            .expect("format_parent_chip_tooltip follows render_parent_child_chip");
        let chip_fn_src = &prod_src[chip_fn_start..chip_fn_end];
        assert!(chip_fn_src.contains("model.format_unread_read_counts()"));
        assert!(chip_fn_src.contains("format!(\"/{read}\")"));
        assert!(chip_fn_src.contains("IconName::ChevronDown"));
        assert!(!chip_fn_src.contains("size(px(7.))"));
    }

    #[test]
    fn wo_098_official_orca_harness_icons_and_non_greyed_child_rows() {
        // Embedded official Google Antigravity PNG asset starts with valid PNG magic bytes.
        assert!(HARNESS_PNG_AGY.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = agy_harness_icon_image();
        assert_eq!(decoded.format(), ImageFormat::Png);
        assert_eq!(decoded.bytes(), HARNESS_PNG_AGY);

        // Codex retains the official OpenAI knot; Pi & Claude match Orca official paths.
        let codex_svg = std::str::from_utf8(SidebarHarnessIcon::Codex.svg_bytes()).unwrap();
        assert!(codex_svg.contains("M11.217 19.384"));

        let pi_svg = std::str::from_utf8(SidebarHarnessIcon::Pi.svg_bytes()).unwrap();
        assert!(pi_svg.contains("viewBox=\"0 0 800 800\""));
        assert!(pi_svg.contains("M165.29 165.29"));

        let claude_svg = std::str::from_utf8(SidebarHarnessIcon::Claude.svg_bytes()).unwrap();
        assert!(claude_svg.contains("M4.709 15.955"));
        assert!(claude_svg.contains("fill-rule=\"nonzero\""));

        // Source guard: `render_harness_icon_with_offline` renders full-color Antigravity PNG when
        // online and falls back to monochrome ghost SVG when offline; local/remote child rows both
        // reuse the shared helpers instead of greying out unselected child icons.
        let src = include_str!("mod.rs").replace("\r\n", "\n");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(prod_src.contains("fn render_harness_icon_with_offline("));
        assert!(prod_src.contains("agy_harness_icon_image()"));
        assert!(prod_src.contains(
            "render_harness_icon_with_offline(\n                theme,\n                harness_icon,\n                16.0,\n                is_offline,"
        ));

        let local_child_start = prod_src
            .find("\nfn render_local_child_row(")
            .expect("render_local_child_row must exist");
        let local_child_end = prod_src[local_child_start..]
            .find("\nfn render_descendant_depth_badge(")
            .map(|off| local_child_start + off)
            .expect("render_descendant_depth_badge follows render_local_child_row");
        let local_child_src = &prod_src[local_child_start..local_child_end];
        assert!(local_child_src.contains(
            "render_harness_icon(\n            theme,\n            harness_icon,\n            DESCENDANT_ICON_SIZE_PX,"
        ));
        assert!(!local_child_src.contains("harness_icon.svg_bytes()"));
        assert!(!local_child_src.contains("engine_color"));

        let remote_child_start = prod_src
            .find("\nfn render_remote_child_row(")
            .expect("render_remote_child_row must exist");
        let remote_child_end = prod_src[remote_child_start..]
            .find("\nfn render_remote_pending_row(")
            .map(|off| remote_child_start + off)
            .expect("render_remote_pending_row follows render_remote_child_row");
        let remote_child_src = &prod_src[remote_child_start..remote_child_end];
        assert!(remote_child_src.contains(
            "render_harness_icon_with_offline(\n            theme,\n            harness_icon,\n            DESCENDANT_ICON_SIZE_PX,\n            is_offline,"
        ));
        assert!(!remote_child_src.contains("harness_icon.svg_bytes()"));
        assert!(!remote_child_src.contains("engine_color"));
    }

    #[test]
    fn wo_106_active_filter_retains_running_pending_and_ancestor_chains_locally() {
        use workbench_core::model::{
            PendingInteractionKind, PendingInteractionRef, SequencedTranscriptItem, SubmitOrigin,
            TranscriptItem,
        };

        let mut store = WorkbenchStore::empty_state();
        let ws1 = WorkspaceProject::from_local_path("ws-1", r"D:\wo-106\alpha");
        let ws2 = WorkspaceProject::from_local_path("ws-2", r"D:\wo-106\idle-only");
        store.workspaces = vec![ws1, ws2];
        store.active_workspace_id = "ws-1".into();

        // 1. Standalone running root -> kept.
        let mut root_running = make_thread("root-running", None, None);
        root_running.workspace_id = "ws-1".into();
        root_running.state = ThreadRunState::Running {
            action_summary: "执行构建中".into(),
        };
        root_running.updated_at_ms = 9_000;

        // 2. Standalone idle/completed root -> filtered out.
        let mut root_completed = make_thread("root-completed", None, None);
        root_completed.workspace_id = "ws-1".into();
        root_completed.state = ThreadRunState::Completed;
        root_completed.updated_at_ms = 8_000;

        // 3. Idle root -> idle mid child -> running grandchild (+ idle sibling branch).
        //    Root, mid child, and running grandchild must all be retained; idle sibling filtered out.
        let mut root_with_active_gc = make_thread("root-anc", None, None);
        root_with_active_gc.workspace_id = "ws-1".into();
        root_with_active_gc.state = ThreadRunState::Completed;
        root_with_active_gc.updated_at_ms = 7_000;

        let mut mid_idle = make_thread("mid-idle", Some("root-anc"), Some(DelegationPhase::Succeeded));
        mid_idle.workspace_id = "ws-1".into();
        mid_idle.state = ThreadRunState::Completed;
        mid_idle.updated_at_ms = 7_100;

        let mut gc_running = make_thread("gc-running", Some("mid-idle"), Some(DelegationPhase::Accepted));
        gc_running.workspace_id = "ws-1".into();
        gc_running.state = ThreadRunState::Running {
            action_summary: "孙会话跑测".into(),
        };
        gc_running.updated_at_ms = 7_200;

        let mut sib_idle = make_thread("sib-idle", Some("root-anc"), Some(DelegationPhase::Succeeded));
        sib_idle.workspace_id = "ws-1".into();
        sib_idle.state = ThreadRunState::Completed;
        sib_idle.updated_at_ms = 7_050;

        // 4. Idle root -> pending approval child -> both retained.
        let mut root_with_pending_child = make_thread("root-pend-anc", None, None);
        root_with_pending_child.workspace_id = "ws-1".into();
        root_with_pending_child.state = ThreadRunState::Idle;
        root_with_pending_child.updated_at_ms = 6_000;

        let mut child_pending = make_thread(
            "child-pending",
            Some("root-pend-anc"),
            Some(DelegationPhase::Accepted),
        );
        child_pending.workspace_id = "ws-1".into();
        child_pending.state = ThreadRunState::NeedsAttention;
        child_pending.pending_interactions.push(PendingInteractionRef {
            id: "pi-106".into(),
            kind: PendingInteractionKind::Approval,
            summary: "等待审批".into(),
        });
        child_pending.updated_at_ms = 6_100;

        // 5. Idle root -> reawakened settled child (WO-094) -> both retained.
        let mut root_reawaken = make_thread("root-reawaken", None, None);
        root_reawaken.workspace_id = "ws-1".into();
        root_reawaken.state = ThreadRunState::Completed;
        root_reawaken.updated_at_ms = 5_000;

        let mut child_reawaken = make_thread(
            "child-reawaken",
            Some("root-reawaken"),
            Some(DelegationPhase::Succeeded),
        );
        child_reawaken.workspace_id = "ws-1".into();
        child_reawaken.state = ThreadRunState::Completed;
        child_reawaken.updated_at_ms = 5_100;

        // 6. Workspace 2 with only completed thread -> hidden under active filter.
        let mut ws2_done = make_thread("ws2-done", None, None);
        ws2_done.workspace_id = "ws-2".into();
        ws2_done.state = ThreadRunState::Completed;
        ws2_done.updated_at_ms = 4_000;

        store.threads = vec![
            root_running,
            root_completed,
            root_with_active_gc,
            mid_idle,
            gc_running,
            sib_idle,
            root_with_pending_child,
            child_pending,
            root_reawaken,
            child_reawaken.clone(),
            ws2_done,
        ];

        // Reawaken `child-reawaken` via live follow-up prompt so it becomes active Running.
        let mut woken = child_reawaken;
        woken.state = ThreadRunState::Running {
            action_summary: "重新唤醒执行中".into(),
        };
        woken.updated_at_ms = 9_500;
        store.apply_prompt_submitted(
            woken,
            SequencedTranscriptItem {
                item_seq: 3,
                item: TranscriptItem::user("u-106", "继续处理", "刚刚"),
            },
            false,
            &SubmitOrigin::user(Some("child-reawaken"), 0),
        );

        store.filter.inbox_only = true;

        // In-memory mode: ws-2 hidden; ws-1 retains running root + all 3 active-descendant chains,
        // excluding `root-completed` and `sib-idle`.
        let groups = sidebar_workspace_groups(&store);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].workspace.id, "ws-1");
        let kept_ids: BTreeSet<&str> = groups[0].threads.iter().map(|t| t.id.as_str()).collect();
        let expected_ids: BTreeSet<&str> = BTreeSet::from([
            "root-running",
            "root-anc",
            "mid-idle",
            "gc-running",
            "root-pend-anc",
            "child-pending",
            "root-reawaken",
            "child-reawaken",
        ]);
        assert_eq!(kept_ids, expected_ids);
        assert!(!kept_ids.contains("root-completed"));
        assert!(!kept_ids.contains("sib-idle"));

        // SQLite persistence mode: even if SQLite's `pending_count > 0` index only returned
        // `["child-pending"]`, resident running threads and ancestor chains are still retained.
        store.sqlite_search_result_ids = Some(vec!["child-pending".into()]);
        let sqlite_groups = sidebar_workspace_groups(&store);
        assert_eq!(sqlite_groups.len(), 1);
        let sqlite_kept: BTreeSet<&str> = sqlite_groups[0]
            .threads
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(sqlite_kept, expected_ids);

        // Full sidebar projection builds proper parent-child families under ws-1.
        let empty = BTreeSet::new();
        let mut unread = BTreeMap::new();
        unread.insert(local_thread_pref_key("root-completed"), TurnOutcome::Done);
        let proj = build_sidebar_projection_with_unread(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &empty,
            &unread,
        );
        assert_eq!(proj.workspaces.len(), 1);
        match &proj.workspaces[0] {
            SidebarWorkspaceSection::Local(ws) => {
                let family_roots: BTreeSet<&str> = ws
                    .families
                    .iter()
                    .map(|f| f.family.root.thread.id.as_str())
                    .collect();
                assert_eq!(
                    family_roots,
                    BTreeSet::from([
                        "root-running",
                        "root-anc",
                        "root-pend-anc",
                        "root-reawaken",
                    ])
                );
                let anc_family = ws
                    .families
                    .iter()
                    .find(|f| f.family.root.thread.id == "root-anc")
                    .expect("root-anc family retained");
                let desc_ids: Vec<&str> = anc_family
                    .family
                    .descendants
                    .iter()
                    .map(|d| d.thread.id.as_str())
                    .collect();
                assert_eq!(desc_ids, vec!["mid-idle", "gc-running"]);
            }
            other => panic!("expected local workspace section, got {other:?}"),
        }
    }

    #[test]
    fn wo_106_remote_active_filter_matches_local_semantics_with_ancestor_linkage() {
        use workbench_core::model::RemoteHostSidebarState;
        use workbench_core::peer::{PairedPeerRecord, RemoteSharedWorkspaceInfo};

        let make_remote = |id: &str,
                           parent: Option<&str>,
                           state: ThreadRunState,
                           phase: Option<DelegationPhase>,
                           pending_count: usize,
                           updated_at_ms: i64| RemoteThreadSummary {
            host_id: "ubuntu-lab".into(),
            shared_workspace_id: "sws-core".into(),
            thread_id: id.into(),
            title: format!("Remote {id}"),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state,
            updated_label: "刚刚".into(),
            updated_at_ms,
            total_transcript_items: 4,
            parent_thread_id: parent.map(str::to_string),
            delegation_request_id: parent.map(|_| format!("req-{id}")),
            delegation_phase: phase,
            pending_interaction_count: pending_count,
        };

        let mut store = WorkbenchStore::empty_state();
        store.paired_peers = vec![PairedPeerRecord {
            host_id: "ubuntu-lab".into(),
            display_name: "Ubuntu-Lab".into(),
            cert_sha256: "c".repeat(64),
            endpoints: vec!["100.64.0.22:7443".into()],
            relay_url: None,
            paired_at_ms: 1_000,
            revoked: false,
            updated_at_ms: 1_000,
        }];
        store.remote_host_states.insert(
            "ubuntu-lab".into(),
            RemoteHostSidebarState {
                status: PeerConnectionStatus::Online,
                active_transport: Some(PeerTransportKind::Direct),
                shared_workspaces: vec![
                    RemoteSharedWorkspaceInfo {
                        shared_workspace_id: "sws-core".into(),
                        name: "Core Repo".into(),
                    },
                    RemoteSharedWorkspaceInfo {
                        shared_workspace_id: "sws-idle".into(),
                        name: "Idle Repo".into(),
                    },
                ],
                threads: vec![
                    make_remote(
                        "r-running-root",
                        None,
                        ThreadRunState::Running {
                            action_summary: "远端运行中".into(),
                        },
                        None,
                        0,
                        9_000,
                    ),
                    make_remote(
                        "r-completed-root",
                        None,
                        ThreadRunState::Completed,
                        None,
                        0,
                        8_500,
                    ),
                    make_remote("r-anc-root", None, ThreadRunState::Idle, None, 0, 7_000),
                    make_remote(
                        "r-anc-mid",
                        Some("r-anc-root"),
                        ThreadRunState::Completed,
                        Some(DelegationPhase::Succeeded),
                        0,
                        7_100,
                    ),
                    make_remote(
                        "r-anc-gc-run",
                        Some("r-anc-mid"),
                        ThreadRunState::Running {
                            action_summary: "远端孙会话运行中".into(),
                        },
                        Some(DelegationPhase::Accepted),
                        0,
                        7_200,
                    ),
                    make_remote(
                        "r-anc-sib-done",
                        Some("r-anc-root"),
                        ThreadRunState::Completed,
                        Some(DelegationPhase::Succeeded),
                        0,
                        7_050,
                    ),
                    make_remote(
                        "r-pend-root",
                        None,
                        ThreadRunState::Completed,
                        None,
                        0,
                        6_000,
                    ),
                    make_remote(
                        "r-pend-child",
                        Some("r-pend-root"),
                        ThreadRunState::NeedsAttention,
                        Some(DelegationPhase::Accepted),
                        1,
                        6_100,
                    ),
                ],
                ..Default::default()
            },
        );

        store.filter.inbox_only = true;
        let empty = BTreeSet::new();
        let proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Remote("ubuntu-lab".into()),
            &empty,
            &empty,
            &empty,
        );

        // `sws-idle` (0 active threads) is hidden; `sws-core` retains running root + both active
        // descendant ancestor chains, filtering out `r-completed-root` and `r-anc-sib-done`.
        assert_eq!(proj.workspaces.len(), 1);
        match &proj.workspaces[0] {
            SidebarWorkspaceSection::Remote(ws) => {
                assert_eq!(ws.shared_workspace_id, "sws-core");
                let roots: BTreeSet<&str> = ws
                    .families
                    .iter()
                    .map(|f| f.family.root.remote.thread_id.as_str())
                    .collect();
                assert_eq!(
                    roots,
                    BTreeSet::from(["r-running-root", "r-anc-root", "r-pend-root"])
                );
                let anc = ws
                    .families
                    .iter()
                    .find(|f| f.family.root.remote.thread_id == "r-anc-root")
                    .expect("remote ancestor root retained");
                let anc_desc: Vec<&str> = anc
                    .family
                    .descendants
                    .iter()
                    .map(|d| d.remote.thread_id.as_str())
                    .collect();
                assert_eq!(anc_desc, vec!["r-anc-mid", "r-anc-gc-run"]);

                let pend = ws
                    .families
                    .iter()
                    .find(|f| f.family.root.remote.thread_id == "r-pend-root")
                    .expect("remote pending ancestor root retained");
                let pend_desc: Vec<&str> = pend
                    .family
                    .descendants
                    .iter()
                    .map(|d| d.remote.thread_id.as_str())
                    .collect();
                assert_eq!(pend_desc, vec!["r-pend-child"]);
            }
            other => panic!("expected remote workspace section, got {other:?}"),
        }
    }

    #[test]
    fn wo_106_toolbar_swaps_search_bar_and_add_workspace_and_updates_active_filter_tooltip() {
        let src = include_str!("mod.rs").replace("\r\n", "\n");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");

        let row2_start = prod_src
            .find("// Row 2 (WO-106):")
            .expect("Row 2 (WO-106) toolbar must exist");
        let row2_end = prod_src[row2_start..]
            .find("// WO-015: Top host switcher tab bar")
            .map(|off| row2_start + off)
            .expect("host switcher follows Row 2 toolbar");
        let row2_src = &prod_src[row2_start..row2_end];

        // 1. Order: Search bar (in-place `sidebar-inline-filter-bar` + `btn-sidebar-search`)
        //    comes before Add Workspace icon button (`btn-sidebar-add-workspace`), which comes
        //    before Active Sessions filter (`btn-sidebar-pending-toggle`).
        let search_pos = row2_src
            .find("\"btn-sidebar-search\"")
            .expect("btn-sidebar-search present");
        let inline_pos = row2_src
            .find("\"sidebar-inline-filter-bar\"")
            .expect("sidebar-inline-filter-bar present in-place");
        let add_ws_pos = row2_src
            .find("\"btn-sidebar-add-workspace\"")
            .expect("btn-sidebar-add-workspace present");
        let filter_pos = row2_src
            .find("\"btn-sidebar-pending-toggle\"")
            .expect("btn-sidebar-pending-toggle present");

        assert!(inline_pos < add_ws_pos);
        assert!(search_pos < add_ws_pos);
        assert!(add_ws_pos < filter_pos);

        // 2. Search bar has `IconName::Search` + placeholder copy `"搜索会话…"` and in-place input/clear.
        assert!(row2_src.contains("IconName::Search.path()"));
        assert!(row2_src.contains("\"搜索会话…\""));
        assert!(row2_src.contains("Input::new(props.search_input)"));
        assert!(row2_src.contains("\"btn-sidebar-filter-clear-query\""));

        // 3. Add Workspace button is a compact 28x28 icon button with `IconName::FolderPlus` and tooltip `"添加工作区"`.
        let add_ws_block = &row2_src[add_ws_pos..filter_pos];
        assert!(add_ws_block.contains(".size(px(28.))"));
        assert!(add_ws_block.contains("IconName::FolderPlus.path()"));
        assert!(add_ws_block.contains("Tooltip::new(\"添加工作区\")"));
        assert!(!add_ws_block.contains(".child(\"添加工作区\")"));

        // 4. Filter button tooltip upgraded to "仅筛选活跃会话" (no legacy pending-only tooltip).
        let filter_block = &row2_src[filter_pos..];
        assert!(filter_block.contains("\"仅筛选活跃会话\""));
        assert!(filter_block.contains("\"当前仅显示活跃会话（点击恢复全部）\""));
        assert!(!prod_src.contains("仅筛选待审批 / 待回答会话"));
    }

    #[test]
    fn wo_112_per_workspace_pagination_truncates_protects_expands_and_bypasses_filters() {
        use workbench_core::model::{PendingInteractionKind, PendingInteractionRef};

        assert_eq!(WORKSPACE_DEFAULT_VISIBLE_ROOTS, 5);

        let build_store_with_roots = |count: usize| -> WorkbenchStore {
            let mut store = WorkbenchStore::empty_state();
            store.workspaces = vec![WorkspaceProject::from_local_path(
                "ws-1",
                r"C:\Work\ws-alpha",
            )];
            store.active_workspace_id = "ws-1".into();
            store.active_thread_id = None;
            store.threads = (0..count)
                .map(|i| {
                    let mut t = make_thread(&format!("root-{i}"), None, None);
                    t.workspace_id = "ws-1".into();
                    t.title = format!("Root session {i}");
                    t.state = ThreadRunState::Completed;
                    t.updated_at_ms = 10_000 - (i as i64) * 100;
                    t
                })
                .collect();
            store
        };

        // 1. 12 total roots (7 in memory + 5 still unloaded in SQLite): default truncates to 5
        //    and computes `hidden_count = 7`.
        let store_7 = build_store_with_roots(7);
        let empty = BTreeSet::new();
        let proj_7 = build_sidebar_projection(
            &store_7,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &empty,
        );
        let SidebarWorkspaceSection::Local(ws_7) = &proj_7.workspaces[0] else {
            panic!("expected local workspace section");
        };
        assert_eq!(ws_7.families.len(), 7);
        let protected_7: Vec<bool> = ws_7
            .families
            .iter()
            .map(|f| is_local_family_protected(f, &store_7))
            .collect();
        let unloaded = compute_unloaded_workspace_roots(ws_7.families.len(), ws_7.pinned_root_count, Some(12));
        assert_eq!(unloaded, 5);
        let folded = select_visible_workspace_roots(&protected_7, unloaded, false, false);
        assert_eq!(folded.visible_indices, vec![0, 1, 2, 3, 4]);
        assert_eq!(folded.workspace_total_roots, 12);
        assert_eq!(folded.hidden_count, 7);
        assert!(!folded.can_collapse);

        // Pinned roots in the same workspace are deducted from db total without double-counting.
        assert_eq!(compute_unloaded_workspace_roots(6, 2, Some(12)), 4);

        // 2. Selected / running / pending root at rank #8 (index 7) stays protected & visible.
        // 2a. Selected root at index 7.
        let mut store_sel = build_store_with_roots(12);
        store_sel.active_thread_id = Some("root-7".into());
        let proj_sel = build_sidebar_projection(
            &store_sel,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &empty,
        );
        let SidebarWorkspaceSection::Local(ws_sel) = &proj_sel.workspaces[0] else {
            panic!("expected local workspace section");
        };
        let prot_sel: Vec<bool> = ws_sel
            .families
            .iter()
            .map(|f| is_local_family_protected(f, &store_sel))
            .collect();
        let slice_sel = select_visible_workspace_roots(&prot_sel, 0, false, false);
        assert_eq!(slice_sel.visible_indices, vec![0, 1, 2, 3, 4, 7]);
        assert_eq!(slice_sel.workspace_total_roots, 12);
        assert_eq!(slice_sel.hidden_count, 6);
        assert!(!slice_sel.can_collapse);

        // 2b. Running root at index 7.
        let mut store_run = build_store_with_roots(12);
        store_run.threads[7].state = ThreadRunState::Running {
            action_summary: "运行中".into(),
        };
        let proj_run = build_sidebar_projection(
            &store_run,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &empty,
        );
        let SidebarWorkspaceSection::Local(ws_run) = &proj_run.workspaces[0] else {
            panic!("expected local workspace section");
        };
        let prot_run: Vec<bool> = ws_run
            .families
            .iter()
            .map(|f| is_local_family_protected(f, &store_run))
            .collect();
        let slice_run = select_visible_workspace_roots(&prot_run, 0, false, false);
        assert_eq!(slice_run.visible_indices, vec![0, 1, 2, 3, 4, 7]);
        assert_eq!(slice_run.hidden_count, 6);

        // 2c. Pending-approval root at index 7.
        let mut store_pend = build_store_with_roots(12);
        store_pend.threads[7]
            .pending_interactions
            .push(PendingInteractionRef {
                id: "pend-7".into(),
                kind: PendingInteractionKind::Approval,
                summary: "等待审批".into(),
            });
        let proj_pend = build_sidebar_projection(
            &store_pend,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &empty,
        );
        let SidebarWorkspaceSection::Local(ws_pend) = &proj_pend.workspaces[0] else {
            panic!("expected local workspace section");
        };
        let prot_pend: Vec<bool> = ws_pend
            .families
            .iter()
            .map(|f| is_local_family_protected(f, &store_pend))
            .collect();
        let slice_pend = select_visible_workspace_roots(&prot_pend, 0, false, false);
        assert_eq!(slice_pend.visible_indices, vec![0, 1, 2, 3, 4, 7]);
        assert_eq!(slice_pend.hidden_count, 6);

        // 3. Expanded workspace shows all 12 roots and exposes the collapse row (`can_collapse`).
        let all_calm = vec![false; 12];
        let expanded = select_visible_workspace_roots(&all_calm, 0, true, false);
        assert_eq!(expanded.visible_indices, (0..12).collect::<Vec<_>>());
        assert_eq!(expanded.workspace_total_roots, 12);
        assert_eq!(expanded.hidden_count, 0);
        assert!(expanded.can_collapse);

        // 4. Search query or active-only filter bypasses truncation completely.
        let filtered = select_visible_workspace_roots(&all_calm, 5, false, true);
        assert_eq!(filtered.visible_indices, (0..12).collect::<Vec<_>>());
        assert_eq!(filtered.workspace_total_roots, 12);
        assert_eq!(filtered.hidden_count, 0);
        assert!(!filtered.can_collapse);
    }

    #[test]
    fn wo_112_removes_global_load_more_button_and_enforces_lightweight_inline_toggle_guards() {
        let src = include_str!("mod.rs").replace("\r\n", "\n");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");

        // 1. Bottom global local load-more black-box button is completely removed.
        assert!(!prod_src.contains("加载更多会话（"));
        assert!(!prod_src.contains("btn-load-more-threads"));
        assert!(!prod_src.contains("show_local_load_more"));

        // 2. Per-workspace inline toggle row matches lightweight caption styling & SVG text_color.
        let fn_start = prod_src
            .find("fn render_workspace_roots_toggle_row(")
            .expect("render_workspace_roots_toggle_row must exist");
        let fn_end = prod_src[fn_start..]
            .find("\nfn render_children_fold_row(")
            .map(|off| fn_start + off)
            .expect("render_children_fold_row follows render_workspace_roots_toggle_row");
        let toggle_src = &prod_src[fn_start..fn_end];

        assert!(toggle_src.contains(".h(px(26.))"));
        assert!(toggle_src.contains(".pl(px(8.))"));
        assert!(toggle_src.contains(".rounded(px(6.))"));
        assert!(toggle_src.contains(".text_size(theme.fonts.caption())"));
        assert!(toggle_src.contains(".text_color(theme.text_faint)"));
        assert!(toggle_src.contains(".text_color(theme.text_muted)"));
        assert!(toggle_src.contains("IconName::ChevronDown"));
        assert!(toggle_src.contains("IconName::ChevronUp"));
        assert!(toggle_src.contains(".size(px(12.))"));
        assert!(toggle_src.contains(".text_color(theme.text_ghost)"));
        assert!(toggle_src.contains("加载更多（还有 "));
        assert!(toggle_src.contains("收起（仅显示 "));
        assert!(!toggle_src.contains(".bg(theme.inset)"));
        assert!(!toggle_src.contains(".border_1()"));

        // 3. WorkbenchShell tracks per-workspace expanded state.
        let layout_src = include_str!("../layout/mod.rs");
        assert!(layout_src.contains("expanded_workspace_threads: HashSet<String>"));
    }

    #[test]
    fn wo_113_uncategorized_workspace_sorting_icon_and_entry_guards() {
        use workbench_core::model::{
            UNCATEGORIZED_WORKSPACE_ID, UNCATEGORIZED_WORKSPACE_NAME,
            is_uncategorized_workspace_id,
        };

        // 1. Built-in「未分类」workspace always sorts first among local workspaces regardless
        //    of insertion order, while ordinary workspaces preserve their relative order.
        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![
            WorkspaceProject::from_local_path("ws-alpha", r"C:\Work\alpha"),
            WorkspaceProject::from_local_path("ws-beta", r"C:\Work\beta"),
            WorkspaceProject::uncategorized_at(r"C:\Users\demo\.sb\uncategorized"),
        ];
        store.active_workspace_id = "ws-alpha".into();

        let groups = sidebar_workspace_groups(&store);
        let ids: Vec<&str> = groups.iter().map(|g| g.workspace.id.as_str()).collect();
        assert_eq!(ids, vec![UNCATEGORIZED_WORKSPACE_ID, "ws-alpha", "ws-beta"]);

        // 2. Projection & WO-112 5-root pagination apply cleanly to「未分类」.
        store.threads = (0..8)
            .map(|i| {
                let mut t = make_thread(&format!("uncat-{i}"), None, None);
                t.workspace_id = UNCATEGORIZED_WORKSPACE_ID.into();
                t.state = ThreadRunState::Completed;
                t.updated_at_ms = 20_000 - (i as i64) * 100;
                t
            })
            .collect();
        let empty = BTreeSet::new();
        let proj = build_sidebar_projection(
            &store,
            &empty,
            &SidebarHostFilter::Local,
            &empty,
            &empty,
            &empty,
        );
        let SidebarWorkspaceSection::Local(first_ws) = &proj.workspaces[0] else {
            panic!("expected local uncategorized workspace at index 0");
        };
        assert!(is_uncategorized_workspace_id(&first_ws.workspace.id));
        assert_eq!(first_ws.workspace.name, UNCATEGORIZED_WORKSPACE_NAME);
        assert_eq!(first_ws.families.len(), 8);
        let calm = vec![false; first_ws.families.len()];
        let folded = select_visible_workspace_roots(&calm, 0, false, false);
        assert_eq!(folded.visible_indices, vec![0, 1, 2, 3, 4]);
        assert_eq!(folded.hidden_count, 3);

        // 3. Offline store activation is idempotent and always activates `ws-uncategorized`.
        let mut offline_store = WorkbenchStore::empty_state();
        let id1 = offline_store.open_uncategorized_workspace();
        let id2 = offline_store.open_uncategorized_workspace();
        assert_eq!(id1, UNCATEGORIZED_WORKSPACE_ID);
        assert_eq!(id2, UNCATEGORIZED_WORKSPACE_ID);
        assert_eq!(offline_store.active_workspace_id, UNCATEGORIZED_WORKSPACE_ID);
        assert_eq!(
            offline_store
                .workspaces
                .iter()
                .filter(|w| is_uncategorized_workspace_id(&w.id))
                .count(),
            1
        );

        // 4. Icon helper maps「未分类」to `IconName::Inbox` in both collapsed & expanded states.
        assert_eq!(
            local_workspace_row_icon(UNCATEGORIZED_WORKSPACE_ID, true).path(),
            IconName::Inbox.path()
        );
        assert_eq!(
            local_workspace_row_icon(UNCATEGORIZED_WORKSPACE_ID, false).path(),
            IconName::Inbox.path()
        );
        assert_eq!(
            local_workspace_row_icon("ws-alpha", true).path(),
            IconName::Folder.path()
        );
        assert_eq!(
            local_workspace_row_icon("ws-alpha", false).path(),
            IconName::FolderOpen.path()
        );

        // 5. Source guards confirm all three "不使用工作区" entry points exist in production code.
        let sidebar_src = include_str!("mod.rs").replace("\r\n", "\n");
        let (sidebar_prod, _) = sidebar_src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");
        assert!(sidebar_prod.contains("\"add-workspace-menu-card\""));
        assert!(sidebar_prod.contains("\"btn-add-ws-pick-local\""));
        assert!(sidebar_prod.contains("\"btn-add-ws-uncategorized\""));
        assert!(sidebar_prod.contains("新建会话归入「未分类」"));

        let thread_src = include_str!("../thread/mod.rs").replace("\r\n", "\n");
        let (thread_prod, _) = thread_src
            .split_once("\n#[cfg(test)]")
            .expect("thread/mod.rs must contain test module at bottom");
        assert!(thread_prod.contains("\"btn-quick-ws-uncategorized\""));
        assert!(thread_prod.contains("\"btn-empty-no-workspace\""));
        assert!(thread_prod.contains("归入未分类"));
    }

    #[test]
    fn wo_133_sidebar_row_scheme_a_separates_status_column_and_hover_actions() {
        let src = include_str!("mod.rs").replace("\r\n", "\n");
        let (prod_src, _) = src
            .split_once("\nmod tests {")
            .expect("sidebar/mod.rs must contain top-level `mod tests {`");

        // 1. Hover overlay is anchored flush right inside the metadata slot with a soft left
        //    linear_gradient fade and at most 2 compact actions (`⋯` more menu + `📌` pin toggle).
        let hover_start = prod_src
            .find("\nfn render_thread_hover_actions(")
            .expect("render_thread_hover_actions must exist");
        let hover_end = prod_src[hover_start..]
            .find("\nfn render_thread_meta_and_hover_zone(")
            .map(|off| hover_start + off)
            .expect("render_thread_meta_and_hover_zone follows render_thread_hover_actions");
        let hover_src = &prod_src[hover_start..hover_end];

        assert!(hover_src.contains(".absolute()"));
        assert!(hover_src.contains(".right_0()"));
        assert!(!hover_src.contains(".right(px(4.))"));
        assert!(hover_src.contains("gpui::linear_gradient("));
        assert!(hover_src.contains("btn-row-more-"));
        assert!(hover_src.contains("IconName::Ellipsis"));
        assert!(hover_src.contains("open_thread_context_menu("));
        assert!(hover_src.contains("btn-row-pin-"));
        assert!(hover_src.contains("IconName::PinOff"));
        assert!(hover_src.contains("IconName::Pin"));
        assert!(!hover_src.contains("btn-row-detach-"));
        assert!(!hover_src.contains("btn-row-reattach-"));

        // 2. Metadata zone uses `.relative()`, fades resting metadata to `opacity(0.)` on
        //    `group_hover`, and houses `render_thread_hover_actions` inside itself.
        let meta_start = prod_src
            .find("\nfn render_thread_meta_and_hover_zone(")
            .expect("render_thread_meta_and_hover_zone must exist");
        let meta_end = prod_src[meta_start..]
            .find("\nfn render_dedicated_status_column(")
            .map(|off| meta_start + off)
            .expect("render_dedicated_status_column follows render_thread_meta_and_hover_zone");
        let meta_src = &prod_src[meta_start..meta_end];

        assert!(meta_src.contains(".relative()"));
        assert!(meta_src.contains(".group_hover(row_group.clone(), |s| s.opacity(0.))"));
        assert!(meta_src.contains("render_thread_hover_actions("));

        // 3. Dedicated trailing status column is strictly outside the hover overlay with `14px`
        //    alignment width and `flex_shrink_0()`.
        let status_start = prod_src
            .find("\nfn render_dedicated_status_column(")
            .expect("render_dedicated_status_column must exist");
        let status_end = prod_src[status_start..]
            .find("\nfn render_remote_host_family(")
            .map(|off| status_start + off)
            .expect("render_remote_host_family follows render_dedicated_status_column");
        let status_src = &prod_src[status_start..status_end];

        assert!(status_src.contains(".w(px(14.))"));
        assert!(status_src.contains(".min_w(px(14.))"));
        assert!(status_src.contains(".flex_shrink_0()"));
        assert!(!status_src.contains("render_thread_hover_actions("));

        // 4. All 5 sidebar thread row renderers delegate to Scheme A's separated metadata zone and
        //    dedicated status column instead of attaching hover actions directly to the outer row.
        assert_eq!(
            prod_src.matches("render_thread_hover_actions(").count(),
            2,
            "render_thread_hover_actions should only appear at its definition and inside render_thread_meta_and_hover_zone"
        );
        assert_eq!(
            prod_src.matches("render_thread_meta_and_hover_zone(").count(),
            6,
            "definition + 5 sidebar row renderers"
        );
        assert_eq!(
            prod_src.matches("render_dedicated_status_column(").count(),
            6,
            "definition + 5 sidebar row renderers"
        );

        // 5. Right-click / More context menu retains all thread actions without feature loss.
        let ctx_start = prod_src
            .find("\npub fn render_thread_context_menu(")
            .expect("render_thread_context_menu must exist");
        let ctx_src = &prod_src[ctx_start..];
        for required_id in [
            "\"btn-ctx-toggle-unread\"",
            "\"btn-ctx-mark-children-read\"",
            "\"btn-ctx-pin-thread\"",
            "\"btn-ctx-detach-thread\"",
            "\"btn-ctx-reference-thread\"",
            "\"btn-ctx-fork-thread\"",
            "\"btn-ctx-rename-thread\"",
            "\"btn-ctx-archive-thread\"",
        ] {
            assert!(
                ctx_src.contains(required_id),
                "context menu must preserve action `{required_id}`"
            );
        }
    }
}
