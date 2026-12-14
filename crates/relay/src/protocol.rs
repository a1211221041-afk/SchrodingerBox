use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::http::HeaderMap;

use crate::auth::validate_host_id;
use crate::error::RelayError;

/// Domain-separation prefix for relay host registration signatures.
pub const REGISTER_DOMAIN_PREFIX: &str = "workbench-relay-register-v1";

/// Control-plane registration path (`WSS /register`).
pub const PATH_REGISTER: &str = "/register";
/// Dialer tunnel initiation path (`WSS /dial/<target_host_id>` or `WSS /dial?target=<target_host_id>`).
pub const PATH_DIAL: &str = "/dial";
/// Host data-plane tunnel attach path prefix (`WSS /tunnel/<tunnel_id>?token=<tunnel_token>`).
pub const PATH_TUNNEL_PREFIX: &str = "/tunnel/";
/// Optional HTTP upgrade header carrying the one-time tunnel attach token.
pub const HEADER_TUNNEL_TOKEN: &str = "x-workbench-tunnel-token";

/// Explicit WebSocket application close codes (`4000-4999` RFC 6455 private range).
pub mod close_codes {
    /// Invalid Ed25519 signature, malformed proof, host_id/pubkey mismatch, or replayed challenge.
    pub const AUTH_FAILED: u16 = 4001;
    /// Host failed to complete challenge-response registration within the allowed window.
    pub const REGISTRATION_TIMEOUT: u16 = 4002;
    /// Target `host_id` slot is already held by a different Ed25519 key; online slot preserved.
    pub const SLOT_OCCUPIED: u16 = 4003;
    /// Online slot was legitimately taken over by a fresh authenticated session with the same key.
    pub const SLOT_REPLACED: u16 = 4004;
    /// Dial target `host_id` is not currently registered online.
    pub const SLOT_NOT_FOUND: u16 = 4005;
    /// Global connection ceiling or per-slot concurrent tunnel ceiling reached.
    pub const CAPACITY_EXCEEDED: u16 = 4006;
    /// Heartbeat or data-tunnel idle timeout expired.
    pub const IDLE_TIMEOUT: u16 = 4007;
    /// Invalid path, unexpected frame kind, oversize frame, or bad tunnel attach token.
    pub const PROTOCOL_ERROR: u16 = 4008;
    /// Target host did not attach a data tunnel before the attach deadline.
    pub const TUNNEL_TIMEOUT: u16 = 4009;
    /// The paired remote endpoint disconnected or encountered an I/O error.
    pub const PEER_DISCONNECTED: u16 = 4010;
}

/// Ed25519 proof sent by a registering host in response to [`ControlServerMessage::RegisterChallenge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterProof {
    pub host_id: String,
    pub public_key_b64: String,
    pub signature_b64: String,
}

/// Control-plane messages sent from `workbench-relay` to a host on `/register`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlServerMessage {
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

/// Control-plane messages sent from a host to `workbench-relay` on `/register`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlClientMessage {
    RegisterProof(RegisterProof),
}

/// Single control frame sent to both tunnel endpoints once pairing succeeds, immediately prior
/// to entering opaque binary forwarding mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TunnelControlMessage {
    Ready { tunnel_id: String },
}

/// Parsed inbound WebSocket upgrade route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayRoute {
    Register,
    Dial {
        target_host_id: String,
    },
    TunnelAttach {
        tunnel_id: String,
        tunnel_token: String,
    },
}

/// Parses an inbound HTTP upgrade request URI and headers into a typed [`RelayRoute`].
pub fn parse_request_route(uri: &str, headers: &HeaderMap) -> Result<RelayRoute, RelayError> {
    let (path, query) = match uri.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (uri, None),
    };

    if path == PATH_REGISTER {
        return Ok(RelayRoute::Register);
    }

    if path == PATH_DIAL {
        let target = query
            .and_then(|q| find_query_param(q, "target"))
            .ok_or_else(|| RelayError::Protocol("missing 'target' query parameter on /dial".into()))?;
        let target_host_id = validate_host_id(target)?;
        return Ok(RelayRoute::Dial { target_host_id });
    }

    if let Some(raw_target) = path.strip_prefix("/dial/") {
        if raw_target.contains('/') {
            return Err(RelayError::Protocol("invalid /dial/<target_host_id> path".into()));
        }
        let target_host_id = validate_host_id(raw_target)?;
        return Ok(RelayRoute::Dial { target_host_id });
    }

    if let Some(tunnel_id) = path.strip_prefix(PATH_TUNNEL_PREFIX) {
        validate_tunnel_id(tunnel_id)?;
        let token_from_query = query.and_then(|q| find_query_param(q, "token"));
        let token_from_header = headers
            .get(HEADER_TUNNEL_TOKEN)
            .and_then(|v| v.to_str().ok());
        let tunnel_token = token_from_query
            .or(token_from_header)
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .ok_or_else(|| RelayError::Protocol("missing tunnel attach token".into()))?;
        return Ok(RelayRoute::TunnelAttach {
            tunnel_id: tunnel_id.to_string(),
            tunnel_token: tunnel_token.to_string(),
        });
    }

    Err(RelayError::Protocol(format!("unknown relay route '{path}'")))
}

fn find_query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    None
}

fn validate_tunnel_id(tunnel_id: &str) -> Result<(), RelayError> {
    if tunnel_id.len() != 32 || !tunnel_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RelayError::Protocol(
            "tunnel_id must be a 32-character hexadecimal identifier".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http::HeaderValue;

    #[test]
    fn parse_routes_for_register_dial_and_tunnel() {
        let headers = HeaderMap::new();
        assert_eq!(
            parse_request_route("/register", &headers).unwrap(),
            RelayRoute::Register
        );
        assert_eq!(
            parse_request_route("/dial?target=wb-0123456789abcdef", &headers).unwrap(),
            RelayRoute::Dial {
                target_host_id: "wb-0123456789abcdef".into()
            }
        );
        assert_eq!(
            parse_request_route("/dial/wb-0123456789abcdef", &headers).unwrap(),
            RelayRoute::Dial {
                target_host_id: "wb-0123456789abcdef".into()
            }
        );

        let tid = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_request_route(&format!("/tunnel/{tid}?token=abc_123"), &headers).unwrap(),
            RelayRoute::TunnelAttach {
                tunnel_id: tid.into(),
                tunnel_token: "abc_123".into(),
            }
        );

        let mut hdrs = HeaderMap::new();
        hdrs.insert(HEADER_TUNNEL_TOKEN, HeaderValue::from_static("hdr-token"));
        assert_eq!(
            parse_request_route(&format!("/tunnel/{tid}"), &hdrs).unwrap(),
            RelayRoute::TunnelAttach {
                tunnel_id: tid.into(),
                tunnel_token: "hdr-token".into(),
            }
        );

        assert!(parse_request_route("/unknown", &headers).is_err());
        assert!(parse_request_route("/dial", &headers).is_err());
        assert!(parse_request_route(&format!("/tunnel/{tid}"), &headers).is_err());
        assert!(parse_request_route("/tunnel/bad-id?token=x", &headers).is_err());
    }
}
