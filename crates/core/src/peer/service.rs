//! Generic-stream symmetric Peer RPC server & client engine (`M6-04` / `M6-05`).
//!
//! Designed directly over `AuthenticatedServerStream<S>` / `AuthenticatedClientStream<S>`
//! (`S: AsyncRead + AsyncWrite + Unpin + Send + 'static`), so both M6 Tailscale TCP listeners
//! and M7 cloud Relay WSS tunnels reuse this exact service and client without modification.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

use super::grant::{PairingV2Payload, PeerInviteRedeemRequest, PeerInviteRedeemResponse};
use super::identity::{HostIdentity, encode_lower_hex};
use super::mtls::{
    AcceptedPeerStream, AuthenticatedClientStream, AuthenticatedServerStream, PeerMtlsAcceptor,
    PeerMtlsConnector, build_pair_enrollment_client_config, peer_server_name,
};
use super::policy::audit_remote_json_value;
use super::relay_client::{RelayTlsConfig, open_relay_dial_stream};
use super::rpc::{
    AuthorizedThreadViewSnapshot, ListRemoteThreadsParams, ListRemoteThreadsResponse,
    ListSharedWorkspacesResponse, METHOD_AUTHORIZE_THREAD_VIEW, METHOD_CREATE_THREAD,
    METHOD_DELEGATE_RECONCILE, METHOD_DELEGATE_START, METHOD_DELEGATE_STATUS,
    METHOD_GET_CAPABILITIES, METHOD_LIST_CHANGES, METHOD_LIST_DIR, METHOD_LIST_SHARED_WORKSPACES,
    METHOD_LIST_THREADS, METHOD_READ_FILE, METHOD_READ_THREAD, METHOD_RESOLVE_INTERACTION,
    METHOD_SUBSCRIBE_THREAD_VIEW, METHOD_THREAD_CANCEL, METHOD_THREAD_SEND,
    METHOD_THREAD_TRANSCRIPT_SNAPSHOT, METHOD_UNSUBSCRIBE_THREAD_VIEW, METHOD_UPDATE_THREAD_CONFIG,
    METHOD_WATCH_REGISTER, METHOD_WATCH_TERMINAL_CALLBACK, PeerPushEvent, PeerRpcError,
    PeerRpcFrame, ReadRemoteThreadParams, RemoteCapabilitiesResponse, RemoteCreateThreadParams,
    RemoteCreateThreadResponse, RemoteDelegateReconcileParams, RemoteDelegateReconcileResponse,
    RemoteDelegateStartParams, RemoteDelegateStartResponse, RemoteDelegateStatusParams,
    RemoteGetCapabilitiesParams, RemoteListChangesParams, RemoteListChangesResponse,
    RemoteListDirParams, RemoteListDirResponse, RemoteReadFileParams, RemoteReadFileResponse,
    RemoteResolveInteractionParams, RemoteResolveInteractionResponse, RemoteThreadCancelParams,
    RemoteThreadSendParams, RemoteThreadViewUpdate, RemoteUpdateThreadConfigParams,
    RemoteUpdateThreadConfigResponse, RemoteWatchRegisterParams, RemoteWatchRegisterResponse,
    SubscribeThreadViewParams, SubscribeThreadViewResponse, ThreadTranscriptSnapshotParams,
    UnsubscribeThreadViewParams, WatchTerminalCallbackParams, read_rpc_frame, write_rpc_frame,
};
use super::tailnet::bind_peer_tcp_listener;
use super::view_stream::{RemoteDeltaCoalescer, matches_remote_thread_view_filter};
use super::PeerError;
use crate::command::{CoreEvent, SequencedEvent};
use crate::control::{
    ControlClient, ControlRequest, ControlResponse, EventSubscription, EventSubscriptionRegistry,
    PeerRpcControlReply, SubscriberFrame,
};
use crate::model::TranscriptPage;
use crate::store::unix_epoch_ms;

const DEFAULT_RPC_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const PAIR_ENROLLMENT_MAX_FRAME_BYTES: usize = 16 * 1024;
const PAIR_ENROLLMENT_TIMEOUT: Duration = Duration::from_secs(15);
const PAIR_ENROLLMENT_DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_VIEW_SUBSCRIPTION_CAPACITY: usize = 64;
const MAX_VIEW_SUBSCRIPTION_CAPACITY: usize = 1024;
const STREAM_WRITE_QUEUE_CAPACITY: usize = 128;
const CLIENT_PUSH_QUEUE_CAPACITY: usize = 256;

static NEXT_PEER_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// Live server-side counters for Peer RPC traffic and remote view subscriptions (observability & tests).
#[derive(Debug, Default)]
pub struct PeerRpcServerMetrics {
    pub total_requests: AtomicUsize,
    pub list_threads_requests: AtomicUsize,
    pub read_thread_requests: AtomicUsize,
    pub delegate_start_requests: AtomicUsize,
    pub delegate_reconcile_requests: AtomicUsize,
    pub resolve_interaction_requests: AtomicUsize,
    pub snapshot_resync_requests: AtomicUsize,
    pub active_view_subscriptions: AtomicUsize,
    pub total_view_subscribes: AtomicUsize,
    pub total_view_unsubscribes: AtomicUsize,
}

impl PeerRpcServerMetrics {
    pub fn total_requests(&self) -> usize {
        self.total_requests.load(Ordering::Relaxed)
    }

    pub fn list_threads_requests(&self) -> usize {
        self.list_threads_requests.load(Ordering::Relaxed)
    }

    pub fn active_view_subscriptions(&self) -> usize {
        self.active_view_subscriptions.load(Ordering::Relaxed)
    }

    pub fn total_view_subscribes(&self) -> usize {
        self.total_view_subscribes.load(Ordering::Relaxed)
    }

    pub fn total_view_unsubscribes(&self) -> usize {
        self.total_view_unsubscribes.load(Ordering::Relaxed)
    }

    pub fn snapshot_resync_requests(&self) -> usize {
        self.snapshot_resync_requests.load(Ordering::Relaxed)
    }

    pub fn resolve_interaction_requests(&self) -> usize {
        self.resolve_interaction_requests.load(Ordering::Relaxed)
    }
}

/// Server-side backend wiring Peer RPC requests into a `CoreRuntime`'s `ControlClient`
/// and `EventSubscriptionRegistry`.
#[derive(Clone)]
pub struct PeerRpcBackend {
    local_host_id: String,
    control: ControlClient,
    subscriptions: EventSubscriptionRegistry<SequencedEvent>,
    metrics: Arc<PeerRpcServerMetrics>,
}

