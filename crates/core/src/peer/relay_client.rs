//! Outbound TCP 443 WSS Relay client & opaque WebSocket-to-AsyncReadWrite tunnel adapter (`M7-03`).
//!
//! Security & layering contract:
//! - Outer transport connects over outbound TLS WSS (`wss://`, defaulting to port 443; loopback
//!   `ws://` allowed only for local tests) using `tokio-rustls` + `rustls` (`ring` provider) with
//!   system root CAs or caller-pinned test root CAs.
//! - Host slot registration uses Ed25519 challenge-response over `/register` bound to
//!   `(relay_host, host_id, challenge_b64)`.
//! - Data tunnels attach to `/tunnel/<tunnel_id>` passing the one-time token strictly via the
//!   `x-workbench-tunnel-token` HTTP upgrade header (never in URL query strings, clearing `R-028`).
//! - Once `TunnelControlMessage::Ready` arrives, [`WsOpaqueStream`] adapts WebSocket `Binary` frames
//!   into a standard `AsyncRead + AsyncWrite + Unpin + Send` byte stream handed directly to M6
//!   [`PeerMtlsAcceptor`] / [`PeerMtlsConnector`] / [`PeerRpcServer`] / [`PeerRpcClient`]. The relay
//!   never sees inner TLS plaintext or business payloads.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

use super::identity::HostIdentity;
use super::mtls::{PeerMtlsAcceptor, PeerMtlsConnector};
use super::service::{PeerRpcBackend, PeerRpcClient, accept_and_serve_stream};
use super::PeerError;

/// HTTP upgrade header carrying the one-time tunnel attach token (`R-028` hygiene: never in query).
pub const HEADER_TUNNEL_TOKEN: &str = "x-workbench-tunnel-token";

/// Maximum opaque binary payload emitted per WebSocket frame (stays comfortably below relay's
/// default 256 KiB `max_frame_bytes` ceiling).
const MAX_WS_BINARY_FRAME_BYTES: usize = 64 * 1024;
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TUNNEL_READY_TIMEOUT: Duration = Duration::from_secs(12);
const REGISTER_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_INITIAL_DELAY: Duration = Duration::from_millis(120);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(5);
const DEFAULT_MAX_FRAME_BYTES: usize = 256 * 1024;

/// Relay WebSocket application close codes aligned with `workbench-relay`.
pub mod relay_close_codes {
    pub const AUTH_FAILED: u16 = 4001;
    pub const REGISTRATION_TIMEOUT: u16 = 4002;
    pub const SLOT_OCCUPIED: u16 = 4003;
    pub const SLOT_REPLACED: u16 = 4004;
    pub const SLOT_NOT_FOUND: u16 = 4005;
    pub const CAPACITY_EXCEEDED: u16 = 4006;
    pub const IDLE_TIMEOUT: u16 = 4007;
    pub const PROTOCOL_ERROR: u16 = 4008;
    pub const TUNNEL_TIMEOUT: u16 = 4009;
    pub const PEER_DISCONNECTED: u16 = 4010;
}

/// TLS trust policy for the outer WSS connection to `workbench-relay`.
///
/// Inner end-to-end authentication is ALWAYS enforced by M6 pinned-fingerprint `rustls` mTLS,
/// completely independent of outer relay TLS.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RelayTlsConfig {
    /// Standard public WebPKI / OS root certificate store (`rustls-native-certs`).
    #[default]
    SystemRoots,
    /// Explicit DER-encoded root/self-signed certificates (for self-signed cloud relay deployments
    /// and deterministic local WSS integration tests).
    PinnedRootCerts(Vec<Vec<u8>>),
}

impl RelayTlsConfig {
    pub fn with_pinned_root_der(cert_der: Vec<u8>) -> Self {
        Self::PinnedRootCerts(vec![cert_der])
    }

    pub fn build_client_config(&self) -> Result<Arc<ClientConfig>, PeerError> {
        let mut roots = RootCertStore::empty();
        match self {
            Self::SystemRoots => {
                let native = rustls_native_certs::load_native_certs();
                let mut added = 0usize;
                for cert in native.certs {
                    if roots.add(cert).is_ok() {
                        added += 1;
                    }
                }
                if added == 0 {
                    let detail = native
                        .errors
                        .into_iter()
                        .next()
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "no trusted root certificates found in OS store".into());
                    return Err(PeerError::Crypto(format!(
                        "failed to load OS root certificates for WSS relay: {detail}"
                    )));
                }
            }
            Self::PinnedRootCerts(ders) => {
                if ders.is_empty() {
                    return Err(PeerError::InvalidInput(
                        "RelayTlsConfig::PinnedRootCerts must contain at least one DER certificate"
                            .into(),
                    ));
                }
                for der in ders {
                    roots
                        .add(CertificateDer::from(der.clone()))
                        .map_err(|err| {
                            PeerError::Crypto(format!(
                                "invalid pinned relay root DER certificate: {err}"
                            ))
                        })?;
                }
            }
        }

        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| {
                PeerError::Crypto(format!("failed to build relay outer TLS config: {err}"))
            })?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Arc::new(config))
    }
}

