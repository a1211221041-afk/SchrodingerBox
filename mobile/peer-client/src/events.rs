//! Bounded event queue and idempotent notification tracker for mobile clients (`WO-131`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use workbench_core::model::{PendingInteractionKind, PendingInteractionRef, ThreadRunState};
use workbench_core::peer::{RemotePendingInteraction, RemoteThreadViewUpdate};

/// Maximum number of buffered bridge events before dropping oldest entries.
pub const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 1024;

/// High-level notification category surfaced to Android/iOS foreground services and notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MobileNotificationKind {
    /// Thread transitioned from running into `Completed`.
    TaskCompleted,
    /// Thread received a new approval prompt or entered `NeedsAttention`.
    ApprovalRequired,
    /// Thread received a new structured single/multi-question prompt.
    QuestionRequired,
}

/// Structured mobile notification payload emitted into [`EventQueue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileNotificationEvent {
    pub notification_id: String,
    pub host_id: String,
    pub host_name: String,
    pub thread_id: String,
    pub thread_title: String,
    pub kind: MobileNotificationKind,
    pub summary: String,
    pub created_at_ms: i64,
}

/// Events consumed by the mobile UI and background keep-alive service via `poll_events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MobileBridgeEvent {
    HostStateChanged {
        host_id: String,
        connected: bool,
        detail: String,
    },
    ThreadStreamEvent {
        host_id: String,
        subscription_id: u64,
        thread_id: String,
        event_json: Value,
    },
    Notification(MobileNotificationEvent),
}

/// Bounded thread-safe FIFO event queue supporting blocking `poll_events(timeout_ms)`.
pub struct EventQueue {
    capacity: usize,
    inner: Mutex<VecDeque<MobileBridgeEvent>>,
    notify: Condvar,
}

impl EventQueue {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(VecDeque::with_capacity(capacity.min(256))),
            notify: Condvar::new(),
        }
    }

    /// Pushes one event into the queue, dropping the oldest entry if the queue is full.
    pub fn push(&self, event: MobileBridgeEvent) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back(event);
        self.notify.notify_all();
    }

    /// Pushes multiple events atomically into the queue.
    pub fn push_batch<I>(&self, events: I)
    where
        I: IntoIterator<Item = MobileBridgeEvent>,
    {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut pushed = false;
        for event in events {
            while guard.len() >= self.capacity {
                guard.pop_front();
            }
            guard.push_back(event);
            pushed = true;
        }
        if pushed {
            self.notify.notify_all();
        }
    }

    /// Drains all currently buffered events, waiting up to `timeout_ms` if the queue is empty.
    pub fn poll(&self, timeout_ms: u64) -> Vec<MobileBridgeEvent> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_empty() && timeout_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while guard.is_empty() {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let remaining = deadline.saturating_duration_since(now);
                let (next_guard, wait_res) = self
                    .notify
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard = next_guard;
                if wait_res.timed_out() {
                    break;
                }
            }
        }
        guard.drain(..).collect()
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new(DEFAULT_EVENT_QUEUE_CAPACITY)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NotificationDedupKey {
    host_id: String,
    thread_id: String,
    kind: MobileNotificationKind,
    key: String,
}

#[derive(Debug, Clone)]
struct TrackedThreadMeta {
    host_name: String,
    thread_title: String,
    last_state: ThreadRunState,
    run_epoch: u64,
    active_interaction_ids: HashSet<String>,
    needs_attention_notified_epoch: Option<u64>,
}

/// Stateful notification classifier and deduplicator.
///
/// Guarantees:
/// - `Running -> Completed` emits `TaskCompleted` once per run epoch.
/// - `InteractionRequested` emits `ApprovalRequired` or `QuestionRequired` keyed by `interaction_id`.
/// - Entering `NeedsAttention` without a dedicated pending interaction emits a deduplicated
///   `ApprovalRequired` fallback notification.
/// - Reconnects, repeated state pushes, or duplicate list polls never spam duplicate notifications.
#[derive(Debug, Default)]
pub struct NotificationTracker {
    threads: HashMap<(String, String), TrackedThreadMeta>,
    emitted: HashSet<NotificationDedupKey>,
    next_id: AtomicU64,
}

