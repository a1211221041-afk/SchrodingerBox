//! On-demand remote sidebar pagination, single active remote thread view subscription,
//! unsubscribe-on-switch cache eviction, and `item_seq` snapshot resynchronization (`M6-05`).
//!
//! Guarantees:
//! - Zero startup prefetching or full remote history mirroring.
//! - Sidebar thread pages are fetched strictly on demand (when expanding a remote host or searching).
//! - Only the currently opened remote thread maintains a live event stream subscription; switching
//!   away immediately triggers `unsubscribe_thread_view` and evicts the inactive transcript cache.
//! - On reconnect or server `Lagged` markers, transcript items are resynchronized via `after_seq`
//!   (or tail snapshot) and merged by `item_seq` with zero duplicates and strict ascending order.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use super::rpc::{
    PeerPushEvent, RemoteSharedWorkspaceInfo, RemoteThreadSummary, RemoteThreadViewUpdate,
    SubscribeThreadViewResponse,
};
use crate::model::{
    PendingInteractionRef, SequencedTranscriptItem, ToolPayload, TranscriptItem, TranscriptPage,
};
use crate::store::truncate_utf8_bytes;

/// Cached single page of remote host threads fetched on demand (`M6-05`, `WO-018`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteHostThreadsPage {
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_workspace_id: Option<String>,
    #[serde(default)]
    pub search: String,
    pub threads: Vec<RemoteThreadSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    /// `true` when loaded via a pagination `cursor` so UI appends to existing rows.
    #[serde(default)]
    pub is_append: bool,
    /// Authoritative enabled shared workspaces returned by `list_shared_workspaces` on head refresh
    /// (`Some(...)` refreshes even 0-thread empty shared workspaces; `None` on append pagination).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_workspaces: Option<Vec<RemoteSharedWorkspaceInfo>>,
}

/// Cause of an automatic remote thread transcript snapshot resynchronization (`M6-05`) or
/// explicit remote history pagination (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum RemoteResyncReason {
    Lagged { missed_from_seq: u64 },
    Reconnected,
    OlderHistoryPage { has_more: bool },
    NewerHistoryPage { has_more: bool },
}

/// Active single remote thread view whose live stream is currently subscribed (`M6-05`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRemoteThreadView {
    pub host_id: String,
    pub thread_id: String,
    pub shared_workspace_id: String,
    pub subscription_id: u64,
    pub summary: RemoteThreadSummary,
    pub pending_interactions: Vec<PendingInteractionRef>,
    items_by_seq: BTreeMap<i64, SequencedTranscriptItem>,
    pub total_items: usize,
    pub has_more: bool,
}

impl ActiveRemoteThreadView {
    pub fn from_subscribe_response(resp: SubscribeThreadViewResponse) -> Self {
        let mut items_by_seq = BTreeMap::new();
        merge_transcript_items_by_seq(&mut items_by_seq, resp.snapshot.items);
        let total_items = resp.snapshot.total_items.max(items_by_seq.len());
        let has_more = resp.snapshot.has_more;
        let pending_interactions = if !resp.pending_interactions.is_empty() {
            resp.pending_interactions
        } else {
            collect_pending_refs_from_items(&items_by_seq)
        };
        let mut summary = resp.thread;
        summary.pending_interaction_count =
            summary.pending_interaction_count.max(pending_interactions.len());
        Self {
            host_id: resp.host_id,
            thread_id: summary.thread_id.clone(),
            shared_workspace_id: summary.shared_workspace_id.clone(),
            subscription_id: resp.subscription_id,
            summary,
            pending_interactions,
            items_by_seq,
            total_items,
            has_more,
        }
    }

    /// Returns all cached transcript items in strict ascending `item_seq` order (zero duplicates).
    pub fn items(&self) -> Vec<SequencedTranscriptItem> {
        self.items_by_seq.values().cloned().collect()
    }

    /// Returns the highest `item_seq` currently present in the local view cache.
    pub fn max_item_seq(&self) -> Option<i64> {
        self.items_by_seq.keys().next_back().copied()
    }

    /// Returns the lowest `item_seq` currently present in the local view cache.
    pub fn min_item_seq(&self) -> Option<i64> {
        self.items_by_seq.keys().next().copied()
    }

    /// Returns the number of cached transcript items currently held in memory.
    pub fn cached_item_count(&self) -> usize {
        self.items_by_seq.len()
    }