/// Parsed relay base URL supporting `wss://` (default port 443), `https://` (normalized to `wss://`),
/// and loopback-only `ws://` for local test harnesses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRelayUrl {
    pub use_tls: bool,
    pub host: String,
    pub port: u16,
    pub base_path: String,
    pub canonical_url: String,
}

impl ParsedRelayUrl {
    pub fn parse(raw: &str) -> Result<Self, PeerError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(PeerError::InvalidInput("relay_url must not be empty".into()));
        }
        if trimmed.len() > 2048 || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err(PeerError::InvalidInput(
                "relay_url contains invalid whitespace or control characters".into(),
            ));
        }

        let (use_tls, rest, default_port) = if let Some(r) = trimmed.strip_prefix("wss://") {
            (true, r, 443u16)
        } else if let Some(r) = trimmed.strip_prefix("https://") {
            (true, r, 443u16)
        } else if let Some(r) = trimmed.strip_prefix("ws://") {
            (false, r, 80u16)
        } else {
            return Err(PeerError::InvalidInput(
                "relay_url must use wss:// or https:// (or loopback ws:// for local tests)".into(),
            ));
        };

        let (authority, raw_path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(PeerError::InvalidInput(
                "relay_url authority must be host[:port] without userinfo".into(),
            ));
        }

        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let Some(close_idx) = after_open.find(']') else {
                return Err(PeerError::InvalidInput(
                    "relay_url IPv6 host is missing closing ']'".into(),
                ));
            };
            let ipv6 = &after_open[..close_idx];
            let tail = &after_open[close_idx + 1..];
            let port = if tail.is_empty() {
                default_port
            } else if let Some(port_str) = tail.strip_prefix(':') {
                port_str.parse::<u16>().map_err(|_| {
                    PeerError::InvalidInput(format!("invalid relay port '{port_str}'"))
                })?
            } else {
                return Err(PeerError::InvalidInput(
                    "invalid suffix after IPv6 host in relay_url".into(),
                ));
            };
            (ipv6.to_ascii_lowercase(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            let port = p
                .parse::<u16>()
                .map_err(|_| PeerError::InvalidInput(format!("invalid relay port '{p}'")))?;
            (h.to_ascii_lowercase(), port)
        } else {
            (authority.to_ascii_lowercase(), default_port)
        };

        if host.is_empty() || port == 0 {
            return Err(PeerError::InvalidInput(
                "relay_url host and port must be non-empty".into(),
            ));
        }

        if !use_tls && !is_loopback_host(&host) {
            return Err(PeerError::InvalidInput(
                "plaintext ws:// relay_url is only permitted for loopback test hosts (127.0.0.1 / ::1 / localhost); use wss:// for remote relays".into(),
            ));
        }

        let path_no_query = raw_path.split('?').next().unwrap_or("");
        let base_path = path_no_query.trim_end_matches('/').to_string();

        let scheme = if use_tls { "wss" } else { "ws" };
        let host_disp = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let port_disp = if port == default_port {
            String::new()
        } else {
            format!(":{port}")
        };
        let canonical_url = format!("{scheme}://{host_disp}{port_disp}{base_path}");

        Ok(Self {
            use_tls,
            host,
            port,
            base_path,
            canonical_url,
        })
    }

    pub fn tcp_connect_target(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn ws_url_for_path(&self, suffix_path: &str) -> String {
        let scheme = if self.use_tls { "wss" } else { "ws" };
        let host_disp = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default_port = if self.use_tls { 443 } else { 80 };
        let port_disp = if self.port == default_port {
            String::new()
        } else {
            format!(":{}", self.port)
        };
        format!("{scheme}://{host_disp}{port_disp}{}{suffix_path}", self.base_path)
    }

    pub fn normalized_relay_host(&self) -> String {
        self.host.trim_end_matches('.').to_ascii_lowercase()
    }
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Validates and canonicalizes a user-configured or pairing-code relay URL.
pub fn validate_relay_url(raw: &str) -> Result<String, PeerError> {
    Ok(ParsedRelayUrl::parse(raw)?.canonical_url)
}

/// Underlying TCP or outer TLS stream for WebSocket connections to `workbench-relay`.
pub enum RelayWsTransport {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for RelayWsTransport {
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

impl AsyncWrite for RelayWsTransport {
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

/// Adapts a `WebSocketStream<S>` carrying opaque `Message::Binary` frames into a standard
/// `tokio::io::AsyncRead + AsyncWrite + Unpin + Send` byte stream (`M7-03`).
///
/// Handed directly to M6 [`PeerMtlsAcceptor::accept`], [`PeerMtlsConnector::connect`],
/// [`accept_and_serve_stream`], and [`PeerRpcClient::connect_over_stream`] with zero changes.
pub struct WsOpaqueStream<S> {
    ws: WebSocketStream<S>,
    read_buf: Vec<u8>,
    read_pos: usize,
    read_eof: bool,
    pending_pong: Option<Vec<u8>>,
    max_write_chunk: usize,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsOpaqueStream<S> {
    pub fn new(ws: WebSocketStream<S>) -> Self {
        Self {
            ws,
            read_buf: Vec::new(),
            read_pos: 0,
            read_eof: false,
            pending_pong: None,
            max_write_chunk: MAX_WS_BINARY_FRAME_BYTES,
        }
    }

    pub fn with_max_write_chunk(mut self, max_write_chunk: usize) -> Self {
        self.max_write_chunk = max_write_chunk.clamp(1024, DEFAULT_MAX_FRAME_BYTES);
        self
    }

    fn try_drain_pending_pong(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending_pong.is_none() {
            return Poll::Ready(Ok(()));
        }
        match Pin::new(&mut self.ws).poll_ready(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(ws_err_to_io(err))),
            Poll::Ready(Ok(())) => {
                if let Some(payload) = self.pending_pong.take() {
                    Pin::new(&mut self.ws)
                        .start_send(Message::Pong(payload.into()))
                        .map_err(ws_err_to_io)?;
                }
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for WsOpaqueStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }

        loop {
            if this.read_pos < this.read_buf.len() {
                let avail = &this.read_buf[this.read_pos..];
                let to_copy = avail.len().min(buf.remaining());
                buf.put_slice(&avail[..to_copy]);
                this.read_pos += to_copy;
                if this.read_pos >= this.read_buf.len() {
                    this.read_buf.clear();
                    this.read_pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if this.read_eof {
                return Poll::Ready(Ok(()));
            }

            if this.pending_pong.is_some() {
                let _ = this.try_drain_pending_pong(cx);
                let _ = Pin::new(&mut this.ws).poll_flush(cx);
            }

            match Pin::new(&mut this.ws).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.read_eof = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Ok(Message::Binary(data)))) => {
                    let bytes: &[u8] = data.as_ref();
                    if bytes.is_empty() {
                        continue;
                    }
                    let to_copy = bytes.len().min(buf.remaining());
                    buf.put_slice(&bytes[..to_copy]);
                    if to_copy < bytes.len() {
                        this.read_buf.clear();
                        this.read_buf.extend_from_slice(&bytes[to_copy..]);
                        this.read_pos = 0;
                    }
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Ok(Message::Ping(payload)))) => {
                    this.pending_pong = Some(payload.to_vec());
                    let _ = this.try_drain_pending_pong(cx);
                    let _ = Pin::new(&mut this.ws).poll_flush(cx);
                }
                Poll::Ready(Some(Ok(Message::Pong(_)))) => {}
                Poll::Ready(Some(Ok(Message::Close(_)))) => {
                    this.read_eof = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Ok(Message::Text(_))))
                | Poll::Ready(Some(Ok(Message::Frame(_)))) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected non-binary WebSocket frame on opaque relay tunnel",
                    )));
                }
                Poll::Ready(Some(Err(err))) => {
                    return Poll::Ready(Err(ws_err_to_io(err)));
                }
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for WsOpaqueStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        match this.try_drain_pending_pong(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {}
        }

        match Pin::new(&mut this.ws).poll_ready(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(ws_err_to_io(err))),
            Poll::Ready(Ok(())) => {
                let n = buf.len().min(this.max_write_chunk);
                Pin::new(&mut this.ws)
                    .start_send(Message::Binary(buf[..n].to_vec().into()))
                    .map_err(ws_err_to_io)?;
                Poll::Ready(Ok(n))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.try_drain_pending_pong(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {}
        }
        Pin::new(&mut this.ws).poll_flush(cx).map_err(ws_err_to_io)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.ws).poll_close(cx).map_err(ws_err_to_io)
    }
}

