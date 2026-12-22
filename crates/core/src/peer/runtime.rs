//! Async Tokio networking bridge for `CoreRuntime` Peer RPC server, outbound mTLS calls,
//! direct-first with automatic Relay WSS fallback, cross-host watch callbacks, and live remote
//! thread view streaming (`M6-04` / `M6-05` / `M7-03`).

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::runtime::{Builder as TokioRuntimeBuilder, Runtime as TokioRuntime};
use tokio::sync::oneshot;

use super::identity::{HostIdentity, HostIdentitySummary};
use super::mtls::{LivePeerTrustStore, PeerMtlsAcceptor, PeerMtlsConnector};
use super::relay_client::{
    RelayRegistrationHandle, RelayRegistrationState, RelayTlsConfig, dial_peer_via_relay,
    spawn_relay_registration_daemon,
};
use super::remote_view::RemoteResyncReason;
use super::rpc::{
    PeerPushEvent, PeerRpcError, RemotePendingInteraction, RemoteResolveInteractionResponse,
    RemoteThreadSummary, RemoteThreadViewUpdate, SubscribeThreadViewParams,
    SubscribeThreadViewResponse, ThreadTranscriptSnapshotParams, WatchTerminalCallbackParams,
};
use super::service::{PeerRpcBackend, PeerRpcClient, PeerRpcServer, PeerRpcServerMetrics};
use super::tailnet::is_tailnet_ip;
use super::PeerError;
use crate::model::{
    DEFAULT_TRANSCRIPT_PAGE_SIZE, MAX_INITIAL_USER_BACKFILL_ITEMS, MIN_INITIAL_TRANSCRIPT_ITEMS,
    PeerTransportKind, PendingInteractionRef, SequencedTranscriptItem, TranscriptPage,
    is_user_or_parent_prompt_item,
};

const DIRECT_ENDPOINT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REMOTE_STREAM_RECONNECT_INITIAL_DELAY: Duration = Duration::from_millis(60);
const REMOTE_STREAM_RECONNECT_MAX_DELAY: Duration = Duration::from_millis(500);
const REMOTE_STREAM_MAX_RECONNECT_ATTEMPTS: usize = 30;
const REMOTE_RESYNC_SNAPSHOT_LIMIT: usize = 200;
const MAX_REMOTE_INITIAL_BACKFILL_PAGES: usize = 10;

/// Prepends an older transcript page fetched via `before_seq` ahead of `snapshot`, preserving
/// ascending `item_seq` order, deduplicating items and payload blob metadata, and updating
/// `earliest_seq`, `latest_seq`, `total_items`, and `has_more` (`WO-014`).
pub fn prepend_older_page_into_snapshot(
    snapshot: &mut TranscriptPage,
    older: TranscriptPage,
) -> usize {
    let existing_seqs: BTreeSet<i64> = snapshot.items.iter().map(|entry| entry.item_seq).collect();
    let mut merged: Vec<SequencedTranscriptItem> = older
        .items
        .into_iter()
        .filter(|entry| !existing_seqs.contains(&entry.item_seq))
        .collect();
    let added = merged.len();
    merged.append(&mut snapshot.items);
    merged.sort_by_key(|entry| entry.item_seq);
    snapshot.items = merged;

    snapshot.earliest_seq = snapshot.items.first().map(|entry| entry.item_seq);
    snapshot.latest_seq = snapshot.items.last().map(|entry| entry.item_seq);
    snapshot.total_items = snapshot
        .total_items
        .max(older.total_items)
        .max(snapshot.items.len());
    snapshot.has_more = older.has_more;

    let mut existing_blobs: BTreeSet<String> = snapshot
        .payload_blobs
        .iter()
        .map(|meta| meta.item_id.clone())
        .collect();
    for meta in older.payload_blobs {
        if existing_blobs.insert(meta.item_id.clone()) {
            snapshot.payload_blobs.push(meta);
        }
    }
    added
}