    /// Extracts a strictly UTF-8 byte-bounded excerpt from the cached remote transcript
    /// (latest finalized assistant reply, falling back to latest user message) for offline manual
    /// insertion into the composer (`M6-06`).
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

    /// Merges a resync/incremental [`TranscriptPage`] strictly by `item_seq` (idempotent, deduplicated).
    pub fn apply_snapshot(&mut self, page: TranscriptPage) {
        self.apply_snapshot_with_meta(page, None, None);
    }

    /// Merges a resync/incremental [`TranscriptPage`] along with optional authoritative thread
    /// summary and pending interactions returned on reconnect (`WO-119B`).
    pub fn apply_snapshot_with_meta(
        &mut self,
        page: TranscriptPage,
        thread: Option<RemoteThreadSummary>,
        pending_interactions: Option<Vec<PendingInteractionRef>>,
    ) {
        merge_transcript_items_by_seq(&mut self.items_by_seq, page.items);
        self.total_items = page.total_items.max(self.items_by_seq.len());
        self.has_more = page.has_more;
        if let Some(mut summary) = thread {
            summary.total_transcript_items = summary.total_transcript_items.max(self.total_items);
            self.summary = summary;
        } else {
            self.summary.total_transcript_items = self.total_items;
        }
        self.pending_interactions = match pending_interactions {
            Some(pending) => pending,
            None => collect_pending_refs_from_items(&self.items_by_seq),
        };
        self.summary.pending_interaction_count = self.pending_interactions.len();
    }

    /// Applies an incremental live view update pushed by the remote host.
    pub fn apply_update(&mut self, update: &RemoteThreadViewUpdate) {
        match update {
            RemoteThreadViewUpdate::TranscriptItemAppended { item }
            | RemoteThreadViewUpdate::TranscriptItemUpserted { item } => {
                self.items_by_seq.insert(item.item_seq, (**item).clone());
                self.total_items = self.total_items.max(self.items_by_seq.len());
                self.summary.total_transcript_items = self.total_items;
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
            }
            RemoteThreadViewUpdate::ThreadStateUpdated { state, .. } => {
                self.summary.state = state.clone();
            }
            RemoteThreadViewUpdate::ThreadTitleUpdated { title } => {
                self.summary.title = title.clone();
            }
            RemoteThreadViewUpdate::TurnMetricsUpdated { .. } => {}
            RemoteThreadViewUpdate::InteractionRequested {
                item,
                state,
                pending_interactions,
            } => {
                self.items_by_seq.insert(item.item_seq, (**item).clone());
                self.total_items = self.total_items.max(self.items_by_seq.len());
                self.summary.total_transcript_items = self.total_items;
                self.summary.state = state.clone();
                self.pending_interactions = pending_interactions.clone();
                self.summary.pending_interaction_count = self.pending_interactions.len();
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
                self.summary.state = state.clone();
                self.pending_interactions = pending_interactions.clone();
                self.summary.pending_interaction_count = self.pending_interactions.len();
            }
        }
    }
}

fn collect_pending_refs_from_items(
    items_by_seq: &BTreeMap<i64, SequencedTranscriptItem>,
) -> Vec<PendingInteractionRef> {
    items_by_seq
        .values()
        .filter_map(|entry| match &entry.item {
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
}

/// Identifies a remote thread view subscription that must be unsubscribed on the remote peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteViewSubscriptionRef {
    pub host_id: String,
    pub thread_id: String,
    pub subscription_id: u64,
}

/// Result of feeding an incoming [`PeerPushEvent`] into [`RemoteHostViewManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteViewPushOutcome {
    Updated {
        host_id: String,
        thread_id: String,
        update: RemoteThreadViewUpdate,
        latest_seq: Option<i64>,
    },
    NeedsSnapshotResync {
        host_id: String,
        thread_id: String,
        subscription_id: u64,
        after_seq: Option<i64>,
        missed_from_seq: u64,
    },
}

/// Pure, deterministic manager for on-demand remote sidebar pagination and the single active
/// remote thread view subscription (`M6-05`).
#[derive(Debug, Default)]
pub struct RemoteHostViewManager {
    /// On-demand cached current sidebar page per expanded remote host (empty on boot).
    host_pages: HashMap<String, RemoteHostThreadsPage>,
    /// At most ONE active remote thread view holds transcript items and a live subscription.
    active_view: Option<ActiveRemoteThreadView>,
}

