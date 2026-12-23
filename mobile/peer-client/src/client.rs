//! Multi-host mobile peer client facade over `workbench-core` (`WO-131`).
//!
//! Manages:
//! - A shared multi-threaded `tokio::runtime::Runtime`
//! - Local Ed25519 `HostIdentity` persisted into Android `filesDir` (or any mobile data dir)
//! - Live pinned `LivePeerTrustStore` and multi-host mTLS connection pool with reconnect backoff
//! - Typed RPC wrappers for all mobile screens (workspaces, threads, live stream, composer,
//!   approvals/questions, files, and diffs)
//! - Bounded `EventQueue` + `NotificationTracker` for foreground/background mobile notifications

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use tokio::runtime::{Builder as TokioRuntimeBuilder, Runtime as TokioRuntime};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use workbench_core::model::{HarnessKind, PeerTransportKind, ThinkingLevel};
use workbench_core::peer::{
    HostIdentity, ListRemoteThreadsParams, ListRemoteThreadsResponse, ListSharedWorkspacesResponse,
    LivePeerTrustStore, PeerDialTarget, PeerError, PeerMtlsConnector, PeerPushEvent, PeerRpcClient,
    PeerRpcError, RelayTlsConfig, RemoteCapabilitiesResponse, RemoteCreateThreadParams,
    RemoteCreateThreadResponse, RemoteGetCapabilitiesParams, RemoteInteractionAction,
    RemoteListChangesParams, RemoteListChangesResponse, RemoteListDirParams, RemoteListDirResponse,
    RemoteReadFileParams, RemoteReadFileResponse, RemoteResolveInteractionParams,
    RemoteResolveInteractionResponse, RemoteThreadCancelParams, RemoteThreadSendParams,
    RemoteUpdateThreadConfigParams, RemoteUpdateThreadConfigResponse, SubscribeThreadViewParams,
    SubscribeThreadViewResponse, ThreadTranscriptSnapshotParams, TrustedPeer,
    connect_peer_with_fallback, decode_pairing_v2_code, redeem_peer_invite_over_tls,
};

use crate::events::{EventQueue, MobileBridgeEvent, NotificationTracker, current_unix_ms};

const RECONNECT_BASE_DELAY_MS: u64 = 500;
const RECONNECT_MAX_DELAY_MS: u64 = 15_000;
const HEALTH_POLL_INTERVAL_MS: u64 = 1_500;

/// Public identity info returned by `init(data_dir)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileIdentityInfo {
    pub mobile_host_id: String,
    pub mobile_cert_fp: String,
}

/// Offline preview of an `sbpair2:` / `wbpair2:` invite code (never exposes `secret`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvitePreview {
    pub invite_id: String,
    pub issuer_host_id: String,
    pub issuer_display_name: String,
    pub issuer_cert_fp: String,
    pub workspace_count: usize,
    pub harness_count: usize,
    pub model_count: usize,
    pub capability_tags: Vec<String>,
    pub expires_at_ms: i64,
    pub expired: bool,
    pub has_direct_endpoints: bool,
    pub has_relay: bool,
    pub grant_digest: String,
}

/// Persistable paired desktop host record returned by `enroll_invite` and accepted by `connect_host`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedHostRecord {
    pub host_id: String,
    pub display_name: String,
    pub cert_sha256: String,
    #[serde(default)]
    pub endpoints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_digest: Option<String>,
    #[serde(default)]
    pub paired_at_ms: i64,
}

