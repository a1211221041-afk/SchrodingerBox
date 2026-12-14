//! Generic Harness process lifecycle queue & idle reclaim gate (`M1-08`).
//!
//! Coordinates prompt dispatch and idle process teardown through a single serial state
//! machine (`Stopped | Active | Reclaiming { queued_prompts }`) so that:
//! - A shared process is never reclaimed while any hosted session fails the 5 safety gates;
//! - Prompts arriving mid-reclaim are buffered in FIFO order (never dropped or raced against
//!   a duplicate process spawn), then dispatched automatically once the old process exits to
//!   zero PIDs and the fresh process resumes the native session.

pub mod reclaim;
pub mod recovery;

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::model::HarnessKind;

pub use reclaim::{
    BackgroundTasksState, DEFAULT_AGY_IDLE_RECLAIM_TIMEOUT, DEFAULT_PI_IDLE_RECLAIM_TIMEOUT,
    ReclaimBlocker, ReclaimBlockerKind, ReclaimDecision, SessionReclaimSnapshot,
    evaluate_shared_process_reclaim, format_reclaim_blockers_summary,
};
pub use recovery::{
    DisconnectBannerState, DisconnectReconcileOutcome, NativeTurnRecord, PendingDisconnectCheck,
    parse_codex_thread_read_turns, reconcile_disconnect_against_native_turns,
};

/// Serial lifecycle state for one shared Harness process tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessLifecycleState<P> {
    Stopped,
    Active,
    Reclaiming { queued_prompts: VecDeque<P> },
}

/// Action returned when enqueueing an outgoing prompt through [`ProcessLifecycleQueue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptEnqueueAction<P> {
    /// Safe to dispatch immediately (spawning the Harness lazily if currently `Stopped`).
    DispatchNow(P),
    /// Process teardown is currently in flight; prompt was buffered and will run once
    /// the old process exits to zero PIDs and a fresh process resumes the native session.
    QueuedDuringReclaim { queue_len: usize },
}

/// Result of attempting to transition into [`ProcessLifecycleState::Reclaiming`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimTransition {
    /// No process is currently running.
    AlreadyStopped,
    /// A reclaim teardown is already in flight.
    AlreadyReclaiming,
    /// Transitioned `Active -> Reclaiming`; caller may now shut down the process tree.
    BeginReclaim,
}

/// Serial queue coordinating prompt submission and idle teardown for a shared Harness process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessLifecycleQueue<P> {
    state: ProcessLifecycleState<P>,
}

impl<P> Default for ProcessLifecycleQueue<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P> ProcessLifecycleQueue<P> {
    pub const fn new() -> Self {
        Self {
            state: ProcessLifecycleState::Stopped,
        }
    }

