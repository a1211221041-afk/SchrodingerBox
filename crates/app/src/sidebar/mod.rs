//! Left navigation sidebar sheet (`288 DIP` wide / `256 DIP` compact, `r-2xl = 25 DIP`).
//!
//! Implements M0-04:
//! - Brand row with new-thread action (switches center sheet to empty state)
//! - Live title-filtering search input + clear trigger
//! - In-sidebar Inbox filter button with teal pending-interaction count badge
//! - "需要你" quick-jump section + workspace-grouped thread tree with running summaries & pending dots
//! - Bottom Oryn-style capsule navigation switching between "线程" and "项目"

pub mod peer_panel;

use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    AnyElement, AppContext as _, Context, Entity, Focusable as _, HighlightStyle,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Window, div, prelude::FluentBuilder as _, px,
    svg,
};
use gpui_component::input::{Input, InputState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::delegation::DelegationPhase;
use workbench_core::layout::{THREAD_HEADER_HEIGHT, WindowChromeMode};
use workbench_core::model::{
    DelegationBadge, HarnessKind, PeerConnectionStatus, PendingInteractionKind,
    SearchHighlightSpan, ThreadReference, ThreadRunState, ThreadSearchResult, ThreadSummary,
    ThreadWorktreeInfo, TranscriptSearchHit, WorkbenchStore, WorkspaceProject,
};
use workbench_core::peer::{RemotePendingInteraction, RemoteThreadSummary};
use workbench_core::theme::{SignalPriority, ThemeMode, ToolCategory};

pub use peer_panel::{
    PeerHostGroupState, PeerManagerModalProps, PeerModalFeedback, filter_remote_threads,
    format_short_host_tag, render_peer_manager_modal, render_peer_status_dot,
    render_peer_status_pill, render_transport_badge,
};

use crate::composer::{DraggedThreadRef, ThreadDragPreview};
use crate::layout::WorkbenchShell;
use crate::settings::SettingsSection;
use crate::theme::GpuiTheme;
use crate::window::drag_spacer;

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

/// Active right-click context menu state anchored to a sidebar thread row (`M4-07`).
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadContextMenuState {
    pub reference: ThreadReference,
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

/// Collects permanent workspace groups for the left sidebar tree (`V4-17`).
///
/// Unlike `WorkbenchStore::filtered_workspace_groups`, this preserves 0-thread empty projects
/// whenever no active filter hides them (including SQLite persistence mode where
/// `sqlite_search_result_ids` is `Some(...)` even for empty search queries), and also matches
/// workspace name/path when searching locally without `inbox_only`.
pub fn sidebar_workspace_groups<'a>(store: &'a WorkbenchStore) -> Vec<SidebarWorkspaceGroup<'a>> {
    let query = store.filter.search_query.trim().to_lowercase();
    let has_query = !query.is_empty();
    let inbox_only = store.filter.inbox_only;
    let matched_set: Option<BTreeSet<&str>> = store
        .sqlite_search_result_ids
        .as_ref()
        .map(|ids| ids.iter().map(String::as_str).collect());

    store
        .workspaces
        .iter()
        .filter_map(|workspace| {
            let threads: Vec<&ThreadSummary> = match (store.sqlite_search_result_ids.as_ref(), matched_set.as_ref()) {
                (Some(matched_ids), Some(set)) => matched_ids
                    .iter()
                    .filter_map(|id| store.threads.iter().find(|t| t.id == *id))
                    .filter(|t| {
                        t.workspace_id == workspace.id
                            && set.contains(t.id.as_str())
                            && (!inbox_only || t.has_pending_interactions())
                    })
                    .collect(),
                _ => store
                    .threads
                    .iter()
                    .filter(|t| t.workspace_id == workspace.id && store.filter.matches_thread(t))
                    .collect(),
            };
            let workspace_matches = has_query
                && !inbox_only
                && (workspace.name.to_lowercase().contains(&query)
                    || workspace.path.to_lowercase().contains(&query));
            if (!has_query && !inbox_only) || !threads.is_empty() || workspace_matches {
                Some(SidebarWorkspaceGroup { workspace, threads })
            } else {
                None
            }
        })
        .collect()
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
const TREE_LANE_START_X: f32 = 12.0;
const TREE_LANE_STEP_PX: f32 = 12.0;
const TREE_BRANCH_ARM_PX: f32 = 8.0;
const TREE_DEEP_BRANCH_X: f32 = 46.0;
const TREE_DEEP_INDENT_PX: f32 = 54.0;
const TREE_RAIL_THICKNESS_PX: f32 = 1.0;
const TREE_BRANCH_Y_PX: f32 = 16.0;

/// Mutually-exclusive progress bucket used to aggregate descendant status counts for
/// the AC-1 3-color segmented progress bar (`WO-020`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescendantProgressBucket {
    Pending,
    Running,
    Completed,
    Idle,
}

/// Classifies one descendant thread into a mutually-exclusive progress bucket (`WO-020`).
///
/// Priority order: `Pending` > `Running` > `Completed` > `Idle` (cancelled / failed / not-started
/// sessions fall into `Idle` so the neutral track represents remaining non-completed work).
pub fn classify_descendant_progress(thread: &ThreadSummary) -> DescendantProgressBucket {
    if thread.has_pending_interactions() || thread.state == ThreadRunState::NeedsAttention {
        DescendantProgressBucket::Pending
    } else if thread.state.is_running() {
        DescendantProgressBucket::Running
    } else if thread.state == ThreadRunState::Completed
        || thread.delegation_phase == Some(DelegationPhase::Succeeded)
    {
        DescendantProgressBucket::Completed
    } else {
        DescendantProgressBucket::Idle
    }
}

/// Pure-flexbox proportional widths (`0.0..=1.0`) for the AC-1 `3px` 3-color segmented
/// progress bar (`WO-020`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidebarProgressSegments {
    pub completed_ratio: f32,
    pub running_ratio: f32,
    pub pending_ratio: f32,
    pub idle_ratio: f32,
}

/// Computes zero-division-safe, clamped segment ratios for a parent thread's descendants (`WO-020`).
pub fn compute_progress_segments(
    completed: usize,
    running: usize,
    pending: usize,
    total: usize,
) -> SidebarProgressSegments {
    if total == 0 {
        return SidebarProgressSegments {
            completed_ratio: 0.0,
            running_ratio: 0.0,
            pending_ratio: 0.0,
            idle_ratio: 0.0,
        };
    }
    let clamped_completed = completed.min(total);
    let clamped_running = running.min(total.saturating_sub(clamped_completed));
    let clamped_pending = pending.min(total.saturating_sub(clamped_completed + clamped_running));
    let remaining_idle = total.saturating_sub(clamped_completed + clamped_running + clamped_pending);
    let denom = total as f32;
    SidebarProgressSegments {
        completed_ratio: clamped_completed as f32 / denom,
        running_ratio: clamped_running as f32 / denom,
        pending_ratio: clamped_pending as f32 / denom,
        idle_ratio: remaining_idle as f32 / denom,
    }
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
    pub collapsed: bool,
    pub is_last_sibling: bool,
    /// One entry per ancestor level `1..depth` (`len == depth.saturating_sub(1)`).
    /// `true` indicates that ancestor still has following siblings and requires a continuing
    /// vertical guide rail `│`; empty for roots and direct children (`depth <= 1`) because
    /// top-level sibling roots are visually separated.
    pub ancestor_continuations: Vec<bool>,
}

/// One root session paired with all currently visible descendants grouped into its AC-1
/// recessed nested well (`WO-020`).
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

/// Partitions flattened [`SidebarTreeNode`] output into top-level root families so each expanded
/// delegation tree renders inside a single recessed nested container cleanly separated from
/// adjacent sibling roots (`WO-020`).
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
/// Depths 1..=3 get full dedicated 12 DIP lanes (`indent = 20 / 32 / 44 DIP`).
/// Depths 4+ cap indentation at `54 DIP`: ancestor lanes 1..=3 stay aligned at `x = 12 / 24 / 36 DIP`,
/// and ancestor continuations at depth `>= 4` fold onto their true `x = 46 DIP` rail so deep
/// hierarchies stay connected without crushing titles in 256 DIP sidebars.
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
            indent_px: branch_rail_x + TREE_BRANCH_ARM_PX,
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

/// Computes compact horizontal guide rail geometry for descendant rows (`depth >= 1`) rendered
/// inside an AC-1 recessed nested well (`WO-020`).
///
/// - `depth == 1` aligns cleanly inside the recessed well without a redundant L0 rail.
/// - `depth == 2..=3` gets dedicated 12 DIP nested guide lanes (`indent = 18 / 30 DIP`).
/// - `depth >= 4` caps indentation at `42 DIP` (`compact_overflow = true`) so deep delegation
///   titles remain readable even in 260 DIP narrow sidebars while keeping ancestor rails accurate.
pub fn compute_well_guide_layout(
    depth: usize,
    ancestor_continuations: &[bool],
) -> SidebarTreeGuideLayout {
    const WELL_RAIL_START_X: f32 = 10.0;
    const WELL_RAIL_STEP_PX: f32 = 12.0;
    const WELL_BRANCH_ARM_PX: f32 = 8.0;
    const WELL_DEEP_BRANCH_X: f32 = 34.0;
    const WELL_DEEP_INDENT_PX: f32 = 42.0;

    if depth <= 1 {
        return SidebarTreeGuideLayout {
            indent_px: if depth == 1 { 2.0 } else { 0.0 },
            branch_rail_x: 0.0,
            branch_arm_px: 0.0,
            ancestor_rails: Vec::new(),
            compact_overflow: false,
        };
    }

    if depth <= TREE_MAX_FULL_DEPTH {
        let mut ancestor_rails = Vec::with_capacity(depth.saturating_sub(2));
        for anc_depth in 2..depth {
            let continues = ancestor_continuations
                .get(anc_depth - 1)
                .copied()
                .unwrap_or(false);
            let rail_x = WELL_RAIL_START_X + ((anc_depth - 2) as f32) * WELL_RAIL_STEP_PX;
            ancestor_rails.push((rail_x, anc_depth, continues));
        }
        let branch_rail_x = WELL_RAIL_START_X + ((depth - 2) as f32) * WELL_RAIL_STEP_PX;
        SidebarTreeGuideLayout {
            indent_px: branch_rail_x + WELL_BRANCH_ARM_PX,
            branch_rail_x,
            branch_arm_px: WELL_BRANCH_ARM_PX,
            ancestor_rails,
            compact_overflow: false,
        }
    } else {
        let mut ancestor_rails = Vec::with_capacity(3);
        let l2_continues = ancestor_continuations.get(1).copied().unwrap_or(false);
        let l3_continues = ancestor_continuations.get(2).copied().unwrap_or(false);
        ancestor_rails.push((WELL_RAIL_START_X, 2, l2_continues));
        ancestor_rails.push((WELL_RAIL_START_X + WELL_RAIL_STEP_PX, 3, l3_continues));

        let deep_ancestor_continues = ancestor_continuations
            .get(3..)
            .is_some_and(|tail| tail.iter().any(|&c| c));
        if deep_ancestor_continues {
            ancestor_rails.push((WELL_DEEP_BRANCH_X, 4, true));
        }

        SidebarTreeGuideLayout {
            indent_px: WELL_DEEP_INDENT_PX,
            branch_rail_x: WELL_DEEP_BRANCH_X,
            branch_arm_px: WELL_BRANCH_ARM_PX,
            ancestor_rails,
            compact_overflow: true,
        }
    }
}

