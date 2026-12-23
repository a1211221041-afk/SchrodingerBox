//! Multi-host peer security foundation (`M6-01`..`M6-03`).
//!
//! Provides the shared security and authorization substrate reused by both M6 Tailscale direct
//! connections and M7 cloud relay tunnels:
//! - [`identity`]: local Ed25519 host keypair, self-signed X.509 certificate, DER SHA-256
//!   fingerprint, and restricted-permission disk persistence (Windows current-user SID DACL).
//! - [`pairing`]: out-of-band one-time pairing codes (`wbpair1:<base64url>`), nonce replay
//!   protection, expiry validation, and mutual pairing persistence.
//! - [`mtls`]: reusable generic `rustls` TLS 1.3 mTLS acceptor/connector (`AsyncRead + AsyncWrite + Unpin`)
//!   with pinned DER SHA-256 certificate verification, live revocation checks, disabled session
//!   resumption, and disabled 0-RTT.
//! - [`tailnet`]: Tailscale Tailnet interface discovery (`100.64.0.0/10` / `fd7a:115c:a1e0::/48`)
//!   and strict listener bind policy rejecting `0.0.0.0` / `::` and non-tailnet addresses.
//! - [`policy`]: `shared_workspace_id` whitelist enforcement and strict remote RPC payload
//!   sanitization rejecting arbitrary local paths, custom executables, `env`, and approval/sandbox
//!   escalation fields.

pub mod grant;
pub mod identity;
pub mod mtls;
pub mod pairing;
pub mod policy;
pub mod relay_client;
pub mod remote_view;
pub mod rpc;
pub mod runtime;
pub mod scoped_fs;
pub mod service;
pub mod tailnet;
pub mod view_stream;

use std::fmt;

use serde::{Deserialize, Serialize};

pub use grant::{
    LEGACY_PAIRING_V2_PREFIX, PAIRING_V2_PREFIX, PAIRING_V2_VERSION, PairingV2Payload,
    PairingV2Summary, PeerCapabilities, PeerCapabilityKind, PeerContext, PeerGrantDraft,
    PeerInviteRedeemRequest, PeerInviteRedeemResponse, PeerPermissionGrant,
    constant_time_eq_ascii, decode_pairing_v2_code, encode_pairing_v2_code,
    generate_pairing_v2_secret_hex, hash_pairing_secret_hex, validate_grant_draft,
};
pub use identity::{
    HostIdentity, HostIdentitySummary, PEER_CERT_FILE_NAME, PEER_KEY_FILE_NAME,
    PEER_META_FILE_NAME, normalize_sha256_hex, peer_dns_name, sha256_hex,
};
pub use scoped_fs::{
    ScopedDirEntry, ScopedDirListing, ScopedFileRead, ScopedFsError, ScopedPath,
    list_scoped_dir_entries, read_scoped_file_bounded, resolve_scoped_workspace_path,
};
pub use mtls::{
    AcceptedPeerStream, AuthenticatedClientStream, AuthenticatedServerStream, LivePeerTrustStore,
    PAIR_ALPN_PROTOCOL, PEER_ALPN_PROTOCOL, PeerMtlsAcceptor, PeerMtlsConnector, PeerTrustStore,
    TrustedPeer, build_mtls_client_config, build_mtls_server_config,
    build_pair_enrollment_client_config, build_pair_enrollment_server_config,
    derive_peer_identity_from_cert_der, peer_server_name,
};
pub use pairing::{
    DEFAULT_PAIRING_TTL_MS, IssuedPairingCode, LEGACY_PAIRING_CODE_PREFIX, PAIRING_CODE_PREFIX,
    PAIRING_CODE_VERSION, PairingNonceRegistry, PairingPayload, consume_peer_pairing_code_into_db,
    decode_pairing_code, encode_pairing_code,
};
pub use policy::{
    AuthorizedRemoteAction, AuthorizedRemoteRequest, FORBIDDEN_REMOTE_FIELDS, PeerPolicyRejection,
    RemoteDelegateRequest, RemotePeerRequest, RemoteThreadReadRequest, audit_remote_json_value,
    authorize_remote_request_json, dispatch_authorized_remote_request, validate_opaque_remote_id,
};
pub use relay_client::{
    HEADER_TUNNEL_TOKEN, ParsedRelayUrl, RelayRegistrationHandle, RelayRegistrationState,
    RelayTlsConfig, RelayWsTransport, WsOpaqueStream, dial_peer_via_relay, open_relay_dial_stream,
    relay_close_codes, spawn_relay_registration_daemon, validate_relay_url,
};
pub use remote_view::{
    ActiveRemoteThreadView, RemoteHostThreadsPage, RemoteHostViewManager, RemoteResyncReason,
    RemoteViewPushOutcome, RemoteViewSubscriptionRef, is_strictly_ascending_unique,
    merge_transcript_items_by_seq,
};
pub use rpc::{
    ListRemoteThreadsParams, ListRemoteThreadsResponse, ListSharedWorkspacesResponse,
    MAX_PEER_RPC_FRAME_BYTES, METHOD_CREATE_THREAD, METHOD_DELEGATE_RECONCILE,
    METHOD_DELEGATE_START, METHOD_DELEGATE_STATUS, METHOD_GET_CAPABILITIES, METHOD_LIST_CHANGES,
    METHOD_LIST_DIR, METHOD_LIST_SHARED_WORKSPACES, METHOD_LIST_THREADS, METHOD_READ_FILE,
    METHOD_READ_THREAD, METHOD_RESOLVE_INTERACTION, METHOD_SUBSCRIBE_THREAD_VIEW,
    METHOD_THREAD_CANCEL, METHOD_THREAD_SEND, METHOD_THREAD_TRANSCRIPT_SNAPSHOT,
    METHOD_UNSUBSCRIBE_THREAD_VIEW, METHOD_UPDATE_THREAD_CONFIG, METHOD_WATCH_REGISTER,
    METHOD_WATCH_TERMINAL_CALLBACK, PeerPushEvent, PeerRpcError, PeerRpcFrame,
    ReadRemoteThreadParams, RemoteCapabilitiesResponse, RemoteChangeSummary,
    RemoteCreateThreadParams, RemoteCreateThreadResponse, RemoteDelegateReconcileParams,
    RemoteDelegateReconcileResponse, RemoteDelegateStartParams, RemoteDelegateStartResponse,
    RemoteDelegateStatusParams, RemoteDirEntry, RemoteGetCapabilitiesParams,
    RemoteInteractionAction, RemoteListChangesParams, RemoteListChangesResponse,
    RemoteListDirParams, RemoteListDirResponse, RemotePendingInteraction, RemoteReadFileParams,
    RemoteReadFileResponse, RemoteResolveInteractionParams, RemoteResolveInteractionResponse,
    RemoteSharedWorkspaceInfo, RemoteThreadCancelParams, RemoteThreadSendParams,
    RemoteThreadSummary, RemoteThreadViewUpdate, RemoteUpdateThreadConfigParams,
    RemoteUpdateThreadConfigResponse, RemoteWatchRegisterParams, RemoteWatchRegisterResponse,
    SubscribeThreadViewParams, SubscribeThreadViewResponse, ThreadTranscriptSnapshotParams,
    UnsubscribeThreadViewParams, WatchTerminalCallbackParams,
    canonical_remote_delegate_payload_hash, read_rpc_frame, write_rpc_frame,
};
pub use runtime::{
    ActiveRemoteStreamHandle, ConnectedPeerClient, PeerDialTarget, PeerNetworkRuntime,
    PeerRuntimeShared, RemoteViewStreamSignal, classify_endpoint_transport,
    connect_peer_endpoints, connect_peer_with_fallback, send_watch_terminal_callback,
    spawn_remote_thread_stream_task,
};
pub use service::{
    PeerRpcBackend, PeerRpcClient, PeerRpcServer, PeerRpcServerMetrics, accept_and_serve_stream,
    handle_pair_enrollment_stream, redeem_peer_invite_over_stream, redeem_peer_invite_over_tls,
    serve_mtls_stream,
};
pub use tailnet::{
    PeerBindError, bind_peer_tcp_listener, discover_local_interface_tailnet_ips,
    discover_tailnet_ips, is_tailnet_ip, is_tailnet_ipv4, is_tailnet_ipv6,
    parse_tailscale_status_json, select_default_peer_bind_addr, validate_peer_bind_addr,
};
pub use view_stream::{
    REMOTE_DELTA_COALESCE_MAX_BYTES, REMOTE_DELTA_COALESCE_WINDOW, RemoteDeltaChannel,
    RemoteDeltaCoalescer, matches_remote_thread_view_filter,
};