impl PeerRpcBackend {
    pub fn new(
        local_host_id: impl Into<String>,
        control: ControlClient,
        subscriptions: EventSubscriptionRegistry<SequencedEvent>,
    ) -> Self {
        Self {
            local_host_id: local_host_id.into(),
            control,
            subscriptions,
            metrics: Arc::new(PeerRpcServerMetrics::default()),
        }
    }

    pub fn local_host_id(&self) -> &str {
        &self.local_host_id
    }

    pub fn metrics(&self) -> &Arc<PeerRpcServerMetrics> {
        &self.metrics
    }

    pub fn subscriptions(&self) -> &EventSubscriptionRegistry<SequencedEvent> {
        &self.subscriptions
    }

    async fn call_core(
        &self,
        caller_host_id: &str,
        caller_fp: &str,
        conn_id: u64,
        method: &str,
        params: Value,
    ) -> PeerRpcControlReply {
        match self
            .control
            .call_async(ControlRequest::PeerRpcCall {
                caller_host_id: caller_host_id.to_string(),
                caller_fp: caller_fp.to_string(),
                conn_id,
                method: method.to_string(),
                params,
            })
            .await
        {
            Ok(ControlResponse::PeerRpcResult(reply)) => reply,
            Ok(_) => PeerRpcControlReply::err(
                500,
                "internal_error",
                "unexpected control response for PeerRpcCall",
            ),
            Err(err) => PeerRpcControlReply::err(
                err.status_code(),
                "control_error",
                err.to_string(),
            ),
        }
    }

    pub(crate) async fn has_active_peer_invite(&self) -> bool {
        matches!(
            self.control
                .call_async(ControlRequest::HasActivePeerInvite)
                .await,
            Ok(ControlResponse::HasActivePeerInvite(true))
        )
    }

    pub(crate) async fn redeem_peer_invite_enrollment(
        &self,
        invite_id: String,
        secret: String,
        peer_host_id: String,
        peer_cert_fp: String,
        peer_display_name: String,
    ) -> PeerInviteRedeemResponse {
        match self
            .control
            .call_async(ControlRequest::RedeemPeerInviteEnrollment {
                invite_id,
                secret,
                peer_host_id,
                peer_cert_fp,
                peer_display_name,
            })
            .await
        {
            Ok(ControlResponse::PeerInviteRedeemed(resp)) => resp,
            Ok(_) => PeerInviteRedeemResponse::err(
                "internal_error",
                "unexpected control response for RedeemPeerInviteEnrollment",
            ),
            Err(err) => PeerInviteRedeemResponse::err("control_error", err.to_string()),
        }
    }
}

struct ActiveRemoteViewSub {
    resync_tx: mpsc::UnboundedSender<()>,
    task: JoinHandle<()>,
}

fn decode_hex_32(hex: &str) -> Result<[u8; 32], PeerError> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 {
        return Err(PeerError::InvalidInput(
            "pairing secret must be 64 hex characters".into(),
        ));
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = (bytes[i * 2] as char)
            .to_digit(16)
            .ok_or_else(|| PeerError::InvalidInput("invalid hex in pairing secret".into()))?;
        let lo = (bytes[i * 2 + 1] as char)
            .to_digit(16)
            .ok_or_else(|| PeerError::InvalidInput("invalid hex in pairing secret".into()))?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Ok(out)
}

fn encode_pairing_secret_b64(secret_hex: &str) -> Result<String, PeerError> {
    let raw = decode_hex_32(secret_hex)?;
    Ok(URL_SAFE_NO_PAD.encode(raw))
}

fn decode_pairing_secret_b64(secret_b64: &str) -> Result<String, PeerError> {
    let trimmed = secret_b64.trim();
    let decoded = URL_SAFE_NO_PAD
        .decode(trimmed.as_bytes())
        .or_else(|_| URL_SAFE.decode(trimmed.as_bytes()))
        .or_else(|_| STANDARD.decode(trimmed.as_bytes()))
        .map_err(|err| PeerError::InvalidInput(format!("invalid secret_b64: {err}")))?;
    if decoded.len() == 32 {
        return Ok(encode_lower_hex(&decoded));
    }
    if decoded.len() == 64 && decoded.iter().all(|b| b.is_ascii_hexdigit()) {
        return Ok(String::from_utf8_lossy(&decoded).to_ascii_lowercase());
    }
    Err(PeerError::InvalidInput(
        "secret_b64 must decode to 32 raw bytes".into(),
    ))
}

async fn read_bounded_json_frame<R, T>(reader: &mut R, max_bytes: usize) -> Result<T, PeerError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .map_err(|err| PeerError::Io(format!("failed reading enrollment frame length: {err}")))?;
    let frame_len = u32::from_be_bytes(len_buf) as usize;
    if frame_len == 0 || frame_len > max_bytes {
        return Err(PeerError::InvalidInput(format!(
            "enrollment frame length {frame_len} out of bounds (1..={max_bytes})"
        )));
    }
    let mut payload = vec![0u8; frame_len];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|err| PeerError::Io(format!("failed reading enrollment frame body: {err}")))?;
    serde_json::from_slice(&payload)
        .map_err(|err| PeerError::InvalidInput(format!("invalid enrollment JSON frame: {err}")))
}

async fn write_bounded_json_frame<W, T>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), PeerError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(value)
        .map_err(|err| PeerError::InvalidInput(format!("encode enrollment JSON frame: {err}")))?;
    if payload.is_empty() || payload.len() > max_bytes {
        return Err(PeerError::InvalidInput(format!(
            "enrollment response frame length {} out of bounds (1..={max_bytes})",
            payload.len()
        )));
    }
    let len_buf = (payload.len() as u32).to_be_bytes();
    writer
        .write_all(&len_buf)
        .await
        .map_err(|err| PeerError::Io(format!("write enrollment frame length failed: {err}")))?;
    writer
        .write_all(&payload)
        .await
        .map_err(|err| PeerError::Io(format!("write enrollment frame body failed: {err}")))?;
    writer
        .flush()
        .await
        .map_err(|err| PeerError::Io(format!("flush enrollment frame failed: {err}")))?;
    Ok(())
}