/// Returns the branch rail `x` coordinate used by direct children of a node at `parent_depth`.
#[cfg(test)]
fn child_branch_rail_x(parent_depth: usize) -> f32 {
    let child_depth = parent_depth + 1;
    if child_depth <= TREE_MAX_FULL_DEPTH {
        TREE_LANE_START_X + ((child_depth - 1) as f32) * TREE_LANE_STEP_PX
    } else {
        TREE_DEEP_BRANCH_X
    }
}

/// Returns the branch rail `x` coordinate inside an AC-1 well for children of a node at `parent_depth`.
fn well_child_branch_rail_x(parent_depth: usize) -> Option<f32> {
    if parent_depth == 0 {
        return None;
    }
    let child_depth = parent_depth + 1;
    Some(if child_depth <= TREE_MAX_FULL_DEPTH {
        10.0 + ((child_depth - 2) as f32) * 12.0
    } else {
        34.0
    })
}

/// Organizes a workspace's threads into a deterministic parent-child hierarchy tree (`M4-07`, `WO-004`).
///
/// - Children whose `parent_thread_id` is present in `threads` nest directly beneath their parent.
/// - Threads whose parent is absent (e.g. filtered out by search/inbox) remain visible as roots.
/// - Computes true `depth`, `is_last_sibling`, `ancestor_continuations`, `descendant_count`,
///   `running_descendant_count`, and `pending_descendant_count` across arbitrarily deep trees.
/// - Collapsed parents hide their descendants while preserving accurate descendant metrics.
/// - Cycle-safe against malformed `parent_thread_id` graphs.
pub fn build_sidebar_thread_tree<'a>(
    threads: &[&'a ThreadSummary],
    collapsed_parents: &BTreeSet<String>,
) -> Vec<SidebarTreeNode<'a>> {
    let present_ids: BTreeSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
    let mut children_by_parent: BTreeMap<&str, Vec<&'a ThreadSummary>> = BTreeMap::new();
    let mut roots: Vec<&'a ThreadSummary> = Vec::new();

    for &thread in threads {
        let parent_in_group = thread
            .parent_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|pid| !pid.is_empty() && *pid != thread.id.as_str() && present_ids.contains(pid));
        if let Some(pid) = parent_in_group {
            children_by_parent.entry(pid).or_default().push(thread);
        } else {
            roots.push(thread);
        }
    }

    let mut out = Vec::with_capacity(threads.len());
    let mut visited: BTreeSet<&str> = BTreeSet::new();

    fn collect_descendant_stats<'a>(
        parent_id: &str,
        children_by_parent: &BTreeMap<&str, Vec<&'a ThreadSummary>>,
        already_visited: &BTreeSet<&'a str>,
        counted: &mut BTreeSet<&'a str>,
    ) -> (usize, usize, usize, usize) {
        let mut total = 0usize;
        let mut completed = 0usize;
        let mut running = 0usize;
        let mut pending = 0usize;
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
                    DescendantProgressBucket::Completed => completed += 1,
                    DescendantProgressBucket::Idle => {}
                }
                let (sub_total, sub_completed, sub_running, sub_pending) =
                    collect_descendant_stats(cid, children_by_parent, already_visited, counted);
                total += sub_total;
                completed += sub_completed;
                running += sub_running;
                pending += sub_pending;
            }
        }
        (total, completed, running, pending)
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
        ) = collect_descendant_stats(
            thread.id.as_str(),
            children_by_parent,
            visited,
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
                    &mut visited,
                    &mut out,
                );
            }
        }
    }

    out
}

pub struct SidebarRenderProps<'a> {
    pub width: f32,
    pub chrome_mode: WindowChromeMode,
    pub store: &'a WorkbenchStore,
    pub default_new_thread_harness: HarnessKind,
    pub new_thread_menu_open: bool,
    pub needs_you_expanded: bool,
    pub inline_workspace_path_open: bool,
    pub collapsed_workspaces: &'a BTreeSet<String>,
    pub stashed_empty_draft_workspaces: &'a BTreeSet<String>,
    pub collapsed_parent_threads: &'a BTreeSet<String>,
    pub peer_host_groups: &'a PeerHostGroupState,
    pub search_input: &'a Entity<InputState>,
    pub workspace_path_input: &'a Entity<InputState>,
    pub sidebar_scroll: &'a gpui::ScrollHandle,
    pub focus_rings: &'a crate::theme::FocusRingRegistry,
}

pub fn render_sidebar(
    theme: &GpuiTheme,
    props: SidebarRenderProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let store = props.store;
    let is_remote_view = store.active_remote_thread.is_some();
    let inbox_active = store.filter.inbox_only;
    let has_search = !store.filter.search_query.trim().is_empty();
    let search_focused = props.search_input.read(cx).focus_handle(cx).is_focused(window);
    let theme_icon = match theme.mode {
        ThemeMode::Dark => IconName::Sun,
        ThemeMode::Light => IconName::Moon,
    };
    let needs_you_proj = build_needs_you_projection(store, props.needs_you_expanded);
    let new_thread_label = if is_remote_view {
        "新建本机会话"
    } else {
        "新会话"
    };
    let press_bg = theme.press_bg();
    let press_ink_bg = theme.press_ink_bg();
    let fh_toggle_theme = props.focus_rings.handle("btn-toggle-theme", cx);
    let fh_collapse_sidebar = props.focus_rings.handle("btn-collapse-sidebar", cx);
    let fh_new_thread = props.focus_rings.handle("btn-new-thread", cx);
    let fh_new_thread_menu = props.focus_rings.handle("btn-new-thread-harness-menu", cx);
    let fh_inbox_filter = props.focus_rings.handle("btn-sidebar-inbox-filter", cx);
    let fh_nav_ws = props.focus_rings.handle("btn-sidebar-nav-workspaces", cx);
    let fh_nav_peers = props.focus_rings.handle("btn-sidebar-nav-peers", cx);
    let fh_nav_settings = props.focus_rings.handle("btn-sidebar-nav-settings", cx);

    div()
        .id("workbench-sidebar")
        .w(px(props.width))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .rounded(theme.r_shell)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        // Brand row (48 DIP)
        .child(
            div()
                .h(px(THREAD_HEADER_HEIGHT))
                .px(px(14.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .flex_shrink_0()
                // Own geometric product mark
                .child(
                    div()
                        .w(px(26.))
                        .h(px(26.))
                        .rounded(theme.r_control)
                        .bg(theme.ink)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_size))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme.ink_fg)
                                .child("✧"),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.prose_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("许愿机"),
                )
                .child(drag_spacer(props.chrome_mode))
                // Runtime Dark / Light theme switch
                .child(
                    crate::theme::with_neutral_focus(
                        div()
                            .id("btn-toggle-theme")
                            .w(px(28.))
                            .h(px(28.))
                            .rounded(theme.r_control)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                            .active(move |s| s.bg(press_bg))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_theme(window, cx);
                            }))
                            .child(
                                svg()
                                    .path(theme_icon.path())
                                    .size(px(14.))
                                    .text_color(theme.text_muted),
                            ),
                        &fh_toggle_theme,
                        theme,
                    ),
                )
                // Collapse sidebar button
                .child(
                    crate::theme::with_neutral_focus(
                        div()
                            .id("btn-collapse-sidebar")
                            .w(px(28.))
                            .h(px(28.))
                            .rounded(theme.r_control)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                            .active(move |s| s.bg(press_bg))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_sidebar(window, cx);
                            }))
                            .child(
                                svg()
                                    .path(IconName::PanelLeftClose.path())
                                    .size(px(14.))
                                    .text_color(theme.text_muted),
                            ),
                        &fh_collapse_sidebar,
                        theme,
                    ),
                ),
        )
        // Top split new-thread button + search box (`V4-16`)
        .child(
            div()
                .px(px(10.))
                .pb(px(6.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .flex_shrink_0()
                // `[＋新会话 ▾]` split button (`[＋新建本机会话 ▾]` when viewing remote thread)
                .child(
                    div()
                        .h(px(32.))
                        .rounded(theme.r_control)
                        .bg(theme.ink)
                        .flex()
                        .flex_row()
                        .items_center()
                        .overflow_hidden()
                        .child(
                            crate::theme::with_neutral_focus(
                                div()
                                    .id("btn-new-thread")
                                    .flex_1()
                                    .min_w(px(0.))
                                    .h_full()
                                    .px(px(10.))
                                    .cursor_pointer()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.))
                                    .hover(|s| s.opacity(0.9))
                                    .active(move |s| s.bg(press_ink_bg))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.start_new_thread(None, window, cx);
                                    })),
                                &fh_new_thread,
                                theme,
                            )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .min_w(px(0.))
                                        .child(
                                            svg()
                                                .path(IconName::Plus.path())
                                                .size(px(13.))
                                                .flex_shrink_0()
                                                .text_color(theme.ink_fg),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.ink_fg)
                                                .truncate()
                                                .child(new_thread_label),
                                        ),
                                )
                                .child(
                                    div()
                                        .px(px(6.))
                                        .h(px(24.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.ink_fg.opacity(0.16))
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.ink_fg)
                                                .child(props.default_new_thread_harness.label()),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .w(px(1.))
                                .h(px(16.))
                                .bg(theme.ink_fg.opacity(0.22))
                                .flex_shrink_0(),
                        )
                        .child(
                            crate::theme::with_neutral_focus(
                                div()
                                    .id("btn-new-thread-harness-menu")
                                    .w(px(28.))
                                    .h_full()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .hover(|s| s.bg(theme.ink_fg.opacity(0.12)))
                                    .active(|s| s.bg(theme.ink_fg.opacity(0.22)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_new_thread_harness_menu(cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(if props.new_thread_menu_open {
                                                IconName::ChevronUp.path()
                                            } else {
                                                IconName::ChevronDown.path()
                                            })
                                            .size(px(12.))
                                            .text_color(theme.ink_fg),
                                    ),
                                &fh_new_thread_menu,
                                theme,
                            ),
                        ),
                )
                // Live search input + compact inbox filter toggle
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .h(px(34.))
                                .px(px(9.))
                                .rounded(theme.r_control)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(if search_focused {
                                    theme.line_strong
                                } else {
                                    theme.line
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    svg()
                                        .path(IconName::Search.path())
                                        .size(px(13.))
                                        .flex_shrink_0()
                                        .text_color(if search_focused {
                                            theme.text
                                        } else {
                                            theme.text_faint
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(theme.typo.ui_size))
                                        .child(
                                            Input::new(props.search_input)
                                                .appearance(false)
                                                .bordered(false)
                                                .text_size(px(theme.typo.ui_size)),
                                        ),
                                )
                                .when(has_search, |row| {
                                    row.child(
                                        div()
                                            .id("btn-clear-sidebar-search")
                                            .w(px(20.))
                                            .h(px(20.))
                                            .rounded(theme.r_chip)
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .hover(|s| s.bg(theme.hover))
                                            .active(move |s| s.bg(press_bg))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.clear_sidebar_search(window, cx);
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::X.path())
                                                    .size(px(12.))
                                                    .text_color(theme.text_faint),
                                            ),
                                    )
                                })
                                .when(!has_search, |row| {
                                    row.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .flex_shrink_0()
                                            .child("Ctrl K"),
                                    )
                                }),
                        )
                        .child(
                            crate::theme::with_neutral_focus(
                                div()
                                    .id("btn-sidebar-inbox-filter")
                                    .w(px(34.))
                                    .h(px(34.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .bg(if inbox_active {
                                        theme.active
                                    } else {
                                        theme.inset
                                    })
                                    .border_1()
                                    .border_color(if inbox_active {
                                        theme.line_strong
                                    } else {
                                        theme.line
                                    })
                                    .hover(|s| s.bg(theme.hover))
                                    .active(move |s| s.bg(press_bg))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_inbox_filter(cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::Inbox.path())
                                            .size(px(13.))
                                            .text_color(if inbox_active {
                                                theme.text
                                            } else {
                                                theme.text_muted
                                            }),
                                    ),
                                &fh_inbox_filter,
                                theme,
                            ),
                        ),
                ),
        )
        // Pinned global "需要你" section directly below search box (0 items => completely hidden, V4-18)
        .when(!needs_you_proj.is_hidden(), |col| {
            col.child(
                div()
                    .px(px(10.))
                    .pb(px(6.))
                    .flex_shrink_0()
                    .child(render_needs_you_section(
                        theme,
                        store,
                        &needs_you_proj,
                        cx,
                    )),
            )
        })
        // Scrollable permanent workspace + session tree (`V4-17`)
        .child(
            div()
                .id("sidebar-scroll-body")
                .track_scroll(props.sidebar_scroll)
                .flex_1()
                .min_h(px(0.))
                .px(px(10.))
                .py(px(4.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(render_threads_body(theme, &props, window, cx)),
        )
        // Bottom single-line navigation directly to secondary Settings window (`V4-17`)
        .child(
            div()
                .px(px(12.))
                .h(px(36.))
                .border_t_1()
                .border_color(theme.line)
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(sidebar_footer_settings_link(
                    "btn-sidebar-nav-workspaces",
                    "工作区",
                    SettingsSection::Workspaces,
                    &fh_nav_ws,
                    theme,
                    cx,
                ))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_ghost)
                        .child("·"),
                )
                .child(sidebar_footer_settings_link(
                    "btn-sidebar-nav-peers",
                    "多主机",
                    SettingsSection::Peers,
                    &fh_nav_peers,
                    theme,
                    cx,
                ))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_ghost)
                        .child("·"),
                )
                .child(sidebar_footer_settings_link(
                    "btn-sidebar-nav-settings",
                    "设置",
                    SettingsSection::Appearance,
                    &fh_nav_settings,
                    theme,
                    cx,
                )),
        )
}

