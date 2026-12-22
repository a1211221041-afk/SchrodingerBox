//! Top active session tab bar (`WO-026`) integrated with turn unread state (`WO-029`).
//!
//! Honors all locked user customizations:
//! - Tabs are sorted by latest family activity timestamp **descending (newest first)**;
//! - Topbar hides session title in `Tabs` mode with **no double-click rename**;
//! - Right-click on any tab opens a rich session + tab close menu (mark read/unread, pin,
//!   reference, fork, rename, archive, plus「关闭此会话」「关闭其他」「关闭右侧」);
//! - Mode toggle (`Sidebar` vs `Tabs`) lives in Settings -> Appearance (and `Ctrl+K` palette).

use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, ScrollEvent, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::delegation::DelegationPhase;
use workbench_core::model::{
    HarnessKind, PeerConnectionStatus, ThreadReference, ThreadRunState, ThreadSummary,
    WorkbenchStore,
};
use workbench_core::peer::RemoteThreadSummary;

use crate::sidebar::{
    ActiveSessionBadge, ChipTier, ParentChipModel, SidebarHarnessIcon, SidebarRowStatus,
    TREE_MAX_FULL_DEPTH, classify_descendant_progress, classify_local_thread_activity,
    classify_remote_thread_activity, format_short_host_tag, render_harness_icon,
    render_parent_child_chip, render_status_slot, resolve_row_status, row_title_needs_attention,
    v7_blue_tint,
};
use crate::theme::{
    GpuiTheme, TurnOutcome, UiPreferences, local_thread_pref_key, remote_thread_pref_key,
};

use super::WorkbenchShell;

/// Total height of the top session tab strip (`36 DIP` bar + `1px` bottom border).
pub const TAB_STRIP_HEIGHT: f32 = 37.0;
/// Maximum number of tabs seeded automatically on first switch to `Tabs` mode.
pub const INITIAL_SEED_TAB_LIMIT: usize = 8;
/// Maximum number of closed tabs retained in memory for Undo / `Ctrl+Shift+T`.
pub const CLOSED_TABS_UNDO_CAP: usize = 10;
/// Synthetic pref key for an active unsaved new-session draft tab (never persisted to conf).
pub const DRAFT_TAB_KEY: &str = "__draft__";

/// Floating overlay owned by the top session tab strip (`WO-026`).
#[derive(Debug, Clone, PartialEq)]
pub enum SessionTabMenuState {
    ChildDropdown {
        tab_key: String,
        anchor_x: f32,
        selected_idx: usize,
    },
    AllTabsPopover,
    TabContextMenu {
        tab_key: String,
        x: f32,
        y: f32,
    },
}

/// Active child breadcrumb rendered inside its parent tab (`父 › #N 子`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveChildBreadcrumb {
    pub ordinal: usize,
    pub title: String,
    pub status: SidebarRowStatus,
    pub full_path_tooltip: String,
}

/// One tree-ordered descendant row inside the tab's child dropdown (`WO-026` §5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTabChildItem {
    pub key: String,
    pub thread_id: String,
    pub host_id: Option<String>,
    pub shared_workspace_id: Option<String>,
    pub depth: usize,
    pub ordinal: usize,
    pub title: String,
    pub harness_icon: SidebarHarnessIcon,
    pub status: SidebarRowStatus,
    pub unread: Option<TurnOutcome>,
    pub is_active: bool,
    pub is_offline: bool,
}

/// Pure view model for one displayed tab in the top session tab strip (`WO-026`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTabModel {
    pub key: String,
    pub root_thread_id: String,
    pub host_id: Option<String>,
    pub host_display_name: Option<String>,
    pub shared_workspace_id: Option<String>,
    pub workspace_name: String,
    pub title: String,
    pub harness: HarnessKind,
    pub harness_icon: SidebarHarnessIcon,
    pub is_remote: bool,
    pub is_offline: bool,
    pub is_draft: bool,
    pub is_active: bool,
    pub active_child: Option<ActiveChildBreadcrumb>,
    pub own_status: SidebarRowStatus,
    pub own_unread: Option<TurnOutcome>,
    pub own_pending: bool,
    pub child_chip: Option<ParentChipModel>,
    pub children: Vec<SessionTabChildItem>,
    pub completed_descendants: usize,
    pub latest_activity_ms: i64,
}

impl SessionTabModel {
    pub fn to_thread_reference(&self) -> Option<ThreadReference> {
        if self.is_draft {
            return None;
        }
        if self.is_remote {
            let host_id = self.host_id.clone()?;
            Some(ThreadReference::remote(
                host_id,
                self.root_thread_id.clone(),
                self.title.clone(),
                self.harness,
            ))
        } else {
            Some(ThreadReference::local(
                self.root_thread_id.clone(),
                self.title.clone(),
                self.harness,
            ))
        }
    }
}

/// Resolves any local or remote thread pref key to its top-level ancestor pref key, stopping at
/// threads marked detached in `detached_threads` (`WO-026` §5.4).
pub fn resolve_tab_root_key(
    store: &WorkbenchStore,
    key: &str,
    detached_threads: &BTreeSet<String>,
) -> String {
    if let Some(local_id) = key.strip_prefix("local:") {
        let mut cursor = local_id.to_string();
        let mut visited = BTreeSet::new();
        visited.insert(cursor.clone());
        loop {
            let cur_key = local_thread_pref_key(&cursor);
            if detached_threads.contains(&cur_key) {
                return cur_key;
            }
            let Some(thread) = store.threads.iter().find(|t| t.id == cursor) else {
                return cur_key;
            };
            let Some(pid) = thread
                .parent_thread_id
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty() && *p != cursor.as_str())
            else {
                return cur_key;
            };
            if !store.threads.iter().any(|t| t.id == pid) || !visited.insert(pid.to_string()) {
                return cur_key;
            }
            cursor = pid.to_string();
        }
    }

    if let Some(rest) = key.strip_prefix("remote:")
        && let Some((host_id, thread_id)) = rest.split_once(':')
    {
        let mut cursor = thread_id.to_string();
        let mut visited = BTreeSet::new();
        visited.insert(cursor.clone());
        let host_threads = store
            .remote_host_states
            .get(host_id)
            .map(|hs| hs.threads.as_slice())
            .unwrap_or(&[]);
        loop {
            let cur_key = remote_thread_pref_key(host_id, &cursor);
            if detached_threads.contains(&cur_key) {
                return cur_key;
            }
            let summary = host_threads
                .iter()
                .find(|t| t.thread_id == cursor)
                .or_else(|| {
                    store
                        .active_remote_thread
                        .as_ref()
                        .filter(|ar| ar.host_id == host_id && ar.summary.thread_id == cursor)
                        .map(|ar| &ar.summary)
                });
            let Some(rt) = summary else {
                return cur_key;
            };
            let Some(pid) = rt
                .parent_thread_id
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty() && *p != cursor.as_str())
            else {
                return cur_key;
            };
            let parent_exists = host_threads.iter().any(|t| t.thread_id == pid);
            if !parent_exists || !visited.insert(pid.to_string()) {
                return cur_key;
            }
            cursor = pid.to_string();
        }
    }

    key.to_string()
}

/// Reconciles persisted `session_tabs` and `session_tab_active` after initial SQLite state +
/// cross-page hydration complete (`WO-026` / `R-031`).
///
/// Prunes only local tabs confirmed absent or archived after `HydratePinnedThreads` finishes and
/// remote tabs whose peer host has been revoked, then normalizes any non-detached child keys back
/// to their top-level ancestor.
pub fn reconcile_persisted_session_tabs(
    store: &WorkbenchStore,
    prefs: &mut UiPreferences,
) -> bool {
    let local_ids: BTreeSet<&str> = store
        .threads
        .iter()
        .filter(|t| !store.is_thread_archived(&t.id))
        .map(|t| t.id.as_str())
        .collect();
    let revoked_hosts: BTreeSet<&str> = store
        .paired_peers
        .iter()
        .filter(|p| p.revoked)
        .map(|p| p.host_id.as_str())
        .collect();

    let mut changed = prefs.retain_session_tabs(|key| {
        if let Some(lid) = key.strip_prefix("local:") {
            local_ids.contains(lid)
        } else if let Some(rest) = key.strip_prefix("remote:")
            && let Some((hid, _)) = rest.split_once(':')
        {
            !revoked_hosts.contains(hid)
        } else {
            false
        }
    }) > 0;

    let detached = prefs.detached_threads.clone();
    for key in prefs.session_tabs.clone() {
        let root = resolve_tab_root_key(store, &key, &detached);
        if root != key && prefs.replace_session_tab(&key, root) {
            changed = true;
        }
    }
    changed
}

