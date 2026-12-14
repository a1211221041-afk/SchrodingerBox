//! Async Tokio networking bridge for `CoreRuntime` Peer RPC server, outbound mTLS calls,
//! cross-host watch callbacks, and live remote thread view streaming (`M6-04` / `M6-05`).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use tokio::runtime::{Builder as TokioRuntimeBuilder, Runtime as TokioRuntime};
use tokio::sync::oneshot;

use super::identity::{HostIdentity, HostIdentitySummary};
use super::mtls::{LivePeerTrustStore, PeerMtlsAcceptor, PeerMtlsConnector};
use super::remote_view::RemoteResyncReason;
use super::rpc::{
    PeerPushEvent, PeerRpcError, RemoteThreadViewUpdate, SubscribeThreadViewParams,
    SubscribeThreadViewResponse, ThreadTranscriptSnapshotParams, WatchTerminalCallbackParams,
};
use super::service::{PeerRpcBackend, PeerRpcClient, PeerRpcServer, PeerRpcServerMetrics};
use super::PeerError;
use crate::model::TranscriptPage;

const REMOTE_STREAM_RECONNECT_INITIAL_DELAY: Duration = Duration::from_millis(60);
const REMOTE_STREAM_RECONNECT_MAX_DELAY: Duration = Duration::from_millis(500);
const REMOTE_STREAM_MAX_RECONNECT_ATTEMPTS: usize = 30;
const REMOTE_RESYNC_SNAPSHOT_LIMIT: usize = 200;

/// Shared lock-free / RwLock snapshot of peer networking state exposed on [`crate::command::CoreHandle`].
pub struct PeerRuntimeShared {
    host_identity: RwLock<Option<HostIdentity>>,
    trust_store: LivePeerTrustStore,
    server_addr: RwLock<Option<SocketAddr>>,
    server_metrics: RwLock<Option<Arc<PeerRpcServerMetrics>>>,
    remote_view_cached_items: AtomicUsize,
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

/// Lazily initialized multi-threaded Tokio runtime hosting Peer RPC server & outbound mTLS tasks.
/// Consumes zero threads until the first peer server bind or outbound peer RPC call.
pub struct PeerNetworkRuntime {
    tokio_rt: OnceLock<TokioRuntime>,
    server: Mutex<Option<PeerRpcServer>>,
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
}

impl Drop for PeerNetworkRuntime {
    fn drop(&mut self) {
        self.stop_server();
    }
}

/// Connects to the first reachable TCP endpoint of `expected_host_id` using pinned TLS 1.3 mTLS.
pub async fn connect_peer_endpoints(
    connector: &PeerMtlsConnector,
    expected_host_id: &str,
    endpoints: &[String],
) -> Result<PeerRpcClient, PeerRpcError> {
    if endpoints.is_empty() {
        return Err(PeerRpcError::transport(format!(
            "paired peer '{expected_host_id}' has no configured endpoints"
        )));
    }
    let mut last_err = None;
    for ep in endpoints {
        let trimmed = ep.trim();
        if trimmed.is_empty() {
            continue;
        }
        match PeerRpcClient::connect_tcp(connector, expected_host_id, trimmed).await {
            Ok(client) => return Ok(client),
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    Err(last_err.map(PeerRpcError::from).unwrap_or_else(|| {
        PeerRpcError::transport(format!("peer '{expected_host_id}' is unreachable"))
    }))
}

/// Sends a one-shot cross-host Watch terminal callback over mTLS to `caller_host_id`.
pub async fn send_watch_terminal_callback(
    connector: PeerMtlsConnector,
    caller_host_id: String,
    endpoints: Vec<String>,
    callback: WatchTerminalCallbackParams,
) -> Result<(), PeerRpcError> {
    let client = connect_peer_endpoints(&connector, &caller_host_id, &endpoints).await?;
    let _ = client.watch_terminal_callback(&callback).await?;
    Ok(())
}

/// Events produced by the background remote thread view stream task (`M6-05`).
#[derive(Debug)]
pub enum RemoteViewStreamSignal {
    Opened {
        generation: u64,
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
        new_subscription_id: Option<u64>,
        snapshot: TranscriptPage,
        reason: RemoteResyncReason,
    },
    Error {
        generation: u64,
        host_id: String,
        thread_id: String,
        message: String,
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

/// Spawns the live remote thread view streaming task for `(host_id, thread_id)`:
/// - Subscribes via `subscribe_thread_view`;
/// - Forwards live incremental updates via `emit_signal`;
/// - Automatically resynchronizes by `item_seq` on `ThreadViewLagged` or transport disconnect/reconnect;
/// - Immediately sends `unsubscribe_thread_view` when cancelled (switched away or closed).
#[allow(clippy::too_many_arguments)]
pub fn spawn_remote_thread_stream_task<F>(
    rt: &tokio::runtime::Handle,
    generation: u64,
    connector: PeerMtlsConnector,
    host_id: String,
    endpoints: Vec<String>,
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

        let mut client = match connect_peer_endpoints(&connector, &host_id, &endpoints).await {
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

        let sub_resp = match client
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: shared_workspace_id.clone(),
                thread_id: thread_id.clone(),
                after_seq: None,
                tail_limit: Some(tail_limit),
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

        if let Some(latest) = sub_resp.snapshot.latest_seq {
            record_seq(latest);
        }
        let mut current_sub_id = sub_resp.subscription_id;
        emit_signal(RemoteViewStreamSignal::Opened {
            generation,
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
                                | RemoteThreadViewUpdate::TranscriptItemUpserted { item } => {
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
                                        new_subscription_id: None,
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
                                match connect_peer_endpoints(&connector, &host_id, &endpoints).await {
                                    Ok(new_client) => {
                                        let after_seq = read_after_seq();
                                        match new_client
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
                                                client = new_client;
                                                emit_signal(RemoteViewStreamSignal::Resynced {
                                                    generation,
                                                    host_id: host_id.clone(),
                                                    thread_id: thread_id.clone(),
                                                    new_subscription_id: Some(current_sub_id),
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