    pub fn state(&self) -> &ProcessLifecycleState<P> {
        &self.state
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self.state, ProcessLifecycleState::Stopped)
    }

    pub fn is_active(&self) -> bool {
        matches!(self.state, ProcessLifecycleState::Active)
    }

    pub fn is_reclaiming(&self) -> bool {
        matches!(self.state, ProcessLifecycleState::Reclaiming { .. })
    }

    pub fn queued_prompt_count(&self) -> usize {
        match &self.state {
            ProcessLifecycleState::Reclaiming { queued_prompts } => queued_prompts.len(),
            ProcessLifecycleState::Stopped | ProcessLifecycleState::Active => 0,
        }
    }

    pub fn queued_prompt_count_matching(&self, pred: impl Fn(&P) -> bool) -> usize {
        match &self.state {
            ProcessLifecycleState::Reclaiming { queued_prompts } => {
                queued_prompts.iter().filter(|p| pred(p)).count()
            }
            ProcessLifecycleState::Stopped | ProcessLifecycleState::Active => 0,
        }
    }

    /// Marks the managed process active after spawning & handshaking.
    pub fn mark_active(&mut self) {
        if !self.is_reclaiming() {
            self.state = ProcessLifecycleState::Active;
        }
    }

    /// Marks the managed process stopped after unexpected exit / transport disconnect.
    pub fn mark_stopped(&mut self) {
        if !self.is_reclaiming() {
            self.state = ProcessLifecycleState::Stopped;
        }
    }

    /// Enqueues a prompt through the serial lifecycle state machine.
    ///
    /// - During `Reclaiming`, buffers `prompt` into `queued_prompts` without dropping or racing.
    /// - During `Stopped` or `Active`, hands `prompt` back for immediate dispatch.
    pub fn enqueue_prompt(&mut self, prompt: P) -> PromptEnqueueAction<P> {
        match &mut self.state {
            ProcessLifecycleState::Reclaiming { queued_prompts } => {
                queued_prompts.push_back(prompt);
                PromptEnqueueAction::QueuedDuringReclaim {
                    queue_len: queued_prompts.len(),
                }
            }
            ProcessLifecycleState::Stopped | ProcessLifecycleState::Active => {
                PromptEnqueueAction::DispatchNow(prompt)
            }
        }
    }

    /// Attempts to begin idle process reclaim (`Active -> Reclaiming`).
    pub fn begin_reclaim(&mut self) -> ReclaimTransition {
        match self.state {
            ProcessLifecycleState::Stopped => ReclaimTransition::AlreadyStopped,
            ProcessLifecycleState::Reclaiming { .. } => ReclaimTransition::AlreadyReclaiming,
            ProcessLifecycleState::Active => {
                self.state = ProcessLifecycleState::Reclaiming {
                    queued_prompts: VecDeque::new(),
                };
                ReclaimTransition::BeginReclaim
            }
        }
    }

    /// Completes an in-flight reclaim teardown (`Reclaiming -> Stopped`) and returns all
    /// prompts buffered while the old process was exiting, preserving strict FIFO order.
    pub fn finish_reclaim(&mut self) -> Vec<P> {
        match std::mem::replace(&mut self.state, ProcessLifecycleState::Stopped) {
            ProcessLifecycleState::Reclaiming { queued_prompts } => {
                queued_prompts.into_iter().collect()
            }
            ProcessLifecycleState::Stopped | ProcessLifecycleState::Active => Vec::new(),
        }
    }

    /// Drops buffered prompts matching `pred` during `Reclaiming` (e.g. when the user clicks
    /// Stop on a thread that had a mid-reclaim message queued), returning the number dropped.
    pub fn remove_queued_prompts(&mut self, pred: impl Fn(&P) -> bool) -> usize {
        match &mut self.state {
            ProcessLifecycleState::Reclaiming { queued_prompts } => {
                let before = queued_prompts.len();
                queued_prompts.retain(|p| !pred(p));
                before.saturating_sub(queued_prompts.len())
            }
            ProcessLifecycleState::Stopped | ProcessLifecycleState::Active => 0,
        }
    }
}

/// High-level phase displayed in the right-panel Info tab for manual idle reclaim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ReclaimPhase {
    #[default]
    Idle,
    Reclaiming,
    Reclaimed,
    Blocked,
    Failed,
}

impl ReclaimPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "待命",
            Self::Reclaiming => "回收中",
            Self::Reclaimed => "已回收",
            Self::Blocked => "门禁拦截",
            Self::Failed => "回收异常",
        }
    }
}

/// Snapshot emitted by `CoreRuntime` to keep the right-panel Info tab truthful about
/// process reclaim outcomes, gate blockers, buffered prompts, and cold-resume latency.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProcessReclaimReport {
    pub harness: HarnessKind,
    /// Optional local thread ID for per-session harnesses (e.g. Pi); `None` for shared processes.
    #[serde(default)]
    pub thread_id: Option<String>,
    pub phase: ReclaimPhase,
    pub process_running: bool,
    pub alive_child_processes: usize,
    pub blockers: Vec<ReclaimBlocker>,
    pub message: String,
    /// Latency (ms) from clicking Send (`SubmitPrompt`) to native session resume confirmation.
    pub last_resume_latency_ms: Option<u64>,
    /// Native session ID confirmed by the most recent cold resume.
    pub last_resumed_session_id: Option<String>,
    /// Number of prompts currently buffered while an idle reclaim is finishing.
    pub queued_prompts: usize,
    /// True when this report originated from the automatic idle-reclaim timer (`M2-04`).
    #[serde(default)]
    pub auto_triggered: bool,
}