fn ws_err_to_io(err: tokio_tungstenite::tungstenite::Error) -> io::Error {
    match err {
        tokio_tungstenite::tungstenite::Error::Io(io_err) => io_err,
        tokio_tungstenite::tungstenite::Error::ConnectionClosed
        | tokio_tungstenite::tungstenite::Error::AlreadyClosed => {
            io::Error::new(io::ErrorKind::ConnectionReset, err.to_string())
        }
        other => io::Error::new(io::ErrorKind::BrokenPipe, other.to_string()),
    }
}

// -----------------------------------------------------------------------------
// Relay control-plane wire types (aligned with `crates/relay/src/protocol.rs`)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WireRegisterProof {
    host_id: String,
    public_key_b64: String,
    signature_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireControlServerMessage {
    RegisterChallenge {
        relay_host: String,
        challenge_b64: String,
        issued_at_ms: u64,
        timeout_secs: u64,
    },
    RegisterAck {
        host_id: String,
        heartbeat_interval_secs: u64,
        max_tunnels_per_slot: usize,
        max_frame_bytes: usize,
    },
    IncomingTunnel {
        tunnel_id: String,
        tunnel_token: String,
        expires_in_secs: u64,
    },
    Error {
        code: u16,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireControlClientMessage {
    RegisterProof(WireRegisterProof),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireTunnelControlMessage {
    Ready { tunnel_id: String },
}

fn client_ws_config(max_frame_bytes: usize) -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.read_buffer_size = 16 * 1024;
    cfg.write_buffer_size = 16 * 1024;
    cfg.max_write_buffer_size = max_frame_bytes.max(64 * 1024);
    cfg.max_message_size = Some(max_frame_bytes);
    cfg.max_frame_size = Some(max_frame_bytes);
    cfg
}

async fn connect_relay_ws(
    parsed: &ParsedRelayUrl,
    suffix_path: &str,
    tls_config: &RelayTlsConfig,
    extra_headers: &[(&str, &str)],
    max_frame_bytes: usize,
) -> Result<WebSocketStream<RelayWsTransport>, PeerError> {
    let tcp_target = parsed.tcp_connect_target();
    let tcp = tokio::time::timeout(WS_CONNECT_TIMEOUT, TcpStream::connect(&tcp_target))
        .await
        .map_err(|_| PeerError::Io(format!("relay TCP connect to '{tcp_target}' timed out")))?
        .map_err(|err| PeerError::Io(format!("relay TCP connect to '{tcp_target}' failed: {err}")))?;
    let _ = tcp.set_nodelay(true);

    let transport = if parsed.use_tls {
        let client_cfg = tls_config.build_client_config()?;
        let connector = TlsConnector::from(client_cfg);
        let server_name = ServerName::try_from(parsed.host.clone()).map_err(|err| {
            PeerError::InvalidInput(format!("invalid relay TLS server name '{}': {err}", parsed.host))
        })?;
        let tls = tokio::time::timeout(WS_CONNECT_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .map_err(|_| {
                PeerError::Io(format!(
                    "relay outer TLS handshake to '{}' timed out",
                    parsed.host
                ))
            })?
            .map_err(|err| {
                PeerError::Crypto(format!(
                    "relay outer TLS handshake to '{}' failed: {err}",
                    parsed.host
                ))
            })?;
        RelayWsTransport::Tls(Box::new(tls))
    } else {
        RelayWsTransport::Plain(tcp)
    };

    let full_url = parsed.ws_url_for_path(suffix_path);
    let mut req = full_url
        .into_client_request()
        .map_err(|err| PeerError::InvalidInput(format!("invalid relay WS request URL: {err}")))?;
    for &(name, value) in extra_headers {
        let header_name = tokio_tungstenite::tungstenite::http::header::HeaderName::from_bytes(
            name.as_bytes(),
        )
        .map_err(|err| PeerError::InvalidInput(format!("invalid header name '{name}': {err}")))?;
        let header_val = HeaderValue::from_str(value)
            .map_err(|err| PeerError::InvalidInput(format!("invalid header value for '{name}': {err}")))?;
        req.headers_mut().insert(header_name, header_val);
    }

    let (ws, _resp) = tokio::time::timeout(
        WS_CONNECT_TIMEOUT,
        client_async_with_config(req, transport, Some(client_ws_config(max_frame_bytes))),
    )
    .await
    .map_err(|_| PeerError::Io(format!("relay WebSocket upgrade to '{suffix_path}' timed out")))?
    .map_err(|err| {
        PeerError::Io(format!(
            "relay WebSocket upgrade to '{suffix_path}' failed: {err}"
        ))
    })?;

    Ok(ws)
}

async fn await_tunnel_ready(
    ws: &mut WebSocketStream<RelayWsTransport>,
    expected_tunnel_id: Option<&str>,
) -> Result<String, PeerError> {
    let deadline = tokio::time::Instant::now() + TUNNEL_READY_TIMEOUT;
    loop {
        let next = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| PeerError::Io("timed out waiting for relay tunnel Ready frame".into()))?;
        match next {
            Some(Ok(Message::Text(txt))) => {
                let msg: WireTunnelControlMessage =
                    serde_json::from_str(txt.as_str()).map_err(|err| {
                        PeerError::Io(format!("malformed relay tunnel control frame: {err}"))
                    })?;
                let WireTunnelControlMessage::Ready { tunnel_id } = msg;
                if let Some(expected) = expected_tunnel_id
                    && tunnel_id != expected
                {
                    return Err(PeerError::Io(format!(
                        "relay tunnel_id mismatch: expected '{expected}', got '{tunnel_id}'"
                    )));
                }
                return Ok(tunnel_id);
            }
            Some(Ok(Message::Ping(p))) => {
                ws.send(Message::Pong(p))
                    .await
                    .map_err(|err| PeerError::Io(format!("relay pong failed: {err}")))?;
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(frame))) => {
                let (code, reason) = frame
                    .map(|f| (u16::from(f.code), f.reason.to_string()))
                    .unwrap_or((1000, "closed".into()));
                return Err(PeerError::Io(format!(
                    "relay closed tunnel before Ready (code {code}: {reason})"
                )));
            }
            Some(Ok(_)) => {
                return Err(PeerError::Io(
                    "unexpected non-text frame before relay tunnel Ready".into(),
                ));
            }
            Some(Err(err)) => {
                return Err(PeerError::Io(format!(
                    "relay error waiting for Ready: {err}"
                )));
            }
            None => {
                return Err(PeerError::Io(
                    "relay closed connection before tunnel Ready".into(),
                ));
            }
        }
    }
}

/// Dials a target peer through `workbench-relay` (`WSS /dial/<target_host_id>`) and returns
/// an opaque [`WsOpaqueStream`] ready to be handed directly to [`PeerMtlsConnector::connect`]
/// or [`PeerRpcClient::connect_over_stream`] (`M7-03`).
pub async fn open_relay_dial_stream(
    relay_url: &str,
    target_host_id: &str,
    tls_config: &RelayTlsConfig,
) -> Result<WsOpaqueStream<RelayWsTransport>, PeerError> {
    let parsed = ParsedRelayUrl::parse(relay_url)?;
    let target = super::identity::validate_host_id(target_host_id)?;
    let path = format!("/dial/{target}");
    let mut ws = connect_relay_ws(&parsed, &path, tls_config, &[], DEFAULT_MAX_FRAME_BYTES).await?;
    let _tunnel_id = await_tunnel_ready(&mut ws, None).await?;
    Ok(WsOpaqueStream::new(ws))
}

/// Dials `target_host_id` through `workbench-relay` and completes the full M6 inner `rustls`
/// TLS 1.3 mTLS handshake (pinned SHA-256 fingerprint, disabled resumption & 0-RTT) returning
/// a multiplexed [`PeerRpcClient`] (`M7-03`).
pub async fn dial_peer_via_relay(
    connector: &PeerMtlsConnector,
    relay_url: &str,
    target_host_id: &str,
    tls_config: &RelayTlsConfig,
) -> Result<PeerRpcClient, PeerError> {
    let stream = open_relay_dial_stream(relay_url, target_host_id, tls_config).await?;
    PeerRpcClient::connect_over_stream(connector, target_host_id, stream).await
}

/// Live registration state reported by the host-side [`RelayRegistrationHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayRegistrationState {
    Disabled,
    Connecting { relay_url: String },
    Registered { relay_url: String },
    Error { relay_url: String, message: String },
}

