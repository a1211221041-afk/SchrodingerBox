use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use ring::rand::SystemRandom;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async_with_config};

use crate::auth::{
    ChallengeConsumeError, ChallengeRegistry, ED25519_PUBLIC_KEY_BYTES, encode_b64,
    encode_lower_hex, random_bytes, verify_register_signature,
};
use crate::config::{RelayConfig, RelayTlsMode};
use crate::error::RelayError;
use crate::limiter::TokenBucket;
use crate::protocol::{
    ControlClientMessage, ControlServerMessage, RelayRoute, TunnelControlMessage, close_codes,
    parse_request_route,
};

const CONTROL_CHANNEL_CAPACITY: usize = 64;
const CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);
const DRAIN_ON_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const REJECT_BURST_OVERHEAD: usize = 64;

/// Unified underlying TCP / TLS stream used by the relay WebSocket server.
pub enum RelayStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl AsyncRead for RelayStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RelayStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Point-in-time operational snapshot of live relay counters (used for telemetry and leak assertions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelayMetricsSnapshot {
    pub active_connections: usize,
    pub active_slots: usize,
    pub pending_tunnels: usize,
    pub active_tunnels: usize,
    pub bytes_forwarded: u64,
    pub rejected_auth: u64,
    pub rejected_slot_occupied: u64,
    pub rejected_capacity: u64,
}

#[derive(Default)]
struct RelayMetrics {
    active_connections: AtomicUsize,
    active_slots: AtomicUsize,
    pending_tunnels: AtomicUsize,
    active_tunnels: AtomicUsize,
    bytes_forwarded: AtomicU64,
    rejected_auth: AtomicU64,
    rejected_slot_occupied: AtomicU64,
    rejected_capacity: AtomicU64,
}

impl RelayMetrics {
    fn snapshot(&self) -> RelayMetricsSnapshot {
        RelayMetricsSnapshot {
            active_connections: self.active_connections.load(Ordering::Acquire),
            active_slots: self.active_slots.load(Ordering::Acquire),
            pending_tunnels: self.pending_tunnels.load(Ordering::Acquire),
            active_tunnels: self.active_tunnels.load(Ordering::Acquire),
            bytes_forwarded: self.bytes_forwarded.load(Ordering::Acquire),
            rejected_auth: self.rejected_auth.load(Ordering::Acquire),
            rejected_slot_occupied: self.rejected_slot_occupied.load(Ordering::Acquire),
            rejected_capacity: self.rejected_capacity.load(Ordering::Acquire),
        }
    }
}

enum SlotControlEvent {
    IncomingTunnel {
        tunnel_id: String,
        tunnel_token: String,
        expires_in_secs: u64,
    },
    Replaced,
}

struct SlotEntry {
    session_id: u64,
    public_key: [u8; ED25519_PUBLIC_KEY_BYTES],
    ctrl_tx: mpsc::Sender<SlotControlEvent>,
    tunnel_semaphore: Arc<Semaphore>,
    rate_limiter: Arc<TokenBucket>,
}

struct AttachedHostStream {
    ws: WebSocketStream<RelayStream>,
    _conn_permit: OwnedSemaphorePermit,
    _conn_counter: CounterGuard,
}

struct PendingTunnel {
    token_bytes: Vec<u8>,
    attach_tx: oneshot::Sender<AttachedHostStream>,
}

struct SharedState {
    config: RelayConfig,
    rng: SystemRandom,
    challenges: ChallengeRegistry,
    global_conns: Arc<Semaphore>,
    admission_guard: Arc<Semaphore>,
    next_session_id: AtomicU64,
    slots: Mutex<HashMap<String, SlotEntry>>,
    pending_tunnels: Mutex<HashMap<String, PendingTunnel>>,
    metrics: Arc<RelayMetrics>,
}

impl SharedState {
    fn ws_config(&self) -> WebSocketConfig {
        let mut cfg = WebSocketConfig::default();
        cfg.read_buffer_size = 16 * 1024;
        cfg.write_buffer_size = 16 * 1024;
        cfg.max_write_buffer_size = self.config.max_frame_bytes.max(64 * 1024);
        cfg.max_message_size = Some(self.config.max_frame_bytes);
        cfg.max_frame_size = Some(self.config.max_frame_bytes);
        cfg
    }
}

struct CounterGuard {
    counter: Arc<RelayMetrics>,
    kind: CounterKind,
}

#[derive(Clone, Copy)]
enum CounterKind {
    Connection,
    ActiveTunnel,
}

impl CounterGuard {
    fn connection(metrics: Arc<RelayMetrics>) -> Self {
        metrics.active_connections.fetch_add(1, Ordering::AcqRel);
        Self {
            counter: metrics,
            kind: CounterKind::Connection,
        }
    }

    fn active_tunnel(metrics: Arc<RelayMetrics>) -> Self {
        metrics.active_tunnels.fetch_add(1, Ordering::AcqRel);
        Self {
            counter: metrics,
            kind: CounterKind::ActiveTunnel,
        }
    }
}

impl Drop for CounterGuard {
    fn drop(&mut self) {
        match self.kind {
            CounterKind::Connection => {
                self.counter
                    .active_connections
                    .fetch_sub(1, Ordering::AcqRel);
            }
            CounterKind::ActiveTunnel => {
                self.counter.active_tunnels.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

struct SlotGuard {
    state: Arc<SharedState>,
    host_id: String,
    session_id: u64,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut slots = self.state.slots.lock().unwrap_or_else(|e| e.into_inner());
        let matches = slots
            .get(&self.host_id)
            .map(|entry| entry.session_id == self.session_id)
            .unwrap_or(false);
        if matches {
            slots.remove(&self.host_id);
            self.state.metrics.active_slots.store(slots.len(), Ordering::Release);
        }
    }
}

struct PendingTunnelGuard {
    state: Arc<SharedState>,
    tunnel_id: String,
}

impl Drop for PendingTunnelGuard {
    fn drop(&mut self) {
        let mut pending = self
            .state
            .pending_tunnels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.remove(&self.tunnel_id).is_some() {
            self.state
                .metrics
                .pending_tunnels
                .store(pending.len(), Ordering::Release);
        }
    }
}

/// Running handle for an embedded or standalone [`RelayServer`].
pub struct RelayHandle {
    local_addr: SocketAddr,
    relay_host: String,
    metrics: Arc<RelayMetrics>,
    shutdown_tx: watch::Sender<bool>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl RelayHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn relay_host(&self) -> &str {
        &self.relay_host
    }

    pub fn metrics_snapshot(&self) -> RelayMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Signals graceful shutdown and awaits accept-loop completion.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for RelayHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Minimal cross-platform opaque WSS relay server (`M7-01` & `M7-02`).
pub struct RelayServer;

impl RelayServer {
    /// Binds the TCP listener and spawns the relay accept loop on the current Tokio runtime.
    pub async fn spawn(mut config: RelayConfig) -> Result<RelayHandle, RelayError> {
        config.validate()?;
        let listener = TcpListener::bind(config.listen_addr).await?;
        let local_addr = listener.local_addr()?;

        if let Some(ready_path) = &config.ready_file {
            if let Some(parent) = ready_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(ready_path, local_addr.to_string())?;
        }

        let tls_acceptor = match &config.tls {
            RelayTlsMode::Rustls(cfg) => Some(TlsAcceptor::from(Arc::clone(cfg))),
            RelayTlsMode::PlaintextForTest => None,
        };

        let relay_host = config.relay_host.clone();
        let max_global = config.max_global_conns;
        let metrics = Arc::new(RelayMetrics::default());
        let state = Arc::new(SharedState {
            challenges: ChallengeRegistry::new(config.register_timeout.max(Duration::from_secs(60))),
            global_conns: Arc::new(Semaphore::new(max_global)),
            admission_guard: Arc::new(Semaphore::new(max_global.saturating_add(REJECT_BURST_OVERHEAD))),
            next_session_id: AtomicU64::new(1),
            slots: Mutex::new(HashMap::new()),
            pending_tunnels: Mutex::new(HashMap::new()),
            metrics: Arc::clone(&metrics),
            config,
            rng: SystemRandom::new(),
        });

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let join_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        break;
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((tcp, _peer)) => {
                                let _ = tcp.set_nodelay(true);
                                let Ok(admission_permit) = Arc::clone(&state.admission_guard).try_acquire_owned() else {
                                    drop(tcp);
                                    continue;
                                };
                                let state_clone = Arc::clone(&state);
                                let acceptor_clone = tls_acceptor.clone();
                                let conn_shutdown = shutdown_rx.clone();
                                tokio::spawn(async move {
                                    let _admission_permit = admission_permit;
                                    handle_tcp_connection(tcp, acceptor_clone, state_clone, conn_shutdown).await;
                                });
                            }
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(RelayHandle {
            local_addr,
            relay_host,
            metrics,
            shutdown_tx,
            join_handle: Some(join_handle),
        })
    }
}

async fn handle_tcp_connection(
    tcp: TcpStream,
    tls_acceptor: Option<TlsAcceptor>,
    state: Arc<SharedState>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let stream = match tls_acceptor {
        Some(acceptor) => match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
            Ok(Ok(tls)) => RelayStream::Tls(Box::new(tls)),
            _ => return,
        },
        None => RelayStream::Plain(tcp),
    };

    let mut parsed_route: Option<RelayRoute> = None;
    let ws_config = state.ws_config();
    let ws_result = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        accept_hdr_async_with_config(
            stream,
            |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                match parse_request_route(&req.uri().to_string(), req.headers()) {
                    Ok(route) => {
                        parsed_route = Some(route);
                        Ok(resp)
                    }
                    Err(err) => {
                        let status = if matches!(err, RelayError::Protocol(_)) {
                            StatusCode::BAD_REQUEST
                        } else {
                            StatusCode::NOT_FOUND
                        };
                        let resp = tokio_tungstenite::tungstenite::http::Response::builder()
                            .status(status)
                            .body(Some(err.to_string()))
                            .unwrap_or_else(|_| {
                                tokio_tungstenite::tungstenite::http::Response::new(Some(
                                    "bad request".into(),
                                ))
                            });
                        Err(resp)
                    }
                }
            },
            Some(ws_config),
        ),
    )
    .await;

    let Ok(Ok(mut ws)) = ws_result else {
        return;
    };
    let Some(route) = parsed_route else {
        let _ = close_ws(&mut ws, close_codes::PROTOCOL_ERROR, "missing route").await;
        return;
    };

    let Ok(conn_permit) = Arc::clone(&state.global_conns).try_acquire_owned() else {
        state
            .metrics
            .rejected_capacity
            .fetch_add(1, Ordering::AcqRel);
        let _ = close_ws(
            &mut ws,
            close_codes::CAPACITY_EXCEEDED,
            "global connection limit reached",
        )
        .await;
        return;
    };
    let conn_counter = CounterGuard::connection(Arc::clone(&state.metrics));

    match route {
        RelayRoute::Register => {
            handle_register_session(ws, state, shutdown_rx, conn_permit, conn_counter).await;
        }
        RelayRoute::Dial { target_host_id } => {
            handle_dial_session(
                ws,
                target_host_id,
                state,
                shutdown_rx,
                conn_permit,
                conn_counter,
            )
            .await;
        }
        RelayRoute::TunnelAttach {
            tunnel_id,
            tunnel_token,
        } => {
            handle_tunnel_attach(ws, tunnel_id, tunnel_token, state, conn_permit, conn_counter)
                .await;
        }
    }
}

async fn handle_register_session(
    mut ws: WebSocketStream<RelayStream>,
    state: Arc<SharedState>,
    mut shutdown_rx: watch::Receiver<bool>,
    _conn_permit: OwnedSemaphorePermit,
    _conn_counter: CounterGuard,
) {
    let issued = match state
        .challenges
        .issue(Instant::now(), state.config.register_timeout)
    {
        Ok(c) => c,
        Err(_) => {
            let _ = close_ws(&mut ws, close_codes::AUTH_FAILED, "challenge failure").await;
            return;
        }
    };

    let challenge_msg = ControlServerMessage::RegisterChallenge {
        relay_host: state.config.relay_host.clone(),
        challenge_b64: issued.challenge_b64.clone(),
        issued_at_ms: issued.issued_at_ms,
        timeout_secs: state.config.register_timeout.as_secs().max(1),
    };
    if send_control_json(&mut ws, &challenge_msg).await.is_err() {
        return;
    }

    // Await RegisterProof within the strict registration deadline.
    let deadline = tokio::time::Instant::from_std(issued.expires_at);
    let proof = loop {
        let next_msg = tokio::time::timeout_at(deadline, ws.next()).await;
        match next_msg {
            Err(_) => {
                state.metrics.rejected_auth.fetch_add(1, Ordering::AcqRel);
                let _ = send_control_error(
                    &mut ws,
                    close_codes::REGISTRATION_TIMEOUT,
                    "registration timeout",
                )
                .await;
                let _ = close_ws(
                    &mut ws,
                    close_codes::REGISTRATION_TIMEOUT,
                    "registration timeout",
                )
                .await;
                return;
            }
            Ok(Some(Ok(Message::Text(text)))) => {
                match serde_json::from_str::<ControlClientMessage>(text.as_str()) {
                    Ok(ControlClientMessage::RegisterProof(proof)) => break proof,
                    Err(_) => {
                        state.metrics.rejected_auth.fetch_add(1, Ordering::AcqRel);
                        let _ = send_control_error(
                            &mut ws,
                            close_codes::PROTOCOL_ERROR,
                            "expected register_proof JSON frame",
                        )
                        .await;
                        let _ = close_ws(
                            &mut ws,
                            close_codes::PROTOCOL_ERROR,
                            "malformed register_proof",
                        )
                        .await;
                        return;
                    }
                }
            }
            Ok(Some(Ok(Message::Ping(payload)))) => {
                if ws.send(Message::Pong(payload)).await.is_err() {
                    return;
                }
            }
            Ok(Some(Ok(Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => return,
            Ok(Some(Ok(_))) => {
                let _ = close_ws(
                    &mut ws,
                    close_codes::PROTOCOL_ERROR,
                    "unexpected non-text frame before registration",
                )
                .await;
                return;
            }
        }
    };

    // Cryptographically verify signature first.
    let verified = match verify_register_signature(
        &state.config.relay_host,
        &issued.challenge_b64,
        &proof,
    ) {
        Ok(v) => v,
        Err(err) => {
            state.metrics.rejected_auth.fetch_add(1, Ordering::AcqRel);
            let _ = send_control_error(&mut ws, close_codes::AUTH_FAILED, &err.to_string()).await;
            let _ = close_ws(&mut ws, close_codes::AUTH_FAILED, "auth failed").await;
            return;
        }
    };

    // Enforce single-use challenge consumption (replay / expiry protection).
    match state
        .challenges
        .consume(&issued.challenge_b64, Instant::now())
    {
        Ok(()) => {}
        Err(ChallengeConsumeError::Expired) => {
            state.metrics.rejected_auth.fetch_add(1, Ordering::AcqRel);
            let _ = close_ws(
                &mut ws,
                close_codes::REGISTRATION_TIMEOUT,
                "challenge expired",
            )
            .await;
            return;
        }
        Err(ChallengeConsumeError::Replayed | ChallengeConsumeError::Unknown) => {
            state.metrics.rejected_auth.fetch_add(1, Ordering::AcqRel);
            let _ = close_ws(&mut ws, close_codes::AUTH_FAILED, "challenge replayed").await;
            return;
        }
    }

    // Atomically register or replace slot with strict anti-preemption check.
    let session_id = state.next_session_id.fetch_add(1, Ordering::AcqRel);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<SlotControlEvent>(CONTROL_CHANNEL_CAPACITY);
    let replaced_old_tx = match register_slot_sync(
        &state,
        &verified.claimed_host_id,
        &verified.derived_host_id,
        verified.public_key,
        session_id,
        ctrl_tx,
    ) {
        SlotRegisterOutcome::Registered { replaced_old_tx } => replaced_old_tx,
        SlotRegisterOutcome::OccupiedByDifferentKey => {
            state
                .metrics
                .rejected_slot_occupied
                .fetch_add(1, Ordering::AcqRel);
            let _ = send_control_error(
                &mut ws,
                close_codes::SLOT_OCCUPIED,
                "routing slot already occupied by another public key",
            )
            .await;
            let _ = close_ws(&mut ws, close_codes::SLOT_OCCUPIED, "slot occupied").await;
            return;
        }
        SlotRegisterOutcome::HostIdMismatch => {
            state.metrics.rejected_auth.fetch_add(1, Ordering::AcqRel);
            let _ = send_control_error(
                &mut ws,
                close_codes::AUTH_FAILED,
                "host_id does not match Ed25519 public key",
            )
            .await;
            let _ = close_ws(&mut ws, close_codes::AUTH_FAILED, "host_id mismatch").await;
            return;
        }
    };

    if let Some(old_tx) = replaced_old_tx {
        let _ = old_tx.try_send(SlotControlEvent::Replaced);
    }

    let _slot_guard = SlotGuard {
        state: Arc::clone(&state),
        host_id: verified.claimed_host_id.clone(),
        session_id,
    };

    let ack = ControlServerMessage::RegisterAck {
        host_id: verified.claimed_host_id,
        heartbeat_interval_secs: state.config.heartbeat_interval.as_secs().max(1),
        max_tunnels_per_slot: state.config.max_tunnels_per_slot,
        max_frame_bytes: state.config.max_frame_bytes,
    };
    if send_control_json(&mut ws, &ack).await.is_err() {
        return;
    }

    let tick_period = state
        .config
        .heartbeat_interval
        .min(state.config.idle_timeout)
        .max(Duration::from_millis(20));
    let mut heartbeat = tokio::time::interval(tick_period);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume immediate initial tick.
    heartbeat.tick().await;

    let mut last_activity = Instant::now();
    let mut last_ping_sent: Option<Instant> = None;

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                let _ = close_ws(&mut ws, 1001, "relay shutting down").await;
                break;
            }
            event = ctrl_rx.recv() => {
                match event {
                    Some(SlotControlEvent::IncomingTunnel { tunnel_id, tunnel_token, expires_in_secs }) => {
                        let msg = ControlServerMessage::IncomingTunnel {
                            tunnel_id,
                            tunnel_token,
                            expires_in_secs,
                        };
                        if send_control_json(&mut ws, &msg).await.is_err() {
                            break;
                        }
                    }
                    Some(SlotControlEvent::Replaced) => {
                        let _ = close_ws(&mut ws, close_codes::SLOT_REPLACED, "slot replaced by authenticated reconnect").await;
                        break;
                    }
                    None => break,
                }
            }
            _ = heartbeat.tick() => {
                if last_activity.elapsed() >= state.config.idle_timeout {
                    let _ = close_ws(&mut ws, close_codes::IDLE_TIMEOUT, "control slot idle timeout").await;
                    break;
                }
                let should_ping = last_ping_sent
                    .map(|t| t.elapsed() >= state.config.heartbeat_interval)
                    .unwrap_or_else(|| last_activity.elapsed() >= state.config.heartbeat_interval);
                if should_ping {
                    if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                    last_ping_sent = Some(Instant::now());
                }
            }
            inbound = ws.next() => {
                match inbound {
                    Some(Ok(Message::Ping(payload))) => {
                        last_activity = Instant::now();
                        if ws.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_activity = Instant::now();
                        last_ping_sent = None;
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {
                        let _ = close_ws(&mut ws, close_codes::PROTOCOL_ERROR, "unexpected frame on control slot").await;
                        break;
                    }
                }
            }
        }
    }
}

async fn handle_dial_session(
    mut dialer_ws: WebSocketStream<RelayStream>,
    target_host_id: String,
    state: Arc<SharedState>,
    mut shutdown_rx: watch::Receiver<bool>,
    dialer_conn_permit: OwnedSemaphorePermit,
    dialer_conn_counter: CounterGuard,
) {
    let slot_handles = {
        let slots = state.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.get(&target_host_id).map(|entry| {
            (
                entry.ctrl_tx.clone(),
                Arc::clone(&entry.tunnel_semaphore),
                Arc::clone(&entry.rate_limiter),
            )
        })
    };

    let Some((ctrl_tx, tunnel_semaphore, rate_limiter)) = slot_handles else {
        let _ = close_ws(&mut dialer_ws, close_codes::SLOT_NOT_FOUND, "target host offline").await;
        return;
    };

    let Ok(slot_tunnel_permit) = tunnel_semaphore.try_acquire_owned() else {
        state
            .metrics
            .rejected_capacity
            .fetch_add(1, Ordering::AcqRel);
        let _ = close_ws(
            &mut dialer_ws,
            close_codes::CAPACITY_EXCEEDED,
            "per-slot tunnel limit reached",
        )
        .await;
        return;
    };

    let Ok(tid_raw) = random_bytes::<16>(&state.rng) else {
        let _ = close_ws(&mut dialer_ws, close_codes::PROTOCOL_ERROR, "rng failure").await;
        return;
    };
    let Ok(tok_raw) = random_bytes::<32>(&state.rng) else {
        let _ = close_ws(&mut dialer_ws, close_codes::PROTOCOL_ERROR, "rng failure").await;
        return;
    };
    let tunnel_id = encode_lower_hex(&tid_raw);
    let tunnel_token = encode_b64(&tok_raw);

    let (attach_tx, mut attach_rx) = oneshot::channel::<AttachedHostStream>();
    {
        let mut pending = state
            .pending_tunnels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        pending.insert(
            tunnel_id.clone(),
            PendingTunnel {
                token_bytes: tunnel_token.as_bytes().to_vec(),
                attach_tx,
            },
        );
        state
            .metrics
            .pending_tunnels
            .store(pending.len(), Ordering::Release);
    }
    let pending_guard = PendingTunnelGuard {
        state: Arc::clone(&state),
        tunnel_id: tunnel_id.clone(),
    };

    let notify = SlotControlEvent::IncomingTunnel {
        tunnel_id: tunnel_id.clone(),
        tunnel_token,
        expires_in_secs: state.config.tunnel_attach_timeout.as_secs().max(1),
    };
    if ctrl_tx.try_send(notify).is_err() {
        drop(pending_guard);
        let _ = close_ws(
            &mut dialer_ws,
            close_codes::CAPACITY_EXCEEDED,
            "target host control channel unavailable",
        )
        .await;
        return;
    }

    // Wait for target host to attach `/tunnel/<tunnel_id>` before the deadline, while noticing
    // immediate dialer disconnect or shutdown.
    let attach_deadline = tokio::time::sleep(state.config.tunnel_attach_timeout);
    tokio::pin!(attach_deadline);

    let attached = loop {
        tokio::select! {
            res = &mut attach_rx => {
                match res {
                    Ok(host) => break host,
                    Err(_) => {
                        let _ = close_ws(&mut dialer_ws, close_codes::TUNNEL_TIMEOUT, "tunnel attach aborted").await;
                        return;
                    }
                }
            }
            _ = &mut attach_deadline => {
                let _ = close_ws(&mut dialer_ws, close_codes::TUNNEL_TIMEOUT, "target host did not attach tunnel in time").await;
                return;
            }
            _ = shutdown_rx.changed() => {
                let _ = close_ws(&mut dialer_ws, 1001, "relay shutting down").await;
                return;
            }
            inbound = dialer_ws.next() => {
                match inbound {
                    Some(Ok(Message::Ping(p))) => {
                        if dialer_ws.send(Message::Pong(p)).await.is_err() {
                            return;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                    Some(Ok(_)) => {
                        let _ = close_ws(&mut dialer_ws, close_codes::PROTOCOL_ERROR, "data sent before tunnel ready").await;
                        return;
                    }
                }
            }
        }
    };

    drop(pending_guard);

    let _active_tunnel_guard = CounterGuard::active_tunnel(Arc::clone(&state.metrics));
    let _dialer_conn_permit = dialer_conn_permit;
    let _dialer_conn_counter = dialer_conn_counter;
    let _slot_tunnel_permit = slot_tunnel_permit;
    let AttachedHostStream {
        ws: host_ws,
        _conn_permit: _host_conn_permit,
        _conn_counter: _host_conn_counter,
    } = attached;

    bridge_opaque_tunnel(
        tunnel_id,
        dialer_ws,
        host_ws,
        rate_limiter,
        Arc::clone(&state),
        shutdown_rx,
    )
    .await;
}

async fn handle_tunnel_attach(
    mut host_ws: WebSocketStream<RelayStream>,
    tunnel_id: String,
    tunnel_token: String,
    state: Arc<SharedState>,
    conn_permit: OwnedSemaphorePermit,
    conn_counter: CounterGuard,
) {
    let attach_tx = {
        let mut pending = state
            .pending_tunnels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let valid = pending.get(&tunnel_id).is_some_and(|entry| {
            constant_time_eq(&entry.token_bytes, tunnel_token.as_bytes())
        });
        if !valid {
            None
        } else {
            let removed = pending.remove(&tunnel_id);
            state
                .metrics
                .pending_tunnels
                .store(pending.len(), Ordering::Release);
            removed.map(|entry| entry.attach_tx)
        }
    };

    let Some(attach_tx) = attach_tx else {
        state.metrics.rejected_auth.fetch_add(1, Ordering::AcqRel);
        let _ = close_ws(
            &mut host_ws,
            close_codes::PROTOCOL_ERROR,
            "unknown tunnel_id or invalid tunnel_token",
        )
        .await;
        return;
    };

    let attached = AttachedHostStream {
        ws: host_ws,
        _conn_permit: conn_permit,
        _conn_counter: conn_counter,
    };
    if let Err(mut returned) = attach_tx.send(attached) {
        let _ = close_ws(
            &mut returned.ws,
            close_codes::PEER_DISCONNECTED,
            "dialer disconnected before tunnel pairing completed",
        )
        .await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TunnelExit {
    DialerClosed,
    HostClosed,
    ProtocolError,
    IoError,
    IdleTimeout,
    Shutdown,
}

async fn bridge_opaque_tunnel(
    tunnel_id: String,
    mut dialer_ws: WebSocketStream<RelayStream>,
    mut host_ws: WebSocketStream<RelayStream>,
    rate_limiter: Arc<TokenBucket>,
    state: Arc<SharedState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let ready_json = match serde_json::to_string(&TunnelControlMessage::Ready { tunnel_id }) {
        Ok(j) => j,
        Err(_) => return,
    };

    let send_dialer = dialer_ws.send(Message::Text(ready_json.clone().into())).await;
    let send_host = host_ws.send(Message::Text(ready_json.into())).await;
    if send_dialer.is_err() || send_host.is_err() {
        let _ = close_ws(&mut dialer_ws, close_codes::PEER_DISCONNECTED, "pairing failed").await;
        let _ = close_ws(&mut host_ws, close_codes::PEER_DISCONNECTED, "pairing failed").await;
        return;
    }

    let (mut dialer_sink, mut dialer_stream) = dialer_ws.split();
    let (mut host_sink, mut host_stream) = host_ws.split();

    let queue_depth = state.config.backpressure_queue_depth;
    let (to_host_tx, mut to_host_rx) = mpsc::channel::<Message>(queue_depth);
    let (to_dialer_tx, mut to_dialer_rx) = mpsc::channel::<Message>(queue_depth);

    let origin = Instant::now();
    let last_activity_ms = Arc::new(AtomicU64::new(0));
    let max_frame_bytes = state.config.max_frame_bytes;
    let idle_timeout = state.config.idle_timeout;

    let exit_reason = {
        let r_dialer = pump_reader(
            &mut dialer_stream,
            &to_host_tx,
            &to_dialer_tx,
            &rate_limiter,
            &state.metrics,
            &last_activity_ms,
            origin,
            max_frame_bytes,
            TunnelExit::DialerClosed,
        );
        let r_host = pump_reader(
            &mut host_stream,
            &to_dialer_tx,
            &to_host_tx,
            &rate_limiter,
            &state.metrics,
            &last_activity_ms,
            origin,
            max_frame_bytes,
            TunnelExit::HostClosed,
        );
        let w_dialer = pump_writer(&mut dialer_sink, &mut to_dialer_rx);
        let w_host = pump_writer(&mut host_sink, &mut to_host_rx);
        let idle_guard = watch_tunnel_idle(&last_activity_ms, origin, idle_timeout);

        tokio::select! {
            res = r_dialer => res,
            res = r_host => res,
            res = w_dialer => res,
            res = w_host => res,
            res = idle_guard => res,
            _ = shutdown_rx.changed() => TunnelExit::Shutdown,
        }
    };

    // Drop senders so draining knows when the bounded queue is exhausted.
    drop(to_host_tx);
    drop(to_dialer_tx);

    match exit_reason {
        TunnelExit::DialerClosed => {
            let _ = tokio::time::timeout(
                DRAIN_ON_CLOSE_TIMEOUT,
                drain_remaining(&mut host_sink, &mut to_host_rx),
            )
            .await;
            let _ = close_sink(&mut host_sink, close_codes::PEER_DISCONNECTED, "dialer closed").await;
            let _ = close_sink(&mut dialer_sink, 1000, "closed").await;
        }
        TunnelExit::HostClosed => {
            let _ = tokio::time::timeout(
                DRAIN_ON_CLOSE_TIMEOUT,
                drain_remaining(&mut dialer_sink, &mut to_dialer_rx),
            )
            .await;
            let _ = close_sink(&mut dialer_sink, close_codes::PEER_DISCONNECTED, "host closed").await;
            let _ = close_sink(&mut host_sink, 1000, "closed").await;
        }
        TunnelExit::IdleTimeout => {
            let _ = tokio::join!(
                close_sink(&mut dialer_sink, close_codes::IDLE_TIMEOUT, "tunnel idle timeout"),
                close_sink(&mut host_sink, close_codes::IDLE_TIMEOUT, "tunnel idle timeout"),
            );
        }
        TunnelExit::ProtocolError => {
            let _ = tokio::join!(
                close_sink(&mut dialer_sink, close_codes::PROTOCOL_ERROR, "tunnel protocol error"),
                close_sink(&mut host_sink, close_codes::PROTOCOL_ERROR, "tunnel protocol error"),
            );
        }
        TunnelExit::IoError => {
            let _ = tokio::join!(
                close_sink(&mut dialer_sink, close_codes::PEER_DISCONNECTED, "peer I/O error"),
                close_sink(&mut host_sink, close_codes::PEER_DISCONNECTED, "peer I/O error"),
            );
        }
        TunnelExit::Shutdown => {
            let _ = tokio::join!(
                close_sink(&mut dialer_sink, 1001, "relay shutting down"),
                close_sink(&mut host_sink, 1001, "relay shutting down"),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pump_reader(
    stream: &mut futures_util::stream::SplitStream<WebSocketStream<RelayStream>>,
    peer_tx: &mpsc::Sender<Message>,
    self_tx: &mpsc::Sender<Message>,
    rate_limiter: &TokenBucket,
    metrics: &RelayMetrics,
    last_activity_ms: &AtomicU64,
    origin: Instant,
    max_frame_bytes: usize,
    on_clean_close: TunnelExit,
) -> TunnelExit {
    while let Some(item) = stream.next().await {
        match item {
            Ok(Message::Binary(payload)) => {
                let len = payload.len();
                if len > max_frame_bytes {
                    return TunnelExit::ProtocolError;
                }
                last_activity_ms.store(origin.elapsed().as_millis() as u64, Ordering::Release);
                rate_limiter.acquire(len).await;
                if peer_tx.send(Message::Binary(payload)).await.is_err() {
                    return TunnelExit::IoError;
                }
                metrics
                    .bytes_forwarded
                    .fetch_add(len as u64, Ordering::Relaxed);
            }
            Ok(Message::Ping(p)) => {
                let _ = self_tx.try_send(Message::Pong(p));
            }
            Ok(Message::Pong(_)) => {}
            Ok(Message::Close(_)) => return on_clean_close,
            Ok(Message::Text(_)) | Ok(Message::Frame(_)) => return TunnelExit::ProtocolError,
            Err(_) => return TunnelExit::IoError,
        }
    }
    on_clean_close
}

async fn pump_writer(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<RelayStream>, Message>,
    rx: &mut mpsc::Receiver<Message>,
) -> TunnelExit {
    while let Some(msg) = rx.recv().await {
        if sink.send(msg).await.is_err() {
            return TunnelExit::IoError;
        }
    }
    TunnelExit::IoError
}

async fn drain_remaining(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<RelayStream>, Message>,
    rx: &mut mpsc::Receiver<Message>,
) {
    while let Some(msg) = rx.recv().await {
        if sink.send(msg).await.is_err() {
            break;
        }
    }
}

async fn watch_tunnel_idle(
    last_activity_ms: &AtomicU64,
    origin: Instant,
    idle_timeout: Duration,
) -> TunnelExit {
    let poll = (idle_timeout / 4).clamp(Duration::from_millis(20), Duration::from_secs(1));
    let timeout_ms = idle_timeout.as_millis() as u64;
    loop {
        tokio::time::sleep(poll).await;
        let now_ms = origin.elapsed().as_millis() as u64;
        let last = last_activity_ms.load(Ordering::Acquire);
        if now_ms.saturating_sub(last) >= timeout_ms {
            return TunnelExit::IdleTimeout;
        }
    }
}

enum SlotRegisterOutcome {
    Registered {
        replaced_old_tx: Option<mpsc::Sender<SlotControlEvent>>,
    },
    OccupiedByDifferentKey,
    HostIdMismatch,
}

fn register_slot_sync(
    state: &SharedState,
    claimed_host_id: &str,
    derived_host_id: &str,
    public_key: [u8; ED25519_PUBLIC_KEY_BYTES],
    session_id: u64,
    ctrl_tx: mpsc::Sender<SlotControlEvent>,
) -> SlotRegisterOutcome {
    let mut slots = state.slots.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = slots.get(claimed_host_id) {
        if existing.public_key != public_key {
            return SlotRegisterOutcome::OccupiedByDifferentKey;
        }
        // Same authenticated Ed25519 owner reconnecting: keep slot tunnel limits & rate limiter intact.
        let tunnel_semaphore = Arc::clone(&existing.tunnel_semaphore);
        let rate_limiter = Arc::clone(&existing.rate_limiter);
        let old = slots.insert(
            claimed_host_id.to_string(),
            SlotEntry {
                session_id,
                public_key,
                ctrl_tx,
                tunnel_semaphore,
                rate_limiter,
            },
        );
        state
            .metrics
            .active_slots
            .store(slots.len(), Ordering::Release);
        SlotRegisterOutcome::Registered {
            replaced_old_tx: old.map(|o| o.ctrl_tx),
        }
    } else {
        if claimed_host_id != derived_host_id {
            return SlotRegisterOutcome::HostIdMismatch;
        }
        slots.insert(
            claimed_host_id.to_string(),
            SlotEntry {
                session_id,
                public_key,
                ctrl_tx,
                tunnel_semaphore: Arc::new(Semaphore::new(state.config.max_tunnels_per_slot)),
                rate_limiter: Arc::new(TokenBucket::new(
                    state.config.rate_limit_bytes_per_sec,
                    state.config.rate_limit_burst_bytes,
                )),
            },
        );
        state
            .metrics
            .active_slots
            .store(slots.len(), Ordering::Release);
        SlotRegisterOutcome::Registered {
            replaced_old_tx: None,
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

async fn send_control_json(
    ws: &mut WebSocketStream<RelayStream>,
    msg: &ControlServerMessage,
) -> Result<(), RelayError> {
    let json = serde_json::to_string(msg)
        .map_err(|err| RelayError::Protocol(format!("serialize control message: {err}")))?;
    ws.send(Message::Text(json.into()))
        .await
        .map_err(|err| RelayError::WebSocket(err.to_string()))
}

async fn send_control_error(
    ws: &mut WebSocketStream<RelayStream>,
    code: u16,
    message: &str,
) -> Result<(), RelayError> {
    send_control_json(
        ws,
        &ControlServerMessage::Error {
            code,
            message: message.to_string(),
        },
    )
    .await
}

async fn close_ws(
    ws: &mut WebSocketStream<RelayStream>,
    code: u16,
    reason: &str,
) -> Result<(), ()> {
    let frame = CloseFrame {
        code: CloseCode::from(code),
        reason: reason.into(),
    };
    let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, ws.close(Some(frame))).await;
    Ok(())
}

async fn close_sink(
    sink: &mut futures_util::stream::SplitSink<WebSocketStream<RelayStream>, Message>,
    code: u16,
    reason: &str,
) {
    let frame = CloseFrame {
        code: CloseCode::from(code),
        reason: reason.into(),
    };
    let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, sink.send(Message::Close(Some(frame)))).await;
    let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, sink.close()).await;
}