/// Persisted paired remote host record stored in SQLite `paired_peers` (`Schema v7`, `M6-01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedPeerRecord {
    pub host_id: String,
    pub display_name: String,
    pub cert_sha256: String,
    pub endpoints: Vec<String>,
    pub relay_url: Option<String>,
    pub paired_at_ms: i64,
    pub revoked: bool,
    pub updated_at_ms: i64,
}

/// Persisted shared workspace whitelist entry stored in SQLite `shared_workspaces` (`Schema v7`, `M6-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedWorkspaceRecord {
    pub shared_workspace_id: String,
    pub project_id: String,
    pub enabled: bool,
    pub updated_at_ms: i64,
}

/// Server-resolved local project backing an authorized `shared_workspace_id` (`M6-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizedSharedWorkspace {
    pub shared_workspace_id: String,
    pub project_id: String,
    pub project_name: String,
    pub local_path: String,
}

/// Unified error returned by peer identity, pairing, mTLS, and tailnet helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerError {
    InvalidInput(String),
    Io(String),
    Crypto(String),
    PairingExpired,
    PairingNonceUnknown,
    PairingNonceAlreadyUsed,
    SelfPairingForbidden,
    TrustRejected(String),
    BindRejected(PeerBindError),
    Store(String),
}

impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid peer input: {msg}"),
            Self::Io(msg) => write!(f, "peer I/O error: {msg}"),
            Self::Crypto(msg) => write!(f, "peer crypto/TLS error: {msg}"),
            Self::PairingExpired => f.write_str("pairing code has expired"),
            Self::PairingNonceUnknown => f.write_str("pairing nonce is unknown or expired"),
            Self::PairingNonceAlreadyUsed => f.write_str("pairing nonce has already been consumed"),
            Self::SelfPairingForbidden => f.write_str("cannot pair a host with itself"),
            Self::TrustRejected(msg) => write!(f, "peer trust verification failed: {msg}"),
            Self::BindRejected(err) => write!(f, "peer bind address rejected: {err}"),
            Self::Store(msg) => write!(f, "peer store error: {msg}"),
        }
    }
}

impl std::error::Error for PeerError {}

impl From<std::io::Error> for PeerError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

impl From<crate::store::StoreError> for PeerError {
    fn from(value: crate::store::StoreError) -> Self {
        Self::Store(value.to_string())
    }
}

impl From<PeerBindError> for PeerError {
    fn from(value: PeerBindError) -> Self {
        Self::BindRejected(value)
    }
}