impl RemoteHostViewManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores the latest on-demand paginated thread list for `page.host_id`.
    pub fn record_host_threads_page(&mut self, page: RemoteHostThreadsPage) {
        self.host_pages.insert(page.host_id.clone(), page);
    }

    pub fn host_threads_page(&self, host_id: &str) -> Option<&RemoteHostThreadsPage> {
        self.host_pages.get(host_id)
    }

    pub fn cached_host_page_count(&self) -> usize {
        self.host_pages.len()
    }

    pub fn clear_host_threads_page(&mut self, host_id: &str) -> bool {
        self.host_pages.remove(host_id).is_some()
    }

    pub fn active_view(&self) -> Option<&ActiveRemoteThreadView> {
        self.active_view.as_ref()
    }

    pub fn apply_direct_update(
        &mut self,
        host_id: &str,
        thread_id: &str,
        update: &RemoteThreadViewUpdate,
    ) {
        if let Some(view) = self.active_view.as_mut()
            && view.host_id == host_id
            && view.thread_id == thread_id
        {
            view.apply_update(update);
        }
    }

    /// Updates cached `model_id` / `thinking_level` on the active remote view after a confirmed
    /// `update_thread_config` RPC (`WO-119C-1`).
    pub fn update_active_config(
        &mut self,
        host_id: &str,
        thread_id: &str,
        model_id: Option<String>,
        thinking_level: Option<crate::model::ThinkingLevel>,
    ) {
        if let Some(view) = self.active_view.as_mut()
            && view.host_id == host_id
            && view.thread_id == thread_id
        {
            view.summary.model_id = model_id;
            view.summary.thinking_level = thinking_level;
        }
    }

    /// Merges an older (`is_older`) or newer (`is_newer`) remote history page into the active
    /// remote view without clobbering the opposite boundary flag (`WO-119C-1`).
    pub fn apply_history_page(
        &mut self,
        host_id: &str,
        thread_id: &str,
        page: TranscriptPage,
        is_older: bool,
        is_newer: bool,
    ) -> Option<(
        Vec<SequencedTranscriptItem>,
        Option<i64>,
        RemoteThreadSummary,
        Vec<PendingInteractionRef>,
    )> {
        let view = self.active_view.as_mut()?;
        if view.host_id != host_id || view.thread_id != thread_id {
            return None;
        }
        let page_has_more = page.has_more;
        let page_total = page.total_items;
        merge_transcript_items_by_seq(&mut view.items_by_seq, page.items);
        view.total_items = page_total.max(view.items_by_seq.len());
        view.summary.total_transcript_items = view.total_items;
        if is_older && !is_newer {
            view.has_more = page_has_more;
        }
        Some((
            view.items(),
            view.max_item_seq(),
            view.summary.clone(),
            view.pending_interactions.clone(),
        ))
    }

    /// Total transcript items currently resident across all remote thread views (0 when closed).
    pub fn cached_active_item_count(&self) -> usize {
        self.active_view
            .as_ref()
            .map_or(0, ActiveRemoteThreadView::cached_item_count)
    }

    /// Replaces the single active remote view with a newly subscribed one, evicting any previous
    /// remote thread's transcript cache and returning its subscription ref for immediate remote
    /// `unsubscribe_thread_view`.
    pub fn open_active_view(
        &mut self,
        resp: SubscribeThreadViewResponse,
    ) -> Option<RemoteViewSubscriptionRef> {
        let evicted = self.close_active_view();
        self.active_view = Some(ActiveRemoteThreadView::from_subscribe_response(resp));
        evicted
    }

    /// Closes the currently active remote view and frees 100% of its cached transcript items.
    pub fn close_active_view(&mut self) -> Option<RemoteViewSubscriptionRef> {
        self.active_view.take().map(|view| RemoteViewSubscriptionRef {
            host_id: view.host_id,
            thread_id: view.thread_id,
            subscription_id: view.subscription_id,
        })
    }

    /// Applies an incoming push event for the active remote thread view.
    /// Events belonging to stale/unsubscribed IDs are safely ignored.
    pub fn apply_push_event(&mut self, event: &PeerPushEvent) -> Option<RemoteViewPushOutcome> {
        let view = self.active_view.as_mut()?;
        match event {
            PeerPushEvent::ThreadViewUpdate {
                subscription_id,
                host_id,
                thread_id,
                update,
            } => {
                if *subscription_id != view.subscription_id
                    || host_id != &view.host_id
                    || thread_id != &view.thread_id
                {
                    return None;
                }
                view.apply_update(update);
                Some(RemoteViewPushOutcome::Updated {
                    host_id: view.host_id.clone(),
                    thread_id: view.thread_id.clone(),
                    update: update.clone(),
                    latest_seq: view.max_item_seq(),
                })
            }
            PeerPushEvent::ThreadViewLagged {
                subscription_id,
                host_id,
                thread_id,
                missed_from_seq,
            } => {
                if *subscription_id != view.subscription_id
                    || host_id != &view.host_id
                    || thread_id != &view.thread_id
                {
                    return None;
                }
                Some(RemoteViewPushOutcome::NeedsSnapshotResync {
                    host_id: view.host_id.clone(),
                    thread_id: view.thread_id.clone(),
                    subscription_id: view.subscription_id,
                    after_seq: view.max_item_seq(),
                    missed_from_seq: *missed_from_seq,
                })
            }
            PeerPushEvent::WatchTerminal { .. } => None,
        }
    }

    /// Merges a snapshot resync response (`after_seq` or tail) into the active remote view
    /// without duplicates or out-of-order entries, optionally updating the active `subscription_id`
    /// after a full reconnect.
    pub fn apply_resync_snapshot(
        &mut self,
        host_id: &str,
        thread_id: &str,
        new_subscription_id: Option<u64>,
        page: TranscriptPage,
    ) -> Option<(Vec<SequencedTranscriptItem>, Option<i64>)> {
        let (items, latest_seq, _, _) = self.apply_resync_snapshot_with_meta(
            host_id,
            thread_id,
            new_subscription_id,
            page,
            None,
            None,
        )?;
        Some((items, latest_seq))
    }

    /// Merges a snapshot resync response together with authoritative reconnect metadata
    /// (`thread` summary and `pending_interactions`) so reconnect never drops off-page pending
    /// cards or updated thread state (`WO-119B`).
    pub fn apply_resync_snapshot_with_meta(
        &mut self,
        host_id: &str,
        thread_id: &str,
        new_subscription_id: Option<u64>,
        page: TranscriptPage,
        thread: Option<RemoteThreadSummary>,
        pending_interactions: Option<Vec<PendingInteractionRef>>,
    ) -> Option<(
        Vec<SequencedTranscriptItem>,
        Option<i64>,
        RemoteThreadSummary,
        Vec<PendingInteractionRef>,
    )> {
        let view = self.active_view.as_mut()?;
        if view.host_id != host_id || view.thread_id != thread_id {
            return None;
        }
        if let Some(sub_id) = new_subscription_id {
            view.subscription_id = sub_id;
        }
        view.apply_snapshot_with_meta(page, thread, pending_interactions);
        Some((
            view.items(),
            view.max_item_seq(),
            view.summary.clone(),
            view.pending_interactions.clone(),
        ))
    }
}

