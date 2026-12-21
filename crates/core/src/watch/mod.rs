//! Persistent Watch engine & SQLite v5 state machine (`M5-01`, `M5-02`, `M5-03`).
//!
//! Enforces:
//! - Watch terminal settlement only on delegation/turn terminal completion (`Succeeded`/`Failed`/`Cancelled`);
//!   pending interactive approvals/questions (`needsInput`) NEVER consume a watch.
//! - For agy child threads, terminal settlement reuses Gate-4 ([`evaluate_agy_background_gate`]):
//!   foreground turn ended AND detached background tasks == 0 AND running subagents == 0
//!   AND wake observation window finished AND native status confirmed [`AgyNativeStatus::Idle`].
//! - Coalesced parent wake delivery: multiple `PendingDelivery` watches for a busy parent are
//!   claimed atomically and formatted into a single concise `SubmitOrigin::WatchWake` message
//!   containing canonical `thread://` URIs and outcomes only (never inlining full transcripts).
//! - Native-acceptance-driven `Delivered` transition: requires validated [`NativeAcceptanceEvidence`].
//!   Explicit pre-dispatch failures revert `Delivering -> PendingDelivery` for retry; unknown
//!   acceptance mid-dispatch/disconnect marks `Undeliverable` and NEVER blindly re-sends.
//! - Crash/restart reconciliation (`reconcile_watches_on_startup`): `Delivering` -> `Undeliverable`,
//!   expired `Armed` -> `TimedOut`, already-terminal `Armed` -> `PendingDelivery`, interrupted
//!   running `Armed` -> `Cancelled` (`Interrupted`), existing `PendingDelivery` queued for drain.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::delegation::{DelegationPhase, NativeAcceptanceEvidence};
use crate::harness::agy_background::{AgyNativeStatus, evaluate_agy_background_gate};
use crate::lifecycle::BackgroundTasksState;
use crate::model::{
    HarnessKind, WORKBENCH_CHILD_STALL_CHECK_PREFIX, sanitize_reference_short_label,
};
use crate::store::WorkbenchDb;

/// A silent foreground turn first enters observation.
pub const DEFAULT_CHILD_STALL_CHECK_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_STALL_OBSERVATION_WINDOW: Duration = Duration::from_secs(30);
pub(crate) const WATCHDOG_STOP_PREFIX: &str = "看门狗经 ";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WatchdogJudgeConfig {
    pub harness: HarnessKind,
    pub model_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct WatchdogConfig {
    pub timeout_secs: Option<u64>,
    pub observation_secs: u64,
    pub judge: Option<WatchdogJudgeConfig>,
    pub auto_wake_parent: bool,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            timeout_secs: Some(DEFAULT_CHILD_STALL_CHECK_TIMEOUT.as_secs()),
            observation_secs: DEFAULT_STALL_OBSERVATION_WINDOW.as_secs(),
            judge: None,
            auto_wake_parent: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum WatchdogEntryPhase {
    Observing { remaining_secs: u64 },
    Judging,
    Terminated,
    ParentWakeAttempted,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WatchdogAlertEntry {
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
    pub title: String,
    pub is_parent: bool,
    pub stalled_secs: u64,
    pub phase: WatchdogEntryPhase,
    pub detail: String,
}

/// Default Watch observation TTL (`29` minutes in milliseconds), retained for remote watch
/// subscriber heartbeats and legacy callers. Local `delegation_watches` registered without an
/// explicit timeout are lifecycle-bound ([`LIFECYCLE_BOUND_WATCH_EXPIRES_AT_MS`]).
pub const DEFAULT_WATCH_TIMEOUT_MS: i64 = 29 * 60 * 1_000;
/// Sentinel `expires_at_ms` for lifecycle-bound watches registered without an explicit
/// `--watch-timeout-ms`: the watch stays armed as long as the target child thread is active,
/// and settles only when the child reaches a terminal state, is cancelled, or fails crash
/// reconciliation (`WO-032`).
pub const LIFECYCLE_BOUND_WATCH_EXPIRES_AT_MS: i64 = i64::MAX;
/// Minimum configurable Watch TTL (`100` ms, enabling deterministic short-timeout tests).
pub const MIN_WATCH_TIMEOUT_MS: i64 = 100;
/// Maximum configurable Watch TTL (`24` hours).
pub const MAX_WATCH_TIMEOUT_MS: i64 = 24 * 60 * 60 * 1_000;
/// Maximum UTF-8 characters retained for brief failure/cancel reasons embedded in wake notices.
const MAX_WAKE_REASON_CHARS: usize = 160;
/// Maximum consecutive pre-dispatch delivery failures before a watch trips the circuit breaker
/// and transitions permanently to [`WatchState::Undeliverable`].
pub const MAX_WATCH_DELIVERY_FAILURES: u32 = 3;
/// Exponential backoff schedule (in milliseconds) after consecutive delivery failures:
/// failure #1 -> 2s, failure #2 -> 8s, failure #3+ -> 30s.
pub const WATCH_DELIVERY_RETRY_BACKOFF_MS: [i64; 3] = [2_000, 8_000, 30_000];
/// Prefix in SQLite `app_preferences` storing per-watch delivery retry backoff & wake dedup state.
const PREF_WATCH_DELIVERY_RETRY_PREFIX: &str = "watch_delivery_retry:";

/// Persistent delivery retry state stored in SQLite `app_preferences` keyed by
/// `watch_delivery_retry:<watch_id>`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WatchDeliveryRetryState {
    pub failure_count: u32,
    pub next_retry_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_posted_wake_digest: Option<String>,
}

/// Result returned by [`record_watch_delivery_failure`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WatchDeliveryFailureReport {
    /// Watches reverted back to `PendingDelivery` with an exponential backoff deadline.
    pub reverted_pending: Vec<WatchRecord>,
    /// Watches that reached [`MAX_WATCH_DELIVERY_FAILURES`] and tripped to terminal `Undeliverable`.
    pub tripped_undeliverable: Vec<WatchRecord>,
}

/// Computes the backoff delay (in milliseconds) after the `failure_count`-th consecutive delivery
/// failure (`1`-indexed: failure 1 -> 2s, failure 2 -> 8s, failure 3+ -> 30s).
pub fn watch_delivery_retry_backoff_ms(failure_count: u32) -> i64 {
    let idx = failure_count
        .saturating_sub(1)
        .min((WATCH_DELIVERY_RETRY_BACKOFF_MS.len() - 1) as u32) as usize;
    WATCH_DELIVERY_RETRY_BACKOFF_MS[idx]
}

/// Lifecycle state persisted in `delegation_watches.state` (Schema v5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchState {
    Armed,
    PendingDelivery,
    Delivering,
    Delivered,
    TimedOut,
    Cancelled,
    Undeliverable,
}

impl WatchState {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Armed => "armed",
            Self::PendingDelivery => "pending_delivery",
            Self::Delivering => "delivering",
            Self::Delivered => "delivered",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Undeliverable => "undeliverable",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "armed" => Some(Self::Armed),
            "pending_delivery" => Some(Self::PendingDelivery),
            "delivering" => Some(Self::Delivering),
            "delivered" => Some(Self::Delivered),
            "timed_out" => Some(Self::TimedOut),
            "cancelled" => Some(Self::Cancelled),
            "undeliverable" => Some(Self::Undeliverable),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Delivered | Self::TimedOut | Self::Cancelled | Self::Undeliverable
        )
    }

    pub const fn is_undelivered(self) -> bool {
        matches!(self, Self::Armed | Self::PendingDelivery | Self::Delivering)
    }

    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Armed,
                Self::PendingDelivery | Self::TimedOut | Self::Cancelled
            ) | (
                Self::PendingDelivery,
                Self::Delivering | Self::Cancelled | Self::Undeliverable
            ) | (
                Self::Delivering,
                Self::Delivered | Self::PendingDelivery | Self::Undeliverable
            )
        )
    }
}

/// Terminal outcome recorded when a watched thread settles or a watch terminates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchTerminalOutcome {
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
    TimedOut,
}

impl WatchTerminalOutcome {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "interrupted" => Some(Self::Interrupted),
            "timed_out" => Some(Self::TimedOut),
            _ => None,
        }
    }

    pub const fn from_delegation_phase(phase: DelegationPhase) -> Option<Self> {
        match phase {
            DelegationPhase::Succeeded => Some(Self::Succeeded),
            DelegationPhase::Failed => Some(Self::Failed),
            DelegationPhase::Cancelled => Some(Self::Cancelled),
            DelegationPhase::Registered
            | DelegationPhase::Dispatching
            | DelegationPhase::Accepted
            | DelegationPhase::UnknownDispatch => None,
        }
    }
}

/// Persisted row from SQLite `delegation_watches` (Schema v5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchRecord {
    pub id: String,
    pub delegation_request_id: Option<String>,
    pub target_thread_id: String,
    pub target_host_id: Option<String>,
    pub notify_thread_id: String,
    pub state: WatchState,
    pub terminal_outcome: Option<WatchTerminalOutcome>,
    pub result_cursor_seq: Option<i64>,
    pub failure_reason: Option<String>,
    pub delivery_acceptance: Option<NativeAcceptanceEvidence>,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
    pub updated_at_ms: i64,
    pub delivered_at_ms: Option<i64>,
}

impl WatchRecord {
    /// Canonical thread URI (`thread://<id>` or `thread://<host_id>/<id>`).
    pub fn canonical_target_uri(&self) -> String {
        match self
            .target_host_id
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
        {
            Some(host) => format!("thread://{host}/{}", self.target_thread_id),
            None => format!("thread://{}", self.target_thread_id),
        }
    }
}

/// Request payload for creating/registering a durable watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterWatchRequest {
    pub delegation_request_id: Option<String>,
    pub target_thread_id: String,
    pub target_host_id: Option<String>,
    pub notify_thread_id: String,
    pub timeout_ms: Option<i64>,
}

/// Outcome returned by [`register_watch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegisterWatchOutcome {
    /// A brand-new watch row was persisted (`Armed`, or immediately `PendingDelivery` if the
    /// target was already terminal at registration time).
    Created(WatchRecord),
    /// An active `Armed` watch already exists for `(target_thread_id, notify_thread_id)`.
    Existing(WatchRecord),
}

impl RegisterWatchOutcome {
    pub fn record(&self) -> &WatchRecord {
        match self {
            Self::Created(r) | Self::Existing(r) => r,
        }
    }

    pub const fn is_existing(&self) -> bool {
        matches!(self, Self::Existing(_))
    }
}

/// Filter criteria for querying `delegation_watches`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchListFilter {
    pub target_thread_id: Option<String>,
    pub notify_thread_id: Option<String>,
    pub delegation_request_id: Option<String>,
    pub state: Option<WatchState>,
    #[serde(default)]
    pub include_terminal: bool,
    pub limit: Option<usize>,
}

/// Immediate terminal snapshot passed to [`register_watch`] when the target thread is already settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitialTerminalSnapshot {
    pub outcome: WatchTerminalOutcome,
    pub result_cursor_seq: Option<i64>,
    pub failure_reason: Option<String>,
}

/// Summary returned by [`reconcile_watches_on_startup`] on `CoreRuntime` boot (`M5-03`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchStartupReconciliation {
    /// Previously `Delivering` watches whose acceptance was unknown across crash -> `Undeliverable`.
    pub delivering_marked_undeliverable: Vec<WatchRecord>,
    /// `Armed` watches whose target already had a committed terminal outcome -> `PendingDelivery`.
    pub armed_promoted_pending: Vec<WatchRecord>,
    /// `Armed` watches whose target was running when the runtime crashed -> `Cancelled` (`Interrupted`).
    pub armed_interrupted_cancelled: Vec<WatchRecord>,
    /// `Armed` watches that passed `expires_at_ms` -> `TimedOut`.
    pub armed_timed_out: Vec<WatchRecord>,
    /// Distinct parent `notify_thread_id`s currently holding `PendingDelivery` watches ready to drain.
    pub pending_notify_thread_ids: Vec<String>,
}