impl fmt::Display for RelayRegistrationState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("未启用"),
            Self::Connecting { .. } => f.write_str("Relay 连接中…"),
            Self::Registered { .. } => f.write_str("Relay 已注册"),
            Self::Error { message, .. } => write!(f, "Relay 断开：{message}"),
        }
    }
}

/// Handle managing the host-side background `/register` control slot and on-demand `/tunnel/<id>`
/// mTLS Peer RPC attachment loop (`M7-03`).
pub struct RelayRegistrationHandle {
    relay_url: String,
    shutdown_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
}

impl RelayRegistrationHandle {
    pub fn relay_url(&self) -> &str {
        &self.relay_url
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}

impl Drop for RelayRegistrationHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Spawns the host-side `workbench-relay` registration daemon on the provided Tokio runtime:
/// - Authenticates via Ed25519 challenge-signature on `/register`;
/// - Maintains WebSocket heartbeat pings and exponential-backoff reconnection;
/// - On `IncomingTunnel { tunnel_id, tunnel_token }`, attaches `/tunnel/<tunnel_id>` using the
///   `x-workbench-tunnel-token` HTTP header (never query string), wraps it as [`WsOpaqueStream`],
///   and serves M6 inner mTLS + Peer RPC via [`accept_and_serve_stream`].
pub fn spawn_relay_registration_daemon<F>(
    rt: &tokio::runtime::Handle,
    relay_url: String,
    tls_config: RelayTlsConfig,
    identity: HostIdentity,
    acceptor: PeerMtlsAcceptor,
    backend: Arc<PeerRpcBackend>,
    on_state_change: F,
) -> Result<RelayRegistrationHandle, PeerError>
where
    F: Fn(RelayRegistrationState) + Send + Sync + 'static,
{
    let parsed = ParsedRelayUrl::parse(&relay_url)?;
    let canonical = parsed.canonical_url.clone();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let cb: Arc<dyn Fn(RelayRegistrationState) + Send + Sync> = Arc::new(on_state_change);

    let task_url = canonical.clone();
    let task = rt.spawn(async move {
        let mut backoff = RECONNECT_INITIAL_DELAY;
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            cb(RelayRegistrationState::Connecting {
                relay_url: task_url.clone(),
            });

            match run_single_registration_session(
                &parsed,
                &tls_config,
                &identity,
                &acceptor,
                &backend,
                &mut shutdown_rx,
                &cb,
                &task_url,
            )
            .await
            {
                Ok(SessionExit::Shutdown) => break,
                Ok(SessionExit::Disconnected { was_registered, reason }) => {
                    if was_registered {
                        backoff = RECONNECT_INITIAL_DELAY;
                    }
                    cb(RelayRegistrationState::Error {
                        relay_url: task_url.clone(),
                        message: reason,
                    });
                }
                Err(err) => {
                    cb(RelayRegistrationState::Error {
                        relay_url: task_url.clone(),
                        message: err.to_string(),
                    });
                }
            }

            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(RECONNECT_MAX_DELAY);
        }
        cb(RelayRegistrationState::Disabled);
    });