/// Computes initial top-level tab keys on first entry into `Tabs` mode when `session_tabs` is empty:
/// active root + all running/pending roots + pinned roots, sorted by latest activity DESC, capped at 8.
pub fn seed_initial_session_tabs(store: &WorkbenchStore, prefs: &UiPreferences) -> Vec<String> {
    let mut candidates: BTreeMap<String, i64> = BTreeMap::new();

    // 1. Currently displayed thread's root
    if let Some(ar) = store.active_remote_thread.as_ref() {
        let root_key = resolve_tab_root_key(
            store,
            &remote_thread_pref_key(&ar.host_id, &ar.summary.thread_id),
            &prefs.detached_threads,
        );
        candidates.insert(root_key, ar.summary.updated_at_ms);
    } else if let Some(tid) = store.active_thread_id.as_deref() {
        let root_key = resolve_tab_root_key(
            store,
            &local_thread_pref_key(tid),
            &prefs.detached_threads,
        );
        let ts = store
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map_or(0, |t| t.updated_at_ms);
        candidates.insert(root_key, ts);
    }

    // 2. All local running / pending / pinned roots
    for thread in &store.threads {
        let key = local_thread_pref_key(&thread.id);
        let is_active_work = thread.state.is_running()
            || thread.has_pending_interactions()
            || thread.state == ThreadRunState::NeedsAttention
            || store
                .agy_background_statuses
                .get(&thread.id)
                .is_some_and(|st| st.is_listening());
        let is_pinned = prefs.pinned_threads.contains(&key);
        if is_active_work || is_pinned {
            let root_key = resolve_tab_root_key(store, &key, &prefs.detached_threads);
            let entry = candidates.entry(root_key).or_insert(i64::MIN);
            *entry = (*entry).max(thread.updated_at_ms);
        }
    }

    // 3. Remote running / pending / pinned roots from non-revoked peers
    for peer in &store.paired_peers {
        if peer.revoked {
            continue;
        }
        if let Some(hs) = store.remote_host_states.get(&peer.host_id) {
            for rt in &hs.threads {
                let key = remote_thread_pref_key(&peer.host_id, &rt.thread_id);
                let is_active_work = rt.state.is_running()
                    || rt.pending_interaction_count > 0
                    || rt.state == ThreadRunState::NeedsAttention;
                let is_pinned = prefs.pinned_threads.contains(&key);
                if is_active_work || is_pinned {
                    let root_key = resolve_tab_root_key(store, &key, &prefs.detached_threads);
                    let entry = candidates.entry(root_key).or_insert(i64::MIN);
                    *entry = (*entry).max(rt.updated_at_ms);
                }
            }
        }
    }

    let mut ranked: Vec<(String, i64)> = candidates.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .take(INITIAL_SEED_TAB_LIMIT)
        .map(|(k, _)| k)
        .collect()
}

/// Chooses the adjacent tab to activate after closing the currently active tab (`WO-026` §5.6):
/// prefers the next tab to the right in displayed order, falling back to the left neighbor.
pub fn choose_next_active_tab_after_close(
    displayed_keys: &[String],
    closed_key: &str,
) -> Option<String> {
    let pos = displayed_keys.iter().position(|k| k == closed_key)?;
    if pos + 1 < displayed_keys.len() {
        Some(displayed_keys[pos + 1].clone())
    } else if pos > 0 {
        Some(displayed_keys[pos - 1].clone())
    } else {
        None
    }
}

/// Returns the keys strictly to the right of `target_key` in displayed descending-activity order.
pub fn keys_to_right_of(displayed_keys: &[String], target_key: &str) -> Vec<String> {
    let Some(pos) = displayed_keys.iter().position(|k| k == target_key) else {
        return Vec::new();
    };
    displayed_keys[pos + 1..]
        .iter()
        .filter(|k| k.as_str() != DRAFT_TAB_KEY)
        .cloned()
        .collect()
}

/// Returns all real (non-draft) keys other than `target_key`.
pub fn keys_other_than(displayed_keys: &[String], target_key: &str) -> Vec<String> {
    displayed_keys
        .iter()
        .filter(|k| k.as_str() != target_key && k.as_str() != DRAFT_TAB_KEY)
        .cloned()
        .collect()
}