/// Typed errors returned by the Watch state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchError {
    InvalidInput(String),
    NotFound(String),
    InvalidTransition {
        watch_id: String,
        from: WatchState,
        to: WatchState,
        reason: String,
    },
    InvalidAcceptanceEvidence(String),
    Storage(String),
}

impl WatchError {
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::InvalidInput(_) | Self::InvalidAcceptanceEvidence(_) => 400,
            Self::NotFound(_) => 404,
            Self::InvalidTransition { .. } => 409,
            Self::Storage(_) => 500,
        }
    }
}

impl fmt::Display for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid watch input: {msg}"),
            Self::NotFound(id) => write!(f, "watch '{id}' not found"),
            Self::InvalidTransition {
                watch_id,
                from,
                to,
                reason,
            } => write!(
                f,
                "invalid watch transition for '{watch_id}': {} -> {} ({reason})",
                from.code(),
                to.code()
            ),
            Self::InvalidAcceptanceEvidence(msg) => {
                write!(f, "invalid watch delivery acceptance evidence: {msg}")
            }
            Self::Storage(msg) => write!(f, "watch storage error: {msg}"),
        }
    }
}

impl std::error::Error for WatchError {}

impl From<rusqlite::Error> for WatchError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Storage(value.to_string())
    }
}

impl From<serde_json::Error> for WatchError {
    fn from(value: serde_json::Error) -> Self {
        Self::Storage(format!("json error: {value}"))
    }
}

/// Live settlement readiness context for a watched target thread (`M5-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSettlementContext {
    pub harness: HarnessKind,
    pub has_pending_interactions: bool,
    pub has_active_foreground_turn: bool,
    pub agy_detached_tasks: usize,
    pub agy_running_subagents: usize,
    pub agy_wake_observing: bool,
    pub agy_native_status: AgyNativeStatus,
}

/// Authoritative terminal-settlement guard (`M5-01`):
/// - `needsInput` (`has_pending_interactions`) NEVER settles a watch.
/// - Active foreground turns NEVER settle a watch.
/// - For agy, reuses [`evaluate_agy_background_gate`] (Gate-4): requires detached tasks == 0,
///   running subagents == 0, wake observation window finished, AND confirmed [`AgyNativeStatus::Idle`].
/// - For Codex / Pi, settles as soon as no foreground turn or pending interaction remains.
pub fn can_settle_watch_for_target(ctx: &TargetSettlementContext) -> bool {
    if ctx.has_pending_interactions || ctx.has_active_foreground_turn {
        return false;
    }
    if ctx.harness == HarnessKind::Agy {
        let (gate_state, _) = evaluate_agy_background_gate(
            ctx.agy_detached_tasks,
            ctx.agy_running_subagents,
            ctx.agy_wake_observing,
            ctx.agy_native_status,
        );
        return gate_state == BackgroundTasksState::Known(0);
    }
    true
}

