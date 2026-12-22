//! Explicit multi-subscriber event registry with per-subscriber bounded queues
//! and `Lagged { missed_from_seq }` snapshot-resync signaling.
//!
//! Replaces competing MPMC event consumption so every subscriber (local GPUI,
//! CLI/Pipe listeners, remote peers, and tests) receives an isolated full copy
//! of events without stealing frames from other subscribers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flume::{Receiver, Sender, TrySendError};

/// Opaque monotonic identifier for one registered event subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SubscriberId(pub u64);

/// Frame delivered over a subscriber's dedicated bounded queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriberFrame<E> {
    /// Normal in-order incremental event.
    Event(E),
    /// The subscriber's bounded queue filled up starting at `missed_from_seq`.
    /// No further incremental events are queued until the subscriber reloads a
    /// snapshot and calls [`EventSubscription::ack_resync`].
    Lagged { missed_from_seq: u64 },
}

/// Summary reported by [`EventSubscriptionRegistry::publish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PublishStats {
    pub delivered: usize,
    pub newly_lagged: usize,
    pub already_lagged: usize,
    pub pruned_disconnected: usize,
}

type EventFilter<E> = Box<dyn Fn(&E) -> bool + Send + Sync>;

struct SubscriberSlot<E> {
    tx: Sender<SubscriberFrame<E>>,
    event_capacity: usize,
    lagged_from_seq: Option<u64>,
    filter: Option<EventFilter<E>>,
}

struct RegistryInner<E> {
    next_id: AtomicU64,
    subscribers: Mutex<HashMap<SubscriberId, SubscriberSlot<E>>>,
}

/// Thread-safe registry maintaining independent bounded queues for all active subscribers.
pub struct EventSubscriptionRegistry<E> {
    inner: Arc<RegistryInner<E>>,
}

impl<E> Default for EventSubscriptionRegistry<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> Clone for EventSubscriptionRegistry<E> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<E> EventSubscriptionRegistry<E> {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                next_id: AtomicU64::new(1),
                subscribers: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Registers a new independent subscriber with a bounded queue holding up to
    /// `event_capacity` incremental events plus 1 reserved slot for a `Lagged` frame.
    pub fn subscribe(&self, event_capacity: usize) -> EventSubscription<E> {
        self.register_subscriber(event_capacity, None)
    }

    /// Registers a new independent subscriber with a lightweight pre-enqueue `predicate`
    /// (`WO-119B`). Events for which `predicate(event)` returns `false` consume zero queue
    /// slots and never trigger `Lagged` on this subscriber.
    pub fn subscribe_filtered<F>(
        &self,
        event_capacity: usize,
        predicate: F,
    ) -> EventSubscription<E>
    where
        F: Fn(&E) -> bool + Send + Sync + 'static,
    {
        self.register_subscriber(event_capacity, Some(Box::new(predicate)))
    }

    fn register_subscriber(
        &self,
        event_capacity: usize,
        filter: Option<EventFilter<E>>,
    ) -> EventSubscription<E> {
        let cap = event_capacity.max(1);
        let id = SubscriberId(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        // Reserve 1 extra slot exclusively for the terminal `SubscriberFrame::Lagged` marker
        // so overflow signaling never blocks the publisher and never gets silently dropped.
        let (tx, rx) = flume::bounded(cap + 1);
        if let Ok(mut map) = self.inner.subscribers.lock() {
            map.insert(
                id,
                SubscriberSlot {
                    tx,
                    event_capacity: cap,
                    lagged_from_seq: None,
                    filter,
                },
            );
        }
        EventSubscription {
            id,
            rx,
            registry: self.clone(),
        }
    }

    /// Removes `id` from the registry immediately.
    pub fn unsubscribe(&self, id: SubscriberId) -> bool {
        self.inner
            .subscribers
            .lock()
            .map(|mut map| map.remove(&id).is_some())
            .unwrap_or(false)
    }

    /// Returns the number of currently registered subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.inner
            .subscribers
            .lock()
            .map(|map| map.len())
            .unwrap_or(0)
    }

    /// Returns `Some(missed_from_seq)` if `id` is currently marked as lagged.
    pub fn lagged_from_seq(&self, id: SubscriberId) -> Option<u64> {
        self.inner
            .subscribers
            .lock()
            .ok()
            .and_then(|map| map.get(&id).and_then(|slot| slot.lagged_from_seq))
    }

