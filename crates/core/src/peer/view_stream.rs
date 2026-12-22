//! Remote thread view stream coalescing and pre-enqueue event filtering (`WO-119B`).
//!
//! - [`matches_remote_thread_view_filter`]: lightweight predicate used with
//!   `EventSubscriptionRegistry::subscribe_filtered` so unrelated threads consume zero
//!   queue slots and can never induce `Lagged` on a remote viewer.
//! - [`RemoteDeltaCoalescer`]: fixed 33 ms window (with 16 KiB early flush cap and zero
//!   idle timer wakeups) that coalesces streaming text/reasoning/tool deltas per
//!   `(item_id, channel)` while flushing immediately on any control/commit barrier.

use std::time::Duration;

use tokio::time::Instant;

use super::rpc::RemoteThreadViewUpdate;
use crate::command::{CoreEvent, SequencedEvent};

/// Fixed coalescing window for outbound remote streaming deltas (~30 Hz network cadence).
pub const REMOTE_DELTA_COALESCE_WINDOW: Duration = Duration::from_millis(33);
/// Early-flush byte cap for one coalesced remote delta batch (16 KiB).
pub const REMOTE_DELTA_COALESCE_MAX_BYTES: usize = 16 * 1024;

/// Distinct streaming delta channel within a remote thread view subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RemoteDeltaChannel {
    AssistantText,
    ReasoningSummary,
    ReasoningDetail,
    ToolOutput,
}

impl RemoteDeltaChannel {
    /// Returns `true` when two distinct channels on the same `item_id` may append to the
    /// same underlying string field (`ToolPayload::Text::detail`), so cross-channel reordering
    /// must be forbidden.
    fn conflicts_on_same_item(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::ReasoningDetail, Self::ToolOutput) | (Self::ToolOutput, Self::ReasoningDetail)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CoalescedDeltaEntry {
    item_id: String,
    channel: RemoteDeltaChannel,
    delta: String,
}

impl CoalescedDeltaEntry {
    fn into_update(self) -> RemoteThreadViewUpdate {
        match self.channel {
            RemoteDeltaChannel::AssistantText => RemoteThreadViewUpdate::StreamTextDelta {
                item_id: self.item_id,
                delta: self.delta,
            },
            RemoteDeltaChannel::ReasoningSummary => RemoteThreadViewUpdate::ReasoningDelta {
                item_id: self.item_id,
                delta: self.delta,
                is_summary: true,
            },
            RemoteDeltaChannel::ReasoningDetail => RemoteThreadViewUpdate::ReasoningDelta {
                item_id: self.item_id,
                delta: self.delta,
                is_summary: false,
            },
            RemoteDeltaChannel::ToolOutput => RemoteThreadViewUpdate::ToolOutputDelta {
                item_id: self.item_id,
                delta: self.delta,
            },
        }
    }
}

/// Pre-enqueue predicate for a remote thread view subscription (`WO-119B`).
///
/// Accepts ONLY:
/// 1. Live view events targeting `target_thread_id`; and
/// 2. Authorization / revocation / workspace teardown control events (`WO-119A` invariant).
pub fn matches_remote_thread_view_filter(
    target_thread_id: &str,
    caller_host_id: &str,
    seq_ev: &SequencedEvent,
) -> bool {
    match &seq_ev.event {
        // Target thread live events
        CoreEvent::TranscriptItemAppended { thread_id, .. }
        | CoreEvent::TranscriptItemUpserted { thread_id, .. }
        | CoreEvent::StreamTextDelta { thread_id, .. }
        | CoreEvent::ReasoningDelta { thread_id, .. }
        | CoreEvent::ToolOutputDelta { thread_id, .. }
        | CoreEvent::ThreadStateUpdated { thread_id, .. }
        | CoreEvent::ThreadTitleUpdated { thread_id, .. }
        | CoreEvent::TurnMetricsUpdated { thread_id, .. } => thread_id == target_thread_id,
        CoreEvent::PromptSubmitted { thread, .. } => thread.id == target_thread_id,
        CoreEvent::TurnStopped { updated_thread, .. }
        | CoreEvent::InteractionRequested { updated_thread, .. }
        | CoreEvent::InteractionResolved { updated_thread, .. } => {
            updated_thread.id == target_thread_id
        }
        // Authorization / revocation / workspace teardown control events (WO-119A)
        CoreEvent::PeerGrantRevoked { peer_id } => peer_id == caller_host_id,
        CoreEvent::PeerGrantUpdated { grant } => grant.peer_id == caller_host_id,
        CoreEvent::PairedPeerRevocationUpdated {
            host_id,
            revoked: true,
            ..
        }
        | CoreEvent::PairedPeerRemoved { host_id, .. } => host_id == caller_host_id,
        CoreEvent::SharedWorkspaceUpdated { .. } | CoreEvent::WorkspaceRemoved { .. } => true,
        _ => false,
    }
}

/// Fixed-window outbound streaming delta coalescer with immediate control/commit barriers
/// (`WO-119B`).
///
/// - Coalesces consecutive `StreamTextDelta`, `ReasoningDelta`, and `ToolOutputDelta` frames
///   by `(item_id, channel)` in first-appearance order without cross-channel reordering on
///   shared target buffers.
/// - Starts a fixed `window` (default 33 ms) deadline on the first non-empty delta and never
///   postpones it on subsequent arrivals; returns `deadline() == None` while idle (zero timer spin).
/// - Flushes early whenever buffered bytes reach `max_bytes` (default 16 KiB), splitting
///   oversized incoming strings strictly on UTF-8 char boundaries.
/// - Any non-delta update acts as an immediate barrier: all pending deltas flush first, then
///   the control/commit update is emitted immediately with zero extra latency.
#[derive(Debug)]
pub struct RemoteDeltaCoalescer {
    window: Duration,
    max_bytes: usize,
    entries: Vec<CoalescedDeltaEntry>,
    buffered_bytes: usize,
    deadline: Option<Instant>,
}

impl Default for RemoteDeltaCoalescer {
    fn default() -> Self {
        Self::new(
            REMOTE_DELTA_COALESCE_WINDOW,
            REMOTE_DELTA_COALESCE_MAX_BYTES,
        )
    }
}

impl RemoteDeltaCoalescer {
    pub fn new(window: Duration, max_bytes: usize) -> Self {
        Self {
            window,
            max_bytes: max_bytes.max(1),
            entries: Vec::new(),
            buffered_bytes: 0,
            deadline: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }

    /// Returns the active flush deadline, or `None` when idle (no timer armed).
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Discards any buffered deltas without emitting them (used on revocation, expiry, or resync ack).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.buffered_bytes = 0;
        self.deadline = None;
    }