/// Snapshot of a paired host's current connection status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConnectionStatus {
    pub host_id: String,
    pub display_name: String,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    pub reconnect_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Unified JSON response envelope returned across C-ABI, JNI, and `dispatch_command_json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BridgeResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

impl BridgeResponse {
    pub fn ok<T: Serialize>(data: T) -> Self {
        match serde_json::to_value(data) {
            Ok(val) => Self {
                ok: true,
                data: Some(val),
                error_code: None,
                error_message: None,
            },
            Err(err) => Self::err("serialize_error", err.to_string()),
        }
    }

    pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            error_code: Some(code.into()),
            error_message: Some(message.into()),
        }
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            r#"{"ok":false,"error_code":"serialize_error","error_message":"failed to encode bridge response"}"#.to_string()
        })
    }
}

/// Internal bridge error mapped into [`BridgeResponse`].
#[derive(Debug, Clone)]
pub struct BridgeError {
    pub code: String,
    pub message: String,
}

impl BridgeError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<PeerError> for BridgeError {
    fn from(value: PeerError) -> Self {
        let code = match &value {
            PeerError::InvalidInput(_) => "invalid_input",
            PeerError::Io(_) => "io_error",
            PeerError::Crypto(_) => "crypto_error",
            PeerError::PairingExpired => "pairing_expired",
            PeerError::PairingNonceUnknown => "pairing_nonce_unknown",
            PeerError::PairingNonceAlreadyUsed => "pairing_nonce_used",
            PeerError::SelfPairingForbidden => "self_pairing_forbidden",
            PeerError::TrustRejected(_) => "trust_rejected",
            PeerError::BindRejected(_) => "bind_rejected",
            PeerError::Store(_) => "store_error",
        };
        Self::new(code, value.to_string())
    }
}

impl From<PeerRpcError> for BridgeError {
    fn from(value: PeerRpcError) -> Self {
        Self::new(value.code, value.message)
    }
}

/// Resolution payload wrapper supporting either a JSON string or an inline JSON object.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ResolutionPayloadInput {
    JsonString(String),
    JsonObject(Value),
}

impl ResolutionPayloadInput {
    pub fn parse_action(&self) -> Result<RemoteInteractionAction, BridgeError> {
        match self {
            Self::JsonString(raw) => serde_json::from_str::<RemoteInteractionAction>(raw)
                .map_err(|err| BridgeError::new("invalid_resolution_json", err.to_string())),
            Self::JsonObject(val) => serde_json::from_value::<RemoteInteractionAction>(val.clone())
                .map_err(|err| BridgeError::new("invalid_resolution_json", err.to_string())),
        }
    }
}

fn deserialize_harness_kind<'de, D>(deserializer: D) -> Result<HarnessKind, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "codex" => Ok(HarnessKind::Codex),
        "pi" => Ok(HarnessKind::Pi),
        "agy" => Ok(HarnessKind::Agy),
        _ => Err(serde::de::Error::custom(format!(
            "unknown harness '{raw}', expected one of: Codex/codex, Pi/pi, Agy/agy"
        ))),
    }
}

fn deserialize_opt_thinking_level<'de, D>(
    deserializer: D,
) -> Result<Option<ThinkingLevel>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw_opt = Option::<String>::deserialize(deserializer)?;
    let Some(raw) = raw_opt else {
        return Ok(None);
    };
    let normalized = raw.trim().to_ascii_lowercase().replace(['-', '_'], "");
    if normalized.is_empty() {
        return Ok(None);
    }
    match normalized.as_str() {
        "off" => Ok(Some(ThinkingLevel::Off)),
        "low" => Ok(Some(ThinkingLevel::Low)),
        "medium" => Ok(Some(ThinkingLevel::Medium)),
        "high" => Ok(Some(ThinkingLevel::High)),
        "xhigh" => Ok(Some(ThinkingLevel::XHigh)),
        "max" => Ok(Some(ThinkingLevel::Max)),
        "ultra" => Ok(Some(ThinkingLevel::Ultra)),
        _ => Err(serde::de::Error::custom(format!(
            "unknown thinking_level '{raw}', expected one of: Off/off, Low/low, Medium/medium, High/high, XHigh/xhigh, Max/max, Ultra/ultra"
        ))),
    }
}

/// Tagged JSON command accepted by `dispatch_command_json`, C-ABI `sb_mobile_invoke`, and Android JNI.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum BridgeCommand {
    Init {
        data_dir: String,
    },
    PreviewInvite {
        code: String,
    },
    EnrollInvite {
        code: String,
        device_name: String,
    },
    ConnectHost {
        host: PairedHostRecord,
    },
    DisconnectHost {
        host_id: String,
    },
    HostConnectionStatus {
        host_id: String,
    },
    ListSharedWorkspaces {
        host_id: String,
    },
    GetCapabilities {
        host_id: String,
        #[serde(default)]
        shared_workspace_id: Option<String>,
    },
    ListThreads {
        host_id: String,
        #[serde(default)]
        shared_workspace_id: Option<String>,
        #[serde(default)]
        search: Option<String>,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    SubscribeThread {
        host_id: String,
        thread_id: String,
        #[serde(default)]
        shared_workspace_id: Option<String>,
        #[serde(default)]
        after_seq: Option<i64>,
        #[serde(default)]
        tail_limit: Option<usize>,
    },
    UnsubscribeThread {
        host_id: String,
        subscription_id: u64,
    },
    LoadTranscriptSnapshot {
        host_id: String,
        thread_id: String,
        #[serde(default)]
        shared_workspace_id: Option<String>,
        #[serde(default)]
        before_seq: Option<i64>,
        #[serde(default)]
        after_seq: Option<i64>,
        #[serde(default)]
        limit: Option<usize>,
    },
    SendMessage {
        host_id: String,
        thread_id: String,
        message: String,
        #[serde(default)]
        shared_workspace_id: Option<String>,
    },
    StopThread {
        host_id: String,
        thread_id: String,
        #[serde(default)]
        shared_workspace_id: Option<String>,
        #[serde(default)]
        reason: Option<String>,
    },
    CreateThread {
        host_id: String,
        shared_workspace_id: String,
        #[serde(deserialize_with = "deserialize_harness_kind")]
        harness: HarnessKind,
        first_prompt: String,
        #[serde(default)]
        model_id: Option<String>,
        #[serde(default, deserialize_with = "deserialize_opt_thinking_level")]
        thinking_level: Option<ThinkingLevel>,
    },
    UpdateThreadConfig {
        host_id: String,
        thread_id: String,
        #[serde(default)]
        shared_workspace_id: Option<String>,
        #[serde(default)]
        model_id: Option<String>,
        #[serde(default, deserialize_with = "deserialize_opt_thinking_level")]
        thinking_level: Option<ThinkingLevel>,
    },
    ResolveInteraction {
        host_id: String,
        thread_id: String,
        interaction_id: String,
        resolution_json: ResolutionPayloadInput,
        #[serde(default)]
        shared_workspace_id: Option<String>,
    },
    ListDir {
        host_id: String,
        shared_workspace_id: String,
        #[serde(default)]
        rel_path: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    ReadFile {
        host_id: String,
        shared_workspace_id: String,
        rel_path: String,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    ListChanges {
        host_id: String,
        thread_id: String,
        #[serde(default)]
        shared_workspace_id: Option<String>,
    },
    PollEvents {
        #[serde(default)]
        timeout_ms: u64,
    },
}

struct HostConnectionEntry {
    record: PairedHostRecord,
    client: Option<PeerRpcClient>,
    transport: Option<PeerTransportKind>,
    reconnect_attempts: u32,
    last_error: Option<String>,
    stop_tx: Option<watch::Sender<bool>>,
    supervisor_task: Option<JoinHandle<()>>,
    push_task: Option<JoinHandle<()>>,
}

impl HostConnectionEntry {
    fn stop_tasks(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.supervisor_task.take() {
            task.abort();
        }
        if let Some(task) = self.push_task.take() {
            task.abort();
        }
    }

    fn status(&self) -> HostConnectionStatus {
        let connected = self.client.as_ref().is_some_and(|c| !c.is_closed());
        HostConnectionStatus {
            host_id: self.record.host_id.clone(),
            display_name: self.record.display_name.clone(),
            connected,
            transport: if connected {
                self.transport.map(transport_label)
            } else {
                None
            },
            reconnect_attempts: self.reconnect_attempts,
            last_error: self.last_error.clone(),
        }
    }
}

/// Core shared mobile peer client bridge.
pub struct MobilePeerBridge {
    runtime: TokioRuntime,
    identity: RwLock<Option<HostIdentity>>,
    trust_store: LivePeerTrustStore,
    hosts: Arc<Mutex<HashMap<String, HostConnectionEntry>>>,
    events: Arc<EventQueue>,
    notifications: Arc<Mutex<NotificationTracker>>,
}

impl MobilePeerBridge {
    /// Creates a new isolated `MobilePeerBridge` with its own Tokio runtime and event queue.
    pub fn new() -> Result<Self, BridgeError> {
        let runtime = TokioRuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .thread_name("sb-mobile-peer")
            .enable_all()
            .build()
            .map_err(|err| BridgeError::new("runtime_init_failed", err.to_string()))?;
        Ok(Self {
            runtime,
            identity: RwLock::new(None),
            trust_store: LivePeerTrustStore::new(),
            hosts: Arc::new(Mutex::new(HashMap::new())),
            events: Arc::new(EventQueue::default()),
            notifications: Arc::new(Mutex::new(NotificationTracker::new())),
        })
    }

    /// Initializes or loads the device's persistent Ed25519 `HostIdentity` under `data_dir`.
    pub fn init(&self, data_dir: &str) -> Result<MobileIdentityInfo, BridgeError> {
        let trimmed = data_dir.trim();
        if trimmed.is_empty() {
            return Err(BridgeError::new(
                "invalid_input",
                "data_dir must not be empty",
            ));
        }
        let dir = PathBuf::from(trimmed);
        let loaded = HostIdentity::load_or_generate(&dir)?;
        let info = MobileIdentityInfo {
            mobile_host_id: loaded.host_id().to_string(),
            mobile_cert_fp: loaded.cert_sha256().to_string(),
        };
        let mut guard = self
            .identity
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(loaded);
        Ok(info)
    }

    /// Offline-decodes an `sbpair2:` (or legacy `wbpair2:`) code and returns a non-secret preview.
    pub fn preview_invite(&self, code: &str) -> Result<InvitePreview, BridgeError> {
        let payload = decode_pairing_v2_code(code)?;
        let now_ms = current_unix_ms();
        Ok(InvitePreview {
            invite_id: payload.invite_id,
            issuer_host_id: payload.issuer_host_id,
            issuer_display_name: payload.issuer_display_name,
            issuer_cert_fp: payload.issuer_fp,
            workspace_count: payload.summary.workspace_count,
            harness_count: payload.summary.harness_count,
            model_count: payload.summary.model_count,
            capability_tags: payload.summary.capability_tags,
            expires_at_ms: payload.expires_at_ms,
            expired: now_ms >= payload.expires_at_ms,
            has_direct_endpoints: !payload.endpoints.is_empty(),
            has_relay: payload
                .relay_url
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
            grant_digest: payload.grant_digest,
        })
    }

    /// Performs first-time `sb-pair/1` remote enrollment, pins the desktop host in the live trust
    /// store, establishes and verifies the initial `workbench-peer/1` mTLS connection, and returns
    /// the persistable [`PairedHostRecord`].
    pub fn enroll_invite(
        &self,
        code: &str,
        device_name: &str,
    ) -> Result<PairedHostRecord, BridgeError> {
        let identity = self.require_identity()?;
        let invite = decode_pairing_v2_code(code)?;
        let display_name = device_name.trim();
        if display_name.is_empty() {
            return Err(BridgeError::new(
                "invalid_input",
                "device_name must not be empty",
            ));
        }

        let redeem_resp = self.runtime.block_on(redeem_peer_invite_over_tls(
            &identity,
            &invite,
            display_name,
            &RelayTlsConfig::SystemRoots,
        ))?;
        if !redeem_resp.ok {
            return Err(BridgeError::new(
                redeem_resp
                    .error_code
                    .unwrap_or_else(|| "enroll_rejected".into()),
                redeem_resp
                    .message
                    .unwrap_or_else(|| "desktop rejected pairing invite".into()),
            ));
        }

        let record = PairedHostRecord {
            host_id: redeem_resp
                .issuer_host_id
                .unwrap_or_else(|| invite.issuer_host_id.clone()),
            display_name: redeem_resp
                .issuer_name
                .unwrap_or_else(|| invite.issuer_display_name.clone()),
            cert_sha256: invite.issuer_fp.clone(),
            endpoints: invite.endpoints.clone(),
            relay_url: invite.relay_url.clone(),
            grant_version: redeem_resp.grant_version,
            grant_digest: redeem_resp
                .grant_digest
                .or_else(|| Some(invite.grant_digest.clone())),
            paired_at_ms: current_unix_ms(),
        };

        // Pin the desktop host in our trust store and establish + verify the initial mTLS channel.
        self.register_trusted_host(&record)?;
        let connected = self.dial_host_sync(&identity, &record)?;
        self.runtime
            .block_on(connected.client.list_shared_workspaces())?;

        self.install_connected_host(record.clone(), connected.client, connected.transport);
        Ok(record)
    }

    /// Registers a previously persisted [`PairedHostRecord`], connects over mTLS, and starts the
    /// background reconnect supervisor for that host.
    pub fn connect_host(&self, host: PairedHostRecord) -> Result<HostConnectionStatus, BridgeError> {
        let identity = self.require_identity()?;
        self.register_trusted_host(&host)?;

        let dial_result = self.dial_host_sync(&identity, &host);
        match dial_result {
            Ok(connected) => {
                self.install_connected_host(host.clone(), connected.client, connected.transport);
                self.host_connection_status(&host.host_id)
            }
            Err(err) => {
                self.install_disconnected_host_with_supervisor(host.clone(), err.message.clone());
                Err(err)
            }
        }
    }

    /// Disconnects a host, stops its reconnect supervisor, and removes it from the active pool.
    pub fn disconnect_host(&self, host_id: &str) -> Result<HostConnectionStatus, BridgeError> {
        let trimmed = host_id.trim();
        let removed = {
            let mut guard = self
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(trimmed)
        };
        if let Some(mut entry) = removed {
            entry.stop_tasks();
            let display_name = entry.record.display_name.clone();
            self.events.push(MobileBridgeEvent::HostStateChanged {
                host_id: trimmed.to_string(),
                connected: false,
                detail: "disconnected".to_string(),
            });
            Ok(HostConnectionStatus {
                host_id: trimmed.to_string(),
                display_name,
                connected: false,
                transport: None,
                reconnect_attempts: 0,
                last_error: None,
            })
        } else {
            Ok(HostConnectionStatus {
                host_id: trimmed.to_string(),
                display_name: trimmed.to_string(),
                connected: false,
                transport: None,
                reconnect_attempts: 0,
                last_error: None,
            })
        }
    }

    /// Returns the current connection status for `host_id`.
    pub fn host_connection_status(&self, host_id: &str) -> Result<HostConnectionStatus, BridgeError> {
        let trimmed = host_id.trim();
        let guard = self
            .hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = guard.get(trimmed) else {
            return Err(BridgeError::new(
                "host_not_connected",
                format!("host '{trimmed}' is not registered in connection pool"),
            ));
        };
        Ok(entry.status())
    }

    pub fn list_shared_workspaces(
        &self,
        host_id: &str,
    ) -> Result<ListSharedWorkspacesResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let resp = self.runtime.block_on(client.list_shared_workspaces())?;
        Ok(resp)
    }

    pub fn get_capabilities(
        &self,
        host_id: &str,
        shared_workspace_id: Option<String>,
    ) -> Result<RemoteCapabilitiesResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = RemoteGetCapabilitiesParams {
            shared_workspace_id,
        };
        let resp = self.runtime.block_on(client.get_capabilities(&params))?;
        Ok(resp)
    }

    pub fn list_threads(
        &self,
        host_id: &str,
        shared_workspace_id: Option<String>,
        search: Option<String>,
        cursor: Option<String>,
        limit: Option<usize>,
    ) -> Result<ListRemoteThreadsResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = ListRemoteThreadsParams {
            shared_workspace_id,
            search,
            cursor,
            limit,
        };
        let resp = self.runtime.block_on(client.list_threads(&params))?;
        let host_name = self.host_display_name(host_id);
        let now_ms = current_unix_ms();

        // Feed thread states and pending interactions into NotificationTracker idempotently.
        let notifications = {
            let mut tracker = self
                .notifications
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut produced = Vec::new();
            for summary in &resp.threads {
                produced.extend(tracker.seed_thread_state(
                    host_id,
                    &host_name,
                    &summary.thread_id,
                    &summary.title,
                    &summary.state,
                    &[],
                    now_ms,
                ));
            }
            produced.extend(tracker.on_remote_pending_interactions(
                host_id,
                &host_name,
                &resp.pending_interactions,
                now_ms,
            ));
            produced
        };
        if !notifications.is_empty() {
            self.events.push_batch(
                notifications
                    .into_iter()
                    .map(MobileBridgeEvent::Notification),
            );
        }
        Ok(resp)
    }

    pub fn subscribe_thread(
        &self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        after_seq: Option<i64>,
        tail_limit: Option<usize>,
    ) -> Result<SubscribeThreadViewResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = SubscribeThreadViewParams {
            shared_workspace_id,
            thread_id: thread_id.to_string(),
            after_seq,
            tail_limit,
            queue_capacity: None,
        };
        let resp = self.runtime.block_on(client.subscribe_thread_view(&params))?;
        let host_name = self.host_display_name(host_id);
        let now_ms = current_unix_ms();
        let notifications = {
            let mut tracker = self
                .notifications
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            tracker.seed_thread_state(
                host_id,
                &host_name,
                &resp.thread.thread_id,
                &resp.thread.title,
                &resp.thread.state,
                &resp.pending_interactions,
                now_ms,
            )
        };
        if !notifications.is_empty() {
            self.events.push_batch(
                notifications
                    .into_iter()
                    .map(MobileBridgeEvent::Notification),
            );
        }
        Ok(resp)
    }

    pub fn unsubscribe_thread(
        &self,
        host_id: &str,
        subscription_id: u64,
    ) -> Result<Value, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let resp = self
            .runtime
            .block_on(client.unsubscribe_thread_view(subscription_id))?;
        Ok(resp)
    }

    pub fn load_transcript_snapshot(
        &self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        before_seq: Option<i64>,
        after_seq: Option<i64>,
        limit: Option<usize>,
    ) -> Result<workbench_core::model::TranscriptPage, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = ThreadTranscriptSnapshotParams {
            shared_workspace_id,
            thread_id: thread_id.to_string(),
            after_seq,
            before_seq,
            limit,
            ack_subscription_id: None,
        };
        let page = self
            .runtime
            .block_on(client.thread_transcript_snapshot(&params))?;
        Ok(page)
    }

    pub fn send_message(
        &self,
        host_id: &str,
        thread_id: &str,
        message: &str,
        shared_workspace_id: Option<String>,
    ) -> Result<Value, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = RemoteThreadSendParams {
            shared_workspace_id,
            thread_id: thread_id.to_string(),
            message: message.to_string(),
            annotations: Vec::new(),
        };
        let resp = self.runtime.block_on(client.thread_send(&params))?;
        Ok(resp)
    }

    pub fn stop_thread(
        &self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        reason: Option<String>,
    ) -> Result<Value, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = RemoteThreadCancelParams {
            shared_workspace_id,
            delegation_id: None,
            request_id: None,
            thread_id: Some(thread_id.to_string()),
            reason,
        };
        let resp = self.runtime.block_on(client.thread_cancel(&params))?;
        Ok(resp)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_thread(
        &self,
        host_id: &str,
        shared_workspace_id: &str,
        harness: HarnessKind,
        first_prompt: &str,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    ) -> Result<RemoteCreateThreadResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = RemoteCreateThreadParams {
            shared_workspace_id: shared_workspace_id.to_string(),
            harness,
            model_id,
            thinking_level,
            first_prompt: first_prompt.to_string(),
            client_op_id: None,
            annotations: Vec::new(),
        };
        let resp = self.runtime.block_on(client.create_thread(&params))?;
        Ok(resp)
    }

    pub fn update_thread_config(
        &self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    ) -> Result<RemoteUpdateThreadConfigResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = RemoteUpdateThreadConfigParams {
            shared_workspace_id,
            thread_id: thread_id.to_string(),
            model_id,
            thinking_level,
        };
        let resp = self
            .runtime
            .block_on(client.update_thread_config(&params))?;
        Ok(resp)
    }

    pub fn resolve_interaction(
        &self,
        host_id: &str,
        thread_id: &str,
        interaction_id: &str,
        action: RemoteInteractionAction,
        shared_workspace_id: Option<String>,
    ) -> Result<RemoteResolveInteractionResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = RemoteResolveInteractionParams {
            shared_workspace_id,
            thread_id: thread_id.to_string(),
            interaction_id: interaction_id.to_string(),
            action,
        };
        let resp = self.runtime.block_on(client.resolve_interaction(&params))?;
        Ok(resp)
    }

    pub fn list_dir(
        &self,
        host_id: &str,
        shared_workspace_id: &str,
        rel_path: Option<String>,
        limit: Option<usize>,
    ) -> Result<RemoteListDirResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = RemoteListDirParams {
            shared_workspace_id: shared_workspace_id.to_string(),
            relative_path: rel_path,
            limit,
        };
        let resp = self.runtime.block_on(client.list_dir(&params))?;
        Ok(resp)
    }

    pub fn read_file(
        &self,
        host_id: &str,
        shared_workspace_id: &str,
        rel_path: &str,
        max_bytes: Option<usize>,
    ) -> Result<RemoteReadFileResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = RemoteReadFileParams {
            shared_workspace_id: shared_workspace_id.to_string(),
            relative_path: rel_path.to_string(),
            max_bytes,
        };
        let resp = self.runtime.block_on(client.read_file(&params))?;
        Ok(resp)
    }

    pub fn list_changes(
        &self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
    ) -> Result<RemoteListChangesResponse, BridgeError> {
        let client = self.ensure_client(host_id)?;
        let params = RemoteListChangesParams {
            thread_id: thread_id.to_string(),
            shared_workspace_id,
        };
        let resp = self.runtime.block_on(client.list_changes(&params))?;
        Ok(resp)
    }

    /// Polls buffered [`MobileBridgeEvent`]s, blocking up to `timeout_ms` if the queue is empty.
    pub fn poll_events(&self, timeout_ms: u64) -> Vec<MobileBridgeEvent> {
        self.events.poll(timeout_ms)
    }

    /// Executes a single tagged JSON command and returns the JSON response envelope string.
    pub fn dispatch_command_json(&self, command_json: &str) -> String {
        let cmd: BridgeCommand = match serde_json::from_str(command_json) {
            Ok(parsed) => parsed,
            Err(err) => {
                return BridgeResponse::err("invalid_command_json", err.to_string())
                    .to_json_string();
            }
        };

        let response = match cmd {
            BridgeCommand::Init { data_dir } => wrap_res(self.init(&data_dir)),
            BridgeCommand::PreviewInvite { code } => wrap_res(self.preview_invite(&code)),
            BridgeCommand::EnrollInvite { code, device_name } => {
                wrap_res(self.enroll_invite(&code, &device_name))
            }
            BridgeCommand::ConnectHost { host } => wrap_res(self.connect_host(host)),
            BridgeCommand::DisconnectHost { host_id } => wrap_res(self.disconnect_host(&host_id)),
            BridgeCommand::HostConnectionStatus { host_id } => {
                wrap_res(self.host_connection_status(&host_id))
            }
            BridgeCommand::ListSharedWorkspaces { host_id } => {
                wrap_res(self.list_shared_workspaces(&host_id))
            }
            BridgeCommand::GetCapabilities {
                host_id,
                shared_workspace_id,
            } => wrap_res(self.get_capabilities(&host_id, shared_workspace_id)),
            BridgeCommand::ListThreads {
                host_id,
                shared_workspace_id,
                search,
                cursor,
                limit,
            } => wrap_res(self.list_threads(&host_id, shared_workspace_id, search, cursor, limit)),
            BridgeCommand::SubscribeThread {
                host_id,
                thread_id,
                shared_workspace_id,
                after_seq,
                tail_limit,
            } => wrap_res(self.subscribe_thread(
                &host_id,
                &thread_id,
                shared_workspace_id,
                after_seq,
                tail_limit,
            )),
            BridgeCommand::UnsubscribeThread {
                host_id,
                subscription_id,
            } => wrap_res(self.unsubscribe_thread(&host_id, subscription_id)),
            BridgeCommand::LoadTranscriptSnapshot {
                host_id,
                thread_id,
                shared_workspace_id,
                before_seq,
                after_seq,
                limit,
            } => wrap_res(self.load_transcript_snapshot(
                &host_id,
                &thread_id,
                shared_workspace_id,
                before_seq,
                after_seq,
                limit,
            )),
            BridgeCommand::SendMessage {
                host_id,
                thread_id,
                message,
                shared_workspace_id,
            } => wrap_res(self.send_message(&host_id, &thread_id, &message, shared_workspace_id)),
            BridgeCommand::StopThread {
                host_id,
                thread_id,
                shared_workspace_id,
                reason,
            } => wrap_res(self.stop_thread(&host_id, &thread_id, shared_workspace_id, reason)),
            BridgeCommand::CreateThread {
                host_id,
                shared_workspace_id,
                harness,
                first_prompt,
                model_id,
                thinking_level,
            } => wrap_res(self.create_thread(
                &host_id,
                &shared_workspace_id,
                harness,
                &first_prompt,
                model_id,
                thinking_level,
            )),
            BridgeCommand::UpdateThreadConfig {
                host_id,
                thread_id,
                shared_workspace_id,
                model_id,
                thinking_level,
            } => wrap_res(self.update_thread_config(
                &host_id,
                &thread_id,
                shared_workspace_id,
                model_id,
                thinking_level,
            )),
            BridgeCommand::ResolveInteraction {
                host_id,
                thread_id,
                interaction_id,
                resolution_json,
                shared_workspace_id,
            } => match resolution_json.parse_action() {
                Ok(action) => wrap_res(self.resolve_interaction(
                    &host_id,
                    &thread_id,
                    &interaction_id,
                    action,
                    shared_workspace_id,
                )),
                Err(err) => BridgeResponse::err(err.code, err.message),
            },
            BridgeCommand::ListDir {
                host_id,
                shared_workspace_id,
                rel_path,
                limit,
            } => wrap_res(self.list_dir(&host_id, &shared_workspace_id, rel_path, limit)),
            BridgeCommand::ReadFile {
                host_id,
                shared_workspace_id,
                rel_path,
                max_bytes,
            } => wrap_res(self.read_file(&host_id, &shared_workspace_id, &rel_path, max_bytes)),
            BridgeCommand::ListChanges {
                host_id,
                thread_id,
                shared_workspace_id,
            } => wrap_res(self.list_changes(&host_id, &thread_id, shared_workspace_id)),
            BridgeCommand::PollEvents { timeout_ms } => {
                BridgeResponse::ok(json!({ "events": self.poll_events(timeout_ms) }))
            }
        };

        response.to_json_string()
    }

    fn require_identity(&self) -> Result<HostIdentity, BridgeError> {
        self.identity
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| {
                BridgeError::new(
                    "not_initialized",
                    "mobile identity not initialized; call init(data_dir) first",
                )
            })
    }

    fn register_trusted_host(&self, host: &PairedHostRecord) -> Result<(), BridgeError> {
        self.trust_store.upsert_active_peer(TrustedPeer {
            host_id: host.host_id.clone(),
            display_name: host.display_name.clone(),
            cert_sha256: host.cert_sha256.clone(),
        })?;
        Ok(())
    }

    fn dial_host_sync(
        &self,
        identity: &HostIdentity,
        host: &PairedHostRecord,
    ) -> Result<workbench_core::peer::ConnectedPeerClient, BridgeError> {
        let connector = PeerMtlsConnector::new(identity.clone(), Arc::new(self.trust_store.clone()));
        let target = build_dial_target(host);
        let connected = self
            .runtime
            .block_on(connect_peer_with_fallback(&connector, &target))?;
        Ok(connected)
    }

    fn ensure_client(&self, host_id: &str) -> Result<PeerRpcClient, BridgeError> {
        let trimmed = host_id.trim();
        let existing_record = {
            let guard = self
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(trimmed) else {
                return Err(BridgeError::new(
                    "host_not_connected",
                    format!("host '{trimmed}' is not registered; call connect_host or enroll_invite first"),
                ));
            };
            if let Some(ref client) = entry.client {
                if !client.is_closed() {
                    return Ok(client.clone());
                }
            }
            entry.record.clone()
        };

        // Connection closed: attempt an immediate on-demand reconnect.
        let identity = self.require_identity()?;
        let connected = self.dial_host_sync(&identity, &existing_record)?;
        let client = connected.client.clone();
        self.install_connected_host(existing_record, connected.client, connected.transport);
        Ok(client)
    }

    fn host_display_name(&self, host_id: &str) -> String {
        let guard = self
            .hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(host_id.trim())
            .map(|e| e.record.display_name.clone())
            .unwrap_or_else(|| host_id.trim().to_string())
    }

    fn install_connected_host(
        &self,
        record: PairedHostRecord,
        client: PeerRpcClient,
        transport: PeerTransportKind,
    ) {
        let host_id = record.host_id.clone();
        let host_name = record.display_name.clone();
        let (stop_tx, stop_rx) = watch::channel(false);

        let push_task = self.spawn_push_dispatcher(host_id.clone(), host_name.clone(), client.clone());
        let supervisor_task = self.spawn_reconnect_supervisor(record.clone(), stop_rx);

        {
            let mut guard = self
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(mut old) = guard.remove(&host_id) {
                old.stop_tasks();
            }
            guard.insert(
                host_id.clone(),
                HostConnectionEntry {
                    record,
                    client: Some(client),
                    transport: Some(transport),
                    reconnect_attempts: 0,
                    last_error: None,
                    stop_tx: Some(stop_tx),
                    supervisor_task: Some(supervisor_task),
                    push_task: Some(push_task),
                },
            );
        }

        self.events.push(MobileBridgeEvent::HostStateChanged {
            host_id,
            connected: true,
            detail: format!("connected via {}", transport_label(transport)),
        });
    }

    fn install_disconnected_host_with_supervisor(&self, record: PairedHostRecord, error: String) {
        let host_id = record.host_id.clone();
        let (stop_tx, stop_rx) = watch::channel(false);
        let supervisor_task = self.spawn_reconnect_supervisor(record.clone(), stop_rx);

        {
            let mut guard = self
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(mut old) = guard.remove(&host_id) {
                old.stop_tasks();
            }
            guard.insert(
                host_id.clone(),
                HostConnectionEntry {
                    record,
                    client: None,
                    transport: None,
                    reconnect_attempts: 1,
                    last_error: Some(error.clone()),
                    stop_tx: Some(stop_tx),
                    supervisor_task: Some(supervisor_task),
                    push_task: None,
                },
            );
        }

        self.events.push(MobileBridgeEvent::HostStateChanged {
            host_id,
            connected: false,
            detail: error,
        });
    }

    fn spawn_push_dispatcher(
        &self,
        host_id: String,
        host_name: String,
        client: PeerRpcClient,
    ) -> JoinHandle<()> {
        spawn_push_dispatcher_task(
            self.runtime.handle(),
            host_id,
            host_name,
            client,
            Arc::clone(&self.events),
            Arc::clone(&self.notifications),
        )
    }

    fn spawn_reconnect_supervisor(
        &self,
        record: PairedHostRecord,
        mut stop_rx: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let host_id = record.host_id.clone();
        let host_name = record.display_name.clone();
        let hosts = Arc::clone(&self.hosts);
        let events = Arc::clone(&self.events);
        let notifications = Arc::clone(&self.notifications);
        let trust_store = self.trust_store.clone();
        let identity = self
            .identity
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let rt_handle = self.runtime.handle().clone();

        self.runtime.spawn(async move {
            let mut backoff_ms = RECONNECT_BASE_DELAY_MS;
            let mut was_connected = {
                let guard = hosts
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .get(&host_id)
                    .and_then(|e| e.client.as_ref())
                    .is_some_and(|c| !c.is_closed())
            };

            loop {
                let wait_ms = if was_connected {
                    HEALTH_POLL_INTERVAL_MS
                } else {
                    backoff_ms
                };
                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                }

                if *stop_rx.borrow() {
                    break;
                }

                let still_alive = {
                    let guard = hosts
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match guard.get(&host_id) {
                        None => break,
                        Some(entry) => entry.client.as_ref().is_some_and(|c| !c.is_closed()),
                    }
                };

                if still_alive {
                    was_connected = true;
                    backoff_ms = RECONNECT_BASE_DELAY_MS;
                    continue;
                }

                if was_connected {
                    was_connected = false;
                    events.push(MobileBridgeEvent::HostStateChanged {
                        host_id: host_id.clone(),
                        connected: false,
                        detail: "connection lost, scheduling reconnect".to_string(),
                    });
                }

                let Some(ref id) = identity else {
                    break;
                };
                let connector = PeerMtlsConnector::new(id.clone(), Arc::new(trust_store.clone()));
                let target = build_dial_target(&record);
                match connect_peer_with_fallback(&connector, &target).await {
                    Ok(connected) => {
                        let new_client = connected.client;
                        let transport = connected.transport;
                        let new_push_task = spawn_push_dispatcher_task(
                            &rt_handle,
                            host_id.clone(),
                            host_name.clone(),
                            new_client.clone(),
                            Arc::clone(&events),
                            Arc::clone(&notifications),
                        );

                        let mut guard = hosts
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if let Some(entry) = guard.get_mut(&host_id) {
                            if let Some(old_push) = entry.push_task.replace(new_push_task) {
                                old_push.abort();
                            }
                            entry.client = Some(new_client);
                            entry.transport = Some(transport);
                            entry.reconnect_attempts = 0;
                            entry.last_error = None;
                        }
                        drop(guard);

                        was_connected = true;
                        backoff_ms = RECONNECT_BASE_DELAY_MS;
                        events.push(MobileBridgeEvent::HostStateChanged {
                            host_id: host_id.clone(),
                            connected: true,
                            detail: format!("reconnected via {}", transport_label(transport)),
                        });
                    }
                    Err(err) => {
                        let mut guard = hosts
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if let Some(entry) = guard.get_mut(&host_id) {
                            entry.client = None;
                            entry.transport = None;
                            entry.reconnect_attempts = entry.reconnect_attempts.saturating_add(1);
                            entry.last_error = Some(err.message.clone());
                        }
                        drop(guard);
                        backoff_ms = (backoff_ms.saturating_mul(2)).min(RECONNECT_MAX_DELAY_MS);
                    }
                }
            }
        })
    }
}

fn spawn_push_dispatcher_task(
    rt_handle: &tokio::runtime::Handle,
    host_id: String,
    host_name: String,
    client: PeerRpcClient,
    events: Arc<EventQueue>,
    notifications: Arc<Mutex<NotificationTracker>>,
) -> JoinHandle<()> {
    rt_handle.spawn(async move {
        while let Some(push) = client.recv_push_event().await {
            match push {
                PeerPushEvent::ThreadViewUpdate {
                    subscription_id,
                    host_id: ev_host,
                    thread_id,
                    update,
                } => {
                    let now_ms = current_unix_ms();
                    let produced = {
                        let mut tracker = notifications
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        tracker.on_thread_view_update(
                            &host_id,
                            &host_name,
                            &thread_id,
                            "",
                            &update,
                            now_ms,
                        )
                    };
                    let event_json = serde_json::to_value(&update).unwrap_or_else(|_| json!({}));
                    events.push(MobileBridgeEvent::ThreadStreamEvent {
                        host_id: ev_host,
                        subscription_id,
                        thread_id,
                        event_json,
                    });
                    if !produced.is_empty() {
                        events.push_batch(
                            produced.into_iter().map(MobileBridgeEvent::Notification),
                        );
                    }
                }
                PeerPushEvent::ThreadViewLagged {
                    subscription_id,
                    host_id: ev_host,
                    thread_id,
                    missed_from_seq,
                } => {
                    events.push(MobileBridgeEvent::ThreadStreamEvent {
                        host_id: ev_host,
                        subscription_id,
                        thread_id,
                        event_json: json!({
                            "update_type": "thread_view_lagged",
                            "missed_from_seq": missed_from_seq,
                        }),
                    });
                }
                PeerPushEvent::WatchTerminal { callback } => {
                    let event_json = serde_json::to_value(&callback).unwrap_or_else(|_| json!({}));
                    events.push(MobileBridgeEvent::ThreadStreamEvent {
                        host_id: host_id.clone(),
                        subscription_id: 0,
                        thread_id: callback.target_thread_id,
                        event_json,
                    });
                }
            }
        }
    })
}

impl Drop for MobilePeerBridge {
    fn drop(&mut self) {
        let mut guard = self
            .hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, mut entry) in guard.drain() {
            entry.stop_tasks();
        }
    }
}

fn build_dial_target(host: &PairedHostRecord) -> PeerDialTarget {
    PeerDialTarget {
        host_id: host.host_id.clone(),
        endpoints: host.endpoints.clone(),
        relay_url: host.relay_url.clone(),
        relay_tls: RelayTlsConfig::SystemRoots,
        disable_direct: false,
    }
}

fn transport_label(kind: PeerTransportKind) -> String {
    match kind {
        PeerTransportKind::TailscaleDirect => "tailscale_direct".to_string(),
        PeerTransportKind::Direct => "direct".to_string(),
        PeerTransportKind::Relay => "relay".to_string(),
    }
}

fn wrap_res<T: Serialize>(res: Result<T, BridgeError>) -> BridgeResponse {
    match res {
        Ok(data) => BridgeResponse::ok(data),
        Err(err) => BridgeResponse::err(err.code, err.message),
    }
}