fn sidebar_footer_settings_link(
    id: &'static str,
    label: &'static str,
    section: SettingsSection,
    focus_handle: &gpui::FocusHandle,
    theme: &GpuiTheme,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let press_bg = theme.press_bg();
    crate::theme::with_neutral_focus(
        div()
            .id(id)
            .px(px(6.))
            .py(px(3.))
            .rounded(theme.r_chip)
            .cursor_pointer()
            .text_size(px(theme.typo.caption_size))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(theme.text_muted)
            .hover(|s| s.bg(theme.hover).text_color(theme.text))
            .active(move |s| s.bg(press_bg))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_settings(Some(section), cx);
            }))
            .child(label),
        focus_handle,
        theme,
    )
}

fn render_threads_body(
    theme: &GpuiTheme,
    props: &SidebarRenderProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let store = props.store;
    let collapsed_workspaces = props.collapsed_workspaces;
    let stashed_empty_draft_workspaces = props.stashed_empty_draft_workspaces;
    let collapsed_parents = props.collapsed_parent_threads;
    let peer_host_groups = props.peer_host_groups;
    let inline_workspace_path_open = props.inline_workspace_path_open;
    let workspace_path_input = props.workspace_path_input;
    let remote_inbox = store.remote_inbox_items();
    let groups = sidebar_workspace_groups(store);
    let show_remote_inbox_section = store.filter.inbox_only && !remote_inbox.is_empty();
    let local_expanded = !peer_host_groups.local_collapsed;
    let local_host_short = store
        .local_host_identity
        .as_ref()
        .map(|id| format_short_host_tag(&id.host_id));
    let local_total_threads: usize = groups.iter().map(|g| g.threads.len()).sum();
    let path_focused = workspace_path_input.read(cx).focus_handle(cx).is_focused(window);
    let has_path = !workspace_path_input.read(cx).value().trim().is_empty();

    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        // Dedicated remote pending interactions section when Inbox filter is active (`@主机名`, V3-06)
        .when(show_remote_inbox_section, |col| {
            col.child(render_remote_inbox_section(theme, store, &remote_inbox, cx))
        })
        // Top-level "本机" host group (default expanded, M6-06)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .id("btn-host-group-local")
                        .px(px(8.))
                        .h(px(30.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_local_host_group(cx);
                        }))
                        .child(
                            svg()
                                .path(if local_expanded {
                                    IconName::ChevronDown.path()
                                } else {
                                    IconName::ChevronRight.path()
                                })
                                .size(px(11.))
                                .flex_shrink_0()
                                .text_color(theme.text_faint),
                        )
                        .child(
                            div()
                                .w(px(6.5))
                                .h(px(6.5))
                                .rounded_full()
                                .bg(if store.background_host_mode {
                                    theme.signal_idle_ink
                                } else {
                                    theme.signal_idle
                                })
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("本机"),
                        )
                        .when_some(local_host_short, |row, tag| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(tag),
                            )
                        })
                        .when(store.local_host_identity.is_none(), |row| row.child(div().flex_1()))
                        .child(neutral_count_pill(theme, local_total_threads)),
                )
                .when(local_expanded, |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .when(groups.is_empty() && !(store.filter.inbox_only && !remote_inbox.is_empty()), |inner| {
                                inner.child(render_empty_filter_notice(theme, store, cx))
                            })
                            .children(groups.into_iter().map(|group| {
                                let ws = group.workspace;
                                let ws_id = ws.id.clone();
                                let ws_id_collapse = ws.id.clone();
                                let ws_id_select = ws.id.clone();
                                let ws_id_ctx = ws.id.clone();
                                let ws_name_ctx = ws.name.clone();
                                let ws_path_ctx = ws.path.clone();
                                let ws_path_tooltip = ws.path.clone();
                                let ws_name = ws.name.clone();
                                let ws_badge = ws.short_badge.clone();
                                let thread_count = group.threads.len();
                                let is_active_ws = store.active_workspace_id == ws.id;
                                let is_ws_collapsed = collapsed_workspaces.contains(&ws.id);
                                let has_stashed_draft =
                                    stashed_empty_draft_workspaces.contains(&ws.id);

                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    // Permanent workspace directory group header (0-thread empty projects visible, V4-17)
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("ws-row-{}", ws.id)))
                                            .px(px(6.))
                                            .h(px(32.))
                                            .rounded(theme.r_control)
                                            .cursor_pointer()
                                            .bg(if is_active_ws {
                                                theme.active.opacity(0.65)
                                            } else {
                                                theme.panel.opacity(0.0)
                                            })
                                            .border_1()
                                            .border_color(if is_active_ws {
                                                theme.line
                                            } else {
                                                theme.panel.opacity(0.0)
                                            })
                                            .hover(|s| s.bg(theme.hover))
                                            .active(|s| s.bg(theme.active))
                                            .tooltip(move |window, cx| {
                                                Tooltip::new(ws_path_tooltip.clone())
                                                    .build(window, cx)
                                            })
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
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.select_workspace_with_window(
                                                    ws_id_select.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-ws-collapse-{}",
                                                        ws.id
                                                    )))
                                                    .w(px(16.))
                                                    .h(px(16.))
                                                    .rounded(theme.r_chip)
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .flex_shrink_0()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .active(|s| s.bg(theme.active))
                                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                        cx.stop_propagation();
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.toggle_workspace_collapsed(
                                                            ws_id_collapse.clone(),
                                                            cx,
                                                        );
                                                        cx.stop_propagation();
                                                    }))
                                                    .child(
                                                        svg()
                                                            .path(if is_ws_collapsed {
                                                                IconName::ChevronRight.path()
                                                            } else {
                                                                IconName::ChevronDown.path()
                                                            })
                                                            .size(px(11.))
                                                            .text_color(theme.text_faint),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .w(px(24.))
                                                    .h(px(24.))
                                                    .rounded(theme.r_chip)
                                                    .bg(if is_active_ws {
                                                        theme.ink
                                                    } else {
                                                        theme.inset
                                                    })
                                                    .border_1()
                                                    .border_color(if is_active_ws {
                                                        theme.ink
                                                    } else {
                                                        theme.line
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .flex_shrink_0()
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .font_weight(gpui::FontWeight::BOLD)
                                                            .text_color(if is_active_ws {
                                                                theme.ink_fg
                                                            } else {
                                                                theme.text_muted
                                                            })
                                                            .child(ws_badge),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .text_size(px(theme.typo.ui_sm_size))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.text)
                                                    .truncate()
                                                    .child(ws_name),
                                            )
                                            .when(has_stashed_draft, |row| {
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
                                                                .child("草稿"),
                                                        ),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-ws-new-{ws_id}"
                                                    )))
                                                    .w(px(20.))
                                                    .h(px(20.))
                                                    .rounded(theme.r_chip)
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .active(|s| s.bg(theme.active))
                                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                        cx.stop_propagation();
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.start_new_thread(
                                                                Some(ws_id.clone()),
                                                                window,
                                                                cx,
                                                            );
                                                            cx.stop_propagation();
                                                        },
                                                    ))
                                                    .child(
                                                        svg()
                                                            .path(IconName::Plus.path())
                                                            .size(px(12.))
                                                            .text_color(theme.text_faint),
                                                    ),
                                            )
                                            .child(neutral_count_pill(theme, thread_count)),
                                    )
                                    .when(!is_ws_collapsed, |ws_col| {
                                        ws_col
                                            .when(group.threads.is_empty(), |empty_col| {
                                                empty_col.child(
                                                    div()
                                                        .pl(px(30.))
                                                        .py(px(3.))
                                                        .text_size(px(theme.typo.caption_size))
                                                        .text_color(theme.text_faint)
                                                        .child("暂无会话"),
                                                )
                                            })
                                            .when(!group.threads.is_empty(), |tree_col| {
                                                let tree_nodes = build_sidebar_thread_tree(
                                                    &group.threads,
                                                    collapsed_parents,
                                                );
                                                let families =
                                                    group_sidebar_thread_families(tree_nodes);
                                                tree_col.child(
                                                    div()
                                                        .flex()
                                                        .flex_col()
                                                        .gap(px(6.))
                                                        .children(families.into_iter().map(
                                                            |family| {
                                                                render_thread_family(
                                                                    theme, store, family, cx,
                                                                )
                                                            },
                                                        )),
                                                )
                                            })
                                    })
                            }))
                            .when(store.search_has_more, |inner| {
                                let loaded = store
                                    .sqlite_search_result_ids
                                    .as_ref()
                                    .map_or(store.threads.len(), Vec::len);
                                let total = store.search_total_matches;
                                inner.child(
                                    div()
                                        .id("btn-load-more-threads")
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
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.load_more_search_results(cx);
                                        }))
                                        .child(
                                            div()
                                                .font_features(theme.tabular_nums())
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.text_muted)
                                                .child(format!("加载更多会话（{loaded}/{total}）")),
                                        ),
                                )
                            })
                            // Bottom of permanent workspace tree: `＋ 打开本地目录…` (`Ctrl+O`) + optional inline path entry (`V4-17`)
                            .child(
                                div()
                                    .pt(px(2.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.))
                                            .child(
                                                div()
                                                    .id("btn-sidebar-open-local-workspace")
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .h(px(30.))
                                                    .px(px(9.))
                                                    .rounded(theme.r_control)
                                                    .bg(theme.inset)
                                                    .border_1()
                                                    .border_color(theme.line)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .active(|s| s.bg(theme.active))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap(px(6.))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.prompt_open_local_workspace(
                                                            window, cx,
                                                        );
                                                    }))
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap(px(6.))
                                                            .min_w(px(0.))
                                                            .child(
                                                                svg()
                                                                    .path(
                                                                        IconName::FolderPlus.path(),
                                                                    )
                                                                    .size(px(12.5))
                                                                    .flex_shrink_0()
                                                                    .text_color(theme.text_muted),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(
                                                                        theme.typo.ui_sm_size,
                                                                    ))
                                                                    .font_weight(
                                                                        gpui::FontWeight::MEDIUM,
                                                                    )
                                                                    .text_color(theme.text)
                                                                    .truncate()
                                                                    .child("打开本地目录…"),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .text_color(theme.text_faint)
                                                            .flex_shrink_0()
                                                            .child("Ctrl O"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-sidebar-toggle-inline-path")
                                                    .w(px(28.))
                                                    .h(px(30.))
                                                    .rounded(theme.r_control)
                                                    .bg(if inline_workspace_path_open {
                                                        theme.active
                                                    } else {
                                                        theme.inset
                                                    })
                                                    .border_1()
                                                    .border_color(if inline_workspace_path_open {
                                                        theme.line_strong
                                                    } else {
                                                        theme.line
                                                    })
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .flex_shrink_0()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .active(|s| s.bg(theme.active))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.toggle_inline_workspace_path_input(
                                                            window, cx,
                                                        );
                                                    }))
                                                    .child(
                                                        svg()
                                                            .path(IconName::FolderOpen.path())
                                                            .size(px(12.))
                                                            .text_color(theme.text_muted),
                                                    ),
                                            ),
                                    )
                                    .when(inline_workspace_path_open, |inline_box| {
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
                                                        .bg(if has_path {
                                                            theme.ink
                                                        } else {
                                                            theme.raised
                                                        })
                                                        .border_1()
                                                        .border_color(if has_path {
                                                            theme.ink
                                                        } else {
                                                            theme.line
                                                        })
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .flex_shrink_0()
                                                        .when(has_path, |btn| {
                                                            btn.cursor_pointer()
                                                                .hover(|s| s.opacity(0.9))
                                                                .active(|s| s.bg(theme.active))
                                                                .on_click(cx.listener(
                                                                    |this, _, window, cx| {
                                                                        this.submit_local_workspace(
                                                                            window, cx,
                                                                        );
                                                                    },
                                                                ))
                                                        })
                                                        .child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .font_weight(
                                                                    gpui::FontWeight::MEDIUM,
                                                                )
                                                                .text_color(if has_path {
                                                                    theme.ink_fg
                                                                } else {
                                                                    theme.text_ghost
                                                                })
                                                                .child("打开"),
                                                        ),
                                                ),
                                        )
                                    }),
                            ),
                    )
                }),
        )
        // Paired remote Windows host groups (default collapsed; on-demand paginated load on expand, M6-06)
        .when(!store.paired_peers.is_empty(), |col| {
            col.children(store.paired_peers.iter().enumerate().map(|(idx, peer)| {
                render_remote_host_group(theme, store, peer, idx, peer_host_groups, cx)
            }))
        })
}