/// Builds the full list of displayed top session tabs **sorted by latest family activity DESC
/// (newest first)** (`WO-026` user override #1).
pub fn build_session_tab_models(
    store: &WorkbenchStore,
    prefs: &UiPreferences,
    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
    show_draft_tab: bool,
) -> Vec<SessionTabModel> {
    let active_display_key = if let Some(ar) = store.active_remote_thread.as_ref() {
        Some(remote_thread_pref_key(&ar.host_id, &ar.summary.thread_id))
    } else {
        store.active_thread_id.as_deref().map(local_thread_pref_key)
    };
    let active_root_key = active_display_key
        .as_deref()
        .map(|k| resolve_tab_root_key(store, k, &prefs.detached_threads));

    // Pre-index local parent -> children map (respecting detached_threads).
    let local_present: BTreeSet<&str> = store.threads.iter().map(|t| t.id.as_str()).collect();
    let mut local_children: BTreeMap<&str, Vec<&ThreadSummary>> = BTreeMap::new();
    for t in &store.threads {
        if prefs
            .detached_threads
            .contains(&local_thread_pref_key(&t.id))
        {
            continue;
        }
        if let Some(pid) = t
            .parent_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty() && *p != t.id.as_str() && local_present.contains(p))
        {
            local_children.entry(pid).or_default().push(t);
        }
    }
    for kids in local_children.values_mut() {
        kids.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    let mut models: Vec<(usize, SessionTabModel)> = Vec::new();
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();

    if show_draft_tab && active_display_key.is_none() {
        let ws_name = store
            .workspace_by_id(&store.active_workspace_id)
            .map(|w| w.name.clone())
            .unwrap_or_else(|| "未选择工作区".to_string());
        let harness = store.selected_new_thread_harness;
        let model_id = store.selected_model().map(|m| m.id.as_str());
        models.push((
            0,
            SessionTabModel {
                key: DRAFT_TAB_KEY.to_string(),
                root_thread_id: String::new(),
                host_id: None,
                host_display_name: None,
                shared_workspace_id: None,
                workspace_name: ws_name,
                title: "新建会话".to_string(),
                harness,
                harness_icon: SidebarHarnessIcon::from_harness_and_model(harness, model_id),
                is_remote: false,
                is_offline: false,
                is_draft: true,
                is_active: true,
                active_child: None,
                own_status: SidebarRowStatus::Idle,
                own_unread: None,
                own_pending: false,
                child_chip: None,
                children: Vec::new(),
                completed_descendants: 0,
                latest_activity_ms: i64::MAX,
            },
        ));
    }

    for (stored_idx, raw_key) in prefs.session_tabs.iter().enumerate() {
        let resolved_key = resolve_tab_root_key(store, raw_key, &prefs.detached_threads);
        if !seen_keys.insert(resolved_key.clone()) {
            continue;
        }
        let is_active = active_root_key.as_deref() == Some(resolved_key.as_str());

        if let Some(local_id) = resolved_key.strip_prefix("local:") {
            let Some(root) = store.threads.iter().find(|t| t.id == local_id) else {
                continue;
            };
            let ws_name = store
                .workspace_by_id(&root.workspace_id)
                .map(|w| w.name.clone())
                .unwrap_or_else(|| root.workspace_id.clone());
            let own_unread = prefs.unread_threads.get(&resolved_key).copied();
            let own_last_outcome = last_turn_outcomes.get(&resolved_key).copied();
            let own_act = classify_local_thread_activity(root, store, &prefs.unread_threads);
            let own_pending = own_act == Some(ActiveSessionBadge::PendingApproval);
            let own_status = resolve_row_status(
                own_pending,
                root.pending_interactions.len().max(1),
                own_act == Some(ActiveSessionBadge::Running),
                own_unread,
                own_last_outcome == Some(TurnOutcome::Failed)
                    || root.delegation_phase == Some(DelegationPhase::Failed),
                root.state == ThreadRunState::Completed
                    || root.delegation_phase == Some(DelegationPhase::Succeeded),
                false,
            );

            // Collect descendants in tree order and compute family latest_activity_ms + counts.
            let mut children = Vec::new();
            let mut latest_ms = root.updated_at_ms;
            let mut pending_cnt = 0usize;
            let mut running_cnt = 0usize;
            let mut failed_cnt = 0usize;
            let mut completed_cnt = 0usize;
            let mut unread_cnt = 0usize;
            let mut failed_unread_cnt = 0usize;
            let mut visited = BTreeSet::new();
            visited.insert(root.id.as_str());
            let mut active_child: Option<ActiveChildBreadcrumb> = None;

            #[allow(clippy::too_many_arguments)]
            fn walk_local<'a>(
                parent_id: &str,
                depth: usize,
                path_titles: &mut Vec<String>,
                local_children: &BTreeMap<&str, Vec<&'a ThreadSummary>>,
                store: &WorkbenchStore,
                prefs: &UiPreferences,
                last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
                active_display_key: Option<&str>,
                visited: &mut BTreeSet<&'a str>,
                out: &mut Vec<SessionTabChildItem>,
                latest_ms: &mut i64,
                pending_cnt: &mut usize,
                running_cnt: &mut usize,
                failed_cnt: &mut usize,
                completed_cnt: &mut usize,
                unread_cnt: &mut usize,
                failed_unread_cnt: &mut usize,
                active_child: &mut Option<ActiveChildBreadcrumb>,
            ) {
                let Some(kids) = local_children.get(parent_id) else {
                    return;
                };
                for (i, &child) in kids.iter().enumerate() {
                    if !visited.insert(child.id.as_str()) {
                        continue;
                    }
                    let ordinal = i + 1;
                    *latest_ms = (*latest_ms).max(child.updated_at_ms);
                    match classify_descendant_progress(child) {
                        crate::sidebar::DescendantProgressBucket::Pending => *pending_cnt += 1,
                        crate::sidebar::DescendantProgressBucket::Running => *running_cnt += 1,
                        crate::sidebar::DescendantProgressBucket::Failed => *failed_cnt += 1,
                        crate::sidebar::DescendantProgressBucket::Completed => *completed_cnt += 1,
                        crate::sidebar::DescendantProgressBucket::Idle => {}
                    }
                    let ckey = local_thread_pref_key(&child.id);
                    let cunread = prefs.unread_threads.get(&ckey).copied();
                    if let Some(o) = cunread {
                        *unread_cnt += 1;
                        if o == TurnOutcome::Failed {
                            *failed_unread_cnt += 1;
                        }
                    }
                    let clast = last_turn_outcomes.get(&ckey).copied();
                    let cact = classify_local_thread_activity(child, store, &prefs.unread_threads);
                    let cstatus = resolve_row_status(
                        cact == Some(ActiveSessionBadge::PendingApproval),
                        child.pending_interactions.len().max(1),
                        cact == Some(ActiveSessionBadge::Running),
                        cunread,
                        clast == Some(TurnOutcome::Failed)
                            || child.delegation_phase == Some(DelegationPhase::Failed),
                        child.state == ThreadRunState::Completed
                            || child.delegation_phase == Some(DelegationPhase::Succeeded),
                        true,
                    );
                    let is_child_active = active_display_key == Some(ckey.as_str());
                    path_titles.push(format!("#{ordinal} {}", child.title));
                    if is_child_active {
                        *active_child = Some(ActiveChildBreadcrumb {
                            ordinal,
                            title: child.title.clone(),
                            status: cstatus,
                            full_path_tooltip: path_titles.join(" › "),
                        });
                    }
                    out.push(SessionTabChildItem {
                        key: ckey,
                        thread_id: child.id.clone(),
                        host_id: None,
                        shared_workspace_id: None,
                        depth,
                        ordinal,
                        title: child.title.clone(),
                        harness_icon: SidebarHarnessIcon::from_harness_and_model(
                            child.harness,
                            child.model_id.as_deref(),
                        ),
                        status: cstatus,
                        unread: cunread,
                        is_active: is_child_active,
                        is_offline: false,
                    });
                    walk_local(
                        &child.id,
                        depth + 1,
                        path_titles,
                        local_children,
                        store,
                        prefs,
                        last_turn_outcomes,
                        active_display_key,
                        visited,
                        out,
                        latest_ms,
                        pending_cnt,
                        running_cnt,
                        failed_cnt,
                        completed_cnt,
                        unread_cnt,
                        failed_unread_cnt,
                        active_child,
                    );
                    path_titles.pop();
                }
            }

            let mut path_titles = vec![root.title.clone()];
            walk_local(
                &root.id,
                1,
                &mut path_titles,
                &local_children,
                store,
                prefs,
                last_turn_outcomes,
                active_display_key.as_deref(),
                &mut visited,
                &mut children,
                &mut latest_ms,
                &mut pending_cnt,
                &mut running_cnt,
                &mut failed_cnt,
                &mut completed_cnt,
                &mut unread_cnt,
                &mut failed_unread_cnt,
                &mut active_child,
            );

            let child_chip = ParentChipModel::from_counts(
                pending_cnt,
                running_cnt,
                failed_cnt,
                children.len(),
                unread_cnt,
                failed_unread_cnt,
                ChipTier::Single,
            );

            models.push((
                stored_idx + 1,
                SessionTabModel {
                    key: resolved_key,
                    root_thread_id: root.id.clone(),
                    host_id: None,
                    host_display_name: None,
                    shared_workspace_id: None,
                    workspace_name: ws_name,
                    title: root.title.clone(),
                    harness: root.harness,
                    harness_icon: SidebarHarnessIcon::from_harness_and_model(
                        root.harness,
                        root.model_id.as_deref(),
                    ),
                    is_remote: false,
                    is_offline: false,
                    is_draft: false,
                    is_active,
                    active_child,
                    own_status,
                    own_unread,
                    own_pending,
                    child_chip,
                    children,
                    completed_descendants: completed_cnt,
                    latest_activity_ms: latest_ms,
                },
            ));
        } else if let Some(rest) = resolved_key.strip_prefix("remote:")
            && let Some((host_id, thread_id)) = rest.split_once(':')
        {
            let peer = store.paired_peers.iter().find(|p| p.host_id == host_id);
            if peer.is_some_and(|p| p.revoked) {
                continue;
            }
            let peer_status = peer
                .map(|p| store.peer_connection_status(p))
                .unwrap_or(PeerConnectionStatus::Offline);
            let is_offline = matches!(
                peer_status,
                PeerConnectionStatus::Offline | PeerConnectionStatus::Revoked
            );
            let host_display = store.peer_display_name(host_id);
            let host_state = store.remote_host_states.get(host_id);
            let remote_root = host_state
                .and_then(|hs| hs.threads.iter().find(|t| t.thread_id == thread_id))
                .or_else(|| {
                    store
                        .active_remote_thread
                        .as_ref()
                        .filter(|ar| ar.host_id == host_id && ar.summary.thread_id == thread_id)
                        .map(|ar| &ar.summary)
                });
            let own_unread = prefs.unread_threads.get(&resolved_key).copied();
            let own_last_outcome = last_turn_outcomes.get(&resolved_key).copied();

            if let Some(root) = remote_root {
                let own_act = classify_remote_thread_activity(root, &prefs.unread_threads);
                let own_pending = own_act == Some(ActiveSessionBadge::PendingApproval);
                let own_status = resolve_row_status(
                    own_pending,
                    root.pending_interaction_count.max(1),
                    own_act == Some(ActiveSessionBadge::Running),
                    own_unread,
                    own_last_outcome == Some(TurnOutcome::Failed)
                        || root.delegation_phase == Some(DelegationPhase::Failed),
                    root.state == ThreadRunState::Completed
                        || root.delegation_phase == Some(DelegationPhase::Succeeded),
                    false,
                );

                let host_threads = host_state.map(|hs| hs.threads.as_slice()).unwrap_or(&[]);
                let remote_present: BTreeSet<&str> =
                    host_threads.iter().map(|t| t.thread_id.as_str()).collect();
                let mut remote_children: BTreeMap<&str, Vec<&RemoteThreadSummary>> = BTreeMap::new();
                for rt in host_threads {
                    if prefs
                        .detached_threads
                        .contains(&remote_thread_pref_key(host_id, &rt.thread_id))
                    {
                        continue;
                    }
                    if let Some(pid) = rt
                        .parent_thread_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|p| {
                            !p.is_empty() && *p != rt.thread_id.as_str() && remote_present.contains(p)
                        })
                    {
                        remote_children.entry(pid).or_default().push(rt);
                    }
                }
                for kids in remote_children.values_mut() {
                    kids.sort_by(|a, b| {
                        b.updated_at_ms
                            .cmp(&a.updated_at_ms)
                            .then_with(|| a.thread_id.cmp(&b.thread_id))
                    });
                }

                let mut children = Vec::new();
                let mut latest_ms = root.updated_at_ms;
                let mut pending_cnt = 0usize;
                let mut running_cnt = 0usize;
                let mut failed_cnt = 0usize;
                let mut completed_cnt = 0usize;
                let mut unread_cnt = 0usize;
                let mut failed_unread_cnt = 0usize;
                let mut visited = BTreeSet::new();
                visited.insert(root.thread_id.as_str());
                let mut active_child: Option<ActiveChildBreadcrumb> = None;

                #[allow(clippy::too_many_arguments)]
                fn walk_remote<'a>(
                    parent_id: &str,
                    host_id: &str,
                    depth: usize,
                    is_offline: bool,
                    path_titles: &mut Vec<String>,
                    remote_children: &BTreeMap<&str, Vec<&'a RemoteThreadSummary>>,
                    prefs: &UiPreferences,
                    last_turn_outcomes: &BTreeMap<String, TurnOutcome>,
                    active_display_key: Option<&str>,
                    visited: &mut BTreeSet<&'a str>,
                    out: &mut Vec<SessionTabChildItem>,
                    latest_ms: &mut i64,
                    pending_cnt: &mut usize,
                    running_cnt: &mut usize,
                    failed_cnt: &mut usize,
                    completed_cnt: &mut usize,
                    unread_cnt: &mut usize,
                    failed_unread_cnt: &mut usize,
                    active_child: &mut Option<ActiveChildBreadcrumb>,
                ) {
                    let Some(kids) = remote_children.get(parent_id) else {
                        return;
                    };
                    for (i, &child) in kids.iter().enumerate() {
                        if !visited.insert(child.thread_id.as_str()) {
                            continue;
                        }
                        let ordinal = i + 1;
                        *latest_ms = (*latest_ms).max(child.updated_at_ms);
                        if child.pending_interaction_count > 0
                            || child.state == ThreadRunState::NeedsAttention
                        {
                            *pending_cnt += 1;
                        } else if child.state.is_running() {
                            *running_cnt += 1;
                        } else if child.delegation_phase == Some(DelegationPhase::Failed) {
                            *failed_cnt += 1;
                        } else if child.state == ThreadRunState::Completed
                            || child.delegation_phase == Some(DelegationPhase::Succeeded)
                        {
                            *completed_cnt += 1;
                        }
                        let ckey = remote_thread_pref_key(host_id, &child.thread_id);
                        let cunread = prefs.unread_threads.get(&ckey).copied();
                        if let Some(o) = cunread {
                            *unread_cnt += 1;
                            if o == TurnOutcome::Failed {
                                *failed_unread_cnt += 1;
                            }
                        }
                        let clast = last_turn_outcomes.get(&ckey).copied();
                        let cact = classify_remote_thread_activity(child, &prefs.unread_threads);
                        let cstatus = resolve_row_status(
                            cact == Some(ActiveSessionBadge::PendingApproval),
                            child.pending_interaction_count.max(1),
                            cact == Some(ActiveSessionBadge::Running),
                            cunread,
                            clast == Some(TurnOutcome::Failed)
                                || child.delegation_phase == Some(DelegationPhase::Failed),
                            child.state == ThreadRunState::Completed
                                || child.delegation_phase == Some(DelegationPhase::Succeeded),
                            true,
                        );
                        let is_child_active = active_display_key == Some(ckey.as_str());
                        path_titles.push(format!("#{ordinal} {}", child.title));
                        if is_child_active {
                            *active_child = Some(ActiveChildBreadcrumb {
                                ordinal,
                                title: child.title.clone(),
                                status: cstatus,
                                full_path_tooltip: path_titles.join(" › "),
                            });
                        }
                        out.push(SessionTabChildItem {
                            key: ckey,
                            thread_id: child.thread_id.clone(),
                            host_id: Some(host_id.to_string()),
                            shared_workspace_id: Some(child.shared_workspace_id.clone()),
                            depth,
                            ordinal,
                            title: child.title.clone(),
                            harness_icon: SidebarHarnessIcon::from_harness_and_model(
                                child.harness,
                                None,
                            ),
                            status: cstatus,
                            unread: cunread,
                            is_active: is_child_active,
                            is_offline,
                        });
                        walk_remote(
                            &child.thread_id,
                            host_id,
                            depth + 1,
                            is_offline,
                            path_titles,
                            remote_children,
                            prefs,
                            last_turn_outcomes,
                            active_display_key,
                            visited,
                            out,
                            latest_ms,
                            pending_cnt,
                            running_cnt,
                            failed_cnt,
                            completed_cnt,
                            unread_cnt,
                            failed_unread_cnt,
                            active_child,
                        );
                        path_titles.pop();
                    }
                }

                let mut path_titles = vec![root.title.clone()];
                walk_remote(
                    &root.thread_id,
                    host_id,
                    1,
                    is_offline,
                    &mut path_titles,
                    &remote_children,
                    prefs,
                    last_turn_outcomes,
                    active_display_key.as_deref(),
                    &mut visited,
                    &mut children,
                    &mut latest_ms,
                    &mut pending_cnt,
                    &mut running_cnt,
                    &mut failed_cnt,
                    &mut completed_cnt,
                    &mut unread_cnt,
                    &mut failed_unread_cnt,
                    &mut active_child,
                );

                let child_chip = ParentChipModel::from_counts(
                    pending_cnt,
                    running_cnt,
                    failed_cnt,
                    children.len(),
                    unread_cnt,
                    failed_unread_cnt,
                    ChipTier::Single,
                );

                models.push((
                    stored_idx + 1,
                    SessionTabModel {
                        root_thread_id: root.thread_id.clone(),
                        host_id: Some(host_id.to_string()),
                        host_display_name: Some(host_display),
                        shared_workspace_id: Some(root.shared_workspace_id.clone()),
                        workspace_name: root.shared_workspace_id.clone(),
                        title: root.title.clone(),
                        harness: root.harness,
                        harness_icon: SidebarHarnessIcon::from_harness_and_model(
                            root.harness,
                            None,
                        ),
                        is_remote: true,
                        is_offline,
                        is_draft: false,
                        is_active,
                        active_child,
                        own_status,
                        own_unread,
                        own_pending,
                        child_chip,
                        children,
                        completed_descendants: completed_cnt,
                        latest_activity_ms: latest_ms,
                        key: resolved_key,
                    },
                ));
            } else {
                // Offline / not-yet-synced remote host tab: preserve tab cleanly (`WO-026` §5.2 & §5.6).
                models.push((
                    stored_idx + 1,
                    SessionTabModel {
                        root_thread_id: thread_id.to_string(),
                        host_id: Some(host_id.to_string()),
                        host_display_name: Some(host_display.clone()),
                        shared_workspace_id: None,
                        workspace_name: host_display,
                        title: "远端会话 · 主机离线".to_string(),
                        harness: HarnessKind::Codex,
                        harness_icon: SidebarHarnessIcon::Codex,
                        is_remote: true,
                        is_offline: true,
                        is_draft: false,
                        is_active,
                        active_child: None,
                        own_status: SidebarRowStatus::Idle,
                        own_unread,
                        own_pending: false,
                        child_chip: None,
                        children: Vec::new(),
                        completed_descendants: 0,
                        latest_activity_ms: 0,
                        key: resolved_key,
                    },
                ));
            }
        }
    }

    // User Override #1 (`TICKET.md` A.4): sort top session tabs by latest activity time DESC (newest first).
    models.sort_by(|a, b| {
        b.1.latest_activity_ms
            .cmp(&a.1.latest_activity_ms)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.key.cmp(&b.1.key))
    });
    models.into_iter().map(|(_, m)| m).collect()
}