    /// Feeds one projected [`RemoteThreadViewUpdate`] at `now` and returns any updates that
    /// must be sent immediately (due to byte cap or control/commit barrier).
    pub fn push_update(
        &mut self,
        update: RemoteThreadViewUpdate,
        now: Instant,
    ) -> Vec<RemoteThreadViewUpdate> {
        let (item_id, channel, delta) = match update {
            RemoteThreadViewUpdate::StreamTextDelta { item_id, delta } => {
                (item_id, RemoteDeltaChannel::AssistantText, delta)
            }
            RemoteThreadViewUpdate::ReasoningDelta {
                item_id,
                delta,
                is_summary,
            } => (
                item_id,
                if is_summary {
                    RemoteDeltaChannel::ReasoningSummary
                } else {
                    RemoteDeltaChannel::ReasoningDetail
                },
                delta,
            ),
            RemoteThreadViewUpdate::ToolOutputDelta { item_id, delta } => {
                (item_id, RemoteDeltaChannel::ToolOutput, delta)
            }
            other => {
                // Control / commit barrier: flush pending text first, then emit immediately.
                let mut emitted = self.flush_all();
                emitted.push(other);
                return emitted;
            }
        };

        if delta.is_empty() {
            return Vec::new();
        }

        let mut emitted = Vec::new();
        let mut remaining = delta.as_str();

        while !remaining.is_empty() {
            if self.buffered_bytes > 0 && self.buffered_bytes + remaining.len() > self.max_bytes {
                emitted.extend(self.flush_all());
            }

            if remaining.len() >= self.max_bytes {
                let split_at = utf8_floor_boundary(remaining, self.max_bytes);
                let (chunk, tail) = remaining.split_at(split_at);
                self.append_entry(&item_id, channel, chunk, now);
                emitted.extend(self.flush_all());
                remaining = tail;
            } else {
                self.append_entry(&item_id, channel, remaining, now);
                if self.buffered_bytes >= self.max_bytes {
                    emitted.extend(self.flush_all());
                }
                break;
            }
        }

        emitted
    }