    Ok(RelayRegistrationHandle {
        relay_url: canonical,
        shutdown_tx: Some(shutdown_tx),
        task: Some(task),
    })
}

enum SessionExit {
    Shutdown,
    Disconnected {
        was_registered: bool,
        reason: String,
    },
}

#[allow(clippy::too_many_arguments)]
async fn run_single_registration_session(
    parsed: &ParsedRelayUrl,
    tls_config: &RelayTlsConfig,
    identity: &HostIdentity,
    acceptor: &PeerMtlsAcceptor,
    backend: &Arc<PeerRpcBackend>,
    shutdown_rx: &mut watch::Receiver<bool>,
    on_state_change: &Arc<dyn Fn(RelayRegistrationState) + Send + Sync>,
    canonical_url: &str,
) -> Result<SessionExit, PeerError> {
    let mut ws = connect_relay_ws(parsed, "/register", tls_config, &[], DEFAULT_MAX_FRAME_BYTES).await?;

    // 1. Receive RegisterChallenge.
    let (srv_relay_host, challenge_b64) = recv_register_challenge(&mut ws).await?;

    // Verify server's claimed relay_host matches the configured relay host (anti-cross-relay replay).
    let expected_host = parsed.normalized_relay_host();
    let norm_srv_host = srv_relay_host.trim().trim_end_matches('.').to_ascii_lowercase();
    if norm_srv_host != expected_host {
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "relay_host mismatch".into(),
            }))
            .await;
        return Err(PeerError::TrustRejected(format!(
            "relay_host mismatch: expected '{expected_host}', server sent '{norm_srv_host}'"
        )));
    }

    // 2. Sign canonical Ed25519 challenge and transmit RegisterProof.
    let (public_key_b64, signature_b64) =
        identity.sign_relay_register_challenge(&norm_srv_host, &challenge_b64)?;
    let proof_msg = WireControlClientMessage::RegisterProof(WireRegisterProof {
        host_id: identity.host_id().to_string(),
        public_key_b64,
        signature_b64,
    });
    let proof_json = serde_json::to_string(&proof_msg)
        .map_err(|err| PeerError::Io(format!("serialize register proof: {err}")))?;
    ws.send(Message::Text(proof_json.into()))
        .await
        .map_err(|err| PeerError::Io(format!("send register proof failed: {err}")))?;

    // 3. Receive RegisterAck.
    let (heartbeat_secs, max_frame_bytes) = recv_register_ack(&mut ws, identity.host_id()).await?;
    on_state_change(RelayRegistrationState::Registered {
        relay_url: canonical_url.to_string(),
    });

    // 4. Maintain heartbeat and spawn on-demand data tunnels for each IncomingTunnel.
    let hb_interval = Duration::from_secs(heartbeat_secs.clamp(1, 60));
    let mut heartbeat = tokio::time::interval(hb_interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await; // consume immediate initial tick

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(250),
                        ws.close(Some(CloseFrame {
                            code: CloseCode::Normal,
                            reason: "host shutting down".into(),
                        })),
                    ).await;
                    return Ok(SessionExit::Shutdown);
                }
            }
            _ = heartbeat.tick() => {
                if let Err(err) = ws.send(Message::Ping(Vec::new().into())).await {
                    return Ok(SessionExit::Disconnected {
                        was_registered: true,
                        reason: format!("heartbeat ping failed: {err}"),
                    });
                }
            }
            inbound = ws.next() => {
                match inbound {
                    Some(Ok(Message::Text(txt))) => {
                        match serde_json::from_str::<WireControlServerMessage>(txt.as_str()) {
                            Ok(WireControlServerMessage::IncomingTunnel {
                                tunnel_id,
                                tunnel_token,
                                ..
                            }) => {
                                let parsed_c = parsed.clone();
                                let tls_c = tls_config.clone();
                                let acceptor_c = acceptor.clone();
                                let backend_c = Arc::clone(backend);
                                let mut tunnel_shutdown = shutdown_rx.clone();
                                let frame_cap = max_frame_bytes.clamp(16 * 1024, DEFAULT_MAX_FRAME_BYTES);
                                tokio::spawn(async move {
                                    tokio::select! {
                                        _ = tunnel_shutdown.changed() => {}
                                        _ = attach_and_serve_relay_tunnel(
                                            parsed_c,
                                            tls_c,
                                            tunnel_id,
                                            tunnel_token,
                                            frame_cap,
                                            acceptor_c,
                                            backend_c,
                                        ) => {}
                                    }
                                });
                            }
                            Ok(WireControlServerMessage::Error { code, message }) => {
                                return Ok(SessionExit::Disconnected {
                                    was_registered: true,
                                    reason: format!("relay error {code}: {message}"),
                                });
                            }
                            Ok(_) => {}
                            Err(err) => {
                                return Ok(SessionExit::Disconnected {
                                    was_registered: true,
                                    reason: format!("malformed relay control message: {err}"),
                                });
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if let Err(err) = ws.send(Message::Pong(p)).await {
                            return Ok(SessionExit::Disconnected {
                                was_registered: true,
                                reason: format!("pong failed: {err}"),
                            });
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        let desc = frame
                            .map(|f| format!("code {}: {}", u16::from(f.code), f.reason))
                            .unwrap_or_else(|| "closed".into());
                        return Ok(SessionExit::Disconnected {
                            was_registered: true,
                            reason: desc,
                        });
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        return Ok(SessionExit::Disconnected {
                            was_registered: true,
                            reason: err.to_string(),
                        });
                    }
                    None => {
                        return Ok(SessionExit::Disconnected {
                            was_registered: true,
                            reason: "relay control stream closed".into(),
                        });
                    }
                }
            }
        }
    }
}