fn render_remote_host_group(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    peer: &workbench_core::peer::PairedPeerRecord,
    idx: usize,
    peer_host_groups: &PeerHostGroupState,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let host_id = peer.host_id.clone();
    let host_toggle = host_id.clone();
    let host_refresh = host_id.clone();
    let host_retry = host_id.clone();
    let host_more = host_id.clone();
    let expanded = peer_host_groups.is_remote_expanded(&host_id);
    let status = store.peer_connection_status(peer);
    let transport = store.peer_transport_kind(peer);
    let host_state = store.remote_host_states.get(&host_id);
    let loading = host_state.is_some_and(|s| s.loading);
    let last_error = host_state.and_then(|s| s.last_error.clone());
    let has_more = host_state.is_some_and(|s| s.has_more);
    let next_cursor = host_state.and_then(|s| s.next_cursor.clone());
    let filtered_threads: Vec<&RemoteThreadSummary> = host_state
        .map(|s| {
            filter_remote_threads(&s.threads, &store.filter.search_query)
                .into_iter()
                .filter(|t| !store.filter.inbox_only || t.pending_interaction_count > 0)
                .collect()
        })
        .unwrap_or_default();
    let truth_pending_label = remote_host_pending_truth_label(store, peer);

    div()
        .id(SharedString::from(format!("remote-host-group-{idx}")))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .id(SharedString::from(format!("btn-host-group-remote-{idx}")))
                .px(px(8.))
                .h(px(32.))
                .rounded(theme.r_control)
                .cursor_pointer()
                .bg(if expanded { theme.raised } else { theme.inset })
                .border_1()
                .border_color(if peer.revoked {
                    theme.signal_error.opacity(0.45)
                } else if expanded {
                    theme.line_strong
                } else {
                    theme.line
                })
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_remote_host_group(host_toggle.clone(), cx);
                }))
                .child(
                    svg()
                        .path(if expanded {
                            IconName::ChevronDown.path()
                        } else {
                            IconName::ChevronRight.path()
                        })
                        .size(px(11.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                )
                .child(render_peer_status_dot(theme, status))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(if peer.revoked {
                            theme.text_faint
                        } else {
                            theme.text
                        })
                        .truncate()
                        .child(peer.display_name.clone()),
                )
                .child(render_transport_badge(theme, transport))
                .child(render_peer_status_pill(theme, status))
                .when_some(
                    truth_pending_label.filter(|_| status == PeerConnectionStatus::Online),
                    |row, label| {
                        let pending_sig = theme.signal(SignalPriority::Pending);
                        row.child(
                            div()
                                .px(px(5.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(pending_sig.bg)
                                .border_1()
                                .border_color(pending_sig.border)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(pending_sig.ink)
                                        .child(label),
                                ),
                        )
                    },
                )
                .when(expanded && !peer.revoked, |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!("btn-refresh-remote-host-{idx}")))
                            .w(px(18.))
                            .h(px(18.))
                            .rounded(theme.r_chip)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.refresh_remote_host_threads(host_refresh.clone(), cx);
                                cx.stop_propagation();
                            }))
                            .child(
                                svg()
                                    .path(IconName::RotateCcw.path())
                                    .size(px(10.))
                                    .text_color(theme.text_faint),
                            ),
                    )
                }),
        )
        .when(expanded, |col| {
            col.child(
                div()
                    .pl(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .when(peer.revoked, |inner| {
                        inner.child(
                            div()
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(theme.r_control)
                                .bg(theme.signal_error.opacity(0.08))
                                .border_1()
                                .border_color(theme.signal_error.opacity(0.35))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.signal_error_ink)
                                .child("该主机已吊销，请在「多主机联动」中恢复或解除配对。"),
                        )
                    })
                    .when(!peer.revoked && loading && filtered_threads.is_empty(), |inner| {
                        inner.child(
                            div()
                                .px(px(8.))
                                .py(px(7.))
                                .rounded(theme.r_control)
                                .bg(theme.inset)
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("正在按需拉取远程会话…"),
                        )
                    })
                    .when_some(last_error.filter(|_| !peer.revoked), |inner, err| {
                        inner.child(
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
                                        .child(err),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-retry-remote-host-{idx}"
                                        )))
                                        .px(px(6.))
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
                                            this.refresh_remote_host_threads(
                                                host_retry.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_muted)
                                                .child("重试"),
                                        ),
                                ),
                        )
                    })
                    .when(
                        !peer.revoked
                            && !loading
                            && status == PeerConnectionStatus::Online
                            && filtered_threads.is_empty(),
                        |inner| {
                            inner.child(
                                div()
                                    .px(px(8.))
                                    .py(px(6.))
                                    .rounded(theme.r_control)
                                    .bg(theme.inset)
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .child("该主机共享工作区暂无匹配会话"),
                            )
                        },
                    )
                    .children(filtered_threads.into_iter().enumerate().map(|(row_idx, rt)| {
                        let is_selected = store.active_remote_thread.as_ref().is_some_and(|v| {
                            v.host_id == rt.host_id && v.summary.thread_id == rt.thread_id
                        });
                        render_remote_thread_row(
                            theme,
                            rt,
                            &peer.display_name,
                            idx,
                            row_idx,
                            is_selected,
                            cx,
                        )
                    }))
                    .when(has_more && !peer.revoked, |inner| {
                        let cursor_arg = next_cursor.clone();
                        inner.child(
                            div()
                                .id(SharedString::from(format!(
                                    "btn-load-more-remote-host-{idx}"
                                )))
                                .h(px(28.))
                                .px(px(8.))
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
                                        .child(if loading {
                                            "加载中…"
                                        } else {
                                            "加载更多远程会话"
                                        }),
                                ),
                        )
                    }),
            )
        })
        .into_any_element()
}

fn render_remote_thread_row(
    theme: &GpuiTheme,
    remote: &RemoteThreadSummary,
    host_display_name: &str,
    host_idx: usize,
    row_idx: usize,
    is_selected: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let host_id = remote.host_id.clone();
    let thread_id = remote.thread_id.clone();
    let sw_id = remote.shared_workspace_id.clone();
    let host_down = host_id.clone();
    let tid_down = thread_id.clone();
    let sw_down = sw_id.clone();
    let host_click = host_id.clone();
    let tid_click = thread_id.clone();
    let sw_click = sw_id.clone();

    let thread_ref = remote.to_reference();
    let ctx_ref = thread_ref.clone();
    let drag_theme = theme.clone();
    let drag_host_label = host_display_name.to_string();
    let weak_shell = cx.weak_entity();
    let has_pending = remote.pending_interaction_count > 0;
    let subtitle = format!("{} · {}", remote.shared_workspace_id, remote.updated_label);

    div()
        .id(SharedString::from(format!(
            "remote-thread-row-{host_idx}-{row_idx}"
        )))
        .w_full()
        .px(px(9.))
        .py(px(7.))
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
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .child(render_thread_state_dot(theme, &remote.state, has_pending))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(if is_selected {
                            gpui::FontWeight::MEDIUM
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(if is_selected {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .truncate()
                        .child(remote.title.clone()),
                )
                .when(has_pending, |row| {
                    if remote.pending_interaction_count > 1 {
                        row.child(inbox_count_pill(theme, remote.pending_interaction_count, false))
                    } else {
                        row.child(
                            div()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded_full()
                                .bg(theme.signal_pending)
                                .flex_shrink_0(),
                        )
                    }
                }),
        )
        .child(
            div()
                .pl(px(12.))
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
                                .child(remote.harness.label()),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(subtitle),
                ),
        )
        .into_any_element()
}

fn render_needs_you_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    projection: &NeedsYouProjection,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pending_sig = theme.signal(SignalPriority::Pending);
    let uncertain_count = projection.uncertain_remote_hosts.len();
    let total = projection.total_count;

    div()
        .id("sidebar-needs-you-section")
        .p(px(6.))
        .rounded(theme.r_shell)
        .bg(theme.inset)
        .border_1()
        .border_color(pending_sig.border)
        .flex()
        .flex_col()
        .gap(px(4.))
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
                        .text_color(pending_sig.ink),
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
                                .bg(pending_sig.bg)
                                .border_1()
                                .border_color(pending_sig.border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(pending_sig.ink)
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
                                .bg(pending_sig.bg)
                                .border_1()
                                .border_color(pending_sig.border)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(pending_sig.ink)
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
                            .text_color(pending_sig.ink)
                            .child(if expanded {
                                "收起（仅置顶 3 条）".to_string()
                            } else {
                                format!("查看全部待处理（{total}）→")
                            }),
                    ),
            )
        })
}

