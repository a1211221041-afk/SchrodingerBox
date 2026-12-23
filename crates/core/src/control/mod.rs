//! Control-plane decoupling primitives (`M4-01`):
//! - Dedicated `oneshot` (`flume::bounded(1)`) request/response channels (never multiplexed over
//!   the shared MPMC event stream)
//! - Explicit multi-subscriber event registry (`EventSubscriptionRegistry`) with isolated bounded
//!   queues and `Lagged { missed_from_seq }` snapshot-resync signaling
//! - Non-blocking Harness turn launch guards (`PendingTurnLaunchGuard`) and Codex tool callback
//!   bindings (`CodexToolCallBinding`)

pub mod dispatch;
pub mod oneshot;
pub mod pipe;
pub mod subscription;

use std::fmt;
use std::time::Duration;

use flume::{Sender, TrySendError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delegation::{
    DelegationError, DelegationListFilter, DelegationPhase, DelegationRecord, ManualRetryRequest,
    NativeAcceptanceEvidence, RegisterDelegationOutcome, RegisterDelegationRequest,
};
use crate::model::HarnessKind;
use crate::peer::PeerInviteRedeemResponse;
use crate::watch::{
    RegisterWatchOutcome, RegisterWatchRequest, WatchError, WatchListFilter, WatchRecord,
};

pub use dispatch::{
    CodexToolCallBinding, PendingTurnLaunch, PendingTurnLaunchConflict, PendingTurnLaunchGuard,
};
pub use oneshot::{
    ControlEnvelope, ControlOneshotReceiver, ControlOneshotRecvError, ControlOneshotSender,
    control_oneshot,
};
pub use pipe::{
    ENV_SB_CLI_PATH, ENV_SB_CONTROL_PIPE, ENV_SB_SESSION_TOKEN, ENV_WORKBENCH_CLI_PATH,
    ENV_WORKBENCH_CONTROL_PIPE, ENV_WORKBENCH_SESSION_TOKEN, NamedPipeControlServer,
    PipeControlError, PipeControlRequest, PipeControlResponse, SessionCredential,
    SessionCredentialRegistry, TokenAuthError, discover_workbench_cli_binary,
    generate_random_bearer_token_hex, handle_pipe_request_line, next_control_pipe_name,
    send_pipe_control_request, send_raw_pipe_line,
};
pub use subscription::{
    EventSubscription, EventSubscriptionRegistry, PublishStats, SubscriberFrame, SubscriberId,
};

/// Default bounded capacity for the dedicated control-plane request channel.
pub const DEFAULT_CONTROL_CHANNEL_CAPACITY: usize = 128;
/// Default timeout for synchronous [`ControlClient`] calls.
pub const DEFAULT_CONTROL_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Control-plane commands exposed to authenticated local Named Pipe CLI sessions (`M4-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionControlCommand {
    DelegateStart,
    ThreadRead,
    ThreadSend,
    ThreadStatus,
    ThreadCancel,
    ThreadWatch,
    ThreadWatches,
}

/// Structured reply returned by `CoreWorker` for [`ControlRequest::ExecuteSessionTool`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionToolReply {
    pub ok: bool,
    pub status_code: u16,
    pub body: Value,
}

impl SessionToolReply {
    pub fn ok(body: Value) -> Self {
        Self {
            ok: true,
            status_code: 200,
            body,
        }
    }

    pub fn err(status_code: u16, body: Value) -> Self {
        Self {
            ok: false,
            status_code,
            body,
        }
    }
}

/// Typed request sent to `CoreWorker` over the dedicated control channel with a `oneshot` reply.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlRequest {
    RegisterDelegation(RegisterDelegationRequest),
    GetDelegation {
        delegation_id: String,
    },
    GetDelegationByKey {
        caller_principal: String,
        request_id: String,
    },
    ListDelegations {
        filter: DelegationListFilter,
    },
    MarkDelegationDispatching {
        delegation_id: String,
        child_thread_id: Option<String>,
    },
    MarkDelegationAccepted {
        delegation_id: String,
        child_thread_id: Option<String>,
        evidence: NativeAcceptanceEvidence,
    },
    MarkDelegationTerminal {
        delegation_id: String,
        phase: DelegationPhase,
        result_cursor_seq: Option<i64>,
        error_message: Option<String>,
    },
    CancelDelegation {
        delegation_id: String,
        reason: Option<String>,
    },
    ReconcileInFlightDelegations {
        reason: String,
    },
    CreateManualRetryAttempt(ManualRetryRequest),
    /// Registers a durable Watch for `target_thread_id -> notify_thread_id` (`M5-01`/`M5-02`).
    RegisterWatch(RegisterWatchRequest),
    /// Fetches a single watch record by ID.
    GetWatch {
        watch_id: String,
    },
    /// Lists persisted watches matching `filter`.
    ListWatches {
        filter: WatchListFilter,
    },
    /// Immediately cancels all undelivered watches bound to `target_thread_id` (`M5-03`).
    CancelWatchesForTarget {
        target_thread_id: String,
        reason: Option<String>,
    },
    /// Verified Pi / agy CLI Named Pipe control call (caller identity resolved solely from token).
    ExecuteSessionTool {
        caller_thread_id: String,
        harness: HarnessKind,
        caller_principal: String,
        command: SessionControlCommand,
        arguments: Value,
    },
    /// Authenticated remote Peer RPC request dispatched over mTLS (`M6-04`/`M6-05`/`WO-119A-1`).
    PeerRpcCall {
        caller_host_id: String,
        caller_fp: String,
        conn_id: u64,
        method: String,
        params: Value,
    },
    /// Checks whether at least one active (unconsumed, unexpired) `sbpair2:` invite exists (`WO-130`).
    HasActivePeerInvite,
    /// Atomically redeems a first-time `sbpair2:` remote enrollment over `sb-pair/1` (`WO-130`).
    ///
    /// `peer_host_id` and `peer_cert_fp` MUST be derived exclusively from the verified TLS 1.3
    /// client certificate, never from untrusted client JSON fields.
    RedeemPeerInviteEnrollment {
        invite_id: String,
        secret: String,
        peer_host_id: String,
        peer_cert_fp: String,
        peer_display_name: String,
    },
}

/// Structured reply returned by `CoreWorker` for [`ControlRequest::PeerRpcCall`] (`M6-04`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerRpcControlReply {
    pub ok: bool,
    pub status_code: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

impl PeerRpcControlReply {
    pub fn ok(result: Value) -> Self {
        Self {
            ok: true,
            status_code: 200,
            error_code: None,
            error_message: None,
            result: Some(result),
        }
    }

    pub fn err(
        status_code: u16,
        error_code: impl Into<String>,
        error_message: impl Into<String>,
    ) -> Self {
        Self {
            ok: false,
            status_code,
            error_code: Some(error_code.into()),
            error_message: Some(error_message.into()),
            result: None,
        }
    }

    pub fn err_with_result(
        status_code: u16,
        error_code: impl Into<String>,
        error_message: impl Into<String>,
        result: Value,
    ) -> Self {
        Self {
            ok: false,
            status_code,
            error_code: Some(error_code.into()),
            error_message: Some(error_message.into()),
            result: Some(result),
        }
    }
}

/// Typed reply returned strictly over the caller's dedicated `oneshot` channel.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlResponse {
    DelegationRegistered(RegisterDelegationOutcome),
    Delegation(Option<DelegationRecord>),
    DelegationUpdated(DelegationRecord),
    Delegations(Vec<DelegationRecord>),
    ReconciledDelegations(Vec<DelegationRecord>),
    WatchRegistered(RegisterWatchOutcome),
    Watch(Option<WatchRecord>),
    Watches(Vec<WatchRecord>),
    WatchesUpdated(Vec<WatchRecord>),
    SessionToolResult(SessionToolReply),
    PeerRpcResult(PeerRpcControlReply),
    HasActivePeerInvite(bool),
    PeerInviteRedeemed(PeerInviteRedeemResponse),
}

/// Error returned by [`ControlClient`] RPC calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlError {
    Delegation(DelegationError),
    Watch(WatchError),
    Backpressure,
    Disconnected,
    Timeout,
    UnexpectedResponse(&'static str),
}

impl ControlError {
    /// Returns an HTTP-style status code suitable for CLI / Peer RPC / dynamicTools error payloads.
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::Delegation(err) => err.status_code(),
            Self::Watch(err) => err.status_code(),
            Self::Backpressure => 429,
            Self::Disconnected => 503,
            Self::Timeout => 504,
            Self::UnexpectedResponse(_) => 500,
        }
    }
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Delegation(err) => write!(f, "{err}"),
            Self::Watch(err) => write!(f, "{err}"),
            Self::Backpressure => write!(f, "control channel full (backpressure)"),
            Self::Disconnected => write!(f, "core runtime control channel disconnected"),
            Self::Timeout => write!(f, "control request timed out"),
            Self::UnexpectedResponse(expected) => {
                write!(f, "unexpected control response (expected {expected})")
            }
        }
    }
}

impl std::error::Error for ControlError {}

impl From<DelegationError> for ControlError {
    fn from(value: DelegationError) -> Self {
        Self::Delegation(value)
    }
}

impl From<WatchError> for ControlError {
    fn from(value: WatchError) -> Self {
        Self::Watch(value)
    }
}

/// Envelope queued on the core worker's dedicated control channel.
pub type ControlCall = ControlEnvelope<ControlRequest, Result<ControlResponse, ControlError>>;

/// Cloneable client handle for issuing `oneshot` control requests to `CoreWorker`.
#[derive(Clone)]
pub struct ControlClient {
    tx: Sender<ControlCall>,
}

impl fmt::Debug for ControlClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlClient").finish_non_exhaustive()
    }
}

impl ControlClient {
    pub(crate) fn new(tx: Sender<ControlCall>) -> Self {
        Self { tx }
    }

    /// Sends a control request and returns its dedicated `oneshot` receiver without blocking.
    pub fn send(
        &self,
        request: ControlRequest,
    ) -> Result<ControlOneshotReceiver<Result<ControlResponse, ControlError>>, ControlError> {
        let (envelope, rx) = ControlEnvelope::new(request);
        match self.tx.try_send(envelope) {
            Ok(()) => Ok(rx),
            Err(TrySendError::Full(_)) => Err(ControlError::Backpressure),
            Err(TrySendError::Disconnected(_)) => Err(ControlError::Disconnected),
        }
    }

    /// Synchronously executes a control request and awaits its `oneshot` reply up to `timeout`.
    pub fn call(
        &self,
        request: ControlRequest,
        timeout: Duration,
    ) -> Result<ControlResponse, ControlError> {
        let (envelope, rx) = ControlEnvelope::new(request);
        self.tx
            .send_timeout(envelope, timeout)
            .map_err(|err| match err {
                flume::SendTimeoutError::Timeout(_) => ControlError::Timeout,
                flume::SendTimeoutError::Disconnected(_) => ControlError::Disconnected,
            })?;
        match rx.recv_timeout(timeout) {
            Ok(resp) => resp,
            Err(ControlOneshotRecvError::Timeout) => Err(ControlError::Timeout),
            Err(ControlOneshotRecvError::Closed) => Err(ControlError::Disconnected),
        }
    }

    /// Asynchronously executes a control request and awaits its `oneshot` reply.
    pub async fn call_async(
        &self,
        request: ControlRequest,
    ) -> Result<ControlResponse, ControlError> {
        let (envelope, rx) = ControlEnvelope::new(request);
        self.tx
            .send_async(envelope)
            .await
            .map_err(|_| ControlError::Disconnected)?;
        match rx.recv_async().await {
            Ok(resp) => resp,
            Err(ControlOneshotRecvError::Timeout) => Err(ControlError::Timeout),
            Err(ControlOneshotRecvError::Closed) => Err(ControlError::Disconnected),
        }
    }

    pub fn register_delegation(
        &self,
        req: RegisterDelegationRequest,
    ) -> Result<RegisterDelegationOutcome, ControlError> {
        match self.call(
            ControlRequest::RegisterDelegation(req),
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::DelegationRegistered(outcome) => Ok(outcome),
            _ => Err(ControlError::UnexpectedResponse("DelegationRegistered")),
        }
    }

    pub fn get_delegation(
        &self,
        delegation_id: impl Into<String>,
    ) -> Result<Option<DelegationRecord>, ControlError> {
        match self.call(
            ControlRequest::GetDelegation {
                delegation_id: delegation_id.into(),
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::Delegation(rec) => Ok(rec),
            _ => Err(ControlError::UnexpectedResponse("Delegation")),
        }
    }

    pub fn get_delegation_by_key(
        &self,
        caller_principal: impl Into<String>,
        request_id: impl Into<String>,
    ) -> Result<Option<DelegationRecord>, ControlError> {
        match self.call(
            ControlRequest::GetDelegationByKey {
                caller_principal: caller_principal.into(),
                request_id: request_id.into(),
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::Delegation(rec) => Ok(rec),
            _ => Err(ControlError::UnexpectedResponse("Delegation")),
        }
    }

    pub fn list_delegations(
        &self,
        filter: DelegationListFilter,
    ) -> Result<Vec<DelegationRecord>, ControlError> {
        match self.call(
            ControlRequest::ListDelegations { filter },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::Delegations(list) => Ok(list),
            _ => Err(ControlError::UnexpectedResponse("Delegations")),
        }
    }

    pub fn mark_delegation_dispatching(
        &self,
        delegation_id: impl Into<String>,
        child_thread_id: Option<String>,
    ) -> Result<DelegationRecord, ControlError> {
        match self.call(
            ControlRequest::MarkDelegationDispatching {
                delegation_id: delegation_id.into(),
                child_thread_id,
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::DelegationUpdated(rec) => Ok(rec),
            _ => Err(ControlError::UnexpectedResponse("DelegationUpdated")),
        }
    }

    pub fn mark_delegation_accepted(
        &self,
        delegation_id: impl Into<String>,
        child_thread_id: Option<String>,
        evidence: NativeAcceptanceEvidence,
    ) -> Result<DelegationRecord, ControlError> {
        match self.call(
            ControlRequest::MarkDelegationAccepted {
                delegation_id: delegation_id.into(),
                child_thread_id,
                evidence,
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::DelegationUpdated(rec) => Ok(rec),
            _ => Err(ControlError::UnexpectedResponse("DelegationUpdated")),
        }
    }

    pub fn mark_delegation_terminal(
        &self,
        delegation_id: impl Into<String>,
        phase: DelegationPhase,
        result_cursor_seq: Option<i64>,
        error_message: Option<String>,
    ) -> Result<DelegationRecord, ControlError> {
        match self.call(
            ControlRequest::MarkDelegationTerminal {
                delegation_id: delegation_id.into(),
                phase,
                result_cursor_seq,
                error_message,
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::DelegationUpdated(rec) => Ok(rec),
            _ => Err(ControlError::UnexpectedResponse("DelegationUpdated")),
        }
    }

    pub fn cancel_delegation(
        &self,
        delegation_id: impl Into<String>,
        reason: Option<String>,
    ) -> Result<DelegationRecord, ControlError> {
        match self.call(
            ControlRequest::CancelDelegation {
                delegation_id: delegation_id.into(),
                reason,
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::DelegationUpdated(rec) => Ok(rec),
            _ => Err(ControlError::UnexpectedResponse("DelegationUpdated")),
        }
    }

    pub fn reconcile_in_flight_delegations(
        &self,
        reason: impl Into<String>,
    ) -> Result<Vec<DelegationRecord>, ControlError> {
        match self.call(
            ControlRequest::ReconcileInFlightDelegations {
                reason: reason.into(),
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::ReconciledDelegations(list) => Ok(list),
            _ => Err(ControlError::UnexpectedResponse("ReconciledDelegations")),
        }
    }

    pub fn create_manual_retry_attempt(
        &self,
        req: ManualRetryRequest,
    ) -> Result<RegisterDelegationOutcome, ControlError> {
        match self.call(
            ControlRequest::CreateManualRetryAttempt(req),
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::DelegationRegistered(outcome) => Ok(outcome),
            _ => Err(ControlError::UnexpectedResponse("DelegationRegistered")),
        }
    }

    pub fn register_watch(
        &self,
        req: RegisterWatchRequest,
    ) -> Result<RegisterWatchOutcome, ControlError> {
        match self.call(ControlRequest::RegisterWatch(req), DEFAULT_CONTROL_CALL_TIMEOUT)? {
            ControlResponse::WatchRegistered(outcome) => Ok(outcome),
            _ => Err(ControlError::UnexpectedResponse("WatchRegistered")),
        }
    }

    pub fn get_watch(&self, watch_id: impl Into<String>) -> Result<Option<WatchRecord>, ControlError> {
        match self.call(
            ControlRequest::GetWatch {
                watch_id: watch_id.into(),
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::Watch(rec) => Ok(rec),
            _ => Err(ControlError::UnexpectedResponse("Watch")),
        }
    }

    pub fn list_watches(&self, filter: WatchListFilter) -> Result<Vec<WatchRecord>, ControlError> {
        match self.call(
            ControlRequest::ListWatches { filter },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::Watches(list) => Ok(list),
            _ => Err(ControlError::UnexpectedResponse("Watches")),
        }
    }

    pub fn cancel_watches_for_target(
        &self,
        target_thread_id: impl Into<String>,
        reason: Option<String>,
    ) -> Result<Vec<WatchRecord>, ControlError> {
        match self.call(
            ControlRequest::CancelWatchesForTarget {
                target_thread_id: target_thread_id.into(),
                reason,
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )? {
            ControlResponse::WatchesUpdated(list) => Ok(list),
            _ => Err(ControlError::UnexpectedResponse("WatchesUpdated")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_oneshot_delivers_single_reply_and_reports_close() {
        let (tx, rx) = control_oneshot::<u64>();
        assert!(!tx.is_closed());
        tx.send(42).expect("deliver oneshot reply");
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)), Ok(42));

        let (tx_drop, rx_drop) = control_oneshot::<u64>();
        drop(tx_drop);
        assert_eq!(
            rx_drop.recv_timeout(Duration::from_secs(1)),
            Err(ControlOneshotRecvError::Closed)
        );
    }

    #[test]
    fn subscription_registry_isolates_multiple_subscribers_without_competing_consumption() {
        let registry = EventSubscriptionRegistry::<u64>::new();
        let sub_a = registry.subscribe(16);
        let sub_b = registry.subscribe(16);
        assert_eq!(registry.subscriber_count(), 2);

        for seq in 1..=5_u64 {
            let stats = registry.publish(seq, &(seq * 10));
            assert_eq!(stats.delivered, 2);
            assert_eq!(stats.newly_lagged, 0);
        }

        let got_a: Vec<u64> = sub_a
            .drain_ready()
            .into_iter()
            .map(|f| match f {
                SubscriberFrame::Event(v) => v,
                SubscriberFrame::Lagged { .. } => panic!("sub_a should not lag"),
            })
            .collect();
        let got_b: Vec<u64> = sub_b
            .drain_ready()
            .into_iter()
            .map(|f| match f {
                SubscriberFrame::Event(v) => v,
                SubscriberFrame::Lagged { .. } => panic!("sub_b should not lag"),
            })
            .collect();

        assert_eq!(got_a, vec![10, 20, 30, 40, 50]);
        assert_eq!(got_b, vec![10, 20, 30, 40, 50]);

        drop(sub_a);
        assert_eq!(registry.subscriber_count(), 1);
    }

    #[test]
    fn slow_subscriber_overflow_emits_lagged_marker_and_recovers_after_ack_resync() {
        let registry = EventSubscriptionRegistry::<u64>::new();
        let fast = registry.subscribe(32);
        let slow = registry.subscribe(3);

        for seq in 1..=8_u64 {
            let stats = registry.publish(seq, &seq);
            if seq <= 3 {
                assert_eq!(stats.delivered, 2);
                assert_eq!(stats.newly_lagged, 0);
            } else if seq == 4 {
                assert_eq!(stats.delivered, 1);
                assert_eq!(stats.newly_lagged, 1);
            } else {
                assert_eq!(stats.delivered, 1);
                assert_eq!(stats.already_lagged, 1);
            }
        }

        assert_eq!(fast.lagged_from_seq(), None);
        assert_eq!(slow.lagged_from_seq(), Some(4));

        let fast_events: Vec<u64> = fast
            .drain_ready()
            .into_iter()
            .map(|f| match f {
                SubscriberFrame::Event(v) => v,
                SubscriberFrame::Lagged { .. } => panic!("fast subscriber lagged"),
            })
            .collect();
        assert_eq!(fast_events, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        let slow_frames = slow.drain_ready();
        assert_eq!(
            slow_frames,
            vec![
                SubscriberFrame::Event(1),
                SubscriberFrame::Event(2),
                SubscriberFrame::Event(3),
                SubscriberFrame::Lagged { missed_from_seq: 4 },
            ]
        );

        // Until `ack_resync`, additional events are suppressed for the lagged subscriber.
        registry.publish(9, &9);
        assert_eq!(slow.try_recv(), None);
        assert_eq!(slow.lagged_from_seq(), Some(4));

        // After snapshot resync, ack_resync clears the lagged marker and resumes delivery.
        slow.ack_resync();
        assert_eq!(slow.lagged_from_seq(), None);

        registry.publish(10, &10);
        registry.publish(11, &11);
        assert_eq!(
            slow.drain_ready(),
            vec![SubscriberFrame::Event(10), SubscriberFrame::Event(11)]
        );
    }

    #[test]
    fn pending_turn_launch_guard_and_tool_call_binding_enforce_single_launch_and_generation() {
        let mut guard = PendingTurnLaunchGuard::new();
        let launch_1 = guard.begin_launch("thr-1", 10).expect("first launch ok");
        assert!(guard.has_pending("thr-1"));

        // Second concurrent launch on the same thread is rejected to prevent cross-turn race.
        let conflict = guard
            .begin_launch("thr-1", 10)
            .expect_err("second concurrent launch must fail");
        assert_eq!(conflict.thread_id, "thr-1");
        assert_eq!(conflict.existing, launch_1);

        // Stale connection generation is rejected.
        assert!(!guard.is_current("thr-1", launch_1, 11));
        assert!(guard.is_current("thr-1", launch_1, 10));

        // Cancelling generation 10 clears the pending slot and rejects late completion.
        let stale = guard.cancel_generation(10);
        assert_eq!(stale, vec!["thr-1".to_string()]);
        assert!(!guard.complete("thr-1", launch_1, 10));

        let launch_2 = guard.begin_launch("thr-1", 11).expect("new gen launch ok");
        assert!(guard.complete("thr-1", launch_2, 11));
        assert!(!guard.has_pending("thr-1"));

        let binding = CodexToolCallBinding::new(11, "native-t1", "turn-2", "call-9");
        assert!(binding.matches_live_turn(11, "native-t1", Some("turn-2")));
        assert!(!binding.matches_live_turn(10, "native-t1", Some("turn-2")));
        assert!(!binding.matches_live_turn(11, "native-t2", Some("turn-2")));
        assert!(!binding.matches_live_turn(11, "native-t1", Some("turn-3")));
    }
}