/// Connection target describing both direct TCP endpoints (Tailscale / LAN) and optional
/// outbound WSS Relay fallback for a paired remote peer (`M7-03`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerDialTarget {
    pub host_id: String,
    pub endpoints: Vec<String>,
    pub relay_url: Option<String>,
    pub relay_tls: RelayTlsConfig,
    /// When `true`, skips all direct TCP endpoints and connects exclusively via `relay_url`
    /// (used for symmetric-NAT / Relay-only testing).
    pub disable_direct: bool,
}

impl PeerDialTarget {
    pub fn direct_only(host_id: impl Into<String>, endpoints: Vec<String>) -> Self {
        Self {
            host_id: host_id.into(),
            endpoints,
            relay_url: None,
            relay_tls: RelayTlsConfig::SystemRoots,
            disable_direct: false,
        }
    }

    pub fn relay_only(
        host_id: impl Into<String>,
        relay_url: impl Into<String>,
        relay_tls: RelayTlsConfig,
    ) -> Self {
        Self {
            host_id: host_id.into(),
            endpoints: Vec::new(),
            relay_url: Some(relay_url.into()),
            relay_tls,
            disable_direct: true,
        }
    }
}

/// Authenticated [`PeerRpcClient`] paired with the actual transport path that succeeded.
pub struct ConnectedPeerClient {
    pub client: PeerRpcClient,
    pub transport: PeerTransportKind,
}

/// Classifies a single `host:port` direct endpoint as `TailscaleDirect` or `Direct`.
pub fn classify_endpoint_transport(endpoint: &str) -> PeerTransportKind {
    let trimmed = endpoint.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return if is_tailnet_ip(sock.ip()) {
            PeerTransportKind::TailscaleDirect
        } else {
            PeerTransportKind::Direct
        };
    }
    let host = trimmed
        .trim_start_matches('[')
        .split(']')
        .next()
        .unwrap_or(trimmed)
        .split(':')
        .next()
        .unwrap_or(trimmed);
    if host.parse::<IpAddr>().is_ok_and(is_tailnet_ip) {
        PeerTransportKind::TailscaleDirect
    } else {
        PeerTransportKind::Direct
    }
}

/// Shared lock-free / RwLock snapshot of peer networking state exposed on [`crate::command::CoreHandle`].
pub struct PeerRuntimeShared {
    host_identity: RwLock<Option<HostIdentity>>,
    trust_store: LivePeerTrustStore,
    server_addr: RwLock<Option<SocketAddr>>,
    server_metrics: RwLock<Option<Arc<PeerRpcServerMetrics>>>,
    remote_view_cached_items: AtomicUsize,
    relay_state: RwLock<RelayRegistrationState>,
    peer_active_transports: RwLock<HashMap<String, PeerTransportKind>>,
}

impl Default for PeerRuntimeShared {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerRuntimeShared {
    pub fn new() -> Self {
        Self {
            host_identity: RwLock::new(None),
            trust_store: LivePeerTrustStore::new(),
            server_addr: RwLock::new(None),
            server_metrics: RwLock::new(None),
            remote_view_cached_items: AtomicUsize::new(0),
            relay_state: RwLock::new(RelayRegistrationState::Disabled),
            peer_active_transports: RwLock::new(HashMap::new()),
        }
    }

    pub fn set_host_identity(&self, identity: HostIdentity) {
        let mut guard = self
            .host_identity
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(identity);
    }

