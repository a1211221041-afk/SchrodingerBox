//! Shared-process idle reclaim safety gate evaluation (`M1-08`).
//!
//! Designed to be shared across Codex (M1), Pi (M2), and agy (M3): every session
//! hosted by a shared Harness process must satisfy all five hard gates before the
//! process tree is eligible for idle teardown.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Default idle threshold before an eligible Pi per-session process is automatically reclaimed
/// (`M2-04`, 5 minutes in production; configurable in `CoreRuntimeConfig` for fast tests).
pub const DEFAULT_PI_IDLE_RECLAIM_TIMEOUT: Duration = Duration::from_secs(300);
/// Default idle threshold before an eligible agy per-session ACP process is automatically reclaimed
/// once all detached tasks/subagents/wake windows settle and native status confirms `IDLE` (`M3-04`).
pub const DEFAULT_AGY_IDLE_RECLAIM_TIMEOUT: Duration = Duration::from_secs(300);

/// Background / detached task count known for a hosted session.
///
/// Per `prototype-plan.md` §3, both non-zero counts and unknown states (`Unknown`,
/// e.g. detached agy subagents whose state has not been verified) must keep the
/// process alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BackgroundTasksState {
    /// Confirmed exact count of running background/detached tasks (`0` allows reclaim).
    #[default]
    Unknown,
    Known(usize),
}

impl BackgroundTasksState {
    pub const fn is_explicitly_zero(self) -> bool {
        matches!(self, Self::Known(0))
    }
}

/// Complete gate evaluation snapshot for one session hosted on a shared Harness process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionReclaimSnapshot {
    pub thread_id: String,
    pub thread_title: String,
    /// Native Harness session identifier (e.g. Codex `thread.id`, Pi JSONL session ID).
    pub native_session_id: Option<String>,
    /// True iff the native resume credential is confirmed persisted on disk (SQLite).
    pub resume_credential_persisted: bool,
    /// Active turn is currently executing on this session.
    pub has_active_turn: bool,
    /// Context compaction is currently running on this session.
    pub is_compacting: bool,
    /// A turn cancellation/interrupt has been requested and has not yet finished settling.
    pub is_interrupting: bool,
    /// Number of unresolved inline approvals or structured questions persisted on this session.
    pub pending_interactions: usize,
    /// Number of unanswered bidirectional server requests associated with this session.
    pub pending_server_requests: usize,
    /// Background/detached task status (must be explicitly `Known(0)`).
    pub background_tasks: BackgroundTasksState,
    /// Optional detailed reason describing active/unknown background state (e.g. agy tasks/subagents/wake/native status).
    #[serde(default)]
    pub background_detail: Option<String>,
    /// Number of queued outgoing prompts waiting to be sent for this session.
    pub queued_messages: usize,
    /// Number of unconfirmed steer/guidance instructions pending for this session.
    pub pending_steers: usize,
}

impl SessionReclaimSnapshot {
    /// Convenience constructor for a cleanly persisted, completely idle session.
    pub fn idle_persisted(
        thread_id: impl Into<String>,
        thread_title: impl Into<String>,
        native_session_id: impl Into<String>,
    ) -> Self {
        Self {
            thread_id: thread_id.into(),
            thread_title: thread_title.into(),
            native_session_id: Some(native_session_id.into()),
            resume_credential_persisted: true,
            has_active_turn: false,
            is_compacting: false,
            is_interrupting: false,
            pending_interactions: 0,
            pending_server_requests: 0,
            background_tasks: BackgroundTasksState::Known(0),
            background_detail: None,
            queued_messages: 0,
            pending_steers: 0,
        }
    }
}

/// Specific hard gate that blocked an idle process reclaim attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReclaimBlockerKind {
    /// Gate 1: `native_session_id` recovery credential is missing or not persisted to SQLite.
    MissingResumeCredential,
    /// Gate 2a: an active turn is still running.
    ActiveTurn,
    /// Gate 2b: context compaction is still running.
    CompactionInProgress,
    /// Gate 2c: a turn cancellation/interrupt has not yet finished settling.
    InterruptSettling,
    /// Gate 3a: unresolved approval or structured question cards remain open.
    PendingInteractions,
    /// Gate 3b: unanswered bidirectional server requests remain open.
    PendingServerRequests,
    /// Gate 4a: one or more background/detached tasks are still running.
    ActiveBackgroundTasks,
    /// Gate 4b: background task count is unknown (keep-alive by default).
    UnknownBackgroundTasks,
    /// Gate 5a: outgoing prompt queue is non-empty.
    QueuedMessages,
    /// Gate 5b: unconfirmed steer/guidance messages remain pending.
    PendingSteer,
}

/// Human-readable & structured reason describing why a specific session blocked reclaim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimBlocker {
    pub thread_id: String,
    pub thread_title: String,
    pub kind: ReclaimBlockerKind,
    pub detail: String,
}