fn render_remote_inbox_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    remote_inbox: &[(RemotePendingInteraction, String)],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .px(px(8.))
                .h(px(24.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    svg()
                        .path(IconName::Globe.path())
                        .size(px(12.))
                        .text_color(theme.signal_pending_ink),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child("远端主机待处理"),
                )
                .child(inbox_count_pill(theme, remote_inbox.len(), false)),
        )
        .children(remote_inbox.iter().enumerate().map(|(ix, (item, host_name))| {
            render_remote_inbox_row(
                theme,
                store,
                item,
                host_name,
                format!("inbox-remote-{ix}-{}", item.interaction_id),
                cx,
            )
        }))
}

fn render_remote_inbox_row(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    item: &RemotePendingInteraction,
    host_display_name: &str,
    element_id: String,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let host_id = item.host_id.clone();
    let thread_id = item.thread_id.clone();
    let sw_id = item.shared_workspace_id.clone();
    let interaction_id = item.interaction_id.clone();
    let host_tag = format!("@{}", format_short_host_tag(host_display_name));
    let is_selected = store.active_remote_thread.as_ref().is_some_and(|v| {
        v.host_id == item.host_id && v.summary.thread_id == item.thread_id
    }) && store.focused_interaction_id.as_deref() == Some(item.interaction_id.as_str());
    let pending_sig = theme.signal(SignalPriority::Pending);

    div()
        .id(SharedString::from(element_id))
        .px(px(10.))
        .py(px(7.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .flex()
        .flex_col()
        .gap(px(4.))
        .border_1()
        .border_color(if is_selected {
            theme.line_strong
        } else {
            theme.panel.opacity(0.0)
        })
        .when(is_selected, |el| el.bg(theme.active))
        .when(!is_selected, |el| el.hover(|s| s.bg(theme.hover)))
        .active(|s| s.bg(theme.active))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.open_remote_thread_at_interaction(
                host_id.clone(),
                thread_id.clone(),
                Some(sw_id.clone()),
                Some(interaction_id.clone()),
                window,
                cx,
            );
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .w(px(7.))
                        .h(px(7.))
                        .rounded_full()
                        .bg(pending_sig.dot)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(item.thread_title.clone()),
                )
                .child(
                    div()
                        .px(px(6.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(pending_sig.bg)
                        .border_1()
                        .border_color(pending_sig.border)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(pending_sig.ink)
                                .child(item.kind.badge()),
                        ),
                ),
        )
        .child(
            div()
                .pl(px(13.))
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
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child(host_tag),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(item.summary.clone()),
                ),
        )
        .into_any_element()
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

/// Returns the restrained per-depth semantic accent used for delegation tree rails, left edge bars,
/// and depth pills across Zinc Dark and Zinc Light (`WO-004`).
fn tree_depth_accent(theme: &GpuiTheme, depth: usize) -> gpui::Hsla {
    match depth {
        0 => theme.line_strong,
        1 => theme.category_color(ToolCategory::Agent),
        2 => theme.category_color(ToolCategory::Web),
        3 => theme.category_color(ToolCategory::Edit),
        _ => theme.category_color(ToolCategory::Exec),
    }
}

/// Returns a restrained guide rail stroke color calibrated for AC-1 recessed wells across
/// both Zinc Dark and Zinc Light (`WO-004`, `WO-020`).
fn tree_guide_rail_color(theme: &GpuiTheme, depth: usize) -> gpui::Hsla {
    if depth <= 2 {
        let alpha = match theme.mode {
            ThemeMode::Dark => 0.78,
            ThemeMode::Light => 0.85,
        };
        return theme.line_strong.opacity(alpha);
    }
    let base = tree_depth_accent(theme, depth);
    let alpha = match theme.mode {
        ThemeMode::Dark => 0.56,
        ThemeMode::Light => 0.64,
    };
    base.opacity(alpha)
}

/// Formats the compact AC-1 completion-ratio fold pill (`{completed}/{total}`) and its semantic
/// highlight priority (`Pending` > `Running` > neutral) for parent nodes (`WO-020`).
pub fn format_ac1_fold_pill(
    node: &SidebarTreeNode<'_>,
) -> Option<(String, Option<SignalPriority>)> {
    if node.child_count == 0 {
        return None;
    }
    let total = node.descendant_count.max(node.child_count);
    let completed = node.completed_descendant_count.min(total);
    let priority = if node.pending_descendant_count > 0 {
        Some(SignalPriority::Pending)
    } else if node.running_descendant_count > 0 {
        Some(SignalPriority::Running)
    } else {
        None
    };
    Some((format!("{completed}/{total}"), priority))
}

/// Formats the compact descendant count badge displayed on parent nodes (`WO-004`).
///
/// - Collapsed parents surface total descendant scale plus live pending/running descendant counts.
/// - Expanded parents show a restrained descendant count indicator so delegation groups stand out
///   clearly from plain leaf threads.
pub fn format_tree_parent_badge(node: &SidebarTreeNode<'_>) -> Option<(String, Option<SignalPriority>)> {
    if node.child_count == 0 {
        return None;
    }
    let total = node.descendant_count.max(node.child_count);
    if node.collapsed {
        if node.pending_descendant_count > 0 {
            Some((
                format!("+{total} · {}待", node.pending_descendant_count),
                Some(SignalPriority::Pending),
            ))
        } else if node.running_descendant_count > 0 {
            Some((
                format!("+{total} · {}运行", node.running_descendant_count),
                Some(SignalPriority::Running),
            ))
        } else {
            Some((format!("+{total}"), None))
        }
    } else if node.pending_descendant_count > 0 {
        Some((
            format!("{total} · {}待", node.pending_descendant_count),
            Some(SignalPriority::Pending),
        ))
    } else if node.running_descendant_count > 0 {
        Some((
            format!("{total} · {}运行", node.running_descendant_count),
            Some(SignalPriority::Running),
        ))
    } else {
        Some((format!("{total}子"), None))
    }
}

fn render_depth_pill(theme: &GpuiTheme, depth: usize, compact_title_badge: bool) -> AnyElement {
    let accent = tree_depth_accent(theme, depth);
    let (bg_alpha, border_alpha) = match theme.mode {
        ThemeMode::Dark => (0.16, 0.42),
        ThemeMode::Light => (0.11, 0.36),
    };
    div()
        .px(px(if compact_title_badge { 5. } else { 4.5 }))
        .h(px(24.))
        .rounded(theme.r_chip)
        .bg(accent.opacity(bg_alpha))
        .border_1()
        .border_color(accent.opacity(border_alpha))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(
            div()
                .font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(accent)
                .child(format!("L{depth}")),
        )
        .into_any_element()
}

/// Renders the AC-1 compact `tnum` completion-ratio fold pill (`2/6`) in the top-right corner
/// of a parent session card; clicking toggles collapse/expand for the entire subtree (`WO-020`).
fn render_ac1_fold_pill(
    theme: &GpuiTheme,
    node: &SidebarTreeNode<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> Option<AnyElement> {
    let (label, priority) = format_ac1_fold_pill(node)?;
    let thread_id_toggle = node.thread.id.clone();
    let toggle_id = SharedString::from(format!("btn-toggle-children-{}", node.thread.id));
    let fold_tooltip = if node.collapsed {
        "展开子代理"
    } else {
        "收起子代理"
    };
    let chevron = if node.collapsed {
        IconName::ChevronRight
    } else {
        IconName::ChevronDown
    };
    let (bg, border, ink) = match priority {
        Some(p) => {
            let sig = theme.signal(p);
            (sig.bg, sig.border, sig.ink)
        }
        None => (theme.accent_soft, theme.line, theme.text_muted),
    };

    Some(
        div()
            .id(toggle_id)
            .px(px(6.))
            .h(px(24.))
            .rounded(theme.r_chip)
            .bg(bg)
            .border_1()
            .border_color(border)
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.))
            .flex_shrink_0()
            .hover(|s| s.bg(theme.active))
            .active(|s| s.bg(theme.active))
            .tooltip(move |window, cx| Tooltip::new(fold_tooltip).build(window, cx))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_parent_thread_collapsed(thread_id_toggle.clone(), cx);
                cx.stop_propagation();
            }))
            .child(
                svg()
                    .path(chevron.path())
                    .size(px(12.))
                    .flex_shrink_0()
                    .text_color(ink),
            )
            .child(
                div()
                    .font_features(theme.tabular_nums())
                    .text_size(px(theme.typo.caption_size))
                    .font_weight(if priority.is_some() {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::MEDIUM
                    })
                    .text_color(ink)
                    .child(label),
            )
            .into_any_element(),
    )
}

/// Renders the AC-1 `3px` flush bottom-edge 3-color segmented progress bar (`completed` / `running`
/// / `pending` over neutral `theme.line` track) using pure flexbox proportional widths (`WO-020`).
fn render_ac1_segmented_progress_bar(
    theme: &GpuiTheme,
    node: &SidebarTreeNode<'_>,
) -> impl IntoElement {
    let total = node.descendant_count.max(node.child_count);
    let segments = compute_progress_segments(
        node.completed_descendant_count,
        node.running_descendant_count,
        node.pending_descendant_count,
        total,
    );

    div()
        .w_full()
        .h(px(3.))
        .bg(theme.line)
        .flex()
        .flex_row()
        .overflow_hidden()
        .flex_shrink_0()
        .when(segments.completed_ratio > 0.0, |bar| {
            bar.child(
                div()
                    .h_full()
                    .w(gpui::relative(segments.completed_ratio))
                    .bg(theme.signal_success),
            )
        })
        .when(segments.running_ratio > 0.0, |bar| {
            bar.child(
                div()
                    .h_full()
                    .w(gpui::relative(segments.running_ratio))
                    .bg(theme.signal_running),
            )
        })
        .when(segments.pending_ratio > 0.0, |bar| {
            bar.child(
                div()
                    .h_full()
                    .w(gpui::relative(segments.pending_ratio))
                    .bg(theme.signal_pending),
            )
        })
}