async fn recv_register_challenge(
    ws: &mut WebSocketStream<RelayWsTransport>,
) -> Result<(String, String), PeerError> {
    let deadline = tokio::time::Instant::now() + REGISTER_HANDSHAKE_TIMEOUT;
    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| PeerError::Io("timed out waiting for relay RegisterChallenge".into()))?;
        match msg {
            Some(Ok(Message::Text(txt))) => {
                let parsed: WireControlServerMessage =
                    serde_json::from_str(txt.as_str()).map_err(|err| {
                        PeerError::Io(format!("malformed RegisterChallenge frame: {err}"))
                    })?;
                match parsed {
                    WireControlServerMessage::RegisterChallenge {
                        relay_host,
                        challenge_b64,
                        ..
                    } => return Ok((relay_host, challenge_b64)),
                    WireControlServerMessage::Error { code, message } => {
                        return Err(PeerError::Io(format!(
                            "relay rejected registration before challenge (code {code}: {message})"
                        )));
                    }
                    other => {
                        return Err(PeerError::Io(format!(
                            "expected RegisterChallenge, got {other:?}"
                        )));
                    }
                }
            }
            Some(Ok(Message::Ping(p))) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(frame))) => {
                let desc = frame
                    .map(|f| format!("code {}: {}", u16::from(f.code), f.reason))
                    .unwrap_or_else(|| "closed".into());
                return Err(PeerError::Io(format!(
                    "relay closed during challenge ({desc})"
                )));
            }
            Some(Ok(_)) => {
                return Err(PeerError::Io("unexpected frame during challenge".into()));
            }
            Some(Err(err)) => {
                return Err(PeerError::Io(format!("relay challenge I/O error: {err}")));
            }
            None => {
                return Err(PeerError::Io(
                    "relay closed connection before RegisterChallenge".into(),
                ));
            }
        }
    }
}