    /// Resets the lagged flag for `id` after the subscriber completed snapshot resync.
    pub fn ack_resync(&self, id: SubscriberId) -> bool {
        self.inner
            .subscribers
            .lock()
            .ok()
            .and_then(|mut map| {
                let slot = map.get_mut(&id)?;
                slot.lagged_from_seq = None;
                Some(true)
            })
            .unwrap_or(false)
    }

    /// Broadcasts `event` (tagged with monotonic `seq`) to every registered subscriber.
    ///
    /// Never blocks the publisher: a slow subscriber whose queue reaches `event_capacity`
    /// is atomically marked `Lagged { missed_from_seq: seq }` and stops receiving further
    /// incremental frames until it resyncs via [`EventSubscription::ack_resync`].
    pub fn publish(&self, seq: u64, event: &E) -> PublishStats
    where
        E: Clone,
    {
        let mut stats = PublishStats::default();
        let Ok(mut map) = self.inner.subscribers.lock() else {
            return stats;
        };

        let mut disconnected = Vec::new();
        for (&id, slot) in map.iter_mut() {
            if slot.tx.is_disconnected() {
                disconnected.push(id);
                continue;
            }
            if let Some(filter) = slot.filter.as_ref()
                && !filter(event)
            {
                continue;
            }
            if slot.lagged_from_seq.is_some() {
                stats.already_lagged += 1;
                continue;
            }
            if slot.tx.len() >= slot.event_capacity {
                slot.lagged_from_seq = Some(seq);
                match slot.tx.try_send(SubscriberFrame::Lagged {
                    missed_from_seq: seq,
                }) {
                    Ok(()) => {
                        stats.newly_lagged += 1;
                    }
                    Err(TrySendError::Full(_)) => {
                        // Reserved slot already holds a Lagged marker; keep lagged state.
                        stats.newly_lagged += 1;
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        disconnected.push(id);
                    }
                }
                continue;
            }

            match slot.tx.try_send(SubscriberFrame::Event(event.clone())) {
                Ok(()) => {
                    stats.delivered += 1;
                }
                Err(TrySendError::Full(_)) => {
                    slot.lagged_from_seq = Some(seq);
                    let _ = slot.tx.try_send(SubscriberFrame::Lagged {
                        missed_from_seq: seq,
                    });
                    stats.newly_lagged += 1;
                }
                Err(TrySendError::Disconnected(_)) => {
                    disconnected.push(id);
                }
            }
        }

        for id in disconnected {
            map.remove(&id);
            stats.pruned_disconnected += 1;
        }
        stats
    }
}

/// Owned handle to one registered subscriber's dedicated bounded queue.
///
/// Automatically unregisters from [`EventSubscriptionRegistry`] on drop.
/// Intentionally NOT `Clone` to prevent accidental competing MPMC consumption.
pub struct EventSubscription<E> {
    id: SubscriberId,
    rx: Receiver<SubscriberFrame<E>>,
    registry: EventSubscriptionRegistry<E>,
}

impl<E> EventSubscription<E> {
    pub fn id(&self) -> SubscriberId {
        self.id
    }

    pub fn try_recv(&self) -> Option<SubscriberFrame<E>> {
        self.rx.try_recv().ok()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<SubscriberFrame<E>> {
        self.rx.recv_timeout(timeout).ok()
    }

    pub async fn recv_async(&self) -> Option<SubscriberFrame<E>> {
        self.rx.recv_async().await.ok()
    }

    /// Drains all currently buffered frames without blocking.
    pub fn drain_ready(&self) -> Vec<SubscriberFrame<E>> {
        let mut out = Vec::new();
        while let Ok(frame) = self.rx.try_recv() {
            out.push(frame);
        }
        out
    }

    /// Returns `Some(missed_from_seq)` if this subscriber is currently flagged as lagged.
    pub fn lagged_from_seq(&self) -> Option<u64> {
        self.registry.lagged_from_seq(self.id)
    }

    /// Drains any stale buffered frames left over before snapshot resync and clears the
    /// `Lagged` state so normal incremental event delivery resumes.
    pub fn ack_resync(&self) {
        while self.rx.try_recv().is_ok() {}
        self.registry.ack_resync(self.id);
    }
}

impl<E> Drop for EventSubscription<E> {
    fn drop(&mut self) {
        self.registry.unsubscribe(self.id);
    }
}