/// Renders one AC-1 delegation family: high-contrast root anchor card plus (when expanded) a
/// flush recessed nested well containing all visible descendants (`WO-020`).
fn render_thread_family(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    family: SidebarThreadFamily<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let has_open_well = family.has_open_well();
    let is_collapsed_parent = family.is_collapsed_parent();
    let root_selected = store.active_remote_thread.is_none()
        && store.active_thread_id.as_deref() == Some(family.root.thread.id.as_str());
    let root_worktree = store.thread_worktree_for(&family.root.thread.id);
    let root_search = store.effective_search_result_for(family.root.thread);

    div()
        .w_full()
        .rounded(px(11.))
        .flex()
        .flex_col()
        .when(has_open_well, |el| {
            el.bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .p(px(3.))
        })
        .child(render_root_thread_card(
            theme,
            &family.root,
            root_worktree,
            root_search.as_ref(),
            root_selected,
            has_open_well,
            is_collapsed_parent,
            store.filter.inbox_only,
            cx,
        ))
        .when(has_open_well, |el| {
            el.child(render_nested_well(theme, store, &family.descendants, cx))
        })
        .into_any_element()
}

fn render_search_body_hit_preview(
    theme: &GpuiTheme,
    hit: &TranscriptSearchHit,
    match_count: usize,
    left_pad: f32,
) -> impl IntoElement {
    div()
        .pl(px(left_pad))
        .pt(px(2.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .child(
            div()
                .px(px(5.))
                .h(px(24.))
                .rounded(theme.r_chip)
                .bg(theme.signal_pending.opacity(0.14))
                .border_1()
                .border_color(theme.signal_pending.opacity(0.4))
                .flex()
                .items_center()
                .flex_shrink_0()
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.signal_pending_ink)
                        .child(if match_count > 1 {
                            format!("{} · {}处", hit.role.label(), match_count)
                        } else {
                            hit.role.label().to_string()
                        }),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(render_highlighted_text(
                    theme,
                    &hit.snippet,
                    &hit.snippet_highlights,
                )),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_root_thread_card(
    theme: &GpuiTheme,
    node: &SidebarTreeNode<'_>,
    worktree: Option<&ThreadWorktreeInfo>,
    search_result: Option<&ThreadSearchResult>,
    is_selected: bool,
    has_open_well: bool,
    is_collapsed_parent: bool,
    inbox_only: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let thread = node.thread;
    let thread_id = thread.id.clone();
    let thread_id_down = thread.id.clone();
    let focus_id = if inbox_only {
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
    let title_highlights: Vec<SearchHighlightSpan> = search_result
        .map(|res| res.title_highlights.clone())
        .unwrap_or_default();
    let body_hit_preview = search_result.and_then(|res| {
        res.body_hit
            .as_ref()
            .map(|hit| (hit.clone(), res.body_match_count))
    });
    let has_pending = thread.has_pending_interactions();
    let is_running = thread.state.is_running();
    let has_children = node.child_count > 0;
    let total_descendants = node.descendant_count.max(node.child_count);
    let completed_descendants = node.completed_descendant_count.min(total_descendants);
    let all_descendants_done = has_children
        && total_descendants > 0
        && node.running_descendant_count == 0
        && node.pending_descendant_count == 0
        && completed_descendants == total_descendants;
    let delegation_badge = thread.delegation_badge();
    let subtitle = thread.sidebar_subtitle();
    let live_leaf_subtitle = (!has_children && subtitle != thread.updated_label.as_str())
        .then(|| subtitle.to_string());
    let has_live_leaf_subtitle = live_leaf_subtitle.is_some();
    let thread_ref = thread.to_reference();
    let ctx_ref = thread_ref.clone();
    let drag_theme = theme.clone();
    let weak_shell = cx.weak_entity();
    let fold_pill = render_ac1_fold_pill(theme, node, cx);

    let card_bg = if is_selected {
        Some(theme.active)
    } else if has_open_well || is_collapsed_parent {
        Some(theme.raised)
    } else {
        None
    };
    let card_border = if is_selected {
        theme.line_strong
    } else if has_open_well || is_collapsed_parent {
        theme.line
    } else {
        theme.panel.opacity(0.0)
    };

    div()
        .id(SharedString::from(format!("thread-row-{}", thread.id)))
        .w_full()
        .rounded(px(8.))
        .overflow_hidden()
        .cursor_pointer()
        .border_1()
        .border_color(card_border)
        .when_some(card_bg, |el, bg| el.bg(bg))
        .when(!is_selected, |el| el.hover(|s| s.bg(theme.hover)))
        .active(|s| s.bg(theme.active))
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
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .flex()
                .flex_col()
                .gap(px(3.))
                // Row 1: State dot + high-contrast root title + fold ratio pill / updated time
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .min_w(px(0.))
                        .child(render_thread_state_dot(theme, &thread.state, has_pending))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.ui_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(render_highlighted_text(
                                    theme,
                                    &thread.title,
                                    &title_highlights,
                                )),
                        )
                        .when(has_pending && thread.pending_interactions.len() > 1, |row| {
                            row.child(inbox_count_pill(
                                theme,
                                thread.pending_interactions.len(),
                                false,
                            ))
                        })
                        .when_some(fold_pill, |row, pill| row.child(pill))
                        .when(!has_children, |row| {
                            row.child(
                                div()
                                    .font_features(theme.tabular_nums())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0()
                                    .child(thread.updated_label.clone()),
                            )
                        }),
                )
                // Row 2: Minimal metadata (engine / short worktree branch with tooltip) + inline descendant status
                .child(
                    div()
                        .pl(px(15.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .min_w(px(0.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .flex_shrink_0()
                                        .child(thread.harness.label()),
                                )
                                .when_some(worktree, |meta, wt| {
                                    let wt_tip =
                                        format!("Worktree 分支：{}\n路径：{}", wt.branch, wt.path);
                                    let wt_id = SharedString::from(format!(
                                        "thread-wt-branch-{}",
                                        thread.id
                                    ));
                                    meta.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_ghost)
                                            .flex_shrink_0()
                                            .child("·"),
                                    )
                                    .child(
                                        div()
                                            .id(wt_id)
                                            .min_w(px(0.))
                                            .when(has_live_leaf_subtitle, |el| {
                                                el.max_w(px(124.))
                                            })
                                            .when(!has_live_leaf_subtitle, |el| el.flex_1())
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .tooltip(move |window, cx| {
                                                Tooltip::new(wt_tip.clone()).build(window, cx)
                                            })
                                            .child(wt.branch.clone()),
                                    )
                                })
                                .when_some(delegation_badge, |meta, badge| {
                                    meta.child(render_delegation_badge(theme, badge))
                                })
                                .when_some(live_leaf_subtitle, |meta, summary| {
                                    meta.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_ghost)
                                            .flex_shrink_0()
                                            .child("·"),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(if has_pending {
                                                theme.signal_pending_ink
                                            } else if is_running {
                                                theme.signal_running_ink
                                            } else {
                                                theme.text_faint
                                            })
                                            .truncate()
                                            .child(summary),
                                    )
                                }),
                        )
                        .when(has_children, |sub| {
                            sub.child(
                                div()
                                    .font_features(theme.tabular_nums())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .flex_shrink_0()
                                    .when(node.running_descendant_count > 0, |st| {
                                        st.child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.signal_running_ink)
                                                .child(format!(
                                                    "{} 运行",
                                                    node.running_descendant_count
                                                )),
                                        )
                                    })
                                    .when(node.pending_descendant_count > 0, |st| {
                                        st.child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.signal_pending_ink)
                                                .child(format!(
                                                    "{} 待审",
                                                    node.pending_descendant_count
                                                )),
                                        )
                                    })
                                    .when(all_descendants_done, |st| {
                                        st.child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.signal_success_ink)
                                                .child("已完成"),
                                        )
                                    })
                                    .when(
                                        node.running_descendant_count == 0
                                            && node.pending_descendant_count == 0
                                            && !all_descendants_done,
                                        |st| {
                                            st.child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text_faint)
                                                    .child(thread.updated_label.clone()),
                                            )
                                        },
                                    ),
                            )
                        }),
                )
                .when_some(body_hit_preview, |inner, (hit, match_count)| {
                    inner.child(render_search_body_hit_preview(theme, &hit, match_count, 15.0))
                }),
        )
        // AC-1 3px flush bottom-edge 3-color segmented progress bar (visible in both collapsed & expanded states)
        .when(has_children, |card| {
            card.child(render_ac1_segmented_progress_bar(theme, node))
        })
        .into_any_element()
}