impl ProcessReclaimReport {
    pub fn default_for_harness(harness: HarnessKind) -> Self {
        Self {
            harness,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_gate_allows_when_all_shared_sessions_satisfy_all_five_gates() {
        let sessions = vec![
            SessionReclaimSnapshot::idle_persisted("thr-1", "会话一", "codex-thr-1"),
            SessionReclaimSnapshot::idle_persisted("thr-2", "会话二", "codex-thr-2"),
        ];
        assert_eq!(evaluate_shared_process_reclaim(&sessions), ReclaimDecision::Allowed);
    }

    #[test]
    fn reclaim_gate_blocks_on_each_of_the_five_safety_conditions() {
        // Gate 1: missing or unpersisted native_session_id
        let mut s1 = SessionReclaimSnapshot::idle_persisted("thr-1", "未落盘会话", "codex-1");
        s1.resume_credential_persisted = false;
        let dec1 = evaluate_shared_process_reclaim(&[s1]);
        assert!(!dec1.is_allowed());
        assert_eq!(dec1.blockers().len(), 1);
        assert_eq!(dec1.blockers()[0].kind, ReclaimBlockerKind::MissingResumeCredential);

        let mut s1b = SessionReclaimSnapshot::idle_persisted("thr-1b", "空凭证会话", "");
        s1b.native_session_id = None;
        let dec1b = evaluate_shared_process_reclaim(&[s1b]);
        assert_eq!(
            dec1b.blockers()[0].kind,
            ReclaimBlockerKind::MissingResumeCredential
        );

        // Gate 2: active turn, compaction in progress, or interrupt settling
        let mut s2_turn = SessionReclaimSnapshot::idle_persisted("thr-2a", "运行回合", "codex-2a");
        s2_turn.has_active_turn = true;
        assert_eq!(
            evaluate_shared_process_reclaim(&[s2_turn]).blockers()[0].kind,
            ReclaimBlockerKind::ActiveTurn
        );

        let mut s2_compact =
            SessionReclaimSnapshot::idle_persisted("thr-2b", "压缩会话", "codex-2b");
        s2_compact.is_compacting = true;
        assert_eq!(
            evaluate_shared_process_reclaim(&[s2_compact]).blockers()[0].kind,
            ReclaimBlockerKind::CompactionInProgress
        );

        let mut s2_interrupt =
            SessionReclaimSnapshot::idle_persisted("thr-2c", "取消收尾", "codex-2c");
        s2_interrupt.is_interrupting = true;
        assert_eq!(
            evaluate_shared_process_reclaim(&[s2_interrupt]).blockers()[0].kind,
            ReclaimBlockerKind::InterruptSettling
        );

        // Gate 3: pending interactions & pending server requests
        let mut s3_int = SessionReclaimSnapshot::idle_persisted("thr-3a", "待审批", "codex-3a");
        s3_int.pending_interactions = 1;
        assert_eq!(
            evaluate_shared_process_reclaim(&[s3_int]).blockers()[0].kind,
            ReclaimBlockerKind::PendingInteractions
        );

        let mut s3_srv = SessionReclaimSnapshot::idle_persisted("thr-3b", "待响应请求", "codex-3b");
        s3_srv.pending_server_requests = 2;
        assert_eq!(
            evaluate_shared_process_reclaim(&[s3_srv]).blockers()[0].kind,
            ReclaimBlockerKind::PendingServerRequests
        );

        // Gate 4: background tasks non-zero OR unknown
        let mut s4_active = SessionReclaimSnapshot::idle_persisted("thr-4a", "后台任务", "codex-4a");
        s4_active.background_tasks = BackgroundTasksState::Known(1);
        assert_eq!(
            evaluate_shared_process_reclaim(&[s4_active]).blockers()[0].kind,
            ReclaimBlockerKind::ActiveBackgroundTasks
        );

        let mut s4_unknown =
            SessionReclaimSnapshot::idle_persisted("thr-4b", "未知后台", "codex-4b");
        s4_unknown.background_tasks = BackgroundTasksState::Unknown;
        assert_eq!(
            evaluate_shared_process_reclaim(&[s4_unknown]).blockers()[0].kind,
            ReclaimBlockerKind::UnknownBackgroundTasks
        );

        // Gate 5: queued messages OR pending steers
        let mut s5_queue = SessionReclaimSnapshot::idle_persisted("thr-5a", "队列消息", "codex-5a");
        s5_queue.queued_messages = 1;
        assert_eq!(
            evaluate_shared_process_reclaim(&[s5_queue]).blockers()[0].kind,
            ReclaimBlockerKind::QueuedMessages
        );

        let mut s5_steer = SessionReclaimSnapshot::idle_persisted("thr-5b", "待确认引导", "codex-5b");
        s5_steer.pending_steers = 1;
        assert_eq!(
            evaluate_shared_process_reclaim(&[s5_steer]).blockers()[0].kind,
            ReclaimBlockerKind::PendingSteer
        );
    }

    #[test]
    fn shared_process_gate_blocks_if_any_single_hosted_session_is_unsafe() {
        let idle = SessionReclaimSnapshot::idle_persisted("thr-idle", "空闲会话", "codex-idle");
        let mut busy = SessionReclaimSnapshot::idle_persisted("thr-busy", "忙碌会话", "codex-busy");
        busy.pending_interactions = 1;

        let decision = evaluate_shared_process_reclaim(&[idle, busy]);
        assert!(!decision.is_allowed());
        assert_eq!(decision.blockers().len(), 1);
        assert_eq!(decision.blockers()[0].thread_id, "thr-busy");
        assert!(format_reclaim_blockers_summary(decision.blockers()).contains("忙碌会话"));
    }

    #[test]
    fn lifecycle_queue_serializes_reclaim_and_buffers_prompts_in_fifo_order() {
        let mut queue: ProcessLifecycleQueue<&'static str> = ProcessLifecycleQueue::new();
        assert!(queue.is_stopped());
        assert_eq!(queue.begin_reclaim(), ReclaimTransition::AlreadyStopped);

        assert_eq!(
            queue.enqueue_prompt("first"),
            PromptEnqueueAction::DispatchNow("first")
        );
        queue.mark_active();
        assert!(queue.is_active());

        assert_eq!(queue.begin_reclaim(), ReclaimTransition::BeginReclaim);
        assert!(queue.is_reclaiming());
        assert_eq!(queue.begin_reclaim(), ReclaimTransition::AlreadyReclaiming);

        assert_eq!(
            queue.enqueue_prompt("mid-reclaim-1"),
            PromptEnqueueAction::QueuedDuringReclaim { queue_len: 1 }
        );
        assert_eq!(
            queue.enqueue_prompt("mid-reclaim-2"),
            PromptEnqueueAction::QueuedDuringReclaim { queue_len: 2 }
        );
        assert_eq!(queue.queued_prompt_count(), 2);

        // Removing one queued prompt leaves remaining FIFO entries intact.
        assert_eq!(queue.remove_queued_prompts(|&p| p == "mid-reclaim-1"), 1);
        assert_eq!(queue.queued_prompt_count(), 1);

        let drained = queue.finish_reclaim();
        assert!(queue.is_stopped());
        assert_eq!(drained, vec!["mid-reclaim-2"]);
        assert_eq!(queue.queued_prompt_count(), 0);
    }
}