/// Returns whether the tab strip should show the rightmost "open right panel" button (`WO-100`).
/// Shown only when the right panel is collapsed so it stays symmetric with the panel header's
/// `PanelRightClose` button without duplicating it.
pub const fn should_show_tab_strip_open_right_panel_button(right_panel_open: bool) -> bool {
    !right_panel_open
}

/// Renders the 36 DIP (+ 1px border) top active session tab strip mounted at the top of the paper sheet.
pub fn render_session_tab_strip(
    theme: &GpuiTheme,
    tabs: &[SessionTabModel],
    active_menu: Option<&SessionTabMenuState>,
    tabs_scroll: &ScrollHandle,
    right_panel_open: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let tab_count = tabs.len();
    let multi_workspace = {
        let ws: BTreeSet<&str> = tabs.iter().map(|t| t.workspace_name.as_str()).collect();
        ws.len() >= 2
    };
    let all_tabs_open = matches!(active_menu, Some(SessionTabMenuState::AllTabsPopover));
    let scroll_for_wheel = tabs_scroll.clone();

    div()
        .id("session-tab-strip")
        .w_full()
        .h(px(TAB_STRIP_HEIGHT))
        .px(px(6.))
        .bg(theme.panel)
        .border_b_1()
        .border_color(theme.line)
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .child(
            div()
                .id("session-tab-strip-scroll")
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .overflow_x_scroll()
                .track_scroll(tabs_scroll)
                .on_scroll(move |ev: &ScrollEvent, _, _| {
                    let delta = ev.delta.pixel_delta(px(28.));
                    let dx = if delta.x != px(0.) { delta.x } else { delta.y };
                    if dx != px(0.) {
                        let cur = scroll_for_wheel.offset();
                        scroll_for_wheel.set_offset(gpui::point(cur.x + dx, cur.y));
                    }
                })
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.))
                .when(tabs.is_empty(), |strip| {
                    strip.child(
                        div()
                            .px(px(8.))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child("没有打开的会话 · 从左侧目录或 + 打开"),
                    )
                })
                .children(tabs.iter().enumerate().map(|(idx, tab)| {
                    render_single_session_tab(
                        theme,
                        idx,
                        tab,
                        active_menu,
                        multi_workspace,
                        cx,
                    )
                })),
        )
        .when(tab_count > 1, |bar| {
            bar.child(
                div()
                    .id("btn-session-tabs-all")
                    .h(px(26.))
                    .px(px(6.))
                    .rounded(theme.r_control)
                    .flex_shrink_0()
                    .cursor_pointer()
                    .bg(if all_tabs_open {
                        theme.raised
                    } else {
                        theme.panel.opacity(0.0)
                    })
                    .border_1()
                    .border_color(if all_tabs_open {
                        theme.line_strong
                    } else {
                        theme.panel.opacity(0.0)
                    })
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .tooltip(|window, cx| Tooltip::new("查看与搜索全部打开的标签").build(window, cx))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_all_session_tabs_popover(window, cx);
                    }))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(3.))
                    .child(
                        svg()
                            .path(IconName::ChevronDown.path())
                            .size(px(11.))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(theme.fonts.micro_label())
                            .text_color(theme.text_muted)
                            .child(tab_count.to_string()),
                    ),
            )
        })
        .child(
            div()
                .id("btn-session-tabs-new")
                .size(px(28.))
                .rounded(theme.r_control)
                .flex_shrink_0()
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .tooltip(|window, cx| {
                    Tooltip::new("新建会话（右键展开左侧会话目录）").build(window, cx)
                })
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, window, cx| {
                        this.toggle_sidebar(window, cx);
                        cx.stop_propagation();
                    }),
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.start_new_thread(None, window, cx);
                }))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    svg()
                        .path(IconName::Plus.path())
                        .size(px(14.))
                        .text_color(theme.text_muted),
                ),
        )
        .when(
            should_show_tab_strip_open_right_panel_button(right_panel_open),
            |bar| {
                bar.child(
                    div()
                        .id("btn-session-tabs-open-right-panel")
                        .size(px(28.))
                        .rounded(theme.r_control)
                        .flex_shrink_0()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .tooltip(|window, cx| {
                            Tooltip::new("展开右侧栏（文件库 / 上下文）").build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_right_panel(window, cx);
                        }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .path(IconName::PanelRightOpen.path())
                                .size(px(14.))
                                .text_color(theme.text_muted),
                        ),
                )
            },
        )
        .into_any_element()
}