/// Handles a single-shot `sb-pair/1` remote enrollment exchange over a verified TLS 1.3 stream,
/// then immediately closes the stream. Never enters everyday Peer RPC dispatch (`WO-130`).
pub async fn handle_pair_enrollment_stream<S>(
    mut stream: tokio_rustls::server::TlsStream<S>,
    peer_host_id: String,
    peer_cert_fp: String,
    backend: Arc<PeerRpcBackend>,
) -> Result<(), PeerError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let result = tokio::time::timeout(PAIR_ENROLLMENT_TIMEOUT, async {
        let req: PeerInviteRedeemRequest =
            match read_bounded_json_frame(&mut stream, PAIR_ENROLLMENT_MAX_FRAME_BYTES).await {
                Ok(req) => req,
                Err(err) => {
                    let resp = PeerInviteRedeemResponse::err("invalid_request", err.to_string());
                    let _ = write_bounded_json_frame(
                        &mut stream,
                        &resp,
                        PAIR_ENROLLMENT_MAX_FRAME_BYTES,
                    )
                    .await;
                    let _ = stream.shutdown().await;
                    return Err(err);
                }
            };

        let resp = match decode_pairing_secret_b64(&req.secret_b64) {
            Ok(secret_hex) => {
                backend
                    .redeem_peer_invite_enrollment(
                        req.invite_id,
                        secret_hex,
                        peer_host_id,
                        peer_cert_fp,
                        req.peer_display_name,
                    )
                    .await
            }
            Err(err) => PeerInviteRedeemResponse::err("secret_mismatch", err.to_string()),
        };

        write_bounded_json_frame(&mut stream, &resp, PAIR_ENROLLMENT_MAX_FRAME_BYTES).await?;
        let _ = stream.shutdown().await;
        Ok(())
    })
    .await;

    match result {
        Ok(inner) => inner,
        Err(_) => {
            let _ = stream.shutdown().await;
            Err(PeerError::Io(
                "sb-pair/1 enrollment stream timed out".into(),
            ))
        }
    }
}

/// Redeems a decoded `sbpair2:` invite over an already-connected raw async stream `S`
/// (direct TCP or WSS `sb-relay` `WsOpaqueStream`) using the `sb-pair/1` TLS 1.3 handshake (`WO-130`).
pub async fn redeem_peer_invite_over_stream<S>(
    identity: &HostIdentity,
    invite: &PairingV2Payload,
    device_name: &str,
    raw_stream: S,
) -> Result<PeerInviteRedeemResponse, PeerError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let display_name = device_name.trim();
    if display_name.is_empty() {
        return Err(PeerError::InvalidInput(
            "device_name must not be empty".into(),
        ));
    }
    let config = Arc::new(build_pair_enrollment_client_config(
        identity,
        &invite.issuer_host_id,
        &invite.issuer_fp,
    )?);
    let connector = TlsConnector::from(config);
    let server_name = peer_server_name(&invite.issuer_host_id)?;
    let secret_b64 = encode_pairing_secret_b64(&invite.secret)?;

    tokio::time::timeout(PAIR_ENROLLMENT_TIMEOUT, async {
        let mut tls = connector.connect(server_name, raw_stream).await.map_err(|err| {
            let is_tls_error = err
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                .is_some();
            if is_tls_error {
                PeerError::TrustRejected(format!("sb-pair/1 TLS handshake failed: {err}"))
            } else {
                PeerError::Io(format!("sb-pair/1 transport failed during handshake: {err}"))
            }
        })?;

        let req = PeerInviteRedeemRequest {
            invite_id: invite.invite_id.clone(),
            secret_b64,
            peer_display_name: display_name.to_string(),
        };
        write_bounded_json_frame(&mut tls, &req, PAIR_ENROLLMENT_MAX_FRAME_BYTES).await?;
        let resp: PeerInviteRedeemResponse =
            read_bounded_json_frame(&mut tls, PAIR_ENROLLMENT_MAX_FRAME_BYTES).await?;
        let _ = tls.shutdown().await;
        Ok(resp)
    })
    .await
    .map_err(|_| PeerError::Io("sb-pair/1 enrollment request timed out".into()))?
}

/// Redeems a decoded `sbpair2:` invite over TLS (`sb-pair/1`), trying direct TCP endpoints first
/// and automatically falling back to `invite.relay_url` (`WSS /dial/<issuer_host_id>`) when
/// direct endpoints are unavailable (`WO-130`).
pub async fn redeem_peer_invite_over_tls(
    identity: &HostIdentity,
    invite: &PairingV2Payload,
    device_name: &str,
    relay_tls: &RelayTlsConfig,
) -> Result<PeerInviteRedeemResponse, PeerError> {
    let mut last_direct_err: Option<PeerError> = None;

    for ep in &invite.endpoints {
        let trimmed = ep.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tcp = match tokio::time::timeout(
            PAIR_ENROLLMENT_DIRECT_CONNECT_TIMEOUT,
            TcpStream::connect(trimmed),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                last_direct_err = Some(PeerError::Io(format!(
                    "connect to invite endpoint '{trimmed}' failed: {err}"
                )));
                continue;
            }
            Err(_) => {
                last_direct_err = Some(PeerError::Io(format!(
                    "connect to invite endpoint '{trimmed}' timed out"
                )));
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        match redeem_peer_invite_over_stream(identity, invite, device_name, tcp).await {
            Ok(resp) => return Ok(resp),
            Err(err @ PeerError::TrustRejected(_)) => return Err(err),
            Err(err) => last_direct_err = Some(err),
        }
    }

    if let Some(relay_url) = invite
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let stream =
            open_relay_dial_stream(relay_url, &invite.issuer_host_id, relay_tls).await?;
        return redeem_peer_invite_over_stream(identity, invite, device_name, stream).await;
    }

    if let Some(err) = last_direct_err {
        return Err(err);
    }

    Err(PeerError::Io(format!(
        "invite '{}' has no reachable endpoints or relay_url",
        invite.invite_id
    )))
}

/// Performs an ALPN-routed TLS 1.3 server handshake over any generic async stream `S`
/// (reused identically by M6 Tailscale TCP and M7 Relay WSS tunnels):
/// - `workbench-peer/1` -> everyday mTLS Peer RPC (`serve_mtls_stream`)
/// - `sb-pair/1` -> single-shot first-time enrollment (`handle_pair_enrollment_stream`) ONLY when
///   an active unconsumed invite exists on this host.
pub async fn accept_and_serve_stream<S>(
    acceptor: &PeerMtlsAcceptor,
    raw_stream: S,
    backend: Arc<PeerRpcBackend>,
) -> Result<(), PeerError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let backend_check = Arc::clone(&backend);
    match acceptor
        .accept_alpn(raw_stream, move || async move {
            backend_check.has_active_peer_invite().await
        })
        .await?
    {
        AcceptedPeerStream::PeerRpc(authed) => serve_mtls_stream(authed, backend).await,
        AcceptedPeerStream::PairEnrollment {
            stream,
            peer_host_id,
            peer_cert_fp,
        } => handle_pair_enrollment_stream(stream, peer_host_id, peer_cert_fp, backend).await,
    }
}