/// Outcome of evaluating the five shared-process reclaim safety gates across all hosted sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReclaimDecision {
    /// Every hosted session satisfies all 5 gates; the managed process tree may be reclaimed.
    Allowed,
    /// At least one hosted session violated a safety gate; never force-kill.
    Blocked(Vec<ReclaimBlocker>),
}

impl ReclaimDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    pub fn blockers(&self) -> &[ReclaimBlocker] {
        match self {
            Self::Allowed => &[],
            Self::Blocked(list) => list.as_slice(),
        }
    }
}

/// Evaluates all 5 idle-reclaim safety gates across every session hosted on a shared process:
///
/// 1. `native_session_id` recovery credential is present and persisted to SQLite;
/// 2. No active turn, no in-progress compaction, and no unfinished interrupt/cancellation;
/// 3. Zero pending interactions and zero unanswered server requests;
/// 4. Background task count is explicitly known to be zero (`BackgroundTasksState::Known(0)`);
/// 5. Outgoing message queue and pending steers are both empty.
///
/// If any single session fails any gate, returns [`ReclaimDecision::Blocked`] with every
/// blocking reason collected and never permits force-killing the shared process.
pub fn evaluate_shared_process_reclaim(sessions: &[SessionReclaimSnapshot]) -> ReclaimDecision {
    let mut blockers = Vec::new();

    for session in sessions {
        let title = if session.thread_title.trim().is_empty() {
            session.thread_id.clone()
        } else {
            session.thread_title.clone()
        };

        // Gate 1: persisted native resume credential
        let has_valid_native_id = session
            .native_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());
        if !session.resume_credential_persisted || !has_valid_native_id {
            blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title.clone(),
                kind: ReclaimBlockerKind::MissingResumeCredential,
                detail: "原生会话恢复凭证尚未落盘 SQLite".to_string(),
            });
        }

        // Gate 2: active turn / compaction / interrupt settling
        if session.has_active_turn {
            blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title.clone(),
                kind: ReclaimBlockerKind::ActiveTurn,
                detail: "存在运行中的回合".to_string(),
            });
        }
        if session.is_compacting {
            blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title.clone(),
                kind: ReclaimBlockerKind::CompactionInProgress,
                detail: "上下文压缩尚未结束".to_string(),
            });
        }
        if session.is_interrupting {
            blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title.clone(),
                kind: ReclaimBlockerKind::InterruptSettling,
                detail: "回合取消尚未完成收尾".to_string(),
            });
        }

        // Gate 3: pending approvals/questions & bidirectional server requests
        if session.pending_interactions > 0 {
            blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title.clone(),
                kind: ReclaimBlockerKind::PendingInteractions,
                detail: format!("仍有 {} 项待处理审批/提问", session.pending_interactions),
            });
        }
        if session.pending_server_requests > 0 {
            blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title.clone(),
                kind: ReclaimBlockerKind::PendingServerRequests,
                detail: format!("仍有 {} 项未响应服务端请求", session.pending_server_requests),
            });
        }

        // Gate 4: background tasks explicitly known to be zero
        match session.background_tasks {
            BackgroundTasksState::Known(0) => {}
            BackgroundTasksState::Known(count) => blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title.clone(),
                kind: ReclaimBlockerKind::ActiveBackgroundTasks,
                detail: session
                    .background_detail
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("仍有 {count} 个运行中后台任务")),
            }),
            BackgroundTasksState::Unknown => blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title.clone(),
                kind: ReclaimBlockerKind::UnknownBackgroundTasks,
                detail: session
                    .background_detail
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "后台任务数量未知，按保活规则禁止回收".to_string()),
            }),
        }

        // Gate 5: message send queue and unconfirmed steers both empty
        if session.queued_messages > 0 {
            blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title.clone(),
                kind: ReclaimBlockerKind::QueuedMessages,
                detail: format!("发送队列仍有 {} 条待发消息", session.queued_messages),
            });
        }
        if session.pending_steers > 0 {
            blockers.push(ReclaimBlocker {
                thread_id: session.thread_id.clone(),
                thread_title: title,
                kind: ReclaimBlockerKind::PendingSteer,
                detail: format!("仍有 {} 条待确认引导消息", session.pending_steers),
            });
        }
    }

    if blockers.is_empty() {
        ReclaimDecision::Allowed
    } else {
        ReclaimDecision::Blocked(blockers)
    }
}

/// Formats a compact single-line summary for the right panel when reclaim is blocked.
pub fn format_reclaim_blockers_summary(blockers: &[ReclaimBlocker]) -> String {
    if blockers.is_empty() {
        return String::new();
    }
    if blockers.len() == 1 {
        let b = &blockers[0];
        return format!("门禁拦截：{}（{}）", b.detail, b.thread_title);
    }
    format!(
        "门禁拦截 {} 项：{}（{}）等",
        blockers.len(),
        blockers[0].detail,
        blockers[0].thread_title
    )
}