/// Renders the recessed nested well housing all visible L1..L4+ descendants beneath a root anchor (`WO-020`).
fn render_nested_well(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    descendants: &[SidebarTreeNode<'_>],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .w_full()
        .px(px(3.))
        .pt(px(4.))
        .pb(px(2.))
        .flex()
        .flex_col()
        .children(descendants.iter().map(|node| {
            let is_selected = store.active_remote_thread.is_none()
                && store.active_thread_id.as_deref() == Some(node.thread.id.as_str());
            let worktree = store.thread_worktree_for(&node.thread.id);
            let search_result = store.effective_search_result_for(node.thread);
            render_well_descendant_row(
                theme,
                node,
                worktree,
                search_result.as_ref(),
                is_selected,
                store.filter.inbox_only,
                cx,
            )
        }))
}

fn render_child_state_indicator(
    theme: &GpuiTheme,
    thread: &ThreadSummary,
    has_pending: bool,
) -> AnyElement {
    if has_pending || thread.state == ThreadRunState::NeedsAttention {
        return div()
            .w(px(8.))
            .h(px(8.))
            .rounded_full()
            .bg(theme.signal_pending)
            .flex_shrink_0()
            .into_any_element();
    }
    if thread.state.is_running() {
        return div()
            .w(px(8.))
            .h(px(8.))
            .rounded_full()
            .bg(theme.signal_running)
            .flex_shrink_0()
            .into_any_element();
    }
    if classify_descendant_progress(thread) == DescendantProgressBucket::Completed {
        return svg()
            .path(IconName::Check.path())
            .size(px(12.))
            .flex_shrink_0()
            .text_color(theme.signal_success_ink)
            .into_any_element();
    }
    div()
        .w(px(7.))
        .h(px(7.))
        .rounded_full()
        .bg(theme.signal_idle.opacity(0.65))
        .flex_shrink_0()
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_well_descendant_row(
    theme: &GpuiTheme,
    node: &SidebarTreeNode<'_>,
    worktree: Option<&ThreadWorktreeInfo>,
    search_result: Option<&ThreadSearchResult>,
    is_selected: bool,
    inbox_only: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let thread = node.thread;
    let thread_id = thread.id.clone();
    let thread_id_down = thread.id.clone();
    let thread_id_toggle = thread.id.clone();
    let focus_id = if inbox_only {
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
    let title_highlights: Vec<SearchHighlightSpan> = search_result
        .map(|res| res.title_highlights.clone())
        .unwrap_or_default();
    let body_hit_preview = search_result.and_then(|res| {
        res.body_hit
            .as_ref()
            .map(|hit| (hit.clone(), res.body_match_count))
    });
    let has_pending = thread.has_pending_interactions();
    let is_completed = classify_descendant_progress(thread) == DescendantProgressBucket::Completed;
    let depth = node.depth;
    let has_children = node.child_count > 0;
    let is_expanded_parent = has_children && !node.collapsed;
    let guide = compute_well_guide_layout(depth, &node.ancestor_continuations);
    let thread_ref = thread.to_reference();
    let ctx_ref = thread_ref.clone();
    let drag_theme = theme.clone();
    let weak_shell = cx.weak_entity();
    let alert_badge = thread.delegation_badge().filter(|badge| {
        matches!(
            badge,
            DelegationBadge::Failed | DelegationBadge::UnknownDispatch
        )
    });
    let row_tooltip = match worktree {
        Some(wt) => format!(
            "{} · {}\nWorktree 分支：{}\n路径：{}",
            thread.title,
            thread.harness.label(),
            wt.branch,
            wt.path
        ),
        None => format!("{} · {}", thread.title, thread.harness.label()),
    };

    let collapsed_ratio_color = if node.pending_descendant_count > 0 {
        theme.signal_pending_ink
    } else if node.running_descendant_count > 0 {
        theme.signal_running_ink
    } else {
        theme.text_faint
    };

    let row_card = div()
        .id(SharedString::from(format!("thread-row-{}", thread.id)))
        .flex_1()
        .min_w(px(0.))
        .px(px(8.))
        .py(px(5.5))
        .rounded(px(7.))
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
        .tooltip(move |window, cx| Tooltip::new(row_tooltip.clone()).build(window, cx))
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
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .min_w(px(0.))
                .when(has_children, |row| {
                    let chevron = if node.collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    };
                    let toggle_id =
                        SharedString::from(format!("btn-toggle-children-{}", thread.id));
                    let fold_tip = if node.collapsed {
                        "展开下级"
                    } else {
                        "收起下级"
                    };
                    row.child(
                        div()
                            .id(toggle_id)
                            .w(px(16.))
                            .h(px(16.))
                            .rounded(theme.r_chip)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .hover(|s| s.bg(theme.active))
                            .tooltip(move |window, cx| Tooltip::new(fold_tip).build(window, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_parent_thread_collapsed(thread_id_toggle.clone(), cx);
                                cx.stop_propagation();
                            }))
                            .child(
                                svg()
                                    .path(chevron.path())
                                    .size(px(11.))
                                    .text_color(theme.text_faint),
                            ),
                    )
                })
                .child(render_child_state_indicator(theme, thread, has_pending))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(if is_selected {
                            gpui::FontWeight::SEMIBOLD
                        } else if depth == 1 && !is_completed {
                            gpui::FontWeight::MEDIUM
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(if is_selected {
                            theme.text
                        } else if is_completed {
                            theme.text_faint
                        } else if depth == 1 {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .truncate()
                        .child(render_highlighted_text(
                            theme,
                            &thread.title,
                            &title_highlights,
                        )),
                )
                // Explicit generation tag whenever indentation is capped at depth >= 4
                .when(guide.compact_overflow, |row| {
                    row.child(render_depth_pill(theme, depth, true))
                })
                .when_some(alert_badge, |row, badge| {
                    row.child(render_delegation_badge(theme, badge))
                })
                .when(has_pending && thread.pending_interactions.len() > 1, |row| {
                    row.child(inbox_count_pill(
                        theme,
                        thread.pending_interactions.len(),
                        false,
                    ))
                })
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(if node.collapsed {
                            collapsed_ratio_color
                        } else {
                            theme.text_faint
                        })
                        .flex_shrink_0()
                        .child(if node.collapsed {
                            let total = node.descendant_count.max(node.child_count);
                            let done = node.completed_descendant_count.min(total);
                            format!("{done}/{total}")
                        } else {
                            thread.updated_label.clone()
                        }),
                ),
        )
        .when_some(body_hit_preview, |card, (hit, match_count)| {
            card.child(render_search_body_hit_preview(theme, &hit, match_count, 14.0))
        });

    if depth <= 1 {
        let child_stem_x = well_child_branch_rail_x(depth);
        let child_stem_color = tree_guide_rail_color(theme, depth + 1);
        return div()
            .relative()
            .w_full()
            .pl(px(guide.indent_px))
            .py(px(1.))
            .flex()
            .flex_row()
            .items_stretch()
            .when_some(
                child_stem_x.filter(|_| is_expanded_parent),
                |el, stem_x| {
                    el.child(
                        div()
                            .absolute()
                            .left(px(stem_x))
                            .bottom(px(0.))
                            .w(px(TREE_RAIL_THICKNESS_PX))
                            .h(px(3.0))
                            .bg(child_stem_color),
                    )
                },
            )
            .child(row_card)
            .into_any_element();
    }

    // Continuous nested tree guides inside the recessed well (L2 / L3 / L4+ capped).
    let branch_color = tree_guide_rail_color(theme, depth);
    let child_stem_x = well_child_branch_rail_x(depth);
    let child_stem_color = tree_guide_rail_color(theme, depth + 1);
    let continue_own_branch_to_bottom =
        !node.is_last_sibling || (guide.compact_overflow && is_expanded_parent);

    let mut row = div()
        .relative()
        .w_full()
        .pl(px(guide.indent_px))
        .py(px(1.))
        .flex()
        .flex_row()
        .items_stretch();

    for &(rail_x, ancestor_depth, continues) in &guide.ancestor_rails {
        if continues {
            row = row.child(
                div()
                    .absolute()
                    .left(px(rail_x))
                    .top(px(0.))
                    .bottom(px(0.))
                    .w(px(TREE_RAIL_THICKNESS_PX))
                    .bg(tree_guide_rail_color(theme, ancestor_depth)),
            );
        }
    }

    row = row.child(
        div()
            .absolute()
            .left(px(guide.branch_rail_x))
            .top(px(0.))
            .when(continue_own_branch_to_bottom, |el| el.bottom(px(0.)))
            .when(!continue_own_branch_to_bottom, |el| {
                el.h(px(TREE_BRANCH_Y_PX + TREE_RAIL_THICKNESS_PX))
            })
            .w(px(TREE_RAIL_THICKNESS_PX))
            .bg(branch_color),
    );

    row = row.child(
        div()
            .absolute()
            .left(px(guide.branch_rail_x))
            .top(px(TREE_BRANCH_Y_PX))
            .w(px(guide.branch_arm_px))
            .h(px(TREE_RAIL_THICKNESS_PX))
            .bg(branch_color),
    );

    if is_expanded_parent
        && !guide.compact_overflow
        && let Some(stem_x) = child_stem_x
    {
        row = row.child(
            div()
                .absolute()
                .left(px(stem_x))
                .bottom(px(0.))
                .w(px(TREE_RAIL_THICKNESS_PX))
                .h(px(3.0))
                .bg(child_stem_color),
        );
    }

    row.child(row_card).into_any_element()
}

fn render_delegation_badge(theme: &GpuiTheme, badge: DelegationBadge) -> impl IntoElement {
    let priority = match badge {
        DelegationBadge::Failed => SignalPriority::Error,
        DelegationBadge::NeedsApproval | DelegationBadge::UnknownDispatch => {
            SignalPriority::Pending
        }
        DelegationBadge::Running => SignalPriority::Running,
        DelegationBadge::Completed | DelegationBadge::Cancelled => SignalPriority::Idle,
    };
    let sig = theme.signal(priority);

    div()
        .px(px(5.))
        .h(px(24.))
        .rounded(theme.r_chip)
        .bg(sig.bg)
        .border_1()
        .border_color(sig.border)
        .flex()
        .items_center()
        .flex_shrink_0()
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(sig.ink)
                .child(badge.label()),
        )
}

/// Renders the lightweight Oryn floating right-click context menu for a sidebar thread row (`M4-07`).
pub fn render_thread_context_menu(
    theme: &GpuiTheme,
    menu: &ThreadContextMenuState,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const MENU_W: f32 = 216.0;
    let is_local = !menu.reference.is_remote();
    let menu_h: f32 = if is_local { 184.0 } else { 112.0 };
    let clamped_x = menu.x.clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
    let clamped_y = menu.y.clamp(8.0, (viewport_height - menu_h - 8.0).max(8.0));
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
        .bg(gpui::Hsla::black().opacity(0.42))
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
        .bg(gpui::Hsla::black().opacity(0.45))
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
                        .child("归档后该会话将从主侧栏活跃列表中隐藏，历史记录仍完整保留，可随时在「设置 → 已归档」中查看或恢复。"),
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

fn render_thread_state_dot(
    theme: &GpuiTheme,
    state: &ThreadRunState,
    has_pending: bool,
) -> impl IntoElement {
    if has_pending {
        return div()
            .w(px(8.))
            .h(px(8.))
            .rounded_full()
            .bg(theme.signal_pending)
            .flex_shrink_0()
            .into_any_element();
    }
    match state {
        ThreadRunState::Running { .. } => div()
            .w(px(8.))
            .h(px(8.))
            .rounded_full()
            .bg(theme.signal_running)
            .flex_shrink_0()
            .into_any_element(),
        ThreadRunState::NeedsAttention => div()
            .w(px(8.))
            .h(px(8.))
            .rounded_full()
            .bg(theme.signal_pending)
            .flex_shrink_0()
            .into_any_element(),
        ThreadRunState::Completed => div()
            .w(px(8.))
            .h(px(8.))
            .rounded_full()
            .bg(theme.signal_success.opacity(0.9))
            .flex_shrink_0()
            .into_any_element(),
        ThreadRunState::Idle => div()
            .w(px(7.))
            .h(px(7.))
            .rounded_full()
            .bg(theme.signal_idle.opacity(0.65))
            .flex_shrink_0()
            .into_any_element(),
    }
}

fn render_empty_filter_notice(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let hint = if store.filter.inbox_only && !store.filter.search_query.trim().is_empty() {
        "收件箱中没有匹配该关键词的待处理会话"
    } else if store.filter.inbox_only {
        "当前没有待审批或待提问会话"
    } else if !store.filter.is_active() && store.threads.is_empty() {
        "暂无本地会话，选择项目后即可开始"
    } else {
        "没有找到匹配该关键词的会话或正文"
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

/// Renders the floating engine selection menu anchored beneath the `[＋新会话 ▾]` split button (`V4-16`).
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
                                    .child(
                                        svg()
                                            .path(IconName::Bot.path())
                                            .size(px(12.5))
                                            .text_color(theme.text_muted),
                                    )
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
                )),
        )
}

/// Renders the right-click context menu for a permanent workspace row (`V4-17`).
pub fn render_workspace_context_menu(
    theme: &GpuiTheme,
    menu: &WorkspaceContextMenuState,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const MENU_W: f32 = 224.0;
    const MENU_H: f32 = 140.0;
    let clamped_x = menu.x.clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
    let clamped_y = menu.y.clamp(8.0, (viewport_height - MENU_H - 8.0).max(8.0));
    let ws_id_new = menu.workspace_id.clone();
    let ws_path_explorer = menu.workspace_path.clone();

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
                        .id("btn-ws-ctx-open-explorer")
                        .h(px(30.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.dismiss_workspace_context_menu(cx);
                            this.open_workspace_in_explorer(ws_path_explorer.clone(), cx);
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
                ),
        )
}