fn render_single_session_tab(
    theme: &GpuiTheme,
    idx: usize,
    tab: &SessionTabModel,
    active_menu: Option<&SessionTabMenuState>,
    multi_workspace: bool,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let tab_key = tab.key.clone();
    let tab_key_click = tab_key.clone();
    let tab_key_middle = tab_key.clone();
    let tab_key_ctx = tab_key.clone();
    let tab_key_close = tab_key.clone();
    let is_active = tab.is_active;
    let is_draft = tab.is_draft;
    let is_offline = tab.is_offline;
    let viewing_child = tab.active_child.is_some();
    let has_chip = !viewing_child && tab.child_chip.is_some();
    let dropdown_open = matches!(
        active_menu,
        Some(SessionTabMenuState::ChildDropdown { tab_key: k, .. }) if k == &tab.key
    );
    let needs_attention = row_title_needs_attention(tab.own_status, tab.own_unread);
    let (min_w, max_w) = if viewing_child {
        (236.0, 360.0)
    } else if has_chip {
        (176.0, 260.0)
    } else {
        (120.0, 240.0)
    };
    let group_name = SharedString::from(format!("sess-tab-grp-{idx}"));
    let badge_ring = if is_active {
        theme.raised
    } else {
        theme.panel
    };

    let tooltip_text = if is_draft {
        format!("新建会话草稿\n工作区：{}", tab.workspace_name)
    } else if is_offline {
        format!(
            "{}\n远端主机离线 · 标签保留，恢复连接后自动同步",
            tab.host_display_name
                .as_deref()
                .unwrap_or(tab.workspace_name.as_str())
        )
    } else {
        let mut tip = match &tab.active_child {
            Some(child) => child.full_path_tooltip.clone(),
            None => tab.title.clone(),
        };
        if multi_workspace || tab.is_remote {
            if let Some(host) = tab.host_display_name.as_deref() {
                tip = format!("远端主机：{host} · {}\n{tip}", tab.workspace_name);
            } else {
                tip = format!("工作区：{}\n{tip}", tab.workspace_name);
            }
        }
        tip
    };

    let own_status_slot: Option<AnyElement> = if is_offline {
        Some(
            svg()
                .path(IconName::CircleSlash.path())
                .size(px(11.))
                .flex_shrink_0()
                .text_color(theme.text_ghost)
                .into_any_element(),
        )
    } else {
        render_status_slot(theme, tab.own_status, false)
    };

    let close_btn = div()
        .id(SharedString::from(format!("btn-session-tab-close-{idx}")))
        .size(px(16.))
        .rounded(theme.r_chip)
        .flex_shrink_0()
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, window, cx| {
            this.close_session_tab_by_key(&tab_key_close, window, cx);
            cx.stop_propagation();
        }))
        .child(
            svg()
                .path(IconName::X.path())
                .size(px(12.))
                .text_color(theme.text_faint),
        );

    let bg = if tab.own_pending && !is_offline {
        theme.beacon
    } else if is_active {
        theme.raised
    } else {
        theme.panel.opacity(0.0)
    };
    let border = if is_active || is_draft {
        theme.line_strong
    } else {
        theme.panel.opacity(0.0)
    };

    div()
        .id(SharedString::from(format!("session-tab-{idx}")))
        .group(group_name.clone())
        .relative()
        .h(px(28.))
        .min_w(px(min_w))
        .max_w(px(max_w))
        .px(px(8.))
        .rounded(theme.r_control)
        .bg(bg)
        .border_1()
        .border_color(border)
        .when(is_active, |el| el.shadow(theme.sh_xs.clone()))
        .when(!is_active && !tab.own_pending, |el| {
            el.hover(|s| s.bg(theme.ghost_hover()))
        })
        .flex_shrink_0()
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |this, _, window, cx| {
                this.close_session_tab_by_key(&tab_key_middle, window, cx);
                cx.stop_propagation();
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.open_session_tab_context_menu(tab_key_ctx.clone(), event.position, cx);
                cx.stop_propagation();
            }),
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            this.activate_session_tab_by_key(&tab_key_click, window, cx);
        }))
        // Engine icon
        .child(render_harness_icon(theme, tab.harness_icon, 14.0))
        // Remote host badge icon
        .when(tab.is_remote, |row| {
            row.child(
                svg()
                    .path(IconName::Server.path())
                    .size(px(11.))
                    .flex_shrink_0()
                    .text_color(if is_offline {
                        theme.text_ghost
                    } else {
                        v7_blue_tint(theme.mode)
                    }),
            )
        })
        // Title or Parent › Child breadcrumb
        .child(
            div()
                .flex_1()
                .min_w(px(56.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .overflow_hidden()
                .child(
                    div()
                        .min_w(px(42.))
                        .when(!viewing_child, |el| el.flex_1())
                        .text_size(px(theme.typo.caption_size))
                        .truncate()
                        .line_clamp(1)
                        .when(is_draft, |el| el.italic().text_color(theme.text_faint))
                        .when(!is_draft && is_offline, |el| {
                            el.text_color(theme.text_ghost)
                        })
                        .when(!is_draft && !is_offline && viewing_child, |el| {
                            el.text_color(theme.text_muted)
                        })
                        .when(
                            !is_draft && !is_offline && !viewing_child && (is_active || needs_attention),
                            |el| {
                                el.font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                            },
                        )
                        .when(
                            !is_draft && !is_offline && !viewing_child && !is_active && !needs_attention,
                            |el| el.text_color(theme.text_muted),
                        )
                        .child(tab.title.clone()),
                )
                .when_some(tab.active_child.clone(), |row, child| {
                    let drop_key = tab.key.clone();
                    let child_slot = render_status_slot(theme, child.status, is_offline);
                    row.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child("›"),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("session-tab-child-seg-{idx}")))
                            .max_w(px(150.))
                            .min_w(px(48.))
                            .h(px(20.))
                            .px(px(4.))
                            .rounded(theme.r_chip)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.))
                            .hover(|s| s.bg(theme.hover))
                            .when(dropdown_open, |el| {
                                el.border_1().border_color(theme.line_strong)
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    this.toggle_session_tab_child_dropdown(
                                        drop_key.clone(),
                                        f32::from(ev.position.x),
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }),
                            )
                            .when_some(child_slot, |seg, slot| seg.child(slot))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.micro_label())
                                    .text_color(theme.text_faint)
                                    .child(format!("#{}", child.ordinal)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if is_offline {
                                        theme.text_ghost
                                    } else {
                                        theme.text
                                    })
                                    .truncate()
                                    .child(child.title),
                            )
                            .child(
                                svg()
                                    .path(IconName::ChevronDown.path())
                                    .size(px(10.))
                                    .flex_shrink_0()
                                    .text_color(theme.text_faint),
                            ),
                    )
                }),
        )
        // Child count pill trigger when not currently viewing a child
        .when_some(
            (!viewing_child).then_some(tab.child_chip).flatten(),
            |row, chip_model| {
                let drop_key = tab.key.clone();
                row.child(
                    div()
                        .id(SharedString::from(format!("session-tab-chip-{idx}")))
                        .flex_shrink_0()
                        .rounded(theme.r_chip)
                        .hover(|s| s.bg(theme.hover))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                this.toggle_session_tab_child_dropdown(
                                    drop_key.clone(),
                                    f32::from(ev.position.x),
                                    cx,
                                );
                                cx.stop_propagation();
                            }),
                        )
                        .child(render_parent_child_chip(
                            theme,
                            &chip_model,
                            true,
                            dropdown_open,
                            badge_ring,
                            is_offline,
                        )),
                )
            },
        )
        // Active tab: own status (if any) sits left of always-visible ×.
        // Inactive tab: status occupies 16×16 slot and swaps to × on hover.
        .map(|row| {
            if is_active {
                row.when_some(own_status_slot, |r, slot| r.child(slot))
                    .child(close_btn)
            } else {
                row.child(
                    div()
                        .relative()
                        .size(px(16.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when_some(own_status_slot, |slot_box, slot| {
                            slot_box.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .group_hover(group_name.clone(), |s| s.opacity(0.))
                                    .child(slot),
                            )
                        })
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .opacity(0.)
                                .group_hover(group_name, |s| s.opacity(1.))
                                .child(close_btn),
                        ),
                )
            }
        })
        // Bottom 16×2 brand indicator bar on active tab
        .when(is_active, |row| {
            row.child(
                div()
                    .absolute()
                    .bottom(px(0.))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w(px(16.))
                            .h(px(2.))
                            .rounded_full()
                            .bg(theme.brand),
                    ),
            )
        })
        .into_any_element()
}