    /// Flushes all buffered deltas when `now >= deadline`, returning an empty `Vec` otherwise.
    pub fn flush_if_due(&mut self, now: Instant) -> Vec<RemoteThreadViewUpdate> {
        if self.deadline.is_some_and(|d| now >= d) {
            self.flush_all()
        } else {
            Vec::new()
        }
    }

    /// Forces immediate emission of every buffered delta in first-appearance order and clears
    /// the active deadline so no idle timer remains armed.
    pub fn flush_all(&mut self) -> Vec<RemoteThreadViewUpdate> {
        if self.entries.is_empty() {
            self.buffered_bytes = 0;
            self.deadline = None;
            return Vec::new();
        }
        self.buffered_bytes = 0;
        self.deadline = None;
        std::mem::take(&mut self.entries)
            .into_iter()
            .map(CoalescedDeltaEntry::into_update)
            .collect()
    }

    fn append_entry(
        &mut self,
        item_id: &str,
        channel: RemoteDeltaChannel,
        chunk: &str,
        now: Instant,
    ) {
        if chunk.is_empty() {
            return;
        }
        // Start fixed deadline on the first non-empty delta; never postpone it on later arrivals.
        if self.deadline.is_none() {
            self.deadline = Some(now + self.window);
        }
        self.buffered_bytes = self.buffered_bytes.saturating_add(chunk.len());

        // Merge into an existing `(item_id, channel)` slot unless a later entry on the same
        // `item_id` belongs to a conflicting channel that writes to the same target string.
        if let Some(pos) = self
            .entries
            .iter()
            .rposition(|e| e.item_id == item_id && e.channel == channel)
        {
            let has_later_conflict = self.entries[pos + 1..]
                .iter()
                .any(|e| e.item_id == item_id && e.channel.conflicts_on_same_item(channel));
            if !has_later_conflict {
                self.entries[pos].delta.push_str(chunk);
                return;
            }
        }

        self.entries.push(CoalescedDeltaEntry {
            item_id: item_id.to_string(),
            channel,
            delta: chunk.to_string(),
        });
    }
}

/// Finds the largest UTF-8 character boundary `<= max_bytes`, advancing by at least one full
/// character if `max_bytes` is smaller than the first character's UTF-8 byte length.
fn utf8_floor_boundary(s: &str, max_bytes: usize) -> usize {
    if s.len() <= max_bytes {
        return s.len();
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    if boundary == 0 {
        s.chars().next().map_or(0, char::len_utf8)
    } else {
        boundary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{EventSubscriptionRegistry, SubscriberFrame};
    use crate::model::{
        ApprovalDetail, ApprovalTargetKind, InteractionCard, InteractionPayload,
        SequencedTranscriptItem, ThreadRunState, TranscriptItem,
    };

    #[test]
    fn wo_119b_filtered_subscription_isolates_unrelated_threads_with_zero_lag() {
        let registry: EventSubscriptionRegistry<SequencedEvent> = EventSubscriptionRegistry::new();
        let target_tid = "thr-target";
        let caller_id = "peer-alpha";

        // Small bounded queue (capacity 8) that would instantly lag if unrelated threads occupied slots.
        let sub = registry.subscribe_filtered(8, move |ev| {
            matches_remote_thread_view_filter(target_tid, caller_id, ev)
        });

        let mut seq = 1u64;
        // Blast 500 events across 10 unrelated threads, interleaved with 5 events for target thread.
        for i in 0..500usize {
            let other_tid = format!("thr-noise-{}", i % 10);
            registry.publish(
                seq,
                &SequencedEvent {
                    seq,
                    event: CoreEvent::StreamTextDelta {
                        thread_id: other_tid,
                        item_id: format!("noise-item-{i}"),
                        delta: format!("noise-{i}"),
                    },
                },
            );
            seq += 1;

            if i % 100 == 0 {
                registry.publish(
                    seq,
                    &SequencedEvent {
                        seq,
                        event: CoreEvent::StreamTextDelta {
                            thread_id: target_tid.to_string(),
                            item_id: "msg-target".to_string(),
                            delta: format!("tok-{i}|"),
                        },
                    },
                );
                seq += 1;
            }
        }

        // Unrelated peer revocation must be filtered out; matching caller revocation must pass.
        registry.publish(
            seq,
            &SequencedEvent {
                seq,
                event: CoreEvent::PeerGrantRevoked {
                    peer_id: "peer-unrelated".to_string(),
                },
            },
        );
        seq += 1;
        registry.publish(
            seq,
            &SequencedEvent {
                seq,
                event: CoreEvent::PeerGrantRevoked {
                    peer_id: caller_id.to_string(),
                },
            },
        );

        assert!(
            sub.lagged_from_seq().is_none(),
            "unrelated threads must consume 0 queue slots and never cause Lagged"
        );

        let frames = sub.drain_ready();
        assert_eq!(frames.len(), 6, "5 target deltas + 1 matching revocation");
        assert!(
            frames
                .iter()
                .all(|f| !matches!(f, SubscriberFrame::Lagged { .. })),
            "zero Lagged frames expected"
        );

        let mut collected = String::new();
        let mut saw_revocation = false;
        for frame in frames {
            match frame {
                SubscriberFrame::Event(ev) => match ev.event {
                    CoreEvent::StreamTextDelta {
                        thread_id, delta, ..
                    } => {
                        assert_eq!(thread_id, target_tid);
                        collected.push_str(&delta);
                    }
                    CoreEvent::PeerGrantRevoked { peer_id } => {
                        assert_eq!(peer_id, caller_id);
                        saw_revocation = true;
                    }
                    other => panic!("unexpected event passed filter: {other:?}"),
                },
                SubscriberFrame::Lagged { .. } => panic!("unexpected Lagged frame"),
            }
        }
        assert_eq!(collected, "tok-0|tok-100|tok-200|tok-300|tok-400|");
        assert!(saw_revocation);
    }

    #[test]
    fn wo_119b_delta_coalescer_merges_within_33ms_respects_16kib_cap_and_flushes_on_barrier() {
        let mut coalescer = RemoteDeltaCoalescer::default();
        assert!(coalescer.is_empty());
        assert!(coalescer.deadline().is_none(), "idle state must arm zero timers");

        let t0 = Instant::from_std(std::time::Instant::now());
        let mut expected_text = String::new();
        let mut expected_reason_sum = String::new();
        let mut expected_reason_det = String::new();
        let mut expected_tool_out = String::new();

        // 1. Interleave multi-channel deltas every 1 ms for 25 ms -> fixed 33 ms deadline, never postponed.
        for step in 0..25u64 {
            let now = t0 + Duration::from_millis(step);
            let txt = format!("t{step}.");
            let rsum = format!("s{step}.");
            let rdet = format!("d{step}.");
            let tout = format!("o{step}.");
            expected_text.push_str(&txt);
            expected_reason_sum.push_str(&rsum);
            expected_reason_det.push_str(&rdet);
            expected_tool_out.push_str(&tout);

            assert!(
                coalescer
                    .push_update(
                        RemoteThreadViewUpdate::StreamTextDelta {
                            item_id: "asst-1".into(),
                            delta: txt,
                        },
                        now,
                    )
                    .is_empty()
            );
            assert!(
                coalescer
                    .push_update(
                        RemoteThreadViewUpdate::ReasoningDelta {
                            item_id: "reason-1".into(),
                            delta: rsum,
                            is_summary: true,
                        },
                        now,
                    )
                    .is_empty()
            );
            assert!(
                coalescer
                    .push_update(
                        RemoteThreadViewUpdate::ReasoningDelta {
                            item_id: "reason-1".into(),
                            delta: rdet,
                            is_summary: false,
                        },
                        now,
                    )
                    .is_empty()
            );
            assert!(
                coalescer
                    .push_update(
                        RemoteThreadViewUpdate::ToolOutputDelta {
                            item_id: "tool-2".into(),
                            delta: tout,
                        },
                        now,
                    )
                    .is_empty()
            );
        }

        // Fixed deadline remains t0 + 33ms despite arrivals up to t0 + 24ms.
        assert_eq!(coalescer.deadline(), Some(t0 + REMOTE_DELTA_COALESCE_WINDOW));
        assert!(
            coalescer
                .flush_if_due(t0 + Duration::from_millis(32))
                .is_empty()
        );

        let flushed = coalescer.flush_if_due(t0 + Duration::from_millis(33));
        assert!(coalescer.is_empty());
        assert!(coalescer.deadline().is_none());
        assert_eq!(
            flushed,
            vec![
                RemoteThreadViewUpdate::StreamTextDelta {
                    item_id: "asst-1".into(),
                    delta: expected_text,
                },
                RemoteThreadViewUpdate::ReasoningDelta {
                    item_id: "reason-1".into(),
                    delta: expected_reason_sum,
                    is_summary: true,
                },
                RemoteThreadViewUpdate::ReasoningDelta {
                    item_id: "reason-1".into(),
                    delta: expected_reason_det,
                    is_summary: false,
                },
                RemoteThreadViewUpdate::ToolOutputDelta {
                    item_id: "tool-2".into(),
                    delta: expected_tool_out,
                },
            ]
        );

        // 2. 16 KiB early flush cap (including multi-byte UTF-8 boundary safety).
        let t_cap = t0 + Duration::from_millis(50);
        let chunk_4k = "a".repeat(4096);
        assert!(
            coalescer
                .push_update(
                    RemoteThreadViewUpdate::StreamTextDelta {
                        item_id: "asst-cap".into(),
                        delta: chunk_4k.clone(),
                    },
                    t_cap,
                )
                .is_empty()
        );
        assert!(
            coalescer
                .push_update(
                    RemoteThreadViewUpdate::StreamTextDelta {
                        item_id: "asst-cap".into(),
                        delta: chunk_4k.clone(),
                    },
                    t_cap + Duration::from_millis(1),
                )
                .is_empty()
        );
        assert!(
            coalescer
                .push_update(
                    RemoteThreadViewUpdate::StreamTextDelta {
                        item_id: "asst-cap".into(),
                        delta: chunk_4k.clone(),
                    },
                    t_cap + Duration::from_millis(2),
                )
                .is_empty()
        );
        let early = coalescer.push_update(
            RemoteThreadViewUpdate::StreamTextDelta {
                item_id: "asst-cap".into(),
                delta: chunk_4k,
            },
            t_cap + Duration::from_millis(3),
        );
        assert_eq!(early.len(), 1);
        match &early[0] {
            RemoteThreadViewUpdate::StreamTextDelta { item_id, delta } => {
                assert_eq!(item_id, "asst-cap");
                assert_eq!(delta.len(), REMOTE_DELTA_COALESCE_MAX_BYTES);
            }
            other => panic!("expected coalesced StreamTextDelta, got {other:?}"),
        }
        assert!(coalescer.is_empty());
        assert!(coalescer.deadline().is_none());

        // Multi-byte UTF-8 payload > 16 KiB splits cleanly without losing any bytes.
        let utf8_big = "中".repeat(6000); // 18,000 bytes (> 16 KiB)
        let mut reassembled = String::new();
        for u in coalescer.push_update(
            RemoteThreadViewUpdate::StreamTextDelta {
                item_id: "asst-utf8".into(),
                delta: utf8_big.clone(),
            },
            t_cap + Duration::from_millis(5),
        ) {
            if let RemoteThreadViewUpdate::StreamTextDelta { delta, .. } = u {
                assert!(delta.len() <= REMOTE_DELTA_COALESCE_MAX_BYTES);
                reassembled.push_str(&delta);
            }
        }
        for u in coalescer.flush_all() {
            if let RemoteThreadViewUpdate::StreamTextDelta { delta, .. } = u {
                assert!(delta.len() <= REMOTE_DELTA_COALESCE_MAX_BYTES);
                reassembled.push_str(&delta);
            }
        }
        assert_eq!(reassembled, utf8_big);

        // 3. Control/commit barriers: InteractionRequested and TranscriptItemUpserted flush immediately.
        let t_bar = t0 + Duration::from_millis(100);
        assert!(
            coalescer
                .push_update(
                    RemoteThreadViewUpdate::StreamTextDelta {
                        item_id: "asst-bar".into(),
                        delta: "before-approval".into(),
                    },
                    t_bar,
                )
                .is_empty()
        );
        let approval_item = SequencedTranscriptItem {
            item_seq: 9,
            item: TranscriptItem::Interaction {
                item_id: "item-appr-1".into(),
                card: InteractionCard {
                    id: "appr-1".into(),
                    related_tool_id: None,
                    title: "需要确认命令".into(),
                    summary: "允许执行 cargo test".into(),
                    payload: InteractionPayload::Approval(ApprovalDetail {
                        target: ApprovalTargetKind::Command,
                        command: Some("cargo test".into()),
                        cwd: None,
                        diff_files: Vec::new(),
                        reason: None,
                    }),
                    resolution: None,
                },
            },
        };
        let barrier_interaction = coalescer.push_update(
            RemoteThreadViewUpdate::InteractionRequested {
                item: Box::new(approval_item),
                state: ThreadRunState::NeedsAttention,
                pending_interactions: Vec::new(),
            },
            t_bar + Duration::from_millis(2),
        );
        assert_eq!(barrier_interaction.len(), 2);
        assert!(matches!(
            &barrier_interaction[0],
            RemoteThreadViewUpdate::StreamTextDelta { item_id, delta }
                if item_id == "asst-bar" && delta == "before-approval"
        ));
        assert!(matches!(
            &barrier_interaction[1],
            RemoteThreadViewUpdate::InteractionRequested { .. }
        ));
        assert!(coalescer.is_empty());
        assert!(coalescer.deadline().is_none());

        assert!(
            coalescer
                .push_update(
                    RemoteThreadViewUpdate::StreamTextDelta {
                        item_id: "asst-bar".into(),
                        delta: "final-tail".into(),
                    },
                    t_bar + Duration::from_millis(5),
                )
                .is_empty()
        );
        let upserted_item = SequencedTranscriptItem {
            item_seq: 10,
            item: TranscriptItem::assistant(
                "asst-bar",
                "before-approvalfinal-tail",
                "刚刚",
                false,
            ),
        };
        let barrier_upsert = coalescer.push_update(
            RemoteThreadViewUpdate::TranscriptItemUpserted {
                item: Box::new(upserted_item),
            },
            t_bar + Duration::from_millis(6),
        );
        assert_eq!(barrier_upsert.len(), 2);
        assert!(matches!(
            &barrier_upsert[0],
            RemoteThreadViewUpdate::StreamTextDelta { item_id, delta }
                if item_id == "asst-bar" && delta == "final-tail"
        ));
        assert!(matches!(
            &barrier_upsert[1],
            RemoteThreadViewUpdate::TranscriptItemUpserted { .. }
        ));
        assert!(coalescer.is_empty());
        assert!(coalescer.deadline().is_none());

        // 4. Conflicting channels on the SAME item_id (ReasoningDetail vs ToolOutput) never reorder.
        let t_ord = t0 + Duration::from_millis(200);
        assert!(
            coalescer
                .push_update(
                    RemoteThreadViewUpdate::ReasoningDelta {
                        item_id: "shared-tool".into(),
                        delta: "r1|".into(),
                        is_summary: false,
                    },
                    t_ord,
                )
                .is_empty()
        );
        assert!(
            coalescer
                .push_update(
                    RemoteThreadViewUpdate::ToolOutputDelta {
                        item_id: "shared-tool".into(),
                        delta: "t1|".into(),
                    },
                    t_ord + Duration::from_millis(1),
                )
                .is_empty()
        );
        assert!(
            coalescer
                .push_update(
                    RemoteThreadViewUpdate::ReasoningDelta {
                        item_id: "shared-tool".into(),
                        delta: "r2|".into(),
                        is_summary: false,
                    },
                    t_ord + Duration::from_millis(2),
                )
                .is_empty()
        );
        let ordered = coalescer.flush_all();
        assert_eq!(
            ordered,
            vec![
                RemoteThreadViewUpdate::ReasoningDelta {
                    item_id: "shared-tool".into(),
                    delta: "r1|".into(),
                    is_summary: false,
                },
                RemoteThreadViewUpdate::ToolOutputDelta {
                    item_id: "shared-tool".into(),
                    delta: "t1|".into(),
                },
                RemoteThreadViewUpdate::ReasoningDelta {
                    item_id: "shared-tool".into(),
                    delta: "r2|".into(),
                    is_summary: false,
                },
            ]
        );
    }
}