impl NotificationTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seeds or refreshes baseline metadata for a thread without firing a spurious `TaskCompleted`
    /// notification for already-completed historical threads. Pending interactions returned alongside
    /// the snapshot are still evaluated idempotently.
    pub fn seed_thread_state(
        &mut self,
        host_id: &str,
        host_name: &str,
        thread_id: &str,
        thread_title: &str,
        state: &ThreadRunState,
        pending_interactions: &[PendingInteractionRef],
        now_ms: i64,
    ) -> Vec<MobileNotificationEvent> {
        let map_key = (host_id.to_string(), thread_id.to_string());
        if let Some(meta) = self.threads.get_mut(&map_key) {
            if !host_name.trim().is_empty() {
                meta.host_name = host_name.to_string();
            }
            if !thread_title.trim().is_empty() {
                meta.thread_title = thread_title.to_string();
            }
            // If we already knew this thread was running and now see it completed, emit completion.
            let mut out = self.apply_state_transition(host_id, thread_id, state, now_ms);
            out.extend(self.observe_pending_refs(host_id, thread_id, pending_interactions, now_ms));
            return out;
        }

        let initial_epoch = u64::from(state.is_running());
        self.threads.insert(
            map_key,
            TrackedThreadMeta {
                host_name: host_name.to_string(),
                thread_title: thread_title.to_string(),
                last_state: state.clone(),
                run_epoch: initial_epoch,
                active_interaction_ids: pending_interactions
                    .iter()
                    .map(|p| p.id.clone())
                    .collect(),
                needs_attention_notified_epoch: None,
            },
        );

        let mut out = self.observe_pending_refs(host_id, thread_id, pending_interactions, now_ms);
        if matches!(state, ThreadRunState::NeedsAttention) && pending_interactions.is_empty() {
            if let Some(ev) = self.emit_once(
                host_id,
                thread_id,
                MobileNotificationKind::ApprovalRequired,
                format!("needs-attention-epoch-{initial_epoch}"),
                "会话需要审批或人工处理".to_string(),
                now_ms,
            ) {
                if let Some(meta) = self
                    .threads
                    .get_mut(&(host_id.to_string(), thread_id.to_string()))
                {
                    meta.needs_attention_notified_epoch = Some(initial_epoch);
                }
                out.push(ev);
            }
        }
        out
    }

    /// Observes a live [`RemoteThreadViewUpdate`] pushed over a subscribed thread stream.
    pub fn on_thread_view_update(
        &mut self,
        host_id: &str,
        host_name: &str,
        thread_id: &str,
        fallback_title: &str,
        update: &RemoteThreadViewUpdate,
        now_ms: i64,
    ) -> Vec<MobileNotificationEvent> {
        self.ensure_thread_meta(host_id, host_name, thread_id, fallback_title);

        match update {
            RemoteThreadViewUpdate::ThreadTitleUpdated { title } => {
                if let Some(meta) = self
                    .threads
                    .get_mut(&(host_id.to_string(), thread_id.to_string()))
                {
                    if !title.trim().is_empty() {
                        meta.thread_title = title.clone();
                    }
                }
                Vec::new()
            }
            RemoteThreadViewUpdate::ThreadStateUpdated { state, .. } => {
                self.apply_state_transition(host_id, thread_id, state, now_ms)
            }
            RemoteThreadViewUpdate::InteractionRequested {
                item,
                state,
                pending_interactions,
            } => {
                let mut out = Vec::new();
                if let Some(meta) = self
                    .threads
                    .get_mut(&(host_id.to_string(), thread_id.to_string()))
                {
                    meta.last_state = state.clone();
                }

                if !pending_interactions.is_empty() {
                    out.extend(self.observe_pending_refs(
                        host_id,
                        thread_id,
                        pending_interactions,
                        now_ms,
                    ));
                } else {
                    let (kind, interaction_id, summary) = classify_interaction_from_item(&item.item);
                    if let Some(ev) = self.emit_interaction_once(
                        host_id,
                        thread_id,
                        kind,
                        &interaction_id,
                        summary,
                        now_ms,
                    ) {
                        out.push(ev);
                    }
                }
                out
            }
            RemoteThreadViewUpdate::InteractionResolved {
                interaction_id,
                state,
                pending_interactions,
                ..
            } => {
                if let Some(meta) = self
                    .threads
                    .get_mut(&(host_id.to_string(), thread_id.to_string()))
                {
                    meta.active_interaction_ids.remove(interaction_id);
                    for p in pending_interactions {
                        meta.active_interaction_ids.insert(p.id.clone());
                    }
                    if !matches!(state, ThreadRunState::NeedsAttention) {
                        meta.needs_attention_notified_epoch = None;
                    }
                }
                self.apply_state_transition(host_id, thread_id, state, now_ms)
            }
            _ => Vec::new(),
        }
    }

    /// Observes pending interactions returned by `list_threads` and emits deduplicated
    /// `ApprovalRequired` / `QuestionRequired` notifications.
    pub fn on_remote_pending_interactions(
        &mut self,
        host_id: &str,
        host_name: &str,
        interactions: &[RemotePendingInteraction],
        now_ms: i64,
    ) -> Vec<MobileNotificationEvent> {
        let mut out = Vec::new();
        for pending in interactions {
            self.ensure_thread_meta(host_id, host_name, &pending.thread_id, &pending.thread_title);
            let kind = match pending.kind {
                PendingInteractionKind::Approval => MobileNotificationKind::ApprovalRequired,
                PendingInteractionKind::Question => MobileNotificationKind::QuestionRequired,
            };
            let summary = if pending.summary.trim().is_empty() {
                default_summary_for_kind(kind).to_string()
            } else {
                pending.summary.trim().to_string()
            };
            if let Some(ev) = self.emit_interaction_once(
                host_id,
                &pending.thread_id,
                kind,
                &pending.interaction_id,
                summary,
                now_ms,
            ) {
                out.push(ev);
            }
        }
        out
    }

    fn ensure_thread_meta(
        &mut self,
        host_id: &str,
        host_name: &str,
        thread_id: &str,
        fallback_title: &str,
    ) {
        let key = (host_id.to_string(), thread_id.to_string());
        self.threads
            .entry(key)
            .and_modify(|meta| {
                if !host_name.trim().is_empty() {
                    meta.host_name = host_name.to_string();
                }
                if meta.thread_title.trim().is_empty() && !fallback_title.trim().is_empty() {
                    meta.thread_title = fallback_title.to_string();
                }
            })
            .or_insert_with(|| TrackedThreadMeta {
                host_name: if host_name.trim().is_empty() {
                    host_id.to_string()
                } else {
                    host_name.to_string()
                },
                thread_title: if fallback_title.trim().is_empty() {
                    thread_id.to_string()
                } else {
                    fallback_title.to_string()
                },
                last_state: ThreadRunState::Idle,
                run_epoch: 0,
                active_interaction_ids: HashSet::new(),
                needs_attention_notified_epoch: None,
            });
    }

    fn apply_state_transition(
        &mut self,
        host_id: &str,
        thread_id: &str,
        next_state: &ThreadRunState,
        now_ms: i64,
    ) -> Vec<MobileNotificationEvent> {
        let key = (host_id.to_string(), thread_id.to_string());
        let Some(meta) = self.threads.get_mut(&key) else {
            return Vec::new();
        };

        let was_running = meta.last_state.is_running();
        let prev_state = meta.last_state.clone();
        if next_state.is_running() && !was_running {
            meta.run_epoch = meta.run_epoch.saturating_add(1);
        }
        if !matches!(next_state, ThreadRunState::NeedsAttention) {
            meta.active_interaction_ids.clear();
            meta.needs_attention_notified_epoch = None;
        }
        let run_epoch = meta.run_epoch;
        let has_active_interactions = !meta.active_interaction_ids.is_empty();
        meta.last_state = next_state.clone();

        let mut out = Vec::new();
        if was_running && matches!(next_state, ThreadRunState::Completed) {
            if let Some(ev) = self.emit_once(
                host_id,
                thread_id,
                MobileNotificationKind::TaskCompleted,
                format!("completed-epoch-{run_epoch}"),
                "任务已完成".to_string(),
                now_ms,
            ) {
                out.push(ev);
            }
        } else if matches!(next_state, ThreadRunState::NeedsAttention)
            && !matches!(prev_state, ThreadRunState::NeedsAttention)
            && !has_active_interactions
        {
            if let Some(ev) = self.emit_once(
                host_id,
                thread_id,
                MobileNotificationKind::ApprovalRequired,
                format!("needs-attention-epoch-{run_epoch}"),
                "会话需要审批或人工处理".to_string(),
                now_ms,
            ) {
                if let Some(meta) = self.threads.get_mut(&key) {
                    meta.needs_attention_notified_epoch = Some(run_epoch);
                }
                out.push(ev);
            }
        }
        out
    }

    fn observe_pending_refs(
        &mut self,
        host_id: &str,
        thread_id: &str,
        pending: &[PendingInteractionRef],
        now_ms: i64,
    ) -> Vec<MobileNotificationEvent> {
        let mut out = Vec::new();
        for item in pending {
            let kind = match item.kind {
                PendingInteractionKind::Approval => MobileNotificationKind::ApprovalRequired,
                PendingInteractionKind::Question => MobileNotificationKind::QuestionRequired,
            };
            let summary = if item.summary.trim().is_empty() {
                default_summary_for_kind(kind).to_string()
            } else {
                item.summary.trim().to_string()
            };
            if let Some(ev) =
                self.emit_interaction_once(host_id, thread_id, kind, &item.id, summary, now_ms)
            {
                out.push(ev);
            }
        }
        out
    }

    /// Emits a notification for a concrete `interaction_id`, coordinating with the
    /// `NeedsAttention` fallback so a single approval turn never emits two notifications
    /// regardless of whether `InteractionRequested` or `ThreadStateUpdated{NeedsAttention}`
    /// arrives first.
    fn emit_interaction_once(
        &mut self,
        host_id: &str,
        thread_id: &str,
        kind: MobileNotificationKind,
        interaction_id: &str,
        summary: String,
        now_ms: i64,
    ) -> Option<MobileNotificationEvent> {
        let map_key = (host_id.to_string(), thread_id.to_string());
        let mut covered_by_fallback = false;
        if let Some(meta) = self.threads.get_mut(&map_key) {
            meta.active_interaction_ids
                .insert(interaction_id.to_string());
            if kind == MobileNotificationKind::ApprovalRequired
                && meta.needs_attention_notified_epoch == Some(meta.run_epoch)
            {
                meta.needs_attention_notified_epoch = None;
                covered_by_fallback = true;
            }
        }

        let dedup_key = NotificationDedupKey {
            host_id: host_id.to_string(),
            thread_id: thread_id.to_string(),
            kind,
            key: format!("interaction:{interaction_id}"),
        };
        if covered_by_fallback {
            self.emitted.insert(dedup_key);
            return None;
        }
        self.emit_once(
            host_id,
            thread_id,
            kind,
            dedup_key.key,
            summary,
            now_ms,
        )
    }

    fn emit_once(
        &mut self,
        host_id: &str,
        thread_id: &str,
        kind: MobileNotificationKind,
        dedup_key: String,
        summary: String,
        now_ms: i64,
    ) -> Option<MobileNotificationEvent> {
        let key = NotificationDedupKey {
            host_id: host_id.to_string(),
            thread_id: thread_id.to_string(),
            kind,
            key: dedup_key,
        };
        if !self.emitted.insert(key) {
            return None;
        }
        let (host_name, thread_title) = self
            .threads
            .get(&(host_id.to_string(), thread_id.to_string()))
            .map(|m| (m.host_name.clone(), m.thread_title.clone()))
            .unwrap_or_else(|| (host_id.to_string(), thread_id.to_string()));
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        Some(MobileNotificationEvent {
            notification_id: format!("notif-{now_ms}-{seq}"),
            host_id: host_id.to_string(),
            host_name,
            thread_id: thread_id.to_string(),
            thread_title,
            kind,
            summary,
            created_at_ms: now_ms,
        })
    }
}