fn neutral_count_pill(theme: &GpuiTheme, count: usize) -> impl IntoElement {
    div()
        .px(px(6.))
        .h(px(24.))
        .rounded(theme.r_chip)
        .border_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(
            div()
                .font_features(theme.tabular_nums())
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child(count.to_string()),
        )
}

fn inbox_count_pill(theme: &GpuiTheme, count: usize, emphasized: bool) -> impl IntoElement {
    let has_items = count > 0;
    let pending_sig = theme.signal(SignalPriority::Pending);
    let (bg, fg, border) = if has_items && emphasized {
        (theme.ink, theme.ink_fg, theme.ink)
    } else if has_items {
        (pending_sig.bg, pending_sig.ink, pending_sig.border)
    } else {
        (theme.inset, theme.text_faint, theme.line)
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
            has_older_history: false,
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
                (12.0, 1, true),
                (24.0, 2, true),
                (36.0, 3, true),
                (46.0, 4, true),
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
            format_tree_parent_badge(&mid_nodes[2]),
            Some(("+2 · 1运行".to_string(), Some(SignalPriority::Running)))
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
        assert_eq!(g1.indent_px, 20.0);
        assert_eq!(g2.indent_px, 32.0);
        assert_eq!(g3.indent_px, 44.0);
        assert!(!g1.compact_overflow && !g2.compact_overflow && !g3.compact_overflow);
        assert_eq!(g3.ancestor_rails, vec![(12.0, 1, true), (24.0, 2, false)]);

        // Depths 4+ clamp indentation at 54 DIP: x=36 strictly reflects depth-3 ancestor,
        // while depth >= 4 ancestor continuations fold onto their true x=46 rail without ghost lines.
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
            vec![(12.0, 1, true), (24.0, 2, false), (36.0, 3, true)]
        );
        assert_eq!(
            g5.ancestor_rails,
            vec![
                (12.0, 1, false),
                (24.0, 2, true),
                (36.0, 3, false),
                (46.0, 4, true),
            ]
        );
        assert_eq!(
            g5_no_deep.ancestor_rails,
            vec![(12.0, 1, false), (24.0, 2, true), (36.0, 3, true)]
        );
        assert_eq!(
            g6.ancestor_rails,
            vec![
                (12.0, 1, true),
                (24.0, 2, false),
                (36.0, 3, false),
                (46.0, 4, true),
            ]
        );

        // Parent downward stems for depths 0..=3 align strictly inside/beneath their parent card.
        assert!(child_branch_rail_x(0) > g0.indent_px);
        assert!(child_branch_rail_x(1) > g1.indent_px);
        assert!(child_branch_rail_x(2) > g2.indent_px);
        assert!(child_branch_rail_x(3) > g3.indent_px);

        // Badge formatting prioritizes pending > running > neutral count.
        let root = make_thread("r", None, None);
        let pending_collapsed = SidebarTreeNode {
            thread: &root,
            depth: 0,
            child_count: 2,
            descendant_count: 5,
            completed_descendant_count: 2,
            running_descendant_count: 2,
            pending_descendant_count: 1,
            collapsed: true,
            is_last_sibling: true,
            ancestor_continuations: vec![],
        };
        assert_eq!(
            format_tree_parent_badge(&pending_collapsed),
            Some(("+5 · 1待".to_string(), Some(SignalPriority::Pending)))
        );
        let idle_collapsed = SidebarTreeNode {
            running_descendant_count: 0,
            pending_descendant_count: 0,
            ..pending_collapsed.clone()
        };
        assert_eq!(
            format_tree_parent_badge(&idle_collapsed),
            Some(("+5".to_string(), None))
        );
        let idle_expanded = SidebarTreeNode {
            collapsed: false,
            ..idle_collapsed
        };
        assert_eq!(
            format_tree_parent_badge(&idle_expanded),
            Some(("5子".to_string(), None))
        );
    }

    #[test]
    fn sidebar_tree_aggregates_four_state_descendant_counts_and_fold_pill() {
        let root = make_thread("root-ac1", None, None);

        // 1. Running child (L1)
        let mut c1 = make_thread("c1-run", Some("root-ac1"), Some(DelegationPhase::Accepted));
        c1.state = ThreadRunState::Running {
            action_summary: "实现嵌套容器".into(),
        };

        // 2. Pending grandchild (L2): even while state is Running, pending interaction wins (mutually exclusive)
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

        // 6. Cancelled / Idle child (L1) -> must land in idle track, never completed
        let c3 = make_thread("c3-cancelled", Some("root-ac1"), Some(DelegationPhase::Cancelled));

        // 7. Failed child (L1) -> must also land in idle/remaining track, never completed
        let c4 = make_thread("c4-failed", Some("root-ac1"), Some(DelegationPhase::Failed));

        assert_eq!(classify_descendant_progress(&g1), DescendantProgressBucket::Pending);
        assert_eq!(classify_descendant_progress(&c1), DescendantProgressBucket::Running);
        assert_eq!(classify_descendant_progress(&g2), DescendantProgressBucket::Completed);
        assert_eq!(classify_descendant_progress(&c2), DescendantProgressBucket::Completed);
        assert_eq!(classify_descendant_progress(&c3), DescendantProgressBucket::Idle);
        assert_eq!(classify_descendant_progress(&c4), DescendantProgressBucket::Idle);

        let refs = vec![&root, &c1, &g1, &gg1, &g2, &c2, &c3, &c4];
        let expanded = build_sidebar_thread_tree(&refs, &BTreeSet::new());
        let r = &expanded[0];
        assert_eq!(r.descendant_count, 7);
        assert_eq!(r.completed_descendant_count, 2);
        assert_eq!(r.running_descendant_count, 2);
        assert_eq!(r.pending_descendant_count, 1);
        assert!(
            r.completed_descendant_count + r.running_descendant_count + r.pending_descendant_count
                <= r.descendant_count
        );
        assert_eq!(
            format_ac1_fold_pill(r),
            Some(("2/7".to_string(), Some(SignalPriority::Pending)))
        );

        // Collapsing root preserves identical 4-state descendant counts and fold pill.
        let mut collapsed_set = BTreeSet::new();
        collapsed_set.insert("root-ac1".to_string());
        let collapsed = build_sidebar_thread_tree(&refs, &collapsed_set);
        assert_eq!(collapsed.len(), 1);
        assert_eq!(collapsed[0].descendant_count, 7);
        assert_eq!(collapsed[0].completed_descendant_count, 2);
        assert_eq!(collapsed[0].running_descendant_count, 2);
        assert_eq!(collapsed[0].pending_descendant_count, 1);
        assert_eq!(
            format_ac1_fold_pill(&collapsed[0]),
            Some(("2/7".to_string(), Some(SignalPriority::Pending)))
        );

        // Running-only parent highlights Running; all-completed parent stays calm neutral.
        let running_only = SidebarTreeNode {
            pending_descendant_count: 0,
            ..collapsed[0].clone()
        };
        assert_eq!(
            format_ac1_fold_pill(&running_only),
            Some(("2/7".to_string(), Some(SignalPriority::Running)))
        );
        let all_done = SidebarTreeNode {
            completed_descendant_count: 7,
            running_descendant_count: 0,
            pending_descendant_count: 0,
            ..collapsed[0].clone()
        };
        assert_eq!(format_ac1_fold_pill(&all_done), Some(("7/7".to_string(), None)));
    }

    #[test]
    fn sidebar_progress_segments_handles_ratios_zero_division_and_clamping() {
        // Zero-division safe when total == 0.
        let zero = compute_progress_segments(0, 0, 0, 0);
        assert_eq!(zero.completed_ratio, 0.0);
        assert_eq!(zero.running_ratio, 0.0);
        assert_eq!(zero.pending_ratio, 0.0);
        assert_eq!(zero.idle_ratio, 0.0);

        // AC-1 canonical 6-descendant mix: 2 done, 2 running, 1 pending, 1 idle.
        let mix = compute_progress_segments(2, 2, 1, 6);
        assert!((mix.completed_ratio - (2.0 / 6.0)).abs() < 1e-6);
        assert!((mix.running_ratio - (2.0 / 6.0)).abs() < 1e-6);
        assert!((mix.pending_ratio - (1.0 / 6.0)).abs() < 1e-6);
        assert!((mix.idle_ratio - (1.0 / 6.0)).abs() < 1e-6);
        let sum = mix.completed_ratio + mix.running_ratio + mix.pending_ratio + mix.idle_ratio;
        assert!((sum - 1.0).abs() < 1e-6);

        // All completed: 100% green bar, zero remaining track.
        let full = compute_progress_segments(4, 0, 0, 4);
        assert_eq!(full.completed_ratio, 1.0);
        assert_eq!(full.running_ratio, 0.0);
        assert_eq!(full.pending_ratio, 0.0);
        assert_eq!(full.idle_ratio, 0.0);

        // Defensive clamping if caller passes inconsistent totals (> total).
        let clamped = compute_progress_segments(3, 5, 4, 4);
        assert!((clamped.completed_ratio - 0.75).abs() < 1e-6);
        assert!((clamped.running_ratio - 0.25).abs() < 1e-6);
        assert_eq!(clamped.pending_ratio, 0.0);
        assert_eq!(clamped.idle_ratio, 0.0);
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

        // Recessed well guide geometry: depth 1 sits flush, depth 2..=3 step cleanly,
        // and depth >= 4 caps indentation at 42 DIP with compact_overflow enabled.
        let w1 = compute_well_guide_layout(1, &[]);
        let w2 = compute_well_guide_layout(2, &[true]);
        let w3_cont = compute_well_guide_layout(3, &[true, true]);
        let w3_stop = compute_well_guide_layout(3, &[true, false]);
        let w4 = compute_well_guide_layout(4, &[true, false, true]);
        let w5 = compute_well_guide_layout(5, &[false, true, false, true]);

        assert_eq!(w1.indent_px, 2.0);
        assert!(w1.ancestor_rails.is_empty());
        assert!(!w1.compact_overflow);

        assert_eq!(w2.branch_rail_x, 10.0);
        assert_eq!(w2.indent_px, 18.0);
        assert!(w2.ancestor_rails.is_empty());

        assert_eq!(w3_cont.branch_rail_x, 22.0);
        assert_eq!(w3_cont.indent_px, 30.0);
        assert_eq!(w3_cont.ancestor_rails, vec![(10.0, 2, true)]);
        assert_eq!(w3_stop.ancestor_rails, vec![(10.0, 2, false)]);

        assert!(w4.compact_overflow && w5.compact_overflow);
        assert_eq!(w4.indent_px, 42.0);
        assert_eq!(w5.indent_px, 42.0);
        assert_eq!(w4.ancestor_rails, vec![(10.0, 2, false), (22.0, 3, true)]);
        assert_eq!(
            w5.ancestor_rails,
            vec![(10.0, 2, true), (22.0, 3, false), (34.0, 4, true)]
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
        assert!(
            prod_src.contains("card.child(render_ac1_segmented_progress_bar(theme, node))"),
            "AC-1 3px 3-color segmented progress bar must be rendered on parent cards"
        );
        assert!(
            prod_src.contains("group_sidebar_thread_families"),
            "AC-1 recessed family container grouping must be wired into workspace tree rendering"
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
}