/// Formats one or more settled watches for the same parent thread into a single concise
/// `SubmitOrigin::WatchWake` notification (`M5-02` / `V3-05`).
///
/// Strictly includes only canonical `thread://` URIs, short sanitized titles, terminal outcomes,
/// settled `result_cursor_seq` cursors (`item_seq`), and brief reasons — NEVER inlines child
/// transcripts.
pub fn format_watch_wake_message(items: &[(WatchRecord, Option<String>)]) -> String {
    let watchdog_only = !items.is_empty()
        && items.iter().all(|(watch, _)| {
            watch.terminal_outcome == Some(WatchTerminalOutcome::Cancelled)
                && watch
                    .failure_reason
                    .as_deref()
                    .is_some_and(|s| s.starts_with(WATCHDOG_STOP_PREFIX))
        });
    let mut out = if watchdog_only {
        String::from("[workbench thread watch] 子会话终止通知\n")
    } else {
        String::from(
            "[workbench thread watch] Watched child thread(s) reached terminal state. Read each thread's result via `thread_read` (pass `at_seq`/`cursor_seq` to pin the settled `result_cursor_seq`) or `workbench-cli thread read --thread-id <uri> --view result --at-seq <seq>` before continuing:\n",
        )
    };
    for (watch, title_opt) in items {
        let raw_label = title_opt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(watch.target_thread_id.as_str());
        let label = sanitize_reference_short_label(raw_label);
        let uri = watch.canonical_target_uri();
        let outcome = watch
            .terminal_outcome
            .map(WatchTerminalOutcome::code)
            .unwrap_or("completed");
        out.push_str(&format!("- [{label}]({uri}): {outcome}"));
        if let Some(cursor_seq) = watch.result_cursor_seq {
            out.push_str(&format!(" (result_cursor_seq={cursor_seq})"));
        }
        if let Some(reason) = watch
            .failure_reason
            .as_deref()
            .map(sanitize_brief_reason)
            .filter(|s| !s.is_empty())
        {
            out.push_str(&format!(". {reason}"));
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// Formats a single non-preemptive parent inspection prompt when a running non-listening child
/// session has had no observable activity beyond the configured stall threshold (`WO-028`).
pub fn format_child_stall_check_message(
    child_thread_id: &str,
    child_title: Option<&str>,
    stalled_secs: u64,
) -> String {
    let raw_label = child_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(child_thread_id);
    let label = sanitize_reference_short_label(raw_label);
    format!(
        "{WORKBENCH_CHILD_STALL_CHECK_PREFIX} 子会话 [{label}](thread://{child_thread_id}) 已超过 {stalled_secs}s 无任何动作（非监听态），请通过 thread_read 检查其最新状态与进程，判断是否卡死并处理。"
    )
}

/// Formats one or more stalled child sessions queued for the same parent into a single concise
/// non-preemptive inspection prompt (`WO-028`).
pub fn format_child_stall_check_batch_message(items: &[(String, Option<String>, u64)]) -> String {
    if let [(child_id, child_title, stalled_secs)] = items {
        return format_child_stall_check_message(child_id, child_title.as_deref(), *stalled_secs);
    }
    let mut out = format!(
        "{WORKBENCH_CHILD_STALL_CHECK_PREFIX} 以下子会话已长时间无任何动作（非监听态），请通过 thread_read 检查各自最新状态与进程，判断是否卡死并处理：\n"
    );
    for (child_id, child_title, stalled_secs) in items {
        let raw_label = child_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(child_id.as_str());
        let label = sanitize_reference_short_label(raw_label);
        out.push_str(&format!(
            "- [{label}](thread://{child_id}) 已超过 {stalled_secs}s 无任何动作\n"
        ));
    }
    out.trim_end().to_string()
}

fn sanitize_brief_reason(raw: &str) -> String {
    let single_line: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = single_line.chars();
    let truncated: String = chars.by_ref().take(MAX_WAKE_REASON_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

/// Validates and clamps an optional explicit watch timeout in milliseconds.
///
/// Returns `Ok(None)` when `raw` is `None` (indicating a lifecycle-bound watch with no
/// wall-clock expiry, `WO-032`), or `Ok(Some(clamped_ms))` when an explicit timeout is given.
pub fn normalize_watch_timeout_ms(raw: Option<i64>) -> Result<Option<i64>, WatchError> {
    let Some(ms) = raw else {
        return Ok(None);
    };
    if ms < MIN_WATCH_TIMEOUT_MS {
        return Err(WatchError::InvalidInput(format!(
            "watch timeout_ms must be >= {MIN_WATCH_TIMEOUT_MS} (got {ms})"
        )));
    }
    Ok(Some(ms.min(MAX_WATCH_TIMEOUT_MS)))
}

/// Atomically registers a durable watch in `delegation_watches`.
///
/// - When `initial_terminal` is `None`, deduplicates against an existing `Armed` watch for the
///   same `(target_thread_id, notify_thread_id)` pair; prior `PendingDelivery` watches are left
///   untouched so a new turn can be watched without dropping the previous notification.
/// - When `initial_terminal` is `Some(...)`, atomically inserts the watch directly in
///   `PendingDelivery` with `terminal_outcome` and `result_cursor_seq`.
pub fn register_watch(
    db: &mut WorkbenchDb,
    req: &RegisterWatchRequest,
    initial_terminal: Option<&InitialTerminalSnapshot>,
    now_ms: i64,
) -> Result<RegisterWatchOutcome, WatchError> {
    let target_thread_id = req.target_thread_id.trim();
    let notify_thread_id = req.notify_thread_id.trim();
    if target_thread_id.is_empty() {
        return Err(WatchError::InvalidInput(
            "target_thread_id must not be empty".into(),
        ));
    }
    if notify_thread_id.is_empty() {
        return Err(WatchError::InvalidInput(
            "notify_thread_id must not be empty".into(),
        ));
    }
    if target_thread_id == notify_thread_id {
        return Err(WatchError::InvalidInput(
            "target_thread_id and notify_thread_id must be distinct threads".into(),
        ));
    }

    let expires_at_ms = match normalize_watch_timeout_ms(req.timeout_ms)? {
        Some(timeout_ms) => now_ms.saturating_add(timeout_ms),
        None => LIFECYCLE_BOUND_WATCH_EXPIRES_AT_MS,
    };
    let delegation_request_id = normalize_optional(req.delegation_request_id.as_deref());
    let target_host_id = normalize_optional(req.target_host_id.as_deref());

    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;

    if initial_terminal.is_none()
        && let Some(existing) = query_armed_pair_in_tx(&tx, target_thread_id, notify_thread_id)?
    {
        tx.commit()?;
        return Ok(RegisterWatchOutcome::Existing(existing));
    }

    let id = WorkbenchDb::next_id("watch", now_ms);
    let (state, terminal_outcome, result_cursor_seq, failure_reason) = match initial_terminal {
        Some(snap) => (
            WatchState::PendingDelivery,
            Some(snap.outcome),
            snap.result_cursor_seq,
            normalize_optional(snap.failure_reason.as_deref()),
        ),
        None => (WatchState::Armed, None, None, None),
    };

    tx.execute(
        "INSERT INTO delegation_watches (
            id, delegation_request_id, target_thread_id, target_host_id, notify_thread_id,
            state, terminal_outcome, result_cursor_seq, failure_reason, delivery_acceptance_json,
            created_at_ms, expires_at_ms, updated_at_ms, delivered_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, ?7, ?8, ?9, NULL,
            ?10, ?11, ?10, NULL
         )",
        params![
            id,
            delegation_request_id,
            target_thread_id,
            target_host_id,
            notify_thread_id,
            state.code(),
            terminal_outcome.map(WatchTerminalOutcome::code),
            result_cursor_seq,
            failure_reason,
            now_ms,
            expires_at_ms,
        ],
    )?;

    append_watch_journal_in_tx(
        &tx,
        Some(notify_thread_id),
        "watch.registered",
        serde_json::json!({
            "watch_id": id,
            "target_thread_id": target_thread_id,
            "notify_thread_id": notify_thread_id,
            "delegation_request_id": delegation_request_id,
            "state": state.code(),
            "terminal_outcome": terminal_outcome.map(WatchTerminalOutcome::code),
            "result_cursor_seq": result_cursor_seq,
            "expires_at_ms": expires_at_ms,
        }),
        now_ms,
    )?;

    let created = query_by_id_in_tx(&tx, &id)?
        .ok_or_else(|| WatchError::Storage(format!("inserted watch '{id}' missing")))?;
    tx.commit()?;
    Ok(RegisterWatchOutcome::Created(created))
}

/// Fetches a watch record by primary `id`.
pub fn get_watch(db: &WorkbenchDb, watch_id: &str) -> Result<Option<WatchRecord>, WatchError> {
    query_by_id(db.conn(), watch_id.trim())
}

/// Lists watches matching `filter`, ordered chronologically by `created_at_ms ASC, id ASC`.
pub fn list_watches(
    db: &WorkbenchDb,
    filter: &WatchListFilter,
) -> Result<Vec<WatchRecord>, WatchError> {
    let limit = filter.limit.unwrap_or(100).max(1) as i64;
    let target = normalize_optional(filter.target_thread_id.as_deref());
    let notify = normalize_optional(filter.notify_thread_id.as_deref());
    let delegation = normalize_optional(filter.delegation_request_id.as_deref());
    let state = filter.state.map(WatchState::code);
    let only_undelivered = i64::from(!filter.include_terminal && state.is_none());

    let mut stmt = db.conn().prepare(
        "SELECT
            id, delegation_request_id, target_thread_id, target_host_id, notify_thread_id,
            state, terminal_outcome, result_cursor_seq, failure_reason, delivery_acceptance_json,
            created_at_ms, expires_at_ms, updated_at_ms, delivered_at_ms
         FROM delegation_watches
         WHERE (?1 IS NULL OR target_thread_id = ?1)
           AND (?2 IS NULL OR notify_thread_id = ?2)
           AND (?3 IS NULL OR delegation_request_id = ?3)
           AND (?4 IS NULL OR state = ?4)
           AND (?5 = 0 OR state IN ('armed', 'pending_delivery', 'delivering'))
         ORDER BY created_at_ms ASC, id ASC
         LIMIT ?6",
    )?;
    let rows = stmt.query_map(
        params![target, notify, delegation, state, only_undelivered, limit],
        parse_watch_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Returns `true` when at least one `Armed` or `PendingDelivery` watch exists in SQLite.
pub fn has_active_or_pending_watches(db: &WorkbenchDb) -> bool {
    db.conn()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM delegation_watches WHERE state IN ('armed', 'pending_delivery'))",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        != 0
}

/// Returns `true` when `target_thread_id` currently has at least one `Armed` watch.
pub fn has_armed_watch_for_target(db: &WorkbenchDb, target_thread_id: &str) -> bool {
    db.conn()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM delegation_watches WHERE target_thread_id = ?1 AND state = 'armed')",
            params![target_thread_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        != 0
}

/// Counts `Armed` or `PendingDelivery` watches waiting to notify `notify_thread_id`.
///
/// Uses `idx_delegation_watches_notify_state` so idle-reclaim checks stay O(log N) and never
/// reclaim a parent session that is actively waiting on child delegations.
pub fn count_active_watches_for_notify_thread(db: &WorkbenchDb, notify_thread_id: &str) -> usize {
    db.conn()
        .query_row(
            "SELECT COUNT(*) FROM delegation_watches
             WHERE notify_thread_id = ?1 AND state IN ('armed', 'pending_delivery')",
            params![notify_thread_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        .max(0) as usize
}

/// Counts `Armed`, `PendingDelivery`, or `Delivering` watches waiting to notify `notify_thread_id`
/// (indicating that `notify_thread_id` is currently listening for its own sub-session, `WO-028`).
pub fn count_undelivered_watches_for_notify_thread(
    db: &WorkbenchDb,
    notify_thread_id: &str,
) -> usize {
    db.conn()
        .query_row(
            "SELECT COUNT(*) FROM delegation_watches
             WHERE notify_thread_id = ?1 AND state IN ('armed', 'pending_delivery', 'delivering')",
            params![notify_thread_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        .max(0) as usize
}

/// Lists distinct local `notify_thread_id` values currently holding an `Armed` watch on
/// `target_thread_id` (`WO-028`).
pub fn list_armed_watch_notify_thread_ids_for_target(
    db: &WorkbenchDb,
    target_thread_id: &str,
) -> Vec<String> {
    let Ok(mut stmt) = db.conn().prepare(
        "SELECT DISTINCT notify_thread_id
         FROM delegation_watches
         WHERE target_thread_id = ?1
           AND (target_host_id IS NULL OR TRIM(target_host_id) = '' OR LOWER(TRIM(target_host_id)) = 'local')
           AND state = 'armed'
         ORDER BY notify_thread_id ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![target_thread_id], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

/// Lists distinct `notify_thread_id` values that currently have `PendingDelivery` watches.
pub fn list_pending_notify_thread_ids(db: &WorkbenchDb) -> Result<Vec<String>, WatchError> {
    let mut stmt = db.conn().prepare(
        "SELECT DISTINCT notify_thread_id
         FROM delegation_watches
         WHERE state = 'pending_delivery'
         ORDER BY notify_thread_id ASC",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Lists distinct `notify_thread_id` values that currently have at least one `PendingDelivery`
/// watch whose delivery retry backoff window has elapsed (`next_retry_at_ms <= now_ms`).
pub fn list_ready_pending_notify_thread_ids(
    db: &WorkbenchDb,
    now_ms: i64,
) -> Result<Vec<String>, WatchError> {
    let mut stmt = db.conn().prepare(
        "SELECT id, notify_thread_id
         FROM delegation_watches
         WHERE state = 'pending_delivery'
         ORDER BY notify_thread_id ASC, created_at_ms ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut ready_parents = BTreeSet::new();
    for row in rows {
        let (watch_id, notify_thread_id) = row?;
        let in_backoff = load_retry_state_conn(db.conn(), &watch_id)?
            .is_some_and(|st| st.next_retry_at_ms > now_ms);
        if !in_backoff {
            ready_parents.insert(notify_thread_id);
        }
    }
    Ok(ready_parents.into_iter().collect())
}

/// Reads the persisted delivery retry state for `watch_id`, if any.
pub fn get_watch_delivery_retry_state(
    db: &WorkbenchDb,
    watch_id: &str,
) -> Result<Option<WatchDeliveryRetryState>, WatchError> {
    load_retry_state_conn(db.conn(), watch_id.trim())
}

/// Atomically transitions all `Armed` watches observing `target_thread_id` to `PendingDelivery`,
/// persisting `terminal_outcome`, `result_cursor_seq`, and optional `failure_reason`.
pub fn settle_armed_watches_for_target(
    db: &mut WorkbenchDb,
    target_thread_id: &str,
    outcome: WatchTerminalOutcome,
    result_cursor_seq: Option<i64>,
    failure_reason: Option<&str>,
    now_ms: i64,
) -> Result<Vec<WatchRecord>, WatchError> {
    let normalized_reason = normalize_optional(failure_reason);
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = select_ids_by_target_and_states_in_tx(&tx, target_thread_id, &["armed"])?;
    if ids.is_empty() {
        tx.commit()?;
        return Ok(Vec::new());
    }

    let mut settled = Vec::with_capacity(ids.len());
    for id in ids {
        tx.execute(
            "UPDATE delegation_watches
             SET state = 'pending_delivery',
                 terminal_outcome = ?1,
                 result_cursor_seq = COALESCE(?2, result_cursor_seq),
                 failure_reason = COALESCE(?3, failure_reason),
                 updated_at_ms = ?4
             WHERE id = ?5 AND state = 'armed'",
            params![
                outcome.code(),
                result_cursor_seq,
                normalized_reason,
                now_ms,
                id,
            ],
        )?;
        if let Some(rec) = query_by_id_in_tx(&tx, &id)? {
            append_watch_journal_in_tx(
                &tx,
                Some(&rec.notify_thread_id),
                "watch.settled_pending_delivery",
                serde_json::json!({
                    "watch_id": rec.id,
                    "target_thread_id": rec.target_thread_id,
                    "terminal_outcome": outcome.code(),
                    "result_cursor_seq": rec.result_cursor_seq,
                    "failure_reason": rec.failure_reason,
                }),
                now_ms,
            )?;
            settled.push(rec);
        }
    }
    tx.commit()?;
    Ok(settled)
}

/// Atomically transitions all `Armed` watches observing remote `(target_host_id, target_thread_id)`
/// to `PendingDelivery` when a cross-host `watch_terminal_callback` arrives (`M6-04`).
pub fn settle_armed_watches_for_remote_target(
    db: &mut WorkbenchDb,
    target_host_id: &str,
    target_thread_id: &str,
    outcome: WatchTerminalOutcome,
    result_cursor_seq: Option<i64>,
    failure_reason: Option<&str>,
    now_ms: i64,
) -> Result<Vec<WatchRecord>, WatchError> {
    let host = target_host_id.trim();
    let tid = target_thread_id.trim();
    let normalized_reason = normalize_optional(failure_reason);
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;

    let ids = {
        let mut stmt = tx.prepare(
            "SELECT id FROM delegation_watches
             WHERE target_host_id = ?1 AND target_thread_id = ?2 AND state = 'armed'
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![host, tid], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out
    };
    if ids.is_empty() {
        tx.commit()?;
        return Ok(Vec::new());
    }

    let mut settled = Vec::with_capacity(ids.len());
    for id in ids {
        tx.execute(
            "UPDATE delegation_watches
             SET state = 'pending_delivery',
                 terminal_outcome = ?1,
                 result_cursor_seq = COALESCE(?2, result_cursor_seq),
                 failure_reason = COALESCE(?3, failure_reason),
                 updated_at_ms = ?4
             WHERE id = ?5 AND state = 'armed'",
            params![
                outcome.code(),
                result_cursor_seq,
                normalized_reason,
                now_ms,
                id,
            ],
        )?;
        if let Some(rec) = query_by_id_in_tx(&tx, &id)? {
            append_watch_journal_in_tx(
                &tx,
                Some(&rec.notify_thread_id),
                "watch.remote_settled_pending_delivery",
                serde_json::json!({
                    "watch_id": rec.id,
                    "target_host_id": rec.target_host_id,
                    "target_thread_id": rec.target_thread_id,
                    "terminal_outcome": outcome.code(),
                    "result_cursor_seq": rec.result_cursor_seq,
                    "failure_reason": rec.failure_reason,
                }),
                now_ms,
            )?;
            settled.push(rec);
        }
    }
    tx.commit()?;
    Ok(settled)
}

/// Atomically claims all `PendingDelivery` watches for `notify_thread_id` by transitioning them
/// to `Delivering` so they can be coalesced into a single `SubmitOrigin::WatchWake` submission.
pub fn claim_pending_watches_for_parent(
    db: &mut WorkbenchDb,
    notify_thread_id: &str,
    now_ms: i64,
) -> Result<Vec<WatchRecord>, WatchError> {
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = {
        let mut stmt = tx.prepare(
            "SELECT id FROM delegation_watches
             WHERE notify_thread_id = ?1 AND state = 'pending_delivery'
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![notify_thread_id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };
    if ids.is_empty() {
        tx.commit()?;
        return Ok(Vec::new());
    }

    let mut claimed = Vec::with_capacity(ids.len());
    for id in ids {
        let in_backoff =
            load_retry_state_conn(&tx, &id)?.is_some_and(|st| st.next_retry_at_ms > now_ms);
        if in_backoff {
            continue;
        }
        let rows = tx.execute(
            "UPDATE delegation_watches
             SET state = 'delivering',
                 updated_at_ms = ?1
             WHERE id = ?2 AND state = 'pending_delivery'",
            params![now_ms, id],
        )?;
        if rows > 0
            && let Some(rec) = query_by_id_in_tx(&tx, &id)?
        {
            claimed.push(rec);
        }
    }
    tx.commit()?;
    Ok(claimed)
}

/// Atomically marks a claimed batch of `Delivering` watches as `Delivered` ONLY after validating
/// native Harness acceptance evidence (`M5-02`).
pub fn mark_watches_delivered(
    db: &mut WorkbenchDb,
    watch_ids: &[String],
    expected_harness: HarnessKind,
    acceptance: &NativeAcceptanceEvidence,
    now_ms: i64,
) -> Result<Vec<WatchRecord>, WatchError> {
    if watch_ids.is_empty() {
        return Ok(Vec::new());
    }
    acceptance
        .validate(expected_harness, None)
        .map_err(|err| WatchError::InvalidAcceptanceEvidence(err.to_string()))?;
    let acceptance_json = serde_json::to_string(acceptance)?;

    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut updated = Vec::with_capacity(watch_ids.len());
    for id in watch_ids {
        let existing = query_by_id_in_tx(&tx, id)?
            .ok_or_else(|| WatchError::NotFound(id.clone()))?;
        if !existing.state.can_transition_to(WatchState::Delivered) {
            return Err(WatchError::InvalidTransition {
                watch_id: existing.id,
                from: existing.state,
                to: WatchState::Delivered,
                reason: "only delivering watches can be marked delivered".into(),
            });
        }
        tx.execute(
            "UPDATE delegation_watches
             SET state = 'delivered',
                 delivery_acceptance_json = ?1,
                 delivered_at_ms = ?2,
                 updated_at_ms = ?2
             WHERE id = ?3 AND state = 'delivering'",
            params![acceptance_json, now_ms, id],
        )?;
        delete_retry_state_in_tx(&tx, id)?;
        if let Some(rec) = query_by_id_in_tx(&tx, id)? {
            append_watch_journal_in_tx(
                &tx,
                Some(&rec.notify_thread_id),
                "watch.delivered",
                serde_json::json!({
                    "watch_id": rec.id,
                    "target_thread_id": rec.target_thread_id,
                    "acceptance": acceptance,
                }),
                now_ms,
            )?;
            updated.push(rec);
        }
    }
    tx.commit()?;
    Ok(updated)
}

/// Records a definitive pre-dispatch delivery failure for a batch of `Delivering` watches:
/// - Increments the persisted consecutive failure counter and schedules exponential backoff
///   (`2s -> 8s -> 30s`) while retaining `posted_wake_digest` so retries do not spam duplicate
///   `[workbench thread watch]` messages into the parent transcript.
/// - Once consecutive failures reach [`MAX_WATCH_DELIVERY_FAILURES`], trips the circuit breaker
///   and transitions the watch permanently to [`WatchState::Undeliverable`], clearing retry state
///   so neither timer ticks nor process restarts will ever retry it again.
pub fn record_watch_delivery_failure(
    db: &mut WorkbenchDb,
    watch_ids: &[String],
    reason: Option<&str>,
    posted_wake_digest: Option<&str>,
    now_ms: i64,
) -> Result<WatchDeliveryFailureReport, WatchError> {
    if watch_ids.is_empty() {
        return Ok(WatchDeliveryFailureReport::default());
    }
    let normalized_reason = normalize_optional(reason);
    let normalized_digest = normalize_optional(posted_wake_digest);
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut report = WatchDeliveryFailureReport::default();

    for id in watch_ids {
        let Some(existing) = query_by_id_in_tx(&tx, id)? else {
            continue;
        };
        if existing.state != WatchState::Delivering {
            continue;
        }
        let prev = load_retry_state_conn(&tx, id)?.unwrap_or_default();
        let next_failure_count = prev.failure_count.saturating_add(1);
        let wake_digest = normalized_digest.clone().or(prev.last_posted_wake_digest);

        if next_failure_count >= MAX_WATCH_DELIVERY_FAILURES {
            let base_reason = normalized_reason.as_deref().unwrap_or("唤醒派发失败");
            let terminal_reason = format!(
                "Watch 唤醒连续投递失败 {next_failure_count} 次（已达上限 {MAX_WATCH_DELIVERY_FAILURES}），已熔断停止重试：{base_reason}"
            );
            tx.execute(
                "UPDATE delegation_watches
                 SET state = 'undeliverable',
                     failure_reason = ?1,
                     updated_at_ms = ?2
                 WHERE id = ?3 AND state = 'delivering'",
                params![terminal_reason, now_ms, id],
            )?;
            delete_retry_state_in_tx(&tx, id)?;
            if let Some(rec) = query_by_id_in_tx(&tx, id)? {
                append_watch_journal_in_tx(
                    &tx,
                    Some(&rec.notify_thread_id),
                    "watch.delivery_circuit_broken",
                    serde_json::json!({
                        "watch_id": rec.id,
                        "target_thread_id": rec.target_thread_id,
                        "failure_count": next_failure_count,
                        "reason": terminal_reason,
                    }),
                    now_ms,
                )?;
                report.tripped_undeliverable.push(rec);
            }
        } else {
            let backoff_ms = watch_delivery_retry_backoff_ms(next_failure_count);
            let next_retry_at_ms = now_ms.saturating_add(backoff_ms);
            tx.execute(
                "UPDATE delegation_watches
                 SET state = 'pending_delivery',
                     updated_at_ms = ?1
                 WHERE id = ?2 AND state = 'delivering'",
                params![now_ms, id],
            )?;
            save_retry_state_in_tx(
                &tx,
                id,
                &WatchDeliveryRetryState {
                    failure_count: next_failure_count,
                    next_retry_at_ms,
                    last_posted_wake_digest: wake_digest,
                },
                now_ms,
            )?;
            if let Some(rec) = query_by_id_in_tx(&tx, id)? {
                append_watch_journal_in_tx(
                    &tx,
                    Some(&rec.notify_thread_id),
                    "watch.reverted_pending_delivery",
                    serde_json::json!({
                        "watch_id": rec.id,
                        "reason": normalized_reason,
                        "failure_count": next_failure_count,
                        "backoff_ms": backoff_ms,
                        "next_retry_at_ms": next_retry_at_ms,
                    }),
                    now_ms,
                )?;
                report.reverted_pending.push(rec);
            }
        }
    }
    tx.commit()?;
    Ok(report)
}

/// Reverts `Delivering` watches back to `PendingDelivery` (with exponential backoff and
/// circuit-breaker protection after [`MAX_WATCH_DELIVERY_FAILURES`]) when a definitive
/// pre-dispatch failure proves no turn was started on the parent Harness (`M5-02`).
pub fn revert_delivering_watches_to_pending(
    db: &mut WorkbenchDb,
    watch_ids: &[String],
    reason: Option<&str>,
    now_ms: i64,
) -> Result<Vec<WatchRecord>, WatchError> {
    let mut report = record_watch_delivery_failure(db, watch_ids, reason, None, now_ms)?;
    report.reverted_pending.extend(report.tripped_undeliverable);
    Ok(report.reverted_pending)
}

/// Marks watches as `Undeliverable` when wake acceptance is unknown (disconnect/crash mid-dispatch)
/// or the notify target thread no longer exists, preventing blind duplicate wakes (`M5-02`).
pub fn mark_watches_undeliverable(
    db: &mut WorkbenchDb,
    watch_ids: &[String],
    reason: &str,
    now_ms: i64,
) -> Result<Vec<WatchRecord>, WatchError> {
    if watch_ids.is_empty() {
        return Ok(Vec::new());
    }
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Err(WatchError::InvalidInput(
            "undeliverable reason must not be empty".into(),
        ));
    }
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut updated = Vec::with_capacity(watch_ids.len());
    for id in watch_ids {
        let rows = tx.execute(
            "UPDATE delegation_watches
             SET state = 'undeliverable',
                 failure_reason = ?1,
                 updated_at_ms = ?2
             WHERE id = ?3 AND state IN ('pending_delivery', 'delivering')",
            params![trimmed, now_ms, id],
        )?;
        if rows > 0
            && let Some(rec) = query_by_id_in_tx(&tx, id)?
        {
            delete_retry_state_in_tx(&tx, id)?;
            append_watch_journal_in_tx(
                &tx,
                Some(&rec.notify_thread_id),
                "watch.undeliverable",
                serde_json::json!({
                    "watch_id": rec.id,
                    "target_thread_id": rec.target_thread_id,
                    "reason": trimmed,
                }),
                now_ms,
            )?;
            updated.push(rec);
        }
    }
    tx.commit()?;
    Ok(updated)
}

/// Immediately cancels all undelivered (`Armed` / `PendingDelivery`) watches bound to
/// `target_thread_id` after explicit `thread cancel` / `StopTurn` (`M5-03`).
pub fn cancel_undelivered_watches_for_target(
    db: &mut WorkbenchDb,
    target_thread_id: &str,
    reason: &str,
    now_ms: i64,
) -> Result<Vec<WatchRecord>, WatchError> {
    let trimmed_reason = if reason.trim().is_empty() {
        "目标会话已主动取消，未投递 Watch 已清理"
    } else {
        reason.trim()
    };
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = select_ids_by_target_and_states_in_tx(
        &tx,
        target_thread_id,
        &["armed", "pending_delivery"],
    )?;
    if ids.is_empty() {
        tx.commit()?;
        return Ok(Vec::new());
    }

    let mut cancelled = Vec::with_capacity(ids.len());
    for id in ids {
        tx.execute(
            "UPDATE delegation_watches
             SET state = 'cancelled',
                 terminal_outcome = 'cancelled',
                 failure_reason = ?1,
                 updated_at_ms = ?2
             WHERE id = ?3 AND state IN ('armed', 'pending_delivery')",
            params![trimmed_reason, now_ms, id],
        )?;
        delete_retry_state_in_tx(&tx, &id)?;
        if let Some(rec) = query_by_id_in_tx(&tx, &id)? {
            append_watch_journal_in_tx(
                &tx,
                Some(&rec.notify_thread_id),
                "watch.cancelled",
                serde_json::json!({
                    "watch_id": rec.id,
                    "target_thread_id": rec.target_thread_id,
                    "reason": trimmed_reason,
                }),
                now_ms,
            )?;
            cancelled.push(rec);
        }
    }
    tx.commit()?;
    Ok(cancelled)
}

/// Settles all `Armed` watches with an explicit deadline
/// (`expires_at_ms < LIFECYCLE_BOUND_WATCH_EXPIRES_AT_MS`) whose `expires_at_ms <= now_ms` as
/// `TimedOut` (`M5-03`, `WO-032`).
pub fn expire_timed_out_watches(
    db: &mut WorkbenchDb,
    now_ms: i64,
) -> Result<Vec<WatchRecord>, WatchError> {
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = {
        let mut stmt = tx.prepare(
            "SELECT id FROM delegation_watches
             WHERE state = 'armed'
               AND expires_at_ms < ?2
               AND expires_at_ms <= ?1
             ORDER BY expires_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(
            params![now_ms, LIFECYCLE_BOUND_WATCH_EXPIRES_AT_MS],
            |row| row.get::<_, String>(0),
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };
    if ids.is_empty() {
        tx.commit()?;
        return Ok(Vec::new());
    }

    let mut expired = Vec::with_capacity(ids.len());
    let reason = "Watch 等待目标会话终态超时（已超过截止时间）";
    for id in ids {
        tx.execute(
            "UPDATE delegation_watches
             SET state = 'timed_out',
                 terminal_outcome = 'timed_out',
                 failure_reason = ?1,
                 updated_at_ms = ?2
             WHERE id = ?3 AND state = 'armed'",
            params![reason, now_ms, id],
        )?;
        delete_retry_state_in_tx(&tx, &id)?;
        if let Some(rec) = query_by_id_in_tx(&tx, &id)? {
            append_watch_journal_in_tx(
                &tx,
                Some(&rec.notify_thread_id),
                "watch.timed_out",
                serde_json::json!({
                    "watch_id": rec.id,
                    "target_thread_id": rec.target_thread_id,
                    "expires_at_ms": rec.expires_at_ms,
                }),
                now_ms,
            )?;
            expired.push(rec);
        }
    }
    tx.commit()?;
    Ok(expired)
}

/// Crash/restart reconciliation invoked when `CoreRuntime` boots (`M5-03`).
///
/// Idempotently reconciles:
/// 1. `Delivering` -> `Undeliverable` (acceptance unknown across crash; NEVER re-sent).
/// 2. `Armed` ->
///    - if linked delegation or target thread already has a committed terminal state -> `PendingDelivery`
///      with `terminal_outcome` and `result_cursor_seq`;
///    - else if `now_ms >= expires_at_ms` -> `TimedOut`;
///    - else if target thread was running before restart (or delegation fell into `UnknownDispatch`)
///      -> `Cancelled` with `terminal_outcome = Interrupted` and restart explanation;
///    - else if target thread is missing -> `Cancelled` with missing-thread explanation;
///    - otherwise keeps `Armed`.
/// 3. Collects all distinct `notify_thread_id`s with `PendingDelivery` watches so `CoreWorker`
///    can immediately drain them if their parent thread is idle.
pub fn reconcile_watches_on_startup(
    db: &mut WorkbenchDb,
    now_ms: i64,
) -> Result<WatchStartupReconciliation, WatchError> {
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut report = WatchStartupReconciliation::default();

    // 1. `Delivering` watches fell in the unknown-acceptance crash window -> `Undeliverable`.
    let delivering_ids = select_ids_by_state_in_tx(&tx, "delivering")?;
    let unknown_delivery_reason =
        "核心运行时在唤醒派发窗口崩溃重启，目标 Harness 受理状态未知，已标为 Undeliverable（未自动重发）";
    for id in delivering_ids {
        tx.execute(
            "UPDATE delegation_watches
             SET state = 'undeliverable',
                 failure_reason = ?1,
                 updated_at_ms = ?2
             WHERE id = ?3 AND state = 'delivering'",
            params![unknown_delivery_reason, now_ms, id],
        )?;
        delete_retry_state_in_tx(&tx, &id)?;
        if let Some(rec) = query_by_id_in_tx(&tx, &id)? {
            append_watch_journal_in_tx(
                &tx,
                Some(&rec.notify_thread_id),
                "watch.reconciled_undeliverable",
                serde_json::json!({
                    "watch_id": rec.id,
                    "target_thread_id": rec.target_thread_id,
                    "reason": unknown_delivery_reason,
                }),
                now_ms,
            )?;
            report.delivering_marked_undeliverable.push(rec);
        }
    }

    // 2. Inspect all `Armed` watches.
    let armed_watches = {
        let mut stmt = tx.prepare(
            "SELECT
                id, delegation_request_id, target_thread_id, target_host_id, notify_thread_id,
                state, terminal_outcome, result_cursor_seq, failure_reason, delivery_acceptance_json,
                created_at_ms, expires_at_ms, updated_at_ms, delivered_at_ms
             FROM delegation_watches
             WHERE state = 'armed'
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map([], parse_watch_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };

    for watch in armed_watches {
        // 2a. Check linked delegation_requests row (by explicit id or latest matching child_thread_id).
        let linked_del = query_linked_delegation_in_tx(
            &tx,
            watch.delegation_request_id.as_deref(),
            &watch.target_thread_id,
        )?;
        let thread_row = query_thread_status_in_tx(&tx, &watch.target_thread_id)?;

        // Committed terminal outcome on linked delegation wins (idempotent promotion to PendingDelivery).
        if let Some(del) = linked_del.as_ref()
            && let Some(outcome) = WatchTerminalOutcome::from_delegation_phase(del.phase)
        {
            let cursor = del.result_cursor_seq.or_else(|| {
                query_latest_result_cursor_in_tx(&tx, &watch.target_thread_id).ok().flatten()
            });
            tx.execute(
                "UPDATE delegation_watches
                 SET state = 'pending_delivery',
                     terminal_outcome = ?1,
                     result_cursor_seq = COALESCE(?2, result_cursor_seq),
                     failure_reason = COALESCE(?3, failure_reason),
                     updated_at_ms = ?4
                 WHERE id = ?5 AND state = 'armed'",
                params![outcome.code(), cursor, del.error_message, now_ms, watch.id],
            )?;
            if let Some(rec) = query_by_id_in_tx(&tx, &watch.id)? {
                append_watch_journal_in_tx(
                    &tx,
                    Some(&rec.notify_thread_id),
                    "watch.reconciled_pending_delivery",
                    serde_json::json!({
                        "watch_id": rec.id,
                        "target_thread_id": rec.target_thread_id,
                        "terminal_outcome": outcome.code(),
                        "result_cursor_seq": rec.result_cursor_seq,
                    }),
                    now_ms,
                )?;
                report.armed_promoted_pending.push(rec);
            }
            continue;
        }

        // Committed terminal status on target thread row (completed with no pending interactions).
        if let Some((ref status_kind, pending_count)) = thread_row
            && status_kind == "completed"
            && pending_count == 0
        {
            let cursor = query_latest_result_cursor_in_tx(&tx, &watch.target_thread_id)
                .ok()
                .flatten();
            tx.execute(
                "UPDATE delegation_watches
                 SET state = 'pending_delivery',
                     terminal_outcome = 'succeeded',
                     result_cursor_seq = COALESCE(?1, result_cursor_seq),
                     updated_at_ms = ?2
                 WHERE id = ?3 AND state = 'armed'",
                params![cursor, now_ms, watch.id],
            )?;
            if let Some(rec) = query_by_id_in_tx(&tx, &watch.id)? {
                append_watch_journal_in_tx(
                    &tx,
                    Some(&rec.notify_thread_id),
                    "watch.reconciled_pending_delivery",
                    serde_json::json!({
                        "watch_id": rec.id,
                        "target_thread_id": rec.target_thread_id,
                        "terminal_outcome": "succeeded",
                        "result_cursor_seq": rec.result_cursor_seq,
                    }),
                    now_ms,
                )?;
                report.armed_promoted_pending.push(rec);
            }
            continue;
        }

        // 2b. Expired explicit deadline -> TimedOut (lifecycle-bound watches never expire by wall clock).
        if watch.expires_at_ms < LIFECYCLE_BOUND_WATCH_EXPIRES_AT_MS
            && now_ms >= watch.expires_at_ms
        {
            let reason = "核心运行时恢复时 Watch 已超过绝对截止时间，已结清为 TimedOut";
            tx.execute(
                "UPDATE delegation_watches
                 SET state = 'timed_out',
                     terminal_outcome = 'timed_out',
                     failure_reason = ?1,
                     updated_at_ms = ?2
                 WHERE id = ?3 AND state = 'armed'",
                params![reason, now_ms, watch.id],
            )?;
            if let Some(rec) = query_by_id_in_tx(&tx, &watch.id)? {
                append_watch_journal_in_tx(
                    &tx,
                    Some(&rec.notify_thread_id),
                    "watch.reconciled_timed_out",
                    serde_json::json!({
                        "watch_id": rec.id,
                        "target_thread_id": rec.target_thread_id,
                    }),
                    now_ms,
                )?;
                report.armed_timed_out.push(rec);
            }
            continue;
        }

        // 2c. Missing target thread or interrupted in-flight run during crash/restart -> Cancelled/Interrupted.
        let interrupted_reason = match (
            thread_row.as_ref(),
            linked_del.as_ref().map(|d| d.phase),
        ) {
            (None, _) => Some("核心运行时重启恢复时目标子会话已不存在"),
            (Some((status_kind, pending_count)), _) if status_kind == "running" && *pending_count == 0 => {
                Some("核心运行时重启导致运行中子会话中断（未提交终态）")
            }
            (_, Some(DelegationPhase::UnknownDispatch)) => {
                Some("核心运行时重启导致派发窗口中断（委派已标为 UnknownDispatch）")
            }
            (_, Some(DelegationPhase::Accepted)) => {
                Some("核心运行时重启导致已受理子会话进程中断（未提交终态）")
            }
            _ => None,
        };

        if let Some(reason) = interrupted_reason {
            tx.execute(
                "UPDATE delegation_watches
                 SET state = 'cancelled',
                     terminal_outcome = 'interrupted',
                     failure_reason = ?1,
                     updated_at_ms = ?2
                 WHERE id = ?3 AND state = 'armed'",
                params![reason, now_ms, watch.id],
            )?;
            if let Some(rec) = query_by_id_in_tx(&tx, &watch.id)? {
                append_watch_journal_in_tx(
                    &tx,
                    Some(&rec.notify_thread_id),
                    "watch.reconciled_interrupted",
                    serde_json::json!({
                        "watch_id": rec.id,
                        "target_thread_id": rec.target_thread_id,
                        "reason": reason,
                    }),
                    now_ms,
                )?;
                report.armed_interrupted_cancelled.push(rec);
            }
        }
    }

    // 3. Collect all parent notify_thread_ids that now have `PendingDelivery` watches.
    let mut notify_ids = BTreeSet::new();
    {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT notify_thread_id
             FROM delegation_watches
             WHERE state = 'pending_delivery'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            notify_ids.insert(row?);
        }
    }
    report.pending_notify_thread_ids = notify_ids.into_iter().collect();

    tx.commit()?;
    Ok(report)
}

fn normalize_optional(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn watch_retry_pref_key(watch_id: &str) -> String {
    format!("{PREF_WATCH_DELIVERY_RETRY_PREFIX}{watch_id}")
}

fn load_retry_state_conn(
    conn: &Connection,
    watch_id: &str,
) -> Result<Option<WatchDeliveryRetryState>, WatchError> {
    let key = watch_retry_pref_key(watch_id);
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM app_preferences WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.and_then(|s| serde_json::from_str::<WatchDeliveryRetryState>(&s).ok()))
}

fn save_retry_state_in_tx(
    tx: &Transaction<'_>,
    watch_id: &str,
    state: &WatchDeliveryRetryState,
    now_ms: i64,
) -> Result<(), WatchError> {
    let key = watch_retry_pref_key(watch_id);
    let val = serde_json::to_string(state)?;
    tx.execute(
        "INSERT INTO app_preferences (key, value, updated_at_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
             value = excluded.value,
             updated_at_ms = excluded.updated_at_ms",
        params![key, val, now_ms],
    )?;
    Ok(())
}

fn delete_retry_state_in_tx(tx: &Transaction<'_>, watch_id: &str) -> Result<(), WatchError> {
    let key = watch_retry_pref_key(watch_id);
    tx.execute("DELETE FROM app_preferences WHERE key = ?1", params![key])?;
    Ok(())
}

fn query_by_id(conn: &Connection, id: &str) -> Result<Option<WatchRecord>, WatchError> {
    conn.query_row(
        "SELECT
            id, delegation_request_id, target_thread_id, target_host_id, notify_thread_id,
            state, terminal_outcome, result_cursor_seq, failure_reason, delivery_acceptance_json,
            created_at_ms, expires_at_ms, updated_at_ms, delivered_at_ms
         FROM delegation_watches
         WHERE id = ?1",
        params![id],
        parse_watch_row,
    )
    .optional()
    .map_err(WatchError::from)
}

fn query_by_id_in_tx(tx: &Transaction<'_>, id: &str) -> Result<Option<WatchRecord>, WatchError> {
    tx.query_row(
        "SELECT
            id, delegation_request_id, target_thread_id, target_host_id, notify_thread_id,
            state, terminal_outcome, result_cursor_seq, failure_reason, delivery_acceptance_json,
            created_at_ms, expires_at_ms, updated_at_ms, delivered_at_ms
         FROM delegation_watches
         WHERE id = ?1",
        params![id],
        parse_watch_row,
    )
    .optional()
    .map_err(WatchError::from)
}

fn query_armed_pair_in_tx(
    tx: &Transaction<'_>,
    target_thread_id: &str,
    notify_thread_id: &str,
) -> Result<Option<WatchRecord>, WatchError> {
    tx.query_row(
        "SELECT
            id, delegation_request_id, target_thread_id, target_host_id, notify_thread_id,
            state, terminal_outcome, result_cursor_seq, failure_reason, delivery_acceptance_json,
            created_at_ms, expires_at_ms, updated_at_ms, delivered_at_ms
         FROM delegation_watches
         WHERE target_thread_id = ?1 AND notify_thread_id = ?2 AND state = 'armed'
         ORDER BY created_at_ms ASC, id ASC
         LIMIT 1",
        params![target_thread_id, notify_thread_id],
        parse_watch_row,
    )
    .optional()
    .map_err(WatchError::from)
}

fn select_ids_by_state_in_tx(tx: &Transaction<'_>, state: &str) -> Result<Vec<String>, WatchError> {
    let mut stmt = tx.prepare(
        "SELECT id FROM delegation_watches
         WHERE state = ?1
         ORDER BY created_at_ms ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![state], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn select_ids_by_target_and_states_in_tx(
    tx: &Transaction<'_>,
    target_thread_id: &str,
    states: &[&str],
) -> Result<Vec<String>, WatchError> {
    let mut stmt = tx.prepare(
        "SELECT id, state FROM delegation_watches
         WHERE target_thread_id = ?1
         ORDER BY created_at_ms ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![target_thread_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, state) = row?;
        if states.iter().any(|allowed| *allowed == state) {
            out.push(id);
        }
    }
    Ok(out)
}

struct LinkedDelegationSnapshot {
    phase: DelegationPhase,
    result_cursor_seq: Option<i64>,
    error_message: Option<String>,
}

fn query_linked_delegation_in_tx(
    tx: &Transaction<'_>,
    delegation_request_id: Option<&str>,
    target_thread_id: &str,
) -> Result<Option<LinkedDelegationSnapshot>, WatchError> {
    let raw: Option<(String, Option<i64>, Option<String>)> = if let Some(del_id) = delegation_request_id {
        tx.query_row(
            "SELECT phase, result_cursor_seq, error_message
             FROM delegation_requests
             WHERE id = ?1",
            params![del_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
    } else {
        tx.query_row(
            "SELECT phase, result_cursor_seq, error_message
             FROM delegation_requests
             WHERE child_thread_id = ?1
             ORDER BY updated_at_ms DESC, id DESC
             LIMIT 1",
            params![target_thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
    };
    Ok(raw.and_then(|(phase_str, result_cursor_seq, error_message)| {
        DelegationPhase::from_code(&phase_str).map(|phase| LinkedDelegationSnapshot {
            phase,
            result_cursor_seq,
            error_message,
        })
    }))
}

fn query_thread_status_in_tx(
    tx: &Transaction<'_>,
    thread_id: &str,
) -> Result<Option<(String, i64)>, WatchError> {
    tx.query_row(
        "SELECT status_kind, pending_count FROM threads WHERE id = ?1",
        params![thread_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(WatchError::from)
}

fn query_latest_result_cursor_in_tx(
    tx: &Transaction<'_>,
    thread_id: &str,
) -> Result<Option<i64>, WatchError> {
    let assistant_seq: Option<i64> = tx
        .query_row(
            "SELECT MAX(item_seq) FROM transcript_items
             WHERE thread_id = ?1 AND item_kind = 'assistant'",
            params![thread_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if assistant_seq.is_some() {
        return Ok(assistant_seq);
    }
    tx.query_row(
        "SELECT MAX(item_seq) FROM transcript_items WHERE thread_id = ?1",
        params![thread_id],
        |row| row.get(0),
    )
    .optional()
    .map(Option::flatten)
    .map_err(WatchError::from)
}

fn append_watch_journal_in_tx(
    tx: &Transaction<'_>,
    thread_id: Option<&str>,
    event_type: &str,
    payload: serde_json::Value,
    now_ms: i64,
) -> Result<(), WatchError> {
    let valid_tid = match thread_id {
        Some(tid) => {
            let exists: i64 = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1)",
                params![tid],
                |row| row.get(0),
            )?;
            (exists != 0).then_some(tid)
        }
        None => None,
    };
    tx.execute(
        "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![valid_tid, event_type, payload.to_string(), now_ms],
    )?;
    Ok(())
}

fn parse_watch_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WatchRecord> {
    let state_raw: String = row.get(5)?;
    let state = WatchState::from_code(&state_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown watch state '{state_raw}'"),
            )),
        )
    })?;
    let outcome_raw: Option<String> = row.get(6)?;
    let terminal_outcome = match outcome_raw {
        Some(raw) => Some(WatchTerminalOutcome::from_code(&raw).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unknown watch terminal_outcome '{raw}'"),
                )),
            )
        })?),
        None => None,
    };
    let acceptance_raw: Option<String> = row.get(9)?;
    let delivery_acceptance = match acceptance_raw {
        Some(raw) => Some(serde_json::from_str::<NativeAcceptanceEvidence>(&raw).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Text,
                Box::new(err),
            )
        })?),
        None => None,
    };

    Ok(WatchRecord {
        id: row.get(0)?,
        delegation_request_id: row.get(1)?,
        target_thread_id: row.get(2)?,
        target_host_id: row.get(3)?,
        notify_thread_id: row.get(4)?,
        state,
        terminal_outcome,
        result_cursor_seq: row.get(7)?,
        failure_reason: row.get(8)?,
        delivery_acceptance,
        created_at_ms: row.get(10)?,
        expires_at_ms: row.get(11)?,
        updated_at_ms: row.get(12)?,
        delivered_at_ms: row.get(13)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ThreadRunState, TranscriptItem, TurnMetrics};

    #[test]
    fn settlement_guard_blocks_needs_input_and_enforces_agy_gate4_zero_and_idle() {
        // Codex/Pi: blocked while active foreground turn or pending interaction (`needsInput`).
        assert!(!can_settle_watch_for_target(&TargetSettlementContext {
            harness: HarnessKind::Codex,
            has_pending_interactions: true,
            has_active_foreground_turn: false,
            agy_detached_tasks: 0,
            agy_running_subagents: 0,
            agy_wake_observing: false,
            agy_native_status: AgyNativeStatus::Unknown,
        }));
        assert!(!can_settle_watch_for_target(&TargetSettlementContext {
            harness: HarnessKind::Pi,
            has_pending_interactions: false,
            has_active_foreground_turn: true,
            agy_detached_tasks: 0,
            agy_running_subagents: 0,
            agy_wake_observing: false,
            agy_native_status: AgyNativeStatus::Unknown,
        }));
        assert!(can_settle_watch_for_target(&TargetSettlementContext {
            harness: HarnessKind::Codex,
            has_pending_interactions: false,
            has_active_foreground_turn: false,
            agy_detached_tasks: 0,
            agy_running_subagents: 0,
            agy_wake_observing: false,
            agy_native_status: AgyNativeStatus::Unknown,
        }));

        // agy Gate-4: detached tasks / subagents / wake window / Running / Unknown ALL block settlement.
        for blocked in [
            TargetSettlementContext {
                harness: HarnessKind::Agy,
                has_pending_interactions: false,
                has_active_foreground_turn: false,
                agy_detached_tasks: 1,
                agy_running_subagents: 0,
                agy_wake_observing: false,
                agy_native_status: AgyNativeStatus::Idle,
            },
            TargetSettlementContext {
                harness: HarnessKind::Agy,
                has_pending_interactions: false,
                has_active_foreground_turn: false,
                agy_detached_tasks: 0,
                agy_running_subagents: 1,
                agy_wake_observing: false,
                agy_native_status: AgyNativeStatus::Idle,
            },
            TargetSettlementContext {
                harness: HarnessKind::Agy,
                has_pending_interactions: false,
                has_active_foreground_turn: false,
                agy_detached_tasks: 0,
                agy_running_subagents: 0,
                agy_wake_observing: true,
                agy_native_status: AgyNativeStatus::Idle,
            },
            TargetSettlementContext {
                harness: HarnessKind::Agy,
                has_pending_interactions: false,
                has_active_foreground_turn: false,
                agy_detached_tasks: 0,
                agy_running_subagents: 0,
                agy_wake_observing: false,
                agy_native_status: AgyNativeStatus::Running,
            },
            TargetSettlementContext {
                harness: HarnessKind::Agy,
                has_pending_interactions: false,
                has_active_foreground_turn: false,
                agy_detached_tasks: 0,
                agy_running_subagents: 0,
                agy_wake_observing: false,
                agy_native_status: AgyNativeStatus::Unknown,
            },
        ] {
            assert!(
                !can_settle_watch_for_target(&blocked),
                "agy Gate-4 must block watch settlement for {blocked:?}"
            );
        }

        // Only all-zero + confirmed Idle allows agy watch settlement.
        assert!(can_settle_watch_for_target(&TargetSettlementContext {
            harness: HarnessKind::Agy,
            has_pending_interactions: false,
            has_active_foreground_turn: false,
            agy_detached_tasks: 0,
            agy_running_subagents: 0,
            agy_wake_observing: false,
            agy_native_status: AgyNativeStatus::Idle,
        }));
    }

    #[test]
    fn watch_state_machine_persists_settlement_native_acceptance_revert_and_cancel() {
        let mut db = WorkbenchDb::open_in_memory().expect("open memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db.open_or_create_project(r"D:\watch-unit", t0).unwrap();
        let parent = db
            .create_thread(&ws.id, "父会话", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let child = db
            .create_thread(&ws.id, "子任务 A", HarnessKind::Pi, None, None, None, t0)
            .unwrap();

        let req = RegisterWatchRequest {
            delegation_request_id: None,
            target_thread_id: child.id.clone(),
            target_host_id: None,
            notify_thread_id: parent.id.clone(),
            timeout_ms: Some(60_000),
        };
        let created = register_watch(&mut db, &req, None, t0).unwrap();
        assert!(!created.is_existing());
        assert_eq!(created.record().state, WatchState::Armed);

        // Duplicate armed registration for same pair returns Existing without duplicating.
        let dup = register_watch(&mut db, &req, None, t0 + 10).unwrap();
        assert!(dup.is_existing());
        assert_eq!(dup.record().id, created.record().id);

        // Settle child -> PendingDelivery with cursor.
        let settled = settle_armed_watches_for_target(
            &mut db,
            &child.id,
            WatchTerminalOutcome::Succeeded,
            Some(42),
            None,
            t0 + 100,
        )
        .unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].state, WatchState::PendingDelivery);
        assert_eq!(settled[0].terminal_outcome, Some(WatchTerminalOutcome::Succeeded));
        assert_eq!(settled[0].result_cursor_seq, Some(42));

        // Claim for delivery -> Delivering, then revert on pre-dispatch error -> PendingDelivery.
        let claimed = claim_pending_watches_for_parent(&mut db, &parent.id, t0 + 200).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].state, WatchState::Delivering);

        let reverted = revert_delivering_watches_to_pending(
            &mut db,
            std::slice::from_ref(&claimed[0].id),
            Some("parent temporarily busy"),
            t0 + 250,
        )
        .unwrap();
        assert_eq!(reverted[0].state, WatchState::PendingDelivery);

        // During backoff window, claim returns empty; once backoff elapses, claim succeeds.
        assert!(
            claim_pending_watches_for_parent(&mut db, &parent.id, t0 + 300)
                .unwrap()
                .is_empty()
        );
        let retry_ready_ms = t0 + 250 + watch_delivery_retry_backoff_ms(1);

        // Claim again, reject invalid acceptance evidence, then accept valid Codex proof.
        let claimed2 =
            claim_pending_watches_for_parent(&mut db, &parent.id, retry_ready_ms).unwrap();
        assert_eq!(claimed2.len(), 1);
        let bad_proof = NativeAcceptanceEvidence::Codex {
            native_thread_id: String::new(),
            turn_id: String::new(),
            connection_generation: None,
        };
        assert!(
            mark_watches_delivered(
                &mut db,
                std::slice::from_ref(&claimed2[0].id),
                HarnessKind::Codex,
                &bad_proof,
                retry_ready_ms + 50,
            )
            .is_err()
        );

        let good_proof = NativeAcceptanceEvidence::Codex {
            native_thread_id: "codex-parent-1".into(),
            turn_id: "turn-wake-1".into(),
            connection_generation: Some(1),
        };
        let delivered = mark_watches_delivered(
            &mut db,
            std::slice::from_ref(&claimed2[0].id),
            HarnessKind::Codex,
            &good_proof,
            retry_ready_ms + 100,
        )
        .unwrap();
        assert_eq!(delivered[0].state, WatchState::Delivered);
        assert_eq!(delivered[0].delivery_acceptance, Some(good_proof));
        assert_eq!(delivered[0].delivered_at_ms, Some(retry_ready_ms + 100));
        assert!(
            get_watch_delivery_retry_state(&db, &delivered[0].id)
                .unwrap()
                .is_none()
        );

        // Wake notice formatting includes canonical thread:// URI, outcome, and settled cursor seq
        // without inlining transcript body (`M5-02` / `V3-05`).
        let settled_cursor = delivered[0]
            .result_cursor_seq
            .expect("delivered watch must retain settled result_cursor_seq");
        let msg = format_watch_wake_message(&[(delivered[0].clone(), Some(child.title.clone()))]);
        assert!(msg.contains(&format!("thread://{}", child.id)));
        assert!(msg.contains("succeeded"));
        assert!(
            msg.contains(&format!("result_cursor_seq={settled_cursor}")),
            "watch wake notice must include settled result_cursor_seq={settled_cursor}, got: {msg}"
        );
    }

    #[test]
    fn startup_reconciliation_handles_delivering_terminal_interrupted_and_expired_watches() {
        let mut db = WorkbenchDb::open_in_memory().expect("open memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db.open_or_create_project(r"D:\watch-reconcile", t0).unwrap();
        let parent = db
            .create_thread(&ws.id, "父会话", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let child_done = db
            .create_thread(&ws.id, "已完成子任务", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let child_running = db
            .create_thread(&ws.id, "运行中子任务", HarnessKind::Pi, None, None, None, t0)
            .unwrap();
        let child_expired = db
            .create_thread(&ws.id, "超时子任务", HarnessKind::Agy, None, None, None, t0)
            .unwrap();
        let child_delivering = db
            .create_thread(&ws.id, "派发未知子任务", HarnessKind::Codex, None, None, None, t0)
            .unwrap();

        // 1. child_done committed assistant reply + Completed state.
        let seq = db
            .append_transcript_item(
                &child_done.id,
                &TranscriptItem::assistant("a-1", "final output", "刚刚", false),
                t0 + 5,
            )
            .unwrap();
        db.update_thread_state_and_metrics(
            &child_done.id,
            &ThreadRunState::Completed,
            &TurnMetrics::empty(),
            t0 + 6,
        )
        .unwrap();
        let w_done = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_done.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(60_000),
            },
            None,
            t0 + 1,
        )
        .unwrap()
        .record()
        .clone();

        // 2. child_running was still running at crash time.
        db.update_thread_state_and_metrics(
            &child_running.id,
            &ThreadRunState::Running {
                action_summary: "running".into(),
            },
            &TurnMetrics::empty(),
            t0 + 6,
        )
        .unwrap();
        let w_running = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_running.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(60_000),
            },
            None,
            t0 + 2,
        )
        .unwrap()
        .record()
        .clone();

        // 3. child_expired idle & expired before reboot.
        let w_expired = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_expired.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(1_000),
            },
            None,
            t0 + 3,
        )
        .unwrap()
        .record()
        .clone();

        // 4. child_delivering was mid-wake (`Delivering`) when process crashed.
        let w_deliv = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_delivering.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(60_000),
            },
            Some(&InitialTerminalSnapshot {
                outcome: WatchTerminalOutcome::Succeeded,
                result_cursor_seq: Some(1),
                failure_reason: None,
            }),
            t0 + 4,
        )
        .unwrap()
        .record()
        .clone();
        let claimed = claim_pending_watches_for_parent(&mut db, &parent.id, t0 + 10).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, w_deliv.id);

        // Simulate restart at t0 + 5_000 (past w_expired's 1s deadline).
        let report = reconcile_watches_on_startup(&mut db, t0 + 5_000).unwrap();
        assert_eq!(report.delivering_marked_undeliverable.len(), 1);
        assert_eq!(report.delivering_marked_undeliverable[0].id, w_deliv.id);
        assert_eq!(
            report.delivering_marked_undeliverable[0].state,
            WatchState::Undeliverable
        );

        assert_eq!(report.armed_promoted_pending.len(), 1);
        assert_eq!(report.armed_promoted_pending[0].id, w_done.id);
        assert_eq!(report.armed_promoted_pending[0].result_cursor_seq, Some(seq));

        assert_eq!(report.armed_interrupted_cancelled.len(), 1);
        assert_eq!(report.armed_interrupted_cancelled[0].id, w_running.id);
        assert_eq!(
            report.armed_interrupted_cancelled[0].state,
            WatchState::Cancelled
        );
        assert_eq!(
            report.armed_interrupted_cancelled[0].terminal_outcome,
            Some(WatchTerminalOutcome::Interrupted)
        );

        assert_eq!(report.armed_timed_out.len(), 1);
        assert_eq!(report.armed_timed_out[0].id, w_expired.id);
        assert_eq!(report.armed_timed_out[0].state, WatchState::TimedOut);

        assert_eq!(report.pending_notify_thread_ids, vec![parent.id.clone()]);

        // Re-running startup reconciliation is strictly idempotent.
        let report2 = reconcile_watches_on_startup(&mut db, t0 + 5_010).unwrap();
        assert!(report2.delivering_marked_undeliverable.is_empty());
        assert!(report2.armed_promoted_pending.is_empty());
        assert!(report2.armed_interrupted_cancelled.is_empty());
        assert!(report2.armed_timed_out.is_empty());
        assert_eq!(report2.pending_notify_thread_ids, vec![parent.id]);
    }

    #[test]
    fn delivery_failure_backoff_circuit_breaker_and_restart_idempotency() {
        let mut db = WorkbenchDb::open_in_memory().expect("open memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db.open_or_create_project(r"D:\watch-backoff", t0).unwrap();
        let parent = db
            .create_thread(&ws.id, "父会话", HarnessKind::Agy, None, None, None, t0)
            .unwrap();
        let child = db
            .create_thread(&ws.id, "子会话", HarnessKind::Agy, None, None, None, t0)
            .unwrap();

        let watch = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(60_000),
            },
            Some(&InitialTerminalSnapshot {
                outcome: WatchTerminalOutcome::Succeeded,
                result_cursor_seq: Some(7),
                failure_reason: None,
            }),
            t0,
        )
        .unwrap()
        .record()
        .clone();

        // Attempt #1 -> fails at t0 + 100 -> reverts to PendingDelivery with 2s backoff + digest.
        let c1 = claim_pending_watches_for_parent(&mut db, &parent.id, t0 + 50).unwrap();
        assert_eq!(c1.len(), 1);
        let r1 = record_watch_delivery_failure(
            &mut db,
            std::slice::from_ref(&watch.id),
            Some("err #1"),
            Some("digest-wake-1"),
            t0 + 100,
        )
        .unwrap();
        assert_eq!(r1.reverted_pending.len(), 1);
        assert!(r1.tripped_undeliverable.is_empty());
        let st1 = get_watch_delivery_retry_state(&db, &watch.id)
            .unwrap()
            .expect("retry state after failure #1");
        assert_eq!(st1.failure_count, 1);
        assert_eq!(st1.next_retry_at_ms, t0 + 100 + watch_delivery_retry_backoff_ms(1));
        assert_eq!(st1.last_posted_wake_digest.as_deref(), Some("digest-wake-1"));

        // Backoff gate blocks both ready-parent listing and claiming before deadline.
        assert!(
            list_ready_pending_notify_thread_ids(&db, st1.next_retry_at_ms - 1)
                .unwrap()
                .is_empty()
        );
        assert!(
            claim_pending_watches_for_parent(&mut db, &parent.id, st1.next_retry_at_ms - 1)
                .unwrap()
                .is_empty()
        );

        // Attempt #2 -> allowed at deadline -> fails -> reverts with 8s backoff & preserved digest.
        assert_eq!(
            list_ready_pending_notify_thread_ids(&db, st1.next_retry_at_ms).unwrap(),
            vec![parent.id.clone()]
        );
        let c2 =
            claim_pending_watches_for_parent(&mut db, &parent.id, st1.next_retry_at_ms).unwrap();
        assert_eq!(c2.len(), 1);
        let t_fail2 = st1.next_retry_at_ms + 50;
        let r2 = record_watch_delivery_failure(
            &mut db,
            std::slice::from_ref(&watch.id),
            Some("err #2"),
            None,
            t_fail2,
        )
        .unwrap();
        assert_eq!(r2.reverted_pending.len(), 1);
        assert!(r2.tripped_undeliverable.is_empty());
        let st2 = get_watch_delivery_retry_state(&db, &watch.id)
            .unwrap()
            .expect("retry state after failure #2");
        assert_eq!(st2.failure_count, 2);
        assert_eq!(st2.next_retry_at_ms, t_fail2 + watch_delivery_retry_backoff_ms(2));
        assert_eq!(st2.last_posted_wake_digest.as_deref(), Some("digest-wake-1"));

        assert!(
            claim_pending_watches_for_parent(&mut db, &parent.id, st2.next_retry_at_ms - 1)
                .unwrap()
                .is_empty()
        );

        // Attempt #3 (MAX_WATCH_DELIVERY_FAILURES) -> trips circuit breaker to Undeliverable.
        let c3 =
            claim_pending_watches_for_parent(&mut db, &parent.id, st2.next_retry_at_ms).unwrap();
        assert_eq!(c3.len(), 1);
        let r3 = record_watch_delivery_failure(
            &mut db,
            std::slice::from_ref(&watch.id),
            Some("err #3"),
            Some("digest-wake-1"),
            st2.next_retry_at_ms + 50,
        )
        .unwrap();
        assert!(r3.reverted_pending.is_empty());
        assert_eq!(r3.tripped_undeliverable.len(), 1);
        assert_eq!(r3.tripped_undeliverable[0].state, WatchState::Undeliverable);
        assert!(
            r3.tripped_undeliverable[0]
                .failure_reason
                .as_deref()
                .is_some_and(|s| s.contains("熔断") && s.contains("err #3"))
        );
        assert!(
            get_watch_delivery_retry_state(&db, &watch.id)
                .unwrap()
                .is_none(),
            "retry state must be cleaned up once watch trips to terminal Undeliverable"
        );
        assert!(!has_active_or_pending_watches(&db));

        // Restart reconciliation MUST NOT re-pick up the terminal circuit-broken watch.
        let reconcile = reconcile_watches_on_startup(&mut db, st2.next_retry_at_ms + 60_000).unwrap();
        assert!(reconcile.pending_notify_thread_ids.is_empty());
        assert!(
            claim_pending_watches_for_parent(&mut db, &parent.id, st2.next_retry_at_ms + 60_000)
                .unwrap()
                .is_empty()
        );
        let persisted = get_watch(&db, &watch.id).unwrap().unwrap();
        assert_eq!(persisted.state, WatchState::Undeliverable);
    }

    #[test]
    fn wo032_default_watch_is_lifecycle_bound_and_never_expires_while_child_runs() {
        let mut db = WorkbenchDb::open_in_memory().expect("open memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\wo032-lifecycle-watch", t0)
            .unwrap();
        let parent = db
            .create_thread(&ws.id, "父会话", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let child_long = db
            .create_thread(
                &ws.id,
                "长耗时子会话",
                HarnessKind::Codex,
                None,
                None,
                None,
                t0,
            )
            .unwrap();
        let child_explicit = db
            .create_thread(
                &ws.id,
                "显式超时子会话",
                HarnessKind::Codex,
                None,
                None,
                None,
                t0,
            )
            .unwrap();

        // `parse_delegate_watch_option` distinguishes lifecycle-bound (`watch: true` -> Some(None))
        // from explicit timeout (`watch_timeout_ms: 5000` -> Some(Some(5000))) and disabled (None).
        assert_eq!(
            crate::delegation::parse_delegate_watch_option(&serde_json::json!({ "watch": true })),
            Ok(Some(None))
        );
        assert_eq!(
            crate::delegation::parse_delegate_watch_option(&serde_json::json!({
                "watch": true,
                "watch_timeout_ms": 5_000
            })),
            Ok(Some(Some(5_000)))
        );
        assert_eq!(
            crate::delegation::parse_delegate_watch_option(&serde_json::json!({ "watch": false })),
            Ok(None)
        );
        assert!(
            crate::delegation::parse_delegate_watch_option(&serde_json::json!({
                "watch": false,
                "watch_timeout_ms": 5_000
            }))
            .is_err()
        );
        assert_eq!(normalize_watch_timeout_ms(None), Ok(None));
        assert_eq!(normalize_watch_timeout_ms(Some(5_000)), Ok(Some(5_000)));
        assert!(normalize_watch_timeout_ms(Some(MIN_WATCH_TIMEOUT_MS - 1)).is_err());

        // Keep `child_long` running while armed.
        db.update_thread_state_and_metrics(
            &child_long.id,
            &ThreadRunState::Running {
                action_summary: "running long task".into(),
            },
            &TurnMetrics::empty(),
            t0,
        )
        .unwrap();

        // 1. Default watch (`timeout_ms: None`) is lifecycle-bound (`expires_at_ms == i64::MAX`).
        let w_lifecycle = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_long.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: None,
            },
            None,
            t0,
        )
        .unwrap()
        .record()
        .clone();
        assert_eq!(w_lifecycle.state, WatchState::Armed);
        assert_eq!(
            w_lifecycle.expires_at_ms,
            LIFECYCLE_BOUND_WATCH_EXPIRES_AT_MS
        );

        // 2. Explicit timeout watch (`timeout_ms: Some(5_000)`) retains wall-clock deadline.
        let w_explicit = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_explicit.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(5_000),
            },
            None,
            t0,
        )
        .unwrap()
        .record()
        .clone();
        assert_eq!(w_explicit.state, WatchState::Armed);
        assert_eq!(w_explicit.expires_at_ms, t0 + 5_000);

        // At `t0 + 5_001`: ONLY the explicit-timeout watch expires to `TimedOut`;
        // the lifecycle-bound watch MUST remain `Armed`.
        let expired_5s = expire_timed_out_watches(&mut db, t0 + 5_001).unwrap();
        assert_eq!(expired_5s.len(), 1);
        assert_eq!(expired_5s[0].id, w_explicit.id);
        assert_eq!(expired_5s[0].state, WatchState::TimedOut);
        assert_eq!(
            expired_5s[0].terminal_outcome,
            Some(WatchTerminalOutcome::TimedOut)
        );
        assert_eq!(
            get_watch(&db, &w_lifecycle.id).unwrap().unwrap().state,
            WatchState::Armed
        );

        // Advance time by 24 hours (well past the legacy 29-minute timeout):
        // lifecycle-bound watch MUST still remain `Armed` while child runs.
        let t_24h = t0 + 24 * 60 * 60 * 1_000;
        let expired_24h = expire_timed_out_watches(&mut db, t_24h).unwrap();
        assert!(expired_24h.is_empty());
        assert_eq!(
            get_watch(&db, &w_lifecycle.id).unwrap().unwrap().state,
            WatchState::Armed
        );
        // Even at the `i64::MAX` sentinel boundary, lifecycle-bound watches never expire.
        assert!(expire_timed_out_watches(&mut db, i64::MAX).unwrap().is_empty());
        assert_eq!(
            get_watch(&db, &w_lifecycle.id).unwrap().unwrap().state,
            WatchState::Armed
        );

        // 3. Child finally reaches terminal `Completed` after 24 hours -> watch settles immediately
        // into `PendingDelivery(Succeeded)` and wakes the parent cleanly.
        let seq = db
            .append_transcript_item(
                &child_long.id,
                &TranscriptItem::assistant("long-final", "done after 24h", "刚刚", false),
                t_24h + 10,
            )
            .unwrap();
        db.update_thread_state_and_metrics(
            &child_long.id,
            &ThreadRunState::Completed,
            &TurnMetrics::empty(),
            t_24h + 15,
        )
        .unwrap();

        let settled = settle_armed_watches_for_target(
            &mut db,
            &child_long.id,
            WatchTerminalOutcome::Succeeded,
            Some(seq),
            None,
            t_24h + 20,
        )
        .unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].id, w_lifecycle.id);
        assert_eq!(settled[0].state, WatchState::PendingDelivery);
        assert_eq!(
            settled[0].terminal_outcome,
            Some(WatchTerminalOutcome::Succeeded)
        );
        assert_eq!(settled[0].result_cursor_seq, Some(seq));

        let claimed = claim_pending_watches_for_parent(&mut db, &parent.id, t_24h + 30).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, w_lifecycle.id);
        assert_eq!(claimed[0].state, WatchState::Delivering);

        let delivered = mark_watches_delivered(
            &mut db,
            std::slice::from_ref(&claimed[0].id),
            HarnessKind::Codex,
            &NativeAcceptanceEvidence::Codex {
                native_thread_id: "codex-parent-wo032".into(),
                turn_id: "turn-wake-wo032".into(),
                connection_generation: Some(1),
            },
            t_24h + 40,
        )
        .unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].state, WatchState::Delivered);
        assert_eq!(
            delivered[0].terminal_outcome,
            Some(WatchTerminalOutcome::Succeeded)
        );
    }

    #[test]
    fn wo032_lifecycle_bound_watch_reconciles_cleanly_across_restart_without_false_timeout() {
        let mut db = WorkbenchDb::open_in_memory().expect("open memory db");
        let t0 = 1_700_000_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\wo032-reconcile", t0)
            .unwrap();
        let parent = db
            .create_thread(&ws.id, "父会话", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let child_completed = db
            .create_thread(
                &ws.id,
                "崩溃前已完成子会话",
                HarnessKind::Codex,
                None,
                None,
                None,
                t0,
            )
            .unwrap();
        let child_crashed = db
            .create_thread(
                &ws.id,
                "崩溃中断子会话",
                HarnessKind::Pi,
                None,
                None,
                None,
                t0,
            )
            .unwrap();

        let seq = db
            .append_transcript_item(
                &child_completed.id,
                &TranscriptItem::assistant("a-wo032", "completed before crash", "刚刚", false),
                t0 + 10,
            )
            .unwrap();
        db.update_thread_state_and_metrics(
            &child_completed.id,
            &ThreadRunState::Completed,
            &TurnMetrics::empty(),
            t0 + 15,
        )
        .unwrap();
        db.update_thread_state_and_metrics(
            &child_crashed.id,
            &ThreadRunState::Running {
                action_summary: "running at crash".into(),
            },
            &TurnMetrics::empty(),
            t0 + 15,
        )
        .unwrap();

        let w_done = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_completed.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: None,
            },
            None,
            t0 + 20,
        )
        .unwrap()
        .record()
        .clone();
        let w_crashed = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child_crashed.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: None,
            },
            None,
            t0 + 21,
        )
        .unwrap()
        .record()
        .clone();

        // Reboot 24 hours later: neither lifecycle-bound watch is falsely marked TimedOut;
        // completed child promotes to PendingDelivery and crashed running child settles as Interrupted.
        let report =
            reconcile_watches_on_startup(&mut db, t0 + 24 * 60 * 60 * 1_000).unwrap();
        assert!(report.armed_timed_out.is_empty());
        assert_eq!(report.armed_promoted_pending.len(), 1);
        assert_eq!(report.armed_promoted_pending[0].id, w_done.id);
        assert_eq!(report.armed_promoted_pending[0].result_cursor_seq, Some(seq));
        assert_eq!(report.armed_interrupted_cancelled.len(), 1);
        assert_eq!(report.armed_interrupted_cancelled[0].id, w_crashed.id);
        assert_eq!(
            report.armed_interrupted_cancelled[0].terminal_outcome,
            Some(WatchTerminalOutcome::Interrupted)
        );
        assert_eq!(report.pending_notify_thread_ids, vec![parent.id]);
    }

    #[test]
    fn active_watch_and_running_delegation_counts_track_parent_reclaim_blocker() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_797_760_000_000_i64;
        let ws = db
            .open_or_create_project("/tmp/watch-reclaim-gate", t0)
            .unwrap();
        let parent = db
            .create_thread(&ws.id, "主会话", HarnessKind::Agy, None, None, None, t0)
            .unwrap();
        let child = db
            .create_thread(
                &ws.id,
                "子会话",
                HarnessKind::Agy,
                None,
                None,
                None,
                t0 + 1,
            )
            .unwrap();

        assert_eq!(count_active_watches_for_notify_thread(&db, &parent.id), 0);
        assert_eq!(
            crate::delegation::count_active_delegations_for_parent(&db, &parent.id),
            0
        );

        let _reg = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: None,
            },
            None,
            t0 + 2,
        )
        .unwrap();
        assert_eq!(count_active_watches_for_notify_thread(&db, &parent.id), 1);

        cancel_undelivered_watches_for_target(&mut db, &child.id, "done", t0 + 3).unwrap();
        assert_eq!(count_active_watches_for_notify_thread(&db, &parent.id), 0);

        let del = crate::delegation::register_delegation(
            &mut db,
            &crate::delegation::RegisterDelegationRequest {
                caller_principal: format!("agy:{}", parent.id),
                request_id: "req-reclaim-gate-1".into(),
                payload_hash: "fnv1a128:test".into(),
                parent_thread_id: Some(parent.id.clone()),
                target_host_id: None,
                workspace_id: ws.id.clone(),
                harness: HarnessKind::Agy,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            t0 + 4,
        )
        .unwrap();
        crate::delegation::mark_dispatching(
            &mut db,
            &del.record().id,
            Some(&child.id),
            t0 + 4,
        )
        .unwrap();

        // Child thread is idle -> does not block parent reclaim when no watch is armed.
        assert_eq!(
            crate::delegation::count_active_delegations_for_parent(&db, &parent.id),
            0
        );
        // Once child thread transitions to running -> blocks parent reclaim.
        db.update_thread_state_and_metrics(
            &child.id,
            &ThreadRunState::Running {
                action_summary: "工作中".into(),
            },
            &TurnMetrics::empty(),
            t0 + 5,
        )
        .unwrap();
        assert_eq!(
            crate::delegation::count_active_delegations_for_parent(&db, &parent.id),
            1
        );
        // Settling child thread back to completed clears the blocker.
        db.update_thread_state_and_metrics(
            &child.id,
            &ThreadRunState::Completed,
            &TurnMetrics::empty(),
            t0 + 6,
        )
        .unwrap();
        assert_eq!(
            crate::delegation::count_active_delegations_for_parent(&db, &parent.id),
            0
        );
    }
}