async fn recv_register_ack(
    ws: &mut WebSocketStream<RelayWsTransport>,
    expected_host_id: &str,
) -> Result<(u64, usize), PeerError> {
    let deadline = tokio::time::Instant::now() + REGISTER_HANDSHAKE_TIMEOUT;
    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| PeerError::Io("timed out waiting for relay RegisterAck".into()))?;
        match msg {
            Some(Ok(Message::Text(txt))) => {
                let parsed: WireControlServerMessage =
                    serde_json::from_str(txt.as_str()).map_err(|err| {
                        PeerError::Io(format!("malformed RegisterAck frame: {err}"))
                    })?;
                match parsed {
                    WireControlServerMessage::RegisterAck {
                        host_id,
                        heartbeat_interval_secs,
                        max_frame_bytes,
                        ..
                    } => {
                        if host_id != expected_host_id {
                            return Err(PeerError::TrustRejected(format!(
                                "relay RegisterAck host_id mismatch: expected '{expected_host_id}', got '{host_id}'"
                            )));
                        }
                        return Ok((heartbeat_interval_secs, max_frame_bytes));
                    }
                    WireControlServerMessage::Error { code, message } => {
                        return Err(PeerError::TrustRejected(format!(
                            "relay rejected host registration (code {code}: {message})"
                        )));
                    }
                    other => {
                        return Err(PeerError::Io(format!(
                            "expected RegisterAck, got {other:?}"
                        )));
                    }
                }
            }
            Some(Ok(Message::Ping(p))) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(frame))) => {
                let desc = frame
                    .map(|f| format!("code {}: {}", u16::from(f.code), f.reason))
                    .unwrap_or_else(|| "closed".into());
                return Err(PeerError::TrustRejected(format!(
                    "relay rejected registration ({desc})"
                )));
            }
            Some(Ok(_)) => {
                return Err(PeerError::Io("unexpected frame waiting for RegisterAck".into()));
            }
            Some(Err(err)) => {
                return Err(PeerError::Io(format!("relay ack I/O error: {err}")));
            }
            None => {
                return Err(PeerError::Io(
                    "relay closed connection before RegisterAck".into(),
                ));
            }
        }
    }
}