/// Renders the root-level floating overlay for active `SessionTabMenuState` (child dropdown,
/// searchable all-tabs popover, or tab right-click context menu).
#[allow(clippy::too_many_arguments)]
pub fn render_session_tab_overlay(
    theme: &GpuiTheme,
    menu: &SessionTabMenuState,
    tabs: &[SessionTabModel],
    pinned_threads: &BTreeSet<String>,
    unread_threads: &BTreeMap<String, TurnOutcome>,
    all_tabs_search_input: &Entity<InputState>,
    strip_bottom_y: f32,
    sidebar_width: f32,
    main_width: f32,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let backdrop = div()
        .id("session-tab-overlay-backdrop")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dismiss_session_tab_menu(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, _, cx| {
                this.dismiss_session_tab_menu(cx);
            }),
        );

    match menu {
        SessionTabMenuState::ChildDropdown {
            tab_key,
            anchor_x,
            selected_idx,
        } => {
            let Some(tab) = tabs.iter().find(|t| t.key == *tab_key) else {
                return backdrop.into_any_element();
            };
            let menu_w = 340.0_f32.min((main_width - 24.0).max(240.0));
            let max_h = 420.0_f32.min((viewport_height * 0.6).max(200.0));
            let left_min = (sidebar_width + 8.0).min((viewport_width - menu_w - 8.0).max(8.0));
            let left_max = (viewport_width - menu_w - 8.0).max(left_min);
            let clamped_x = (*anchor_x - 24.0).clamp(left_min, left_max);
            let top_y = strip_bottom_y + 4.0;
            let running = tab.child_chip.map_or(0, |c| c.running);
            let pending = tab.child_chip.map_or(0, |c| c.pending);
            let completed = tab.completed_descendants;
            let root_key_back = tab.key.clone();
            let root_title = tab.title.clone();
            let viewing_child = tab.active_child.is_some();

            backdrop
                .child(
                    div()
                        .id("session-tab-child-dropdown")
                        .absolute()
                        .left(px(clamped_x))
                        .top(px(top_y))
                        .w(px(menu_w))
                        .max_h(px(max_h))
                        .p(px(6.))
                        .rounded(theme.r_shell)
                        .bg(theme.floating)
                        .border_1()
                        .border_color(theme.line)
                        .shadow(theme.sh_floating.clone())
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        // Header
                        .child(
                            div()
                                .h(px(32.))
                                .px(px(8.))
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(format!("子会话 · {}", tab.children.len())),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .font(theme.fonts.mono_font.clone())
                                        .font_features(theme.tabular_nums())
                                        .text_size(theme.fonts.meta())
                                        .when(running > 0, |s| {
                                            s.child(
                                                div()
                                                    .text_color(theme.good_ink)
                                                    .child(format!("● {running} 运行")),
                                            )
                                        })
                                        .when(pending > 0, |s| {
                                            s.child(
                                                div()
                                                    .text_color(theme.signal_pending_ink)
                                                    .child(format!("◆ {pending} 待审批")),
                                            )
                                        })
                                        .when(completed > 0, |s| {
                                            s.child(
                                                div()
                                                    .text_color(theme.text_faint)
                                                    .child(format!("✓ {completed} 完成")),
                                            )
                                        }),
                                ),
                        )
                        // Scrollable tree-ordered child rows
                        .child(
                            div()
                                .id("session-tab-child-dropdown-list")
                                .flex_1()
                                .min_h(px(0.))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .children(tab.children.iter().enumerate().map(|(cidx, child)| {
                                    let indent =
                                        (child.depth.saturating_sub(1).min(TREE_MAX_FULL_DEPTH - 1)
                                            as f32)
                                            * 14.0;
                                    let is_kb_selected = cidx == *selected_idx;
                                    let is_cur = child.is_active;
                                    let child_tid = child.thread_id.clone();
                                    let child_host = child.host_id.clone();
                                    let child_sw = child.shared_workspace_id.clone();
                                    let status_slot =
                                        render_status_slot(theme, child.status, child.is_offline);
                                    let bold = is_cur
                                        || row_title_needs_attention(child.status, child.unread);

                                    div()
                                        .id(SharedString::from(format!(
                                            "session-tab-child-row-{cidx}"
                                        )))
                                        .relative()
                                        .w_full()
                                        .h(px(30.))
                                        .pl(px(8.0 + indent))
                                        .pr(px(8.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .when(is_cur, |r| {
                                            r.bg(theme.raised).child(
                                                div()
                                                    .absolute()
                                                    .left(px(0.))
                                                    .top(px(5.))
                                                    .bottom(px(5.))
                                                    .w(px(3.))
                                                    .rounded_full()
                                                    .bg(theme.brand),
                                            )
                                        })
                                        .when(!is_cur && is_kb_selected, |r| r.bg(theme.hover))
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.dismiss_session_tab_menu(cx);
                                            if let Some(ref hid) = child_host {
                                                this.open_remote_thread(
                                                    hid.clone(),
                                                    child_tid.clone(),
                                                    child_sw.clone(),
                                                    window,
                                                    cx,
                                                );
                                            } else {
                                                this.select_thread(
                                                    child_tid.clone(),
                                                    None,
                                                    window,
                                                    cx,
                                                );
                                            }
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(render_harness_icon(theme, child.harness_icon, 13.0))
                                        .when(child.depth > TREE_MAX_FULL_DEPTH, |r| {
                                            r.child(
                                                div()
                                                    .px(px(4.))
                                                    .rounded(theme.r_chip)
                                                    .bg(theme.inset)
                                                    .font(theme.fonts.mono_font.clone())
                                                    .text_size(theme.fonts.micro_label())
                                                    .text_color(theme.text_faint)
                                                    .child(format!("L{}", child.depth)),
                                            )
                                        })
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .font(theme.fonts.mono_font.clone())
                                                .font_features(theme.tabular_nums())
                                                .text_size(theme.fonts.micro_label())
                                                .text_color(theme.text_faint)
                                                .child(format!("#{}", child.ordinal)),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .text_size(px(theme.typo.caption_size))
                                                .when(bold, |t| {
                                                    t.font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.text)
                                                })
                                                .when(!bold, |t| t.text_color(theme.text_muted))
                                                .truncate()
                                                .child(child.title.clone()),
                                        )
                                        .when_some(status_slot, |r, slot| r.child(slot))
                                })),
                        )
                        // Footer: back to parent when viewing a child
                        .when(viewing_child, |card| {
                            card.child(div().h(px(1.)).mx(px(4.)).bg(theme.line)).child(
                                div()
                                    .id("btn-session-tab-back-to-parent")
                                    .h(px(30.))
                                    .px(px(8.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.dismiss_session_tab_menu(cx);
                                        this.activate_session_tab_by_key(
                                            &root_key_back,
                                            window,
                                            cx,
                                        );
                                    }))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        svg()
                                            .path(IconName::Undo2.path())
                                            .size(px(12.5))
                                            .flex_shrink_0()
                                            .text_color(theme.text_muted),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_muted)
                                            .truncate()
                                            .child(format!("返回父会话 · {root_title}")),
                                    ),
                            )
                        }),
                )
                .into_any_element()
        }

        SessionTabMenuState::AllTabsPopover => {
            let query = all_tabs_search_input
                .read(cx)
                .value()
                .trim()
                .to_lowercase();
            let filtered: Vec<&SessionTabModel> = tabs
                .iter()
                .filter(|t| {
                    query.is_empty()
                        || t.title.to_lowercase().contains(&query)
                        || t.workspace_name.to_lowercase().contains(&query)
                        || t.host_display_name
                            .as_deref()
                            .is_some_and(|h| h.to_lowercase().contains(&query))
                })
                .collect();
            let menu_w = 340.0_f32.min((main_width - 24.0).max(240.0));
            let max_h = 420.0_f32.min((viewport_height * 0.6).max(220.0));
            let right_edge = (sidebar_width + main_width - 8.0).min(viewport_width - 8.0);
            let left_x = (right_edge - menu_w).max(8.0);
            let top_y = strip_bottom_y + 4.0;

            backdrop
                .child(
                    div()
                        .id("session-tab-all-popover")
                        .absolute()
                        .left(px(left_x))
                        .top(px(top_y))
                        .w(px(menu_w))
                        .max_h(px(max_h))
                        .p(px(6.))
                        .rounded(theme.r_shell)
                        .bg(theme.floating)
                        .border_1()
                        .border_color(theme.line)
                        .shadow(theme.sh_floating.clone())
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .h(px(30.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    svg()
                                        .path(IconName::Search.path())
                                        .size(px(13.))
                                        .flex_shrink_0()
                                        .text_color(theme.text_faint),
                                )
                                .child(
                                    div().flex_1().min_w(px(0.)).child(
                                        Input::new(all_tabs_search_input)
                                            .appearance(false)
                                            .bordered(false)
                                            .text_size(px(theme.typo.ui_size)),
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .id("session-tab-all-popover-list")
                                .flex_1()
                                .min_h(px(0.))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .when(filtered.is_empty(), |list| {
                                    list.child(
                                        div()
                                            .px(px(8.))
                                            .py(px(12.))
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .child("没有匹配的标签"),
                                    )
                                })
                                .children(filtered.into_iter().enumerate().map(|(ridx, tab)| {
                                    let k_open = tab.key.clone();
                                    let k_close = tab.key.clone();
                                    let grp = SharedString::from(format!("all-tab-row-{ridx}"));
                                    let status_slot =
                                        render_status_slot(theme, tab.own_status, tab.is_offline);
                                    let bold = tab.is_active
                                        || row_title_needs_attention(tab.own_status, tab.own_unread);

                                    div()
                                        .id(SharedString::from(format!("btn-all-tab-{ridx}")))
                                        .group(grp.clone())
                                        .h(px(32.))
                                        .px(px(8.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .when(tab.is_active, |r| r.bg(theme.raised))
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.dismiss_session_tab_menu(cx);
                                            this.activate_session_tab_by_key(&k_open, window, cx);
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(render_harness_icon(theme, tab.harness_icon, 13.0))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex()
                                                .flex_col()
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .when(bold, |t| {
                                                            t.font_weight(gpui::FontWeight::SEMIBOLD)
                                                                .text_color(theme.text)
                                                        })
                                                        .when(!bold, |t| {
                                                            t.text_color(theme.text_muted)
                                                        })
                                                        .truncate()
                                                        .child(tab.title.clone()),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .max_w(px(86.))
                                                .text_size(theme.fonts.micro_label())
                                                .text_color(theme.text_faint)
                                                .truncate()
                                                .child(tab.workspace_name.clone()),
                                        )
                                        .when_some(status_slot, |r, slot| r.child(slot))
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-all-tab-close-{ridx}"
                                                )))
                                                .size(px(18.))
                                                .rounded(theme.r_chip)
                                                .flex_shrink_0()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .opacity(0.)
                                                .group_hover(grp, |s| s.opacity(1.))
                                                .hover(|s| s.bg(theme.active))
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.close_session_tab_by_key(
                                                        &k_close, window, cx,
                                                    );
                                                    cx.stop_propagation();
                                                }))
                                                .child(
                                                    svg()
                                                        .path(IconName::X.path())
                                                        .size(px(11.))
                                                        .text_color(theme.text_muted),
                                                ),
                                        )
                                })),
                        ),
                )
                .into_any_element()
        }

        // User Override #2 (`TICKET.md` A.4): Tab right-click context menu containing session
        // operations (mark read/unread, rename, pin/unpin, reference, fork, archive) PLUS
        //「关闭此会话」「关闭其他」「关闭右侧」.
        SessionTabMenuState::TabContextMenu { tab_key, x, y } => {
            const MENU_W: f32 = 232.0;
            let Some(tab) = tabs.iter().find(|t| t.key == *tab_key) else {
                return backdrop.into_any_element();
            };
            let displayed_keys: Vec<String> = tabs.iter().map(|t| t.key.clone()).collect();
            let other_keys = keys_other_than(&displayed_keys, tab_key);
            let right_keys = keys_to_right_of(&displayed_keys, tab_key);
            let is_draft = tab.is_draft;
            let is_local = !tab.is_remote && !is_draft;
            let is_pinned = pinned_threads.contains(tab_key);
            let is_unread = unread_threads.contains_key(tab_key);
            let unread_child_keys: Vec<String> = tab
                .children
                .iter()
                .filter(|c| c.unread.is_some())
                .map(|c| c.key.clone())
                .collect();
            let has_unread_children = !unread_child_keys.is_empty();
            let mut menu_h = if is_draft { 130.0 } else { 290.0 };
            if is_local {
                menu_h += 70.0;
            }
            if has_unread_children {
                menu_h += 34.0;
            }
            let clamped_x = x.clamp(8.0, (viewport_width - MENU_W - 8.0).max(8.0));
            let clamped_y = y.clamp(8.0, (viewport_height - menu_h - 8.0).max(8.0));
            let danger_sig = theme.signal(workbench_core::theme::SignalPriority::Error);

            let key_unread = tab.key.clone();
            let key_pin = tab.key.clone();
            let attach_ref = tab.to_thread_reference();
            let fork_tid = tab.root_thread_id.clone();
            let fork_host = tab.is_remote.then(|| tab.host_id.clone()).flatten();
            let rename_tid = tab.root_thread_id.clone();
            let rename_title = tab.title.clone();
            let archive_tid = tab.root_thread_id.clone();
            let archive_title = tab.title.clone();
            let key_close_self = tab.key.clone();
            let can_close_others = !other_keys.is_empty();
            let can_close_right = !right_keys.is_empty();

            backdrop
                .child(
                    div()
                        .id("session-tab-context-menu")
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
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        // Header title summary
                        .child(
                            div()
                                .px(px(8.))
                                .py(px(3.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(render_harness_icon(theme, tab.harness_icon, 13.0))
                                .when_some(
                                    tab.host_display_name
                                        .as_deref()
                                        .filter(|_| tab.is_remote),
                                    |row, host| {
                                        row.child(
                                            div()
                                                .px(px(4.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.inset)
                                                .text_size(theme.fonts.micro_label())
                                                .text_color(theme.text_muted)
                                                .child(format!("@{}", format_short_host_tag(host))),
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
                                        .child(tab.title.clone()),
                                ),
                        )
                        // Session actions (for non-draft tabs)
                        .when(!is_draft, |card| {
                            card.child(
                                div()
                                    .id("btn-tab-ctx-toggle-unread")
                                    .h(px(30.))
                                    .px(px(8.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.dismiss_session_tab_menu(cx);
                                        this.toggle_thread_unread_manual(key_unread.clone(), cx);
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
                            .when(has_unread_children, |c| {
                                let count = unread_child_keys.len();
                                let keys = unread_child_keys.clone();
                                c.child(
                                    div()
                                        .id("btn-tab-ctx-children-read")
                                        .h(px(30.))
                                        .px(px(8.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dismiss_session_tab_menu(cx);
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
                            .child(
                                div()
                                    .id("btn-tab-ctx-pin")
                                    .h(px(30.))
                                    .px(px(8.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.dismiss_session_tab_menu(cx);
                                        this.toggle_thread_pinned(key_pin.clone(), cx);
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
                            .when_some(attach_ref, |c, aref| {
                                c.child(
                                    div()
                                        .id("btn-tab-ctx-reference")
                                        .h(px(30.))
                                        .px(px(8.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dismiss_session_tab_menu(cx);
                                            this.attach_reference_to_active_composer(
                                                aref.clone(),
                                                cx,
                                            );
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
                            })
                            .child(
                                div()
                                    .id("btn-tab-ctx-fork")
                                    .h(px(30.))
                                    .px(px(8.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.dismiss_session_tab_menu(cx);
                                        this.fork_thread(
                                            fork_tid.clone(),
                                            None,
                                            fork_host.clone(),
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
                            .when(is_local, |c| {
                                c.child(
                                    div()
                                        .id("btn-tab-ctx-rename")
                                        .h(px(30.))
                                        .px(px(8.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.dismiss_session_tab_menu(cx);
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
                                        .id("btn-tab-ctx-archive")
                                        .h(px(30.))
                                        .px(px(8.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(danger_sig.bg))
                                        .active(|s| s.bg(theme.active))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dismiss_session_tab_menu(cx);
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
                            })
                        })
                        .child(div().h(px(1.)).mx(px(6.)).my(px(2.)).bg(theme.line))
                        // Tab closing group: 关闭此会话 / 关闭其他 / 关闭右侧
                        .child(
                            div()
                                .id("btn-tab-ctx-close-self")
                                .h(px(30.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.dismiss_session_tab_menu(cx);
                                    this.close_session_tab_by_key(&key_close_self, window, cx);
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(13.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("关闭此会话"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-tab-ctx-close-others")
                                .h(px(30.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .when(can_close_others, |el| {
                                    let keys = other_keys.clone();
                                    el.cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.dismiss_session_tab_menu(cx);
                                            this.close_session_tabs_batch(keys.clone(), window, cx);
                                        }))
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.))
                                .child(div().w(px(13.)).flex_shrink_0())
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(if can_close_others {
                                            theme.text
                                        } else {
                                            theme.text_ghost
                                        })
                                        .child("关闭其他"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-tab-ctx-close-right")
                                .h(px(30.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .when(can_close_right, |el| {
                                    let keys = right_keys.clone();
                                    el.cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.dismiss_session_tab_menu(cx);
                                            this.close_session_tabs_batch(keys.clone(), window, cx);
                                        }))
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.))
                                .child(div().w(px(13.)).flex_shrink_0())
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(if can_close_right {
                                            theme.text
                                        } else {
                                            theme.text_ghost
                                        })
                                        .child("关闭右侧"),
                                ),
                        ),
                )
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{TurnMetrics, WorkspaceProject};

    fn make_local_thread(
        id: &str,
        parent: Option<&str>,
        updated_at_ms: i64,
        state: ThreadRunState,
    ) -> ThreadSummary {
        ThreadSummary {
            id: id.to_string(),
            workspace_id: "ws-1".to_string(),
            title: format!("Thread {id}"),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state,
            updated_label: "刚刚".to_string(),
            updated_at_ms,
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
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        }
    }

    #[test]
    fn wo_026_tabs_sort_by_latest_activity_descending_newest_first() {
        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![WorkspaceProject::from_local_path("ws-1", "/tmp/w1")];
        store.active_workspace_id = "ws-1".into();
        let old_root = make_local_thread("old", None, 1_000, ThreadRunState::Idle);
        let mid_root = make_local_thread("mid", None, 2_000, ThreadRunState::Idle);
        // `old` gets a fresh child at 9_000 -> `old` family becomes newest!
        let fresh_child = make_local_thread("old-c1", Some("old"), 9_000, ThreadRunState::Completed);
        let new_root = make_local_thread("new", None, 5_000, ThreadRunState::Idle);
        store.threads = vec![old_root, mid_root, fresh_child, new_root];
        store.active_thread_id = Some("old-c1".into());

        let mut prefs = UiPreferences::default();
        prefs.open_session_tab("local:mid".into(), None);
        prefs.open_session_tab("local:old".into(), None);
        prefs.open_session_tab("local:new".into(), None);

        let models = build_session_tab_models(&store, &prefs, &BTreeMap::new(), false);
        let order: Vec<&str> = models.iter().map(|m| m.root_thread_id.as_str()).collect();
        assert_eq!(order, vec!["old", "new", "mid"]);
        assert!(models[0].is_active);
        assert_eq!(
            models[0].active_child.as_ref().map(|c| c.title.as_str()),
            Some("Thread old-c1")
        );
    }

    #[test]
    fn wo_026_resolve_tab_root_respects_multilevel_ancestry_and_detached() {
        let mut store = WorkbenchStore::empty_state();
        let root = make_local_thread("r", None, 100, ThreadRunState::Idle);
        let child = make_local_thread("c", Some("r"), 200, ThreadRunState::Idle);
        let grand = make_local_thread("g", Some("c"), 300, ThreadRunState::Idle);
        store.threads = vec![root, child, grand];

        let empty = BTreeSet::new();
        assert_eq!(resolve_tab_root_key(&store, "local:g", &empty), "local:r");

        let detached = BTreeSet::from(["local:c".to_string()]);
        assert_eq!(resolve_tab_root_key(&store, "local:g", &detached), "local:c");
    }

    #[test]
    fn wo_026_close_adjacent_selection_and_right_others_helpers() {
        let displayed = vec![
            "local:newest".to_string(),
            "local:mid".to_string(),
            "local:oldest".to_string(),
        ];
        assert_eq!(
            choose_next_active_tab_after_close(&displayed, "local:newest").as_deref(),
            Some("local:mid")
        );
        assert_eq!(
            choose_next_active_tab_after_close(&displayed, "local:oldest").as_deref(),
            Some("local:mid")
        );
        assert_eq!(
            choose_next_active_tab_after_close(&["local:only".to_string()], "local:only"),
            None
        );
        assert_eq!(
            keys_to_right_of(&displayed, "local:newest"),
            vec!["local:mid".to_string(), "local:oldest".to_string()]
        );
        assert!(keys_to_right_of(&displayed, "local:oldest").is_empty());
        assert_eq!(
            keys_other_than(&displayed, "local:mid"),
            vec!["local:newest".to_string(), "local:oldest".to_string()]
        );
    }

    #[test]
    fn wo_026_tab_icons_in_allowlist_and_no_double_click_rename() {
        let main_src = include_str!("../main.rs");
        let allowlist_body = main_src
            .split("icon_assets!(")
            .nth(1)
            .and_then(|s| s.split('[').nth(1))
            .and_then(|s| s.split(']').next())
            .expect("main.rs must define icon_assets!");
        let embedded: BTreeSet<&str> = allowlist_body
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();

        let src = include_str!("session_tabs.rs").replace("\r\n", "\n");
        let (prod_src, _) = src
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("session_tabs.rs must have tests module");
        let mut rest = prod_src;
        while let Some(idx) = rest.find("IconName::") {
            let after = &rest[idx + "IconName::".len()..];
            let end = after
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(after.len());
            let variant = &after[..end];
            assert!(
                embedded.contains(variant),
                "session_tabs.rs uses IconName::{variant} missing from WorkbenchIcons"
            );
            rest = &after[end..];
        }
        // User Override #2: right-click context menu instead of double-click rename.
        assert!(!prod_src.contains("click_count() >= 2"));
        assert!(!prod_src.contains("click_count == 2"));
        assert!(prod_src.contains("关闭此会话"));
        assert!(prod_src.contains("关闭其他"));
        assert!(prod_src.contains("关闭右侧"));
    }

    #[test]
    fn wo_026_r031_cross_page_persisted_tabs_survive_hydration_restore_active_and_prune_dead() {
        use workbench_core::model::ThreadSearchPage;
        use workbench_core::peer::PairedPeerRecord;

        let mut store = WorkbenchStore::empty_state();
        store.workspaces = vec![WorkspaceProject::from_local_path("ws-1", "/tmp/w1")];
        store.active_workspace_id = "ws-1".into();
        store.paired_peers = vec![
            PairedPeerRecord {
                host_id: "h-ok".into(),
                display_name: "Office".into(),
                cert_sha256: "aa".into(),
                endpoints: Vec::new(),
                relay_url: None,
                paired_at_ms: 1_000,
                revoked: false,
                updated_at_ms: 2_000,
            },
            PairedPeerRecord {
                host_id: "h-revoked".into(),
                display_name: "OldLaptop".into(),
                cert_sha256: "bb".into(),
                endpoints: Vec::new(),
                relay_url: None,
                paired_at_ms: 1_000,
                revoked: true,
                updated_at_ms: 1_500,
            },
        ];

        // Persisted preferences before restart:
        // - `t-51`: unpinned local tab beyond page 0 (rank #51), also `session_tab_active`
        // - `t-52`: pinned local tab beyond page 0 (rank #52)
        // - `t-deleted`: deleted local thread
        // - `t-archived`: archived local thread
        // - `remote:h-ok:r-1`: valid remote tab
        // - `remote:h-revoked:r-2`: revoked remote host tab
        let mut prefs = UiPreferences::default();
        prefs.set_session_nav_mode(crate::theme::SessionNavMode::Tabs);
        prefs.pinned_threads.insert("local:t-52".into());
        prefs.open_session_tab("local:t-51".into(), None);
        prefs.open_session_tab("local:t-52".into(), None);
        prefs.open_session_tab("local:t-deleted".into(), None);
        prefs.open_session_tab("local:t-archived".into(), None);
        prefs.open_session_tab("remote:h-ok:r-1".into(), None);
        prefs.open_session_tab("remote:h-revoked:r-2".into(), None);
        prefs.set_session_tab_active(Some("local:t-51".into()));

        // Startup hydration IDs merge session_tabs + pinned_threads without duplicates or remotes.
        assert_eq!(
            prefs.startup_hydrate_local_thread_ids(),
            vec![
                "t-51".to_string(),
                "t-52".to_string(),
                "t-deleted".to_string(),
                "t-archived".to_string(),
            ]
        );

        store.set_pinned_sidebar_thread_ids(prefs.pinned_local_thread_ids().into_iter().collect());
        store.set_session_tab_local_thread_ids(
            prefs.session_tab_local_thread_ids().into_iter().collect(),
        );

        // Step 1: InitialStateLoaded delivers only the 50 newest threads (`t-01`..`t-50`).
        let page0_threads: Vec<ThreadSummary> = (1..=50)
            .map(|i| {
                make_local_thread(
                    &format!("t-{i:02}"),
                    None,
                    100_000 - i as i64 * 100,
                    ThreadRunState::Idle,
                )
            })
            .collect();
        store.apply_search_page(
            ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 50,
                total_matches: 52,
                has_more: true,
                threads: page0_threads.clone(),
                results: Vec::new(),
            },
            false,
        );
        assert!(!store.threads.iter().any(|t| t.id == "t-51"));
        assert!(!store.threads.iter().any(|t| t.id == "t-52"));

        // Step 2: HydratePinnedThreads returns valid unarchived cross-page tabs + active child
        // (`t-deleted` and `t-archived` are absent from Core SQLite results).
        let t51 = make_local_thread("t-51", None, 4_000, ThreadRunState::Idle);
        let t51_child = make_local_thread("t-51-child", Some("t-51"), 4_500, ThreadRunState::Completed);
        let t52 = make_local_thread("t-52", None, 3_000, ThreadRunState::Idle);
        store.apply_hydrated_pinned_threads(vec![t51, t51_child, t52]);

        // Step 3: Deferred reconcile runs AFTER hydration finishes.
        assert!(reconcile_persisted_session_tabs(&store, &mut prefs));
        assert_eq!(
            prefs.session_tabs,
            vec![
                "local:t-51".to_string(),
                "local:t-52".to_string(),
                "remote:h-ok:r-1".to_string(),
            ]
        );
        assert_eq!(prefs.session_tab_active.as_deref(), Some("local:t-51"));

        // Both cross-page tabs are visible in the rendered tab strip sorted newest-first,
        // and `t-51` keeps its hydrated child list.
        store.active_thread_id = Some("t-51".into());
        let models = build_session_tab_models(&store, &prefs, &BTreeMap::new(), false);
        let local_models: Vec<&SessionTabModel> = models.iter().filter(|m| !m.is_remote).collect();
        assert_eq!(
            local_models
                .iter()
                .map(|m| m.root_thread_id.as_str())
                .collect::<Vec<_>>(),
            vec!["t-51", "t-52"]
        );
        assert!(local_models[0].is_active);
        assert_eq!(local_models[0].children.len(), 1);
        assert_eq!(local_models[0].children[0].thread_id, "t-51-child");

        // Page-0 refresh after syncing `session_tab_thread_ids` must NOT evict `t-51` or `t-52`.
        store.set_session_tab_local_thread_ids(
            prefs.session_tab_local_thread_ids().into_iter().collect(),
        );
        store.active_thread_id = Some("t-01".into());
        store.apply_search_page(
            ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 50,
                total_matches: 52,
                has_more: true,
                threads: page0_threads,
                results: Vec::new(),
            },
            false,
        );
        let after_refresh = build_session_tab_models(&store, &prefs, &BTreeMap::new(), false);
        assert!(after_refresh.iter().any(|m| m.root_thread_id == "t-51"));
        assert!(after_refresh.iter().any(|m| m.root_thread_id == "t-52"));

        // When `session_tab_active` pointed to a deleted/archived tab, reconcile clears it cleanly.
        let mut stale_prefs = UiPreferences::default();
        stale_prefs.open_session_tab("local:t-deleted".into(), None);
        stale_prefs.set_session_tab_active(Some("local:t-deleted".into()));
        assert!(reconcile_persisted_session_tabs(&store, &mut stale_prefs));
        assert!(stale_prefs.session_tabs.is_empty());
        assert_eq!(stale_prefs.session_tab_active, None);

        // Source wiring guard: startup & events must defer reconcile until HydratePinnedThreads lands.
        let mod_src = include_str!("mod.rs");
        let events_src = include_str!("events.rs");
        assert!(mod_src.contains("startup_hydrate_local_thread_ids()"));
        assert!(events_src.contains("if !self.pending_session_tab_reconcile_after_hydrate"));
        assert!(events_src.contains("CoreEvent::PinnedThreadsHydrated"));
    }

    #[test]
    fn wo_100_tab_strip_open_right_panel_button_matches_panel_collapsed_state() {
        assert!(should_show_tab_strip_open_right_panel_button(false));
        assert!(!should_show_tab_strip_open_right_panel_button(true));
    }
}