/// Serves multiplexed Peer RPC frames on an already-authenticated mTLS server stream `S`.
pub async fn serve_mtls_stream<S>(
    stream: AuthenticatedServerStream<S>,
    backend: Arc<PeerRpcBackend>,
) -> Result<(), PeerError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let caller_host_id = stream.peer().host_id.clone();
    let caller_fp = stream.peer().cert_sha256.clone();
    let conn_id = NEXT_PEER_CONN_ID.fetch_add(1, Ordering::Relaxed);
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (out_tx, mut out_rx) = mpsc::channel::<PeerRpcFrame>(STREAM_WRITE_QUEUE_CAPACITY);

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if write_rpc_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    let active_subs: Arc<Mutex<HashMap<u64, ActiveRemoteViewSub>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let next_sub_id = Arc::new(AtomicU64::new(1));

    let loop_result: Result<(), PeerError> = loop {
        let frame = match read_rpc_frame(&mut reader).await {
            Ok(Some(f)) => f,
            Ok(None) => break Ok(()),
            Err(err) => break Err(err),
        };

        match frame {
            PeerRpcFrame::Request { id, method, params } => {
                backend.metrics.total_requests.fetch_add(1, Ordering::Relaxed);
                match method.as_str() {
                    METHOD_LIST_THREADS => {
                        backend
                            .metrics
                            .list_threads_requests
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    METHOD_READ_THREAD => {
                        backend
                            .metrics
                            .read_thread_requests
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    METHOD_DELEGATE_START => {
                        backend
                            .metrics
                            .delegate_start_requests
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    METHOD_DELEGATE_RECONCILE => {
                        backend
                            .metrics
                            .delegate_reconcile_requests
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    METHOD_RESOLVE_INTERACTION => {
                        backend
                            .metrics
                            .resolve_interaction_requests
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    METHOD_THREAD_TRANSCRIPT_SNAPSHOT => {
                        backend
                            .metrics
                            .snapshot_resync_requests
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }

                // Hard security boundary: audit EVERY incoming RPC parameter tree against
                // `policy::FORBIDDEN_REMOTE_FIELDS` BEFORE any deserialization or CoreWorker hop.
                if let Err(rej) = audit_remote_json_value(&params) {
                    let resp = PeerRpcFrame::Response {
                        id,
                        ok: false,
                        status_code: rej.status_code,
                        error_code: Some(rej.code),
                        error_message: Some(rej.reason),
                        result: None,
                    };
                    if out_tx.send(resp).await.is_err() {
                        break Ok(());
                    }
                    continue;
                }

                let backend_c = Arc::clone(&backend);
                let out_tx_c = out_tx.clone();
                let caller_c = caller_host_id.clone();
                let caller_fp_c = caller_fp.clone();
                let active_subs_c = Arc::clone(&active_subs);
                let next_sub_id_c = Arc::clone(&next_sub_id);

                tokio::spawn(async move {
                    let reply = dispatch_server_request(
                        &backend_c,
                        &caller_c,
                        &caller_fp_c,
                        conn_id,
                        &method,
                        params,
                        &out_tx_c,
                        &active_subs_c,
                        &next_sub_id_c,
                    )
                    .await;
                    let frame = PeerRpcFrame::Response {
                        id,
                        ok: reply.ok,
                        status_code: reply.status_code,
                        error_code: reply.error_code,
                        error_message: reply.error_message,
                        result: reply.result,
                    };
                    let _ = out_tx_c.send(frame).await;
                });
            }
            PeerRpcFrame::Response { .. } | PeerRpcFrame::Event { .. } => {
                // Server connections only process incoming requests.
            }
        }
    };

    // Connection teardown: immediately abort and release every active view subscription.
    let drained: Vec<ActiveRemoteViewSub> = {
        let mut guard = active_subs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.drain().map(|(_, sub)| sub).collect()
    };
    let dropped_count = drained.len();
    for sub in drained {
        sub.task.abort();
    }
    if dropped_count > 0 {
        backend
            .metrics
            .active_view_subscriptions
            .fetch_sub(dropped_count, Ordering::Relaxed);
        backend
            .metrics
            .total_view_unsubscribes
            .fetch_add(dropped_count, Ordering::Relaxed);
    }

    drop(out_tx);
    let _ = writer_task.await;
    loop_result
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_server_request(
    backend: &Arc<PeerRpcBackend>,
    caller_host_id: &str,
    caller_fp: &str,
    conn_id: u64,
    method: &str,
    params: Value,
    out_tx: &mpsc::Sender<PeerRpcFrame>,
    active_subs: &Arc<Mutex<HashMap<u64, ActiveRemoteViewSub>>>,
    next_sub_id: &Arc<AtomicU64>,
) -> PeerRpcControlReply {
    match method {
        // Internal-only control method; MUST NEVER be directly reachable from the wire.
        METHOD_AUTHORIZE_THREAD_VIEW => PeerRpcControlReply::err(
            404,
            "unknown_method",
            format!("unsupported Peer RPC method '{METHOD_AUTHORIZE_THREAD_VIEW}'"),
        ),
        METHOD_SUBSCRIBE_THREAD_VIEW => {
            let parsed: SubscribeThreadViewParams = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(err) => {
                    let code = if err.to_string().contains("unknown field") {
                        "unknown_field"
                    } else {
                        "invalid_payload"
                    };
                    return PeerRpcControlReply::err(400, code, err.to_string());
                }
            };
            let queue_cap = parsed
                .queue_capacity
                .unwrap_or(DEFAULT_VIEW_SUBSCRIPTION_CAPACITY)
                .clamp(1, MAX_VIEW_SUBSCRIPTION_CAPACITY);

            // Register filtered subscriber BEFORE capturing the initial snapshot so zero live
            // updates occurring during snapshot capture are missed, while unrelated threads
            // consume 0 queue slots and never cause `Lagged` (`WO-119B`).
            let filter_tid = parsed.thread_id.trim().to_string();
            let filter_caller = caller_host_id.to_string();
            let event_sub = backend.subscriptions.subscribe_filtered(queue_cap, move |ev| {
                matches_remote_thread_view_filter(&filter_tid, &filter_caller, ev)
            });

            let auth_reply = backend
                .call_core(
                    caller_host_id,
                    caller_fp,
                    conn_id,
                    METHOD_AUTHORIZE_THREAD_VIEW,
                    params,
                )
                .await;
            if !auth_reply.ok {
                drop(event_sub);
                return auth_reply;
            }
            let Some(result_val) = auth_reply.result else {
                drop(event_sub);
                return PeerRpcControlReply::err(
                    500,
                    "internal_error",
                    "missing thread view snapshot payload",
                );
            };
            let snapshot_bundle: AuthorizedThreadViewSnapshot =
                match serde_json::from_value(result_val) {
                    Ok(v) => v,
                    Err(err) => {
                        drop(event_sub);
                        return PeerRpcControlReply::err(
                            500,
                            "internal_error",
                            format!("failed to decode thread view snapshot: {err}"),
                        );
                    }
                };

            let sub_id = next_sub_id.fetch_add(1, Ordering::Relaxed);
            let target_thread_id = snapshot_bundle.thread.thread_id.clone();
            let target_shared_workspace_id = snapshot_bundle.thread.shared_workspace_id.clone();
            let target_project_id = snapshot_bundle.project_id.clone();
            let grant_expires_at_ms = snapshot_bundle.grant_expires_at_ms;
            let host_id = snapshot_bundle.host_id.clone();
            let (resync_tx, resync_rx) = mpsc::unbounded_channel::<()>();

            {
                let mut guard = active_subs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let task = spawn_thread_view_forwarder(
                    sub_id,
                    caller_host_id.to_string(),
                    host_id.clone(),
                    target_thread_id,
                    target_shared_workspace_id,
                    target_project_id,
                    grant_expires_at_ms,
                    event_sub,
                    resync_rx,
                    out_tx.clone(),
                    Arc::downgrade(active_subs),
                    Arc::clone(&backend.metrics),
                );
                guard.insert(sub_id, ActiveRemoteViewSub { resync_tx, task });
                backend
                    .metrics
                    .active_view_subscriptions
                    .fetch_add(1, Ordering::Relaxed);
                backend
                    .metrics
                    .total_view_subscribes
                    .fetch_add(1, Ordering::Relaxed);
            }

            let response = SubscribeThreadViewResponse {
                host_id,
                subscription_id: sub_id,
                thread: snapshot_bundle.thread,
                snapshot: snapshot_bundle.snapshot,
                pending_interactions: snapshot_bundle.pending_interactions,
            };
            PeerRpcControlReply::ok(serde_json::to_value(response).unwrap_or_else(|_| json!({})))
        }
        METHOD_UNSUBSCRIBE_THREAD_VIEW => {
            let parsed: UnsubscribeThreadViewParams = match serde_json::from_value(params) {
                Ok(v) => v,
                Err(err) => {
                    return PeerRpcControlReply::err(400, "invalid_payload", err.to_string());
                }
            };
            let removed = {
                let mut guard = active_subs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.remove(&parsed.subscription_id)
            };
            if let Some(sub) = removed {
                sub.task.abort();
                backend
                    .metrics
                    .active_view_subscriptions
                    .fetch_sub(1, Ordering::Relaxed);
                backend
                    .metrics
                    .total_view_unsubscribes
                    .fetch_add(1, Ordering::Relaxed);
                PeerRpcControlReply::ok(json!({
                    "unsubscribed": true,
                    "subscription_id": parsed.subscription_id,
                }))
            } else {
                PeerRpcControlReply::ok(json!({
                    "unsubscribed": false,
                    "subscription_id": parsed.subscription_id,
                }))
            }
        }
        METHOD_THREAD_TRANSCRIPT_SNAPSHOT => {
            let ack_sub_id = params
                .get("ack_subscription_id")
                .and_then(Value::as_u64);
            let reply = backend
                .call_core(
                    caller_host_id,
                    caller_fp,
                    conn_id,
                    METHOD_THREAD_TRANSCRIPT_SNAPSHOT,
                    params,
                )
                .await;
            if reply.ok
                && let Some(sub_id) = ack_sub_id
            {
                let guard = active_subs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(sub) = guard.get(&sub_id) {
                    let _ = sub.resync_tx.send(());
                }
            }
            reply
        }
        other => {
            backend
                .call_core(caller_host_id, caller_fp, conn_id, other, params)
                .await
        }
    }
}

async fn send_thread_view_updates(
    out_tx: &mpsc::Sender<PeerRpcFrame>,
    subscription_id: u64,
    host_id: &str,
    thread_id: &str,
    grant_expires_at_ms: Option<i64>,
    updates: Vec<RemoteThreadViewUpdate>,
) -> bool {
    for update in updates {
        if grant_expires_at_ms.is_some_and(|exp| unix_epoch_ms() >= exp) {
            return false;
        }
        let push = PeerRpcFrame::Event {
            event: PeerPushEvent::ThreadViewUpdate {
                subscription_id,
                host_id: host_id.to_string(),
                thread_id: thread_id.to_string(),
                update,
            },
        };
        if out_tx.send(push).await.is_err() {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn spawn_thread_view_forwarder(
    subscription_id: u64,
    caller_host_id: String,
    host_id: String,
    target_thread_id: String,
    target_shared_workspace_id: String,
    target_project_id: String,
    grant_expires_at_ms: Option<i64>,
    subscription: EventSubscription<SequencedEvent>,
    mut resync_rx: mpsc::UnboundedReceiver<()>,
    out_tx: mpsc::Sender<PeerRpcFrame>,
    active_subs: Weak<Mutex<HashMap<u64, ActiveRemoteViewSub>>>,
    metrics: Arc<PeerRpcServerMetrics>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let expiry_deadline: Option<tokio::time::Instant> = grant_expires_at_ms.map(|exp_ms| {
            let remaining_ms = exp_ms.saturating_sub(unix_epoch_ms()).max(0) as u64;
            tokio::time::Instant::now() + Duration::from_millis(remaining_ms)
        });
        let mut coalescer = RemoteDeltaCoalescer::default();

        loop {
            if grant_expires_at_ms.is_some_and(|exp| unix_epoch_ms() >= exp) {
                coalescer.clear();
                break;
            }
            let coalesce_deadline = coalescer.deadline();
            tokio::select! {
                biased;
                _ = async {
                    if let Some(deadline) = expiry_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    coalescer.clear();
                    break;
                }
                ack = resync_rx.recv() => {
                    match ack {
                        Some(()) => {
                            coalescer.clear();
                            subscription.ack_resync();
                        }
                        None => break,
                    }
                }
                _ = async {
                    if let Some(deadline) = coalesce_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let ready = coalescer.flush_all();
                    if !send_thread_view_updates(
                        &out_tx,
                        subscription_id,
                        &host_id,
                        &target_thread_id,
                        grant_expires_at_ms,
                        ready,
                    )
                    .await
                    {
                        break;
                    }
                }
                maybe_frame = subscription.recv_async() => {
                    let Some(frame) = maybe_frame else {
                        break;
                    };
                    if grant_expires_at_ms.is_some_and(|exp| unix_epoch_ms() >= exp) {
                        coalescer.clear();
                        break;
                    }
                    match frame {
                        SubscriberFrame::Event(seq_ev) => {
                            match &seq_ev.event {
                                CoreEvent::PeerGrantRevoked { peer_id } if peer_id == &caller_host_id => {
                                    coalescer.clear();
                                    break;
                                }
                                CoreEvent::PeerGrantUpdated { grant }
                                    if grant.peer_id == caller_host_id =>
                                {
                                    coalescer.clear();
                                    break;
                                }
                                CoreEvent::PairedPeerRevocationUpdated {
                                    host_id: revoked_id,
                                    revoked: true,
                                    ..
                                }
                                | CoreEvent::PairedPeerRemoved {
                                    host_id: revoked_id,
                                    ..
                                } if revoked_id == &caller_host_id => {
                                    coalescer.clear();
                                    break;
                                }
                                CoreEvent::SharedWorkspaceUpdated { workspace, .. }
                                    if (workspace.shared_workspace_id == target_shared_workspace_id
                                        && !workspace.enabled)
                                        || (workspace.project_id == target_project_id
                                            && (!workspace.enabled
                                                || workspace.shared_workspace_id
                                                    != target_shared_workspace_id)) =>
                                {
                                    coalescer.clear();
                                    break;
                                }
                                CoreEvent::WorkspaceRemoved { project_id, .. }
                                    if project_id == &target_project_id =>
                                {
                                    coalescer.clear();
                                    break;
                                }
                                _ => {}
                            }
                            if let Some(update) = project_event_for_thread(&target_thread_id, seq_ev.event) {
                                let ready = coalescer.push_update(update, tokio::time::Instant::now());
                                if !send_thread_view_updates(
                                    &out_tx,
                                    subscription_id,
                                    &host_id,
                                    &target_thread_id,
                                    grant_expires_at_ms,
                                    ready,
                                )
                                .await
                                {
                                    break;
                                }
                            }
                        }
                        SubscriberFrame::Lagged { missed_from_seq } => {
                            if grant_expires_at_ms.is_some_and(|exp| unix_epoch_ms() >= exp) {
                                coalescer.clear();
                                break;
                            }
                            let flushed = coalescer.flush_all();
                            if !send_thread_view_updates(
                                &out_tx,
                                subscription_id,
                                &host_id,
                                &target_thread_id,
                                grant_expires_at_ms,
                                flushed,
                            )
                            .await
                            {
                                break;
                            }
                            let push = PeerRpcFrame::Event {
                                event: PeerPushEvent::ThreadViewLagged {
                                    subscription_id,
                                    host_id: host_id.clone(),
                                    thread_id: target_thread_id.clone(),
                                    missed_from_seq,
                                },
                            };
                            if out_tx.send(push).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        drop(subscription);
        let removed_self = active_subs.upgrade().is_some_and(|subs| {
            let mut guard = subs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(&subscription_id).is_some()
        });
        if removed_self {
            metrics
                .active_view_subscriptions
                .fetch_sub(1, Ordering::Relaxed);
            metrics
                .total_view_unsubscribes
                .fetch_add(1, Ordering::Relaxed);
        }
    })
}

fn project_event_for_thread(
    target_thread_id: &str,
    event: CoreEvent,
) -> Option<RemoteThreadViewUpdate> {
    match event {
        CoreEvent::TranscriptItemAppended { thread_id, item } if thread_id == target_thread_id => {
            Some(RemoteThreadViewUpdate::TranscriptItemAppended {
                item: Box::new(item),
            })
        }
        CoreEvent::TranscriptItemUpserted { thread_id, item } if thread_id == target_thread_id => {
            Some(RemoteThreadViewUpdate::TranscriptItemUpserted {
                item: Box::new(item),
            })
        }
        CoreEvent::PromptSubmitted {
            thread, user_item, ..
        } if thread.id == target_thread_id => {
            Some(RemoteThreadViewUpdate::TranscriptItemAppended {
                item: Box::new(user_item),
            })
        }
        CoreEvent::TurnStopped {
            updated_thread,
            notice_item,
            ..
        } if updated_thread.id == target_thread_id => {
            Some(RemoteThreadViewUpdate::TranscriptItemAppended {
                item: Box::new(notice_item),
            })
        }
        CoreEvent::StreamTextDelta {
            thread_id,
            item_id,
            delta,
        } if thread_id == target_thread_id => {
            Some(RemoteThreadViewUpdate::StreamTextDelta { item_id, delta })
        }
        CoreEvent::ReasoningDelta {
            thread_id,
            item_id,
            delta,
            is_summary,
        } if thread_id == target_thread_id => Some(RemoteThreadViewUpdate::ReasoningDelta {
            item_id,
            delta,
            is_summary,
        }),
        CoreEvent::ToolOutputDelta {
            thread_id,
            item_id,
            delta,
        } if thread_id == target_thread_id => {
            Some(RemoteThreadViewUpdate::ToolOutputDelta { item_id, delta })
        }
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state,
            turn_metrics,
        } if thread_id == target_thread_id => Some(RemoteThreadViewUpdate::ThreadStateUpdated {
            state,
            turn_metrics,
        }),
        CoreEvent::ThreadTitleUpdated { thread_id, title } if thread_id == target_thread_id => {
            Some(RemoteThreadViewUpdate::ThreadTitleUpdated { title })
        }
        CoreEvent::TurnMetricsUpdated {
            thread_id,
            turn_metrics,
        } if thread_id == target_thread_id => {
            Some(RemoteThreadViewUpdate::TurnMetricsUpdated { turn_metrics })
        }
        CoreEvent::InteractionRequested {
            updated_thread,
            item,
        } if updated_thread.id == target_thread_id => {
            Some(RemoteThreadViewUpdate::InteractionRequested {
                item: Box::new(item),
                state: updated_thread.state,
                pending_interactions: updated_thread.pending_interactions,
            })
        }
        CoreEvent::InteractionResolved {
            updated_thread,
            interaction_id,
            resolution,
        } if updated_thread.id == target_thread_id => {
            Some(RemoteThreadViewUpdate::InteractionResolved {
                interaction_id,
                resolution,
                state: updated_thread.state,
                pending_interactions: updated_thread.pending_interactions,
            })
        }
        _ => None,
    }
}

/// TCP mTLS Peer RPC listener bound strictly through [`bind_peer_tcp_listener`].
pub struct PeerRpcServer {
    local_addr: SocketAddr,
    metrics: Arc<PeerRpcServerMetrics>,
    shutdown_tx: Option<watch::Sender<bool>>,
    accept_task: Option<JoinHandle<()>>,
}

impl PeerRpcServer {
    pub async fn bind(
        addr: SocketAddr,
        allow_loopback_for_test: bool,
        acceptor: PeerMtlsAcceptor,
        backend: Arc<PeerRpcBackend>,
    ) -> Result<Self, PeerError> {
        let listener = bind_peer_tcp_listener(addr, allow_loopback_for_test).await?;
        let local_addr = listener.local_addr()?;
        let metrics = Arc::clone(backend.metrics());
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((tcp, _)) = accepted else {
                            break;
                        };
                        let acceptor_c = acceptor.clone();
                        let backend_c = Arc::clone(&backend);
                        let mut conn_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = conn_shutdown.changed() => {}
                                _ = accept_and_serve_stream(&acceptor_c, tcp, backend_c) => {}
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            local_addr,
            metrics,
            shutdown_tx: Some(shutdown_tx),
            accept_task: Some(accept_task),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn metrics(&self) -> &Arc<PeerRpcServerMetrics> {
        &self.metrics
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.accept_task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for PeerRpcServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
    }
}

/// Multiplexed full-duplex Peer RPC client over any authenticated mTLS stream (`M6-04`/`M6-05`).
#[derive(Clone)]
pub struct PeerRpcClient {
    remote_host_id: String,
    out_tx: mpsc::Sender<PeerRpcFrame>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<PeerRpcFrame>>>>,
    next_request_id: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    push_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<PeerPushEvent>>>,
}

impl PeerRpcClient {
    /// Connects over any generic async byte stream `S` (TCP, `tokio::io::duplex`, or M7 Relay WSS)
    /// performing TLS 1.3 mTLS pinned to `expected_host_id`.
    pub async fn connect_over_stream<S>(
        connector: &PeerMtlsConnector,
        expected_host_id: &str,
        raw_stream: S,
    ) -> Result<Self, PeerError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let authed = connector.connect(expected_host_id, raw_stream).await?;
        Ok(Self::from_mtls_stream(authed))
    }

    /// Connects over TCP to `endpoint` (e.g. `"100.64.1.10:41234"` or loopback in tests)
    /// and completes pinned TLS 1.3 mTLS authentication.
    pub async fn connect_tcp(
        connector: &PeerMtlsConnector,
        expected_host_id: &str,
        endpoint: &str,
    ) -> Result<Self, PeerError> {
        let tcp = TcpStream::connect(endpoint)
            .await
            .map_err(|err| PeerError::Io(format!("connect to peer '{endpoint}' failed: {err}")))?;
        Self::connect_over_stream(connector, expected_host_id, tcp).await
    }

    /// Wraps an already-authenticated mTLS client stream into a multiplexed [`PeerRpcClient`].
    pub fn from_mtls_stream<S>(stream: AuthenticatedClientStream<S>) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let remote_host_id = stream.peer().host_id.clone();
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (out_tx, mut out_rx) = mpsc::channel::<PeerRpcFrame>(STREAM_WRITE_QUEUE_CAPACITY);
        let (push_tx, push_rx) = mpsc::channel::<PeerPushEvent>(CLIENT_PUSH_QUEUE_CAPACITY);
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<PeerRpcFrame>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let closed_w = Arc::clone(&closed);
        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if write_rpc_frame(&mut writer, &frame).await.is_err() {
                    break;
                }
            }
            closed_w.store(true, Ordering::Release);
            let _ = writer.shutdown().await;
        });

        let pending_r = Arc::clone(&pending);
        let closed_r = Arc::clone(&closed);
        tokio::spawn(async move {
            while let Ok(Some(frame)) = read_rpc_frame(&mut reader).await {
                match frame {
                    PeerRpcFrame::Response { id, .. } => {
                        let waiter = {
                            let mut guard = pending_r
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            guard.remove(&id)
                        };
                        if let Some(tx) = waiter {
                            let _ = tx.send(frame);
                        }
                    }
                    PeerRpcFrame::Event { event } => {
                        if push_tx.send(event).await.is_err() {
                            break;
                        }
                    }
                    PeerRpcFrame::Request { .. } => {}
                }
            }
            closed_r.store(true, Ordering::Release);
            let mut guard = pending_r
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.clear();
        });

        Self {
            remote_host_id,
            out_tx,
            pending,
            next_request_id: Arc::new(AtomicU64::new(1)),
            closed,
            push_rx: Arc::new(tokio::sync::Mutex::new(push_rx)),
        }
    }

    pub fn remote_host_id(&self) -> &str {
        &self.remote_host_id
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.out_tx.is_closed()
    }

    /// Receives the next server-pushed [`PeerPushEvent`] (`ThreadViewUpdate`, `ThreadViewLagged`,
    /// or `WatchTerminal`), or `None` when the underlying mTLS stream closes.
    pub async fn recv_push_event(&self) -> Option<PeerPushEvent> {
        let mut rx = self.push_rx.lock().await;
        rx.recv().await
    }

    /// Sends a raw JSON Peer RPC request and returns the raw JSON result value (or structured error).
    pub async fn call_raw(&self, method: &str, params: Value) -> Result<Value, PeerRpcError> {
        if self.is_closed() {
            return Err(PeerRpcError::transport(format!(
                "connection to peer '{}' is closed",
                self.remote_host_id
            )));
        }
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(id, tx);
        }

        let frame = PeerRpcFrame::Request {
            id,
            method: method.to_string(),
            params,
        };
        if self.out_tx.send(frame).await.is_err() {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(&id);
            return Err(PeerRpcError::transport(format!(
                "failed to send RPC '{method}' to peer '{}'",
                self.remote_host_id
            )));
        }

        let reply = match tokio::time::timeout(DEFAULT_RPC_CALL_TIMEOUT, rx).await {
            Ok(Ok(frame)) => frame,
            Ok(Err(_)) => {
                return Err(PeerRpcError::transport(format!(
                    "peer '{}' disconnected before replying to '{method}'",
                    self.remote_host_id
                )));
            }
            Err(_) => {
                let mut guard = self
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.remove(&id);
                return Err(PeerRpcError::new(
                    504,
                    "rpc_timeout",
                    format!("peer RPC '{method}' timed out"),
                ));
            }
        };

        match reply {
            PeerRpcFrame::Response {
                ok: true, result, ..
            } => Ok(result.unwrap_or_else(|| json!({}))),
            PeerRpcFrame::Response {
                ok: false,
                status_code,
                error_code,
                error_message,
                ..
            } => Err(PeerRpcError::new(
                status_code,
                error_code.unwrap_or_else(|| "rpc_error".into()),
                error_message.unwrap_or_else(|| format!("remote RPC '{method}' failed")),
            )),
            _ => Err(PeerRpcError::new(
                500,
                "protocol_error",
                "unexpected non-response frame for RPC call",
            )),
        }
    }

    async fn call_typed<P, R>(&self, method: &str, params: &P) -> Result<R, PeerRpcError>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let raw_params = serde_json::to_value(params).map_err(|err| {
            PeerRpcError::new(400, "invalid_payload", format!("encode params: {err}"))
        })?;
        let val = self.call_raw(method, raw_params).await?;
        serde_json::from_value(val).map_err(|err| {
            PeerRpcError::new(500, "decode_error", format!("decode '{method}' reply: {err}"))
        })
    }

    pub async fn list_shared_workspaces(&self) -> Result<ListSharedWorkspacesResponse, PeerRpcError> {
        self.call_typed(METHOD_LIST_SHARED_WORKSPACES, &json!({})).await
    }

    pub async fn get_capabilities(
        &self,
        params: &RemoteGetCapabilitiesParams,
    ) -> Result<RemoteCapabilitiesResponse, PeerRpcError> {
        self.call_typed(METHOD_GET_CAPABILITIES, params).await
    }

    pub async fn create_thread(
        &self,
        params: &RemoteCreateThreadParams,
    ) -> Result<RemoteCreateThreadResponse, PeerRpcError> {
        self.call_typed(METHOD_CREATE_THREAD, params).await
    }

    pub async fn update_thread_config(
        &self,
        params: &RemoteUpdateThreadConfigParams,
    ) -> Result<RemoteUpdateThreadConfigResponse, PeerRpcError> {
        self.call_typed(METHOD_UPDATE_THREAD_CONFIG, params).await
    }

    pub async fn list_threads(
        &self,
        params: &ListRemoteThreadsParams,
    ) -> Result<ListRemoteThreadsResponse, PeerRpcError> {
        self.call_typed(METHOD_LIST_THREADS, params).await
    }

    pub async fn read_thread(
        &self,
        params: &ReadRemoteThreadParams,
    ) -> Result<Value, PeerRpcError> {
        let raw = serde_json::to_value(params)
            .map_err(|err| PeerRpcError::new(400, "invalid_payload", err.to_string()))?;
        self.call_raw(METHOD_READ_THREAD, raw).await
    }

    pub async fn delegate_start(
        &self,
        params: &RemoteDelegateStartParams,
    ) -> Result<RemoteDelegateStartResponse, PeerRpcError> {
        self.call_typed(METHOD_DELEGATE_START, params).await
    }

    pub async fn delegate_reconcile(
        &self,
        params: &RemoteDelegateReconcileParams,
    ) -> Result<RemoteDelegateReconcileResponse, PeerRpcError> {
        self.call_typed(METHOD_DELEGATE_RECONCILE, params).await
    }

    pub async fn delegate_status(
        &self,
        params: &RemoteDelegateStatusParams,
    ) -> Result<Value, PeerRpcError> {
        let raw = serde_json::to_value(params)
            .map_err(|err| PeerRpcError::new(400, "invalid_payload", err.to_string()))?;
        self.call_raw(METHOD_DELEGATE_STATUS, raw).await
    }

    pub async fn thread_send(&self, params: &RemoteThreadSendParams) -> Result<Value, PeerRpcError> {
        let raw = serde_json::to_value(params)
            .map_err(|err| PeerRpcError::new(400, "invalid_payload", err.to_string()))?;
        self.call_raw(METHOD_THREAD_SEND, raw).await
    }

    pub async fn thread_cancel(
        &self,
        params: &RemoteThreadCancelParams,
    ) -> Result<Value, PeerRpcError> {
        let raw = serde_json::to_value(params)
            .map_err(|err| PeerRpcError::new(400, "invalid_payload", err.to_string()))?;
        self.call_raw(METHOD_THREAD_CANCEL, raw).await
    }

    pub async fn watch_register(
        &self,
        params: &RemoteWatchRegisterParams,
    ) -> Result<RemoteWatchRegisterResponse, PeerRpcError> {
        self.call_typed(METHOD_WATCH_REGISTER, params).await
    }

    pub async fn watch_terminal_callback(
        &self,
        params: &WatchTerminalCallbackParams,
    ) -> Result<Value, PeerRpcError> {
        let raw = serde_json::to_value(params)
            .map_err(|err| PeerRpcError::new(400, "invalid_payload", err.to_string()))?;
        self.call_raw(METHOD_WATCH_TERMINAL_CALLBACK, raw).await
    }

    pub async fn subscribe_thread_view(
        &self,
        params: &SubscribeThreadViewParams,
    ) -> Result<SubscribeThreadViewResponse, PeerRpcError> {
        self.call_typed(METHOD_SUBSCRIBE_THREAD_VIEW, params).await
    }

    pub async fn unsubscribe_thread_view(
        &self,
        subscription_id: u64,
    ) -> Result<Value, PeerRpcError> {
        let raw = serde_json::to_value(UnsubscribeThreadViewParams { subscription_id })
            .map_err(|err| PeerRpcError::new(400, "invalid_payload", err.to_string()))?;
        self.call_raw(METHOD_UNSUBSCRIBE_THREAD_VIEW, raw).await
    }

    pub async fn thread_transcript_snapshot(
        &self,
        params: &ThreadTranscriptSnapshotParams,
    ) -> Result<TranscriptPage, PeerRpcError> {
        self.call_typed(METHOD_THREAD_TRANSCRIPT_SNAPSHOT, params).await
    }

    /// Manual desktop UI-only RPC to resolve a pending approval or question on the remote peer (`V3-06`).
    pub async fn resolve_interaction(
        &self,
        params: &RemoteResolveInteractionParams,
    ) -> Result<RemoteResolveInteractionResponse, PeerRpcError> {
        self.call_typed(METHOD_RESOLVE_INTERACTION, params).await
    }

    /// Read-only scoped workspace directory listing RPC (`WO-119C-2`).
    pub async fn list_dir(
        &self,
        params: &RemoteListDirParams,
    ) -> Result<RemoteListDirResponse, PeerRpcError> {
        self.call_typed(METHOD_LIST_DIR, params).await
    }

    /// Read-only bounded workspace file preview RPC (`WO-119C-2`).
    pub async fn read_file(
        &self,
        params: &RemoteReadFileParams,
    ) -> Result<RemoteReadFileResponse, PeerRpcError> {
        self.call_typed(METHOD_READ_FILE, params).await
    }

    /// Read-only confirmed thread change summary & diff preview RPC (`WO-119C-2`).
    pub async fn list_changes(
        &self,
        params: &RemoteListChangesParams,
    ) -> Result<RemoteListChangesResponse, PeerRpcError> {
        self.call_typed(METHOD_LIST_CHANGES, params).await
    }
}