/// Merges `incoming` transcript items into `target` keyed by `item_seq` (deduplicated, ascending).
pub fn merge_transcript_items_by_seq(
    target: &mut BTreeMap<i64, SequencedTranscriptItem>,
    incoming: Vec<SequencedTranscriptItem>,
) {
    for entry in incoming {
        target.insert(entry.item_seq, entry);
    }
}

/// Verifies that `items` has strictly ascending, duplicate-free `item_seq` values.
pub fn is_strictly_ascending_unique(items: &[SequencedTranscriptItem]) -> bool {
    items.windows(2).all(|w| w[0].item_seq < w[1].item_seq)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HarnessKind, ThreadRunState};

    fn sample_item(seq: i64, text: &str) -> SequencedTranscriptItem {
        SequencedTranscriptItem {
            item_seq: seq,
            item: TranscriptItem::assistant(format!("msg-{seq}"), text, "刚刚", false),
        }
    }

    fn sample_subscribe_resp(
        host_id: &str,
        thread_id: &str,
        sub_id: u64,
        items: Vec<SequencedTranscriptItem>,
    ) -> SubscribeThreadViewResponse {
        let earliest_seq = items.first().map(|i| i.item_seq);
        let latest_seq = items.last().map(|i| i.item_seq);
        let total = items.len();
        SubscribeThreadViewResponse {
            host_id: host_id.to_string(),
            subscription_id: sub_id,
            thread: RemoteThreadSummary {
                host_id: host_id.to_string(),
                shared_workspace_id: "sws-alpha".into(),
                thread_id: thread_id.to_string(),
                title: format!("Thread {thread_id}"),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                state: ThreadRunState::Idle,
                updated_label: "刚刚".into(),
                updated_at_ms: 1000,
                total_transcript_items: total,
                parent_thread_id: None,
                delegation_request_id: None,
                delegation_phase: None,
                pending_interaction_count: 0,
            },
            snapshot: TranscriptPage {
                thread_id: thread_id.to_string(),
                items,
                earliest_seq,
                latest_seq,
                total_items: total,
                has_more: false,
                has_newer: false,
                payload_blobs: Vec::new(),
            },
            pending_interactions: Vec::new(),
        }
    }

    #[test]
    fn remote_view_manager_evicts_on_switch_and_merges_resync_without_duplicates_or_reordering() {
        let mut mgr = RemoteHostViewManager::new();
        assert_eq!(mgr.cached_host_page_count(), 0);
        assert_eq!(mgr.cached_active_item_count(), 0);

        // Open remote thread 1.
        let evicted = mgr.open_active_view(sample_subscribe_resp(
            "wb-b",
            "thr-1",
            10,
            vec![sample_item(1, "one"), sample_item(2, "two")],
        ));
        assert!(evicted.is_none());
        assert_eq!(mgr.cached_active_item_count(), 2);

        // Apply live update (seq 3).
        let push = PeerPushEvent::ThreadViewUpdate {
            subscription_id: 10,
            host_id: "wb-b".into(),
            thread_id: "thr-1".into(),
            update: RemoteThreadViewUpdate::TranscriptItemAppended {
                item: Box::new(sample_item(3, "three")),
            },
        };
        assert!(matches!(
            mgr.apply_push_event(&push),
            Some(RemoteViewPushOutcome::Updated {
                latest_seq: Some(3),
                ..
            })
        ));

        // Lagged event requests snapshot resync from max_item_seq = 3.
        let lagged = PeerPushEvent::ThreadViewLagged {
            subscription_id: 10,
            host_id: "wb-b".into(),
            thread_id: "thr-1".into(),
            missed_from_seq: 99,
        };
        assert_eq!(
            mgr.apply_push_event(&lagged),
            Some(RemoteViewPushOutcome::NeedsSnapshotResync {
                host_id: "wb-b".into(),
                thread_id: "thr-1".into(),
                subscription_id: 10,
                after_seq: Some(3),
                missed_from_seq: 99,
            })
        );

        // Snapshot contains overlapping + out-of-order seqs (5, 3, 4); merge must deduplicate & sort.
        let (aligned, max_seq) = mgr
            .apply_resync_snapshot(
                "wb-b",
                "thr-1",
                Some(11),
                TranscriptPage {
                    thread_id: "thr-1".into(),
                    items: vec![
                        sample_item(5, "five"),
                        sample_item(3, "three-updated"),
                        sample_item(4, "four"),
                    ],
                    earliest_seq: Some(3),
                    latest_seq: Some(5),
                    total_items: 5,
                    has_more: false,
                    has_newer: false,
                    payload_blobs: Vec::new(),
                },
            )
            .expect("resync applied");
        assert_eq!(max_seq, Some(5));
        assert_eq!(aligned.len(), 5);
        assert!(is_strictly_ascending_unique(&aligned));
        let seqs: Vec<i64> = aligned.iter().map(|i| i.item_seq).collect();
        assert_eq!(seqs, vec![1, 2, 3, 4, 5]);

        // Switch to another remote thread -> evicts thr-1 and returns old sub_id 11 for unsubscribe.
        let evicted = mgr
            .open_active_view(sample_subscribe_resp(
                "wb-b",
                "thr-2",
                20,
                vec![sample_item(1, "second-thread")],
            ))
            .expect("must return previous subscription to unsubscribe");
        assert_eq!(evicted.thread_id, "thr-1");
        assert_eq!(evicted.subscription_id, 11);
        assert_eq!(mgr.cached_active_item_count(), 1);

        // Close remote view -> cache drops to zero.
        let closed = mgr.close_active_view().expect("closed active view");
        assert_eq!(closed.subscription_id, 20);
        assert_eq!(mgr.cached_active_item_count(), 0);
        assert!(mgr.active_view().is_none());
    }
}