fn classify_interaction_from_item(
    item: &workbench_core::model::TranscriptItem,
) -> (MobileNotificationKind, String, String) {
    use workbench_core::model::TranscriptItem;

    match item {
        TranscriptItem::Interaction { card, .. } => {
            let kind = match card.kind() {
                PendingInteractionKind::Approval => MobileNotificationKind::ApprovalRequired,
                PendingInteractionKind::Question => MobileNotificationKind::QuestionRequired,
            };
            let summary = if !card.summary.trim().is_empty() {
                card.summary.trim().to_string()
            } else if !card.title.trim().is_empty() {
                card.title.trim().to_string()
            } else {
                default_summary_for_kind(kind).to_string()
            };
            (kind, card.id.clone(), summary)
        }
        _ => (
            MobileNotificationKind::ApprovalRequired,
            item.id().to_string(),
            default_summary_for_kind(MobileNotificationKind::ApprovalRequired).to_string(),
        ),
    }
}

const fn default_summary_for_kind(kind: MobileNotificationKind) -> &'static str {
    match kind {
        MobileNotificationKind::TaskCompleted => "任务已完成",
        MobileNotificationKind::ApprovalRequired => "需要权限审批",
        MobileNotificationKind::QuestionRequired => "需要回答提问",
    }
}

/// Returns current UNIX epoch timestamp in milliseconds.
pub fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