async fn attach_and_serve_relay_tunnel(
    parsed: ParsedRelayUrl,
    tls_config: RelayTlsConfig,
    tunnel_id: String,
    tunnel_token: String,
    max_frame_bytes: usize,
    acceptor: PeerMtlsAcceptor,
    backend: Arc<PeerRpcBackend>,
) {
    // Strictly pass tunnel attach token via HTTP upgrade header (`x-workbench-tunnel-token`)
    // rather than URL query string so reverse proxies/access logs cannot leak the one-time token.
    let path = format!("/tunnel/{tunnel_id}");
    let headers = [(HEADER_TUNNEL_TOKEN, tunnel_token.as_str())];
    let Ok(mut ws) = connect_relay_ws(&parsed, &path, &tls_config, &headers, max_frame_bytes).await
    else {
        return;
    };
    if await_tunnel_ready(&mut ws, Some(&tunnel_id)).await.is_err() {
        return;
    }

    let write_chunk = (max_frame_bytes / 4).clamp(4 * 1024, MAX_WS_BINARY_FRAME_BYTES);
    let opaque_stream = WsOpaqueStream::new(ws).with_max_write_chunk(write_chunk);
    let _ = accept_and_serve_stream(&acceptor, opaque_stream, backend).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::mtls::{LivePeerTrustStore, TrustedPeer};
    use rustls::HandshakeKind;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::{accept_async, client_async};

    #[test]
    fn parsed_relay_url_enforces_wss_default_443_and_loopback_ws_only() {
        let u1 = ParsedRelayUrl::parse("wss://Relay.Example.COM/").unwrap();
        assert!(u1.use_tls);
        assert_eq!(u1.host, "relay.example.com");
        assert_eq!(u1.port, 443);
        assert_eq!(u1.canonical_url, "wss://relay.example.com");
        assert_eq!(u1.ws_url_for_path("/register"), "wss://relay.example.com/register");

        let u2 = ParsedRelayUrl::parse("https://relay.example.com:8443/prefix/").unwrap();
        assert!(u2.use_tls);
        assert_eq!(u2.port, 8443);
        assert_eq!(u2.base_path, "/prefix");
        assert_eq!(
            u2.ws_url_for_path("/dial/wb-0123456789abcdef"),
            "wss://relay.example.com:8443/prefix/dial/wb-0123456789abcdef"
        );

        let u3 = ParsedRelayUrl::parse("ws://127.0.0.1:18443").unwrap();
        assert!(!u3.use_tls);
        assert_eq!(u3.host, "127.0.0.1");
        assert_eq!(u3.port, 18443);

        // Non-loopback plaintext ws:// must be rejected.
        assert!(ParsedRelayUrl::parse("ws://relay.example.com:8080").is_err());
        assert!(ParsedRelayUrl::parse("http://relay.example.com").is_err());
    }

    #[tokio::test]
    async fn ws_opaque_stream_carries_m6_mtls_and_large_bidirectional_payloads() {
        let (a_io, b_io) = tokio::io::duplex(32 * 1024);

        let server_ws_fut = accept_async(b_io);
        let client_ws_fut = client_async("ws://localhost/tunnel/test", a_io);
        let (server_ws, client_ws_res) = tokio::join!(server_ws_fut, client_ws_fut);
        let server_opaque = WsOpaqueStream::new(server_ws.expect("accept ws"));
        let client_opaque = WsOpaqueStream::new(client_ws_res.expect("client ws").0);

        let host_a = HostIdentity::generate_ephemeral().unwrap();
        let host_b = HostIdentity::generate_ephemeral().unwrap();
        let trust_a = LivePeerTrustStore::new();
        let trust_b = LivePeerTrustStore::new();
        trust_a
            .upsert_active_peer(TrustedPeer {
                host_id: host_b.host_id().to_string(),
                display_name: "Host B".into(),
                cert_sha256: host_b.cert_sha256().to_string(),
            })
            .unwrap();
        trust_b
            .upsert_active_peer(TrustedPeer {
                host_id: host_a.host_id().to_string(),
                display_name: "Host A".into(),
                cert_sha256: host_a.cert_sha256().to_string(),
            })
            .unwrap();

        let acceptor = PeerMtlsAcceptor::new(&host_b, Arc::new(trust_b)).unwrap();
        let connector = PeerMtlsConnector::new(host_a.clone(), Arc::new(trust_a));

        // 300 KiB payload (> 256 KiB relay frame limit) verifies chunked framing & full roundtrip.
        let payload: Vec<u8> = (0..(300 * 1024))
            .map(|i| ((i * 73 + 19) & 0xff) as u8)
            .collect();
        let expected_server = payload.clone();
        let expected_client = payload.clone();
        let host_a_id = host_a.host_id().to_string();
        let host_b_id = host_b.host_id().to_string();

        let server_task = tokio::spawn(async move {
            let mut tls = acceptor.accept(server_opaque).await.expect("mTLS accept over WS");
            assert_eq!(tls.peer().host_id, host_a_id);
            assert_eq!(tls.handshake_kind(), Some(HandshakeKind::Full));
            let mut got = vec![0u8; expected_server.len()];
            tls.read_exact(&mut got).await.expect("server read exact");
            assert_eq!(got, expected_server);
            tls.write_all(&got).await.expect("server echo write");
            tls.flush().await.expect("server flush");
            let _ = tls.shutdown().await;
        });

        let mut tls_client = connector
            .connect(&host_b_id, client_opaque)
            .await
            .expect("mTLS connect over WS");
        assert_eq!(tls_client.peer().host_id, host_b_id);
        assert_eq!(tls_client.handshake_kind(), Some(HandshakeKind::Full));
        tls_client.write_all(&payload).await.expect("client write");
        tls_client.flush().await.expect("client flush");
        let mut echoed = vec![0u8; expected_client.len()];
        tls_client
            .read_exact(&mut echoed)
            .await
            .expect("client read exact");
        assert_eq!(echoed, expected_client);
        let _ = tls_client.shutdown().await;

        server_task.await.expect("server task completed");
    }
}