    pub fn host_identity(&self) -> Option<HostIdentity> {
        self.host_identity
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn host_identity_summary(&self) -> Option<HostIdentitySummary> {
        self.host_identity().map(|id| id.summary())
    }

    pub fn trust_store(&self) -> &LivePeerTrustStore {
        &self.trust_store
    }

    pub fn set_server_state(&self, addr: Option<SocketAddr>, metrics: Option<Arc<PeerRpcServerMetrics>>) {
        *self
            .server_addr
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = addr;
        *self
            .server_metrics
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = metrics;
    }

    pub fn server_addr(&self) -> Option<SocketAddr> {
        *self
            .server_addr
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn server_metrics(&self) -> Option<Arc<PeerRpcServerMetrics>> {
        self.server_metrics
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_remote_view_cached_items(&self, count: usize) {
        self.remote_view_cached_items.store(count, Ordering::Release);
    }

    pub fn remote_view_cached_items(&self) -> usize {
        self.remote_view_cached_items.load(Ordering::Acquire)
    }

    pub fn set_relay_state(&self, state: RelayRegistrationState) {
        *self
            .relay_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = state;
    }

    pub fn relay_state(&self) -> RelayRegistrationState {
        self.relay_state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Records the latest observed active transport kind for `host_id`.
    /// Returns `true` when the value changed (or was newly recorded).
    pub fn set_peer_active_transport(&self, host_id: &str, transport: PeerTransportKind) -> bool {
        let mut guard = self
            .peer_active_transports
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prev = guard.insert(host_id.trim().to_string(), transport);
        prev != Some(transport)
    }

    pub fn peer_active_transport(&self, host_id: &str) -> Option<PeerTransportKind> {
        self.peer_active_transports
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(host_id.trim())
            .copied()
    }

    pub fn clear_peer_active_transport(&self, host_id: &str) {
        self.peer_active_transports
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(host_id.trim());
    }

    pub fn mtls_connector(&self) -> Option<PeerMtlsConnector> {
        let id = self.host_identity()?;
        Some(PeerMtlsConnector::new(id, Arc::new(self.trust_store.clone())))
    }

    pub fn mtls_acceptor(&self) -> Result<PeerMtlsAcceptor, PeerError> {
        let id = self
            .host_identity()
            .ok_or_else(|| PeerError::InvalidInput("host identity not yet initialized".into()))?;
        PeerMtlsAcceptor::new(&id, Arc::new(self.trust_store.clone()))
    }
}

/// Lazily initialized multi-threaded Tokio runtime hosting Peer RPC server, Relay registration
/// daemon, and outbound mTLS tasks.
/// Consumes zero threads until the first peer server bind, relay registration, or outbound RPC call.
pub struct PeerNetworkRuntime {
    tokio_rt: OnceLock<TokioRuntime>,
    server: Mutex<Option<PeerRpcServer>>,
    relay: Mutex<Option<RelayRegistrationHandle>>,
}

impl Default for PeerNetworkRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerNetworkRuntime {
    pub fn new() -> Self {
        Self {
            tokio_rt: OnceLock::new(),
            server: Mutex::new(None),
            relay: Mutex::new(None),
        }
    }

    pub fn handle(&self) -> tokio::runtime::Handle {
        self.tokio_rt
            .get_or_init(|| {
                TokioRuntimeBuilder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("workbench-peer-io")
                    .enable_all()
                    .build()
                    .expect("failed to build workbench peer tokio runtime")
            })
            .handle()
            .clone()
    }

    pub fn start_server(
        &self,
        addr: SocketAddr,
        allow_loopback_for_test: bool,
        acceptor: PeerMtlsAcceptor,
        backend: Arc<PeerRpcBackend>,
    ) -> Result<(SocketAddr, Arc<PeerRpcServerMetrics>), PeerError> {
        let rt = self.handle();
        let server = rt.block_on(PeerRpcServer::bind(
            addr,
            allow_loopback_for_test,
            acceptor,
            backend,
        ))?;
        let local_addr = server.local_addr();
        let metrics = Arc::clone(server.metrics());
        let mut guard = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(prev) = guard.replace(server) {
            rt.block_on(prev.shutdown());
        }
        Ok((local_addr, metrics))
    }

    pub fn stop_server(&self) {
        let prev = {
            let mut guard = self
                .server
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        if let Some(server) = prev
            && let Some(rt) = self.tokio_rt.get()
        {
            rt.block_on(server.shutdown());
        }
    }

    pub fn start_relay_registration<F>(
        &self,
        relay_url: String,
        tls_config: RelayTlsConfig,
        identity: HostIdentity,
        acceptor: PeerMtlsAcceptor,
        backend: Arc<PeerRpcBackend>,
        on_state_change: F,
    ) -> Result<String, PeerError>
    where
        F: Fn(RelayRegistrationState) + Send + Sync + 'static,
    {
        let rt = self.handle();
        let prev = {
            let mut guard = self
                .relay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        if let Some(old) = prev {
            rt.block_on(old.shutdown());
        }

        let handle = spawn_relay_registration_daemon(
            &rt,
            relay_url,
            tls_config,
            identity,
            acceptor,
            backend,
            on_state_change,
        )?;
        let canonical = handle.relay_url().to_string();
        let mut guard = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(handle);
        Ok(canonical)
    }

    pub fn stop_relay_registration(&self) {
        let prev = {
            let mut guard = self
                .relay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        if let Some(handle) = prev
            && let Some(rt) = self.tokio_rt.get()
        {
            rt.block_on(handle.shutdown());
        }
    }
}

impl Drop for PeerNetworkRuntime {
    fn drop(&mut self) {
        self.stop_relay_registration();
        self.stop_server();
    }
}

/// Connects to the first reachable direct TCP endpoint of `expected_host_id` using pinned TLS 1.3 mTLS.
pub async fn connect_peer_endpoints(
    connector: &PeerMtlsConnector,
    expected_host_id: &str,
    endpoints: &[String],
) -> Result<PeerRpcClient, PeerRpcError> {
    let target = PeerDialTarget::direct_only(expected_host_id, endpoints.to_vec());
    Ok(connect_peer_with_fallback(connector, &target).await?.client)
}

/// Connects to a paired remote host using **direct-first, automatic Relay fallback** (`M7-03`):
/// 1. When `!target.disable_direct && !target.endpoints.is_empty()`, tries each direct TCP endpoint
///    with bounded timeout and pinned M6 mTLS. If a peer's TLS certificate is explicitly rejected
///    (`PeerError::TrustRejected`), fails fast without falling back.
/// 2. If direct endpoints are empty, disabled (`disable_direct`), or all unreachable over TCP/I/O,
///    and `target.relay_url` is configured, automatically falls back to dialing through
///    `workbench-relay` (`WSS /dial/<host_id>`) and running the exact same M6 inner mTLS handshake.
pub async fn connect_peer_with_fallback(
    connector: &PeerMtlsConnector,
    target: &PeerDialTarget,
) -> Result<ConnectedPeerClient, PeerRpcError> {
    let mut last_direct_err: Option<PeerError> = None;

    if !target.disable_direct {
        for ep in &target.endpoints {
            let trimmed = ep.trim();
            if trimmed.is_empty() {
                continue;
            }
            let tcp_res =
                tokio::time::timeout(DIRECT_ENDPOINT_CONNECT_TIMEOUT, TcpStream::connect(trimmed))
                    .await;
            let tcp = match tcp_res {
                Ok(Ok(stream)) => stream,
                Ok(Err(err)) => {
                    last_direct_err = Some(PeerError::Io(format!(
                        "connect to peer '{trimmed}' failed: {err}"
                    )));
                    continue;
                }
                Err(_) => {
                    last_direct_err = Some(PeerError::Io(format!(
                        "connect to peer '{trimmed}' timed out"
                    )));
                    continue;
                }
            };
            let _ = tcp.set_nodelay(true);
            match PeerRpcClient::connect_over_stream(connector, &target.host_id, tcp).await {
                Ok(client) => {
                    return Ok(ConnectedPeerClient {
                        client,
                        transport: classify_endpoint_transport(trimmed),
                    });
                }
                Err(err @ PeerError::TrustRejected(_)) => {
                    // Cryptographic trust rejection (wrong fingerprint / revoked peer) MUST fail fast.
                    return Err(PeerRpcError::from(err));
                }
                Err(err) => {
                    last_direct_err = Some(err);
                }
            }
        }
    }

    if let Some(relay_url) = target
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let client =
            dial_peer_via_relay(connector, relay_url, &target.host_id, &target.relay_tls).await?;
        return Ok(ConnectedPeerClient {
            client,
            transport: PeerTransportKind::Relay,
        });
    }

    if let Some(err) = last_direct_err {
        return Err(PeerRpcError::from(err));
    }

    Err(PeerRpcError::transport(format!(
        "paired peer '{}' has no reachable endpoints or configured relay_url",
        target.host_id
    )))
}

/// Sends a one-shot cross-host Watch terminal callback over mTLS (direct-first with Relay fallback)
/// to `target.host_id`.
pub async fn send_watch_terminal_callback(
    connector: PeerMtlsConnector,
    target: PeerDialTarget,
    callback: WatchTerminalCallbackParams,
) -> Result<PeerTransportKind, PeerRpcError> {
    let connected = connect_peer_with_fallback(&connector, &target).await?;
    let _ = connected.client.watch_terminal_callback(&callback).await?;
    Ok(connected.transport)
}

/// Events produced by the background remote thread view stream task (`M6-05` / `M7-03`).
#[derive(Debug)]
pub enum RemoteViewStreamSignal {
    Opened {
        generation: u64,
        transport: PeerTransportKind,
        response: SubscribeThreadViewResponse,
    },
    Push {
        generation: u64,
        event: PeerPushEvent,
    },
    Resynced {
        generation: u64,
        host_id: String,
        thread_id: String,
        transport: Option<PeerTransportKind>,
        new_subscription_id: Option<u64>,
        thread: Option<RemoteThreadSummary>,
        pending_interactions: Option<Vec<PendingInteractionRef>>,
        snapshot: TranscriptPage,
        reason: RemoteResyncReason,
    },
    Error {
        generation: u64,
        host_id: String,
        thread_id: String,
        message: String,
    },
    /// Pending approval/question snapshot synced alongside `list_threads` (`V3-06`).
    HostPendingInteractionsSynced {
        host_id: String,
        is_append: bool,
        pending_interactions: Vec<RemotePendingInteraction>,
    },
    /// Completed manual UI `resolve_interaction` RPC (`V3-06`).
    InteractionResolved {
        host_id: String,
        thread_id: String,
        interaction_id: String,
        result: Result<RemoteResolveInteractionResponse, PeerRpcError>,
    },
}

/// Handle held by `CoreWorker` to cancel the currently active remote thread view subscription.
pub struct ActiveRemoteStreamHandle {
    pub generation: u64,
    pub host_id: String,
    pub thread_id: String,
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl ActiveRemoteStreamHandle {
    pub fn cancel(mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for ActiveRemoteStreamHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Spawns the live remote thread view streaming task for `(target.host_id, thread_id)`:
/// - Connects via direct-first / automatic Relay fallback (`connect_peer_with_fallback`);
/// - Subscribes via `subscribe_thread_view`;
/// - Forwards live incremental updates via `emit_signal`;
/// - Automatically resynchronizes by `item_seq` on `ThreadViewLagged` or transport disconnect/reconnect;
/// - Immediately sends `unsubscribe_thread_view` when cancelled (switched away or closed).
#[allow(clippy::too_many_arguments)]
pub fn spawn_remote_thread_stream_task<F>(
    rt: &tokio::runtime::Handle,
    generation: u64,
    connector: PeerMtlsConnector,
    target: PeerDialTarget,
    shared_workspace_id: Option<String>,
    thread_id: String,
    tail_limit: usize,
    queue_capacity: Option<usize>,
    emit_signal: F,
) -> ActiveRemoteStreamHandle
where
    F: Fn(RemoteViewStreamSignal) + Send + Sync + 'static,
{
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    let host_id = target.host_id.clone();
    let host_for_handle = host_id.clone();
    let thread_for_handle = thread_id.clone();

    rt.spawn(async move {
        let max_seen_seq = AtomicI64::new(i64::MIN);
        let read_after_seq = || -> Option<i64> {
            let v = max_seen_seq.load(Ordering::Acquire);
            (v != i64::MIN).then_some(v)
        };
        let record_seq = |seq: i64| {
            let mut cur = max_seen_seq.load(Ordering::Acquire);
            while seq > cur {
                match max_seen_seq.compare_exchange_weak(
                    cur,
                    seq,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
        };

        let connected = match connect_peer_with_fallback(&connector, &target).await {
            Ok(c) => c,
            Err(err) => {
                emit_signal(RemoteViewStreamSignal::Error {
                    generation,
                    host_id,
                    thread_id,
                    message: err.to_string(),
                });
                return;
            }
        };
        let mut client = connected.client;
        let initial_transport = connected.transport;

        let effective_tail_limit = tail_limit.clamp(MIN_INITIAL_TRANSCRIPT_ITEMS, 500);
        let max_backfill_items = effective_tail_limit.max(MAX_INITIAL_USER_BACKFILL_ITEMS);
        let mut sub_resp = match client
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: shared_workspace_id.clone(),
                thread_id: thread_id.clone(),
                after_seq: None,
                tail_limit: Some(effective_tail_limit),
                queue_capacity,
            })
            .await
        {
            Ok(r) => r,
            Err(err) => {
                emit_signal(RemoteViewStreamSignal::Error {
                    generation,
                    host_id,
                    thread_id,
                    message: err.to_string(),
                });
                return;
            }
        };

        // Backward-compatibility backfill for older remote peers that only returned the raw tail
        // page without expanding back to the most recent user / parent-session prompt (`WO-014`).
        let mut backfill_pages = 0usize;
        while sub_resp.snapshot.has_more
            && sub_resp.snapshot.items.len() < max_backfill_items
            && backfill_pages < MAX_REMOTE_INITIAL_BACKFILL_PAGES
            && !sub_resp
                .snapshot
                .items
                .iter()
                .any(|entry| is_user_or_parent_prompt_item(&entry.item))
        {
            let Some(before_seq) = sub_resp.snapshot.earliest_seq else {
                break;
            };
            let remaining_budget = max_backfill_items.saturating_sub(sub_resp.snapshot.items.len());
            let page_limit = remaining_budget.min(DEFAULT_TRANSCRIPT_PAGE_SIZE).max(1);
            match client
                .thread_transcript_snapshot(&ThreadTranscriptSnapshotParams {
                    shared_workspace_id: shared_workspace_id.clone(),
                    thread_id: thread_id.clone(),
                    after_seq: None,
                    before_seq: Some(before_seq),
                    limit: Some(page_limit),
                    ack_subscription_id: None,
                })
                .await
            {
                Ok(older_page) => {
                    backfill_pages += 1;
                    let added =
                        prepend_older_page_into_snapshot(&mut sub_resp.snapshot, older_page);
                    if added == 0 {
                        break;
                    }
                }
                Err(_) => break,
            }
        }

        if let Some(latest) = sub_resp.snapshot.latest_seq {
            record_seq(latest);
        }
        let mut current_sub_id = sub_resp.subscription_id;
        emit_signal(RemoteViewStreamSignal::Opened {
            generation,
            transport: initial_transport,
            response: sub_resp,
        });

        loop {
            tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    let _ = client.unsubscribe_thread_view(current_sub_id).await;
                    return;
                }
                maybe_ev = client.recv_push_event() => {
                    match maybe_ev {
                        Some(PeerPushEvent::ThreadViewUpdate {
                            subscription_id,
                            host_id: ev_host,
                            thread_id: ev_tid,
                            update,
                        }) => {
                            if subscription_id != current_sub_id {
                                continue;
                            }
                            match &update {
                                RemoteThreadViewUpdate::TranscriptItemAppended { item }
                                | RemoteThreadViewUpdate::TranscriptItemUpserted { item }
                                | RemoteThreadViewUpdate::InteractionRequested { item, .. } => {
                                    record_seq(item.item_seq);
                                }
                                _ => {}
                            }
                            emit_signal(RemoteViewStreamSignal::Push {
                                generation,
                                event: PeerPushEvent::ThreadViewUpdate {
                                    subscription_id,
                                    host_id: ev_host,
                                    thread_id: ev_tid,
                                    update,
                                },
                            });
                        }
                        Some(PeerPushEvent::ThreadViewLagged {
                            subscription_id,
                            missed_from_seq,
                            ..
                        }) => {
                            if subscription_id != current_sub_id {
                                continue;
                            }
                            let after_seq = read_after_seq();
                            match client
                                .thread_transcript_snapshot(&ThreadTranscriptSnapshotParams {
                                    shared_workspace_id: shared_workspace_id.clone(),
                                    thread_id: thread_id.clone(),
                                    after_seq,
                                    before_seq: None,
                                    limit: Some(REMOTE_RESYNC_SNAPSHOT_LIMIT),
                                    ack_subscription_id: Some(current_sub_id),
                                })
                                .await
                            {
                                Ok(page) => {
                                    if let Some(latest) = page.latest_seq {
                                        record_seq(latest);
                                    }
                                    emit_signal(RemoteViewStreamSignal::Resynced {
                                        generation,
                                        host_id: host_id.clone(),
                                        thread_id: thread_id.clone(),
                                        transport: None,
                                        new_subscription_id: None,
                                        thread: None,
                                        pending_interactions: None,
                                        snapshot: page,
                                        reason: RemoteResyncReason::Lagged { missed_from_seq },
                                    });
                                }
                                Err(_) => {
                                    // Fall through to reconnect loop if transport also broke.
                                }
                            }
                        }
                        Some(PeerPushEvent::WatchTerminal { .. }) => {}
                        None => {
                            // Transport disconnected unexpectedly: reconnect & resync by `after_seq`.
                            let mut delay = REMOTE_STREAM_RECONNECT_INITIAL_DELAY;
                            let mut reconnected = false;
                            for _ in 0..REMOTE_STREAM_MAX_RECONNECT_ATTEMPTS {
                                tokio::select! {
                                    biased;
                                    _ = &mut cancel_rx => return,
                                    _ = tokio::time::sleep(delay) => {}
                                }
                                match connect_peer_with_fallback(&connector, &target).await {
                                    Ok(reconn) => {
                                        let after_seq = read_after_seq();
                                        match reconn
                                            .client
                                            .subscribe_thread_view(&SubscribeThreadViewParams {
                                                shared_workspace_id: shared_workspace_id.clone(),
                                                thread_id: thread_id.clone(),
                                                after_seq,
                                                tail_limit: Some(tail_limit),
                                                queue_capacity,
                                            })
                                            .await
                                        {
                                            Ok(resp) => {
                                                if let Some(latest) = resp.snapshot.latest_seq {
                                                    record_seq(latest);
                                                }
                                                current_sub_id = resp.subscription_id;
                                                client = reconn.client;
                                                emit_signal(RemoteViewStreamSignal::Resynced {
                                                    generation,
                                                    host_id: host_id.clone(),
                                                    thread_id: thread_id.clone(),
                                                    transport: Some(reconn.transport),
                                                    new_subscription_id: Some(current_sub_id),
                                                    thread: Some(resp.thread),
                                                    pending_interactions: Some(
                                                        resp.pending_interactions,
                                                    ),
                                                    snapshot: resp.snapshot,
                                                    reason: RemoteResyncReason::Reconnected,
                                                });
                                                reconnected = true;
                                                break;
                                            }
                                            Err(_) => {
                                                delay = (delay * 2).min(REMOTE_STREAM_RECONNECT_MAX_DELAY);
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        delay = (delay * 2).min(REMOTE_STREAM_RECONNECT_MAX_DELAY);
                                    }
                                }
                            }
                            if !reconnected {
                                emit_signal(RemoteViewStreamSignal::Error {
                                    generation,
                                    host_id,
                                    thread_id,
                                    message: "remote thread view stream disconnected and reconnect attempts exhausted".into(),
                                });
                                return;
                            }
                        }
                    }
                }
            }
        }
    });

    ActiveRemoteStreamHandle {
        generation,
        host_id: host_for_handle,
        thread_id: thread_for_handle,
        cancel_tx: Some(cancel_tx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PayloadBlobKind, PayloadBlobMeta, TranscriptItem};

    #[test]
    fn wo014_prepend_older_page_into_snapshot_dedups_and_preserves_order() {
        let mut snapshot = TranscriptPage {
            thread_id: "rthr-1".into(),
            items: vec![
                SequencedTranscriptItem {
                    item_seq: 11,
                    item: TranscriptItem::assistant("a-11", "步骤 11", "10:01", false),
                },
                SequencedTranscriptItem {
                    item_seq: 12,
                    item: TranscriptItem::assistant("a-12", "步骤 12", "10:02", false),
                },
            ],
            earliest_seq: Some(11),
            latest_seq: Some(12),
            total_items: 12,
            has_more: true,
            has_newer: false,
            payload_blobs: vec![PayloadBlobMeta {
                thread_id: "rthr-1".into(),
                item_id: "blob-11".into(),
                kind: PayloadBlobKind::CommandOutput,
                byte_len: 100,
                line_count: 5,
            }],
        };

        // Older page includes an overlapping seq 11 + duplicate blob meta plus seq 9..=10.
        let older = TranscriptPage {
            thread_id: "rthr-1".into(),
            items: vec![
                SequencedTranscriptItem {
                    item_seq: 9,
                    item: TranscriptItem::user("u-9", "远端最近用户消息", "10:00"),
                },
                SequencedTranscriptItem {
                    item_seq: 10,
                    item: TranscriptItem::assistant("a-10", "步骤 10", "10:00", false),
                },
                SequencedTranscriptItem {
                    item_seq: 11,
                    item: TranscriptItem::assistant("a-11", "步骤 11", "10:01", false),
                },
            ],
            earliest_seq: Some(9),
            latest_seq: Some(11),
            total_items: 12,
            has_more: true,
            has_newer: false,
            payload_blobs: vec![
                PayloadBlobMeta {
                    thread_id: "rthr-1".into(),
                    item_id: "blob-11".into(),
                    kind: PayloadBlobKind::CommandOutput,
                    byte_len: 100,
                    line_count: 5,
                },
                PayloadBlobMeta {
                    thread_id: "rthr-1".into(),
                    item_id: "blob-9".into(),
                    kind: PayloadBlobKind::CommandOutput,
                    byte_len: 50,
                    line_count: 2,
                },
            ],
        };

        let added = prepend_older_page_into_snapshot(&mut snapshot, older);
        assert_eq!(added, 2);
        let seqs: Vec<i64> = snapshot.items.iter().map(|e| e.item_seq).collect();
        assert_eq!(seqs, vec![9, 10, 11, 12]);
        assert_eq!(snapshot.earliest_seq, Some(9));
        assert_eq!(snapshot.latest_seq, Some(12));
        assert!(snapshot.has_more);
        assert_eq!(snapshot.payload_blobs.len(), 2);
        assert!(snapshot
            .items
            .iter()
            .any(|e| is_user_or_parent_prompt_item(&e.item)));
    }
}
