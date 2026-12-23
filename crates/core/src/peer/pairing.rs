//! Out-of-band one-time pairing codes (`sbpair1:<base64url>`, backward-compatible with
//! `wbpair1:<base64url>`) with single-use nonce registry, expiry validation, and SQLite
//! persistence (`M6-01` / `WO-130`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use super::identity::{encode_lower_hex, normalize_sha256_hex, validate_host_id};
use super::{HostIdentity, PairedPeerRecord, PeerError};
use crate::store::WorkbenchDb;

/// String prefix identifying version-1 out-of-band SchrodingerBox pairing codes.
pub const PAIRING_CODE_PREFIX: &str = "sbpair1:";
/// Legacy version-1 pairing code prefix accepted for backward-compatible decoding.
pub const LEGACY_PAIRING_CODE_PREFIX: &str = "wbpair1:";
/// Wire schema version embedded inside [`PairingPayload`].
pub const PAIRING_CODE_VERSION: u8 = 1;
/// Default pairing code time-to-live (10 minutes).
pub const DEFAULT_PAIRING_TTL_MS: i64 = 10 * 60 * 1000;
/// Maximum allowed pairing code TTL (24 hours) to bound stale out-of-band tokens.
const MAX_PAIRING_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// Maximum pairing code string length accepted before decoding (8 KiB).
const MAX_PAIRING_CODE_LEN: usize = 8 * 1024;

/// Structured payload encoded inside an out-of-band one-time pairing code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingPayload {
    pub version: u8,
    pub host_id: String,
    pub display_name: String,
    pub cert_sha256: String,
    pub endpoints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub expires_at_ms: i64,
    pub nonce: String,
}

/// Result of issuing a one-time pairing code on the local host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedPairingCode {
    pub code: String,
    pub payload: PairingPayload,
}

#[derive(Debug, Clone)]
struct IssuedNonceEntry {
    payload: PairingPayload,
    consumed: bool,
}

#[derive(Default, Debug)]
struct PairingNonceState {
    issued: HashMap<String, IssuedNonceEntry>,
    consumed_incoming: HashMap<String, i64>,
}

/// Thread-safe in-memory registry tracking single-use pairing nonces (both locally issued and
/// incoming consumed codes) with automatic expiry pruning.
#[derive(Clone, Default, Debug)]
pub struct PairingNonceRegistry {
    inner: Arc<Mutex<PairingNonceState>>,
}

impl PairingNonceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Generates a fresh single-use pairing code backed by a 256-bit `ring` CSPRNG nonce.
    pub fn issue_pairing_code(
        &self,
        identity: &HostIdentity,
        display_name: impl Into<String>,
        endpoints: Vec<String>,
        relay_url: Option<String>,
        ttl_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<IssuedPairingCode, PeerError> {
        let display_name = display_name.into().trim().to_string();
        if display_name.is_empty() {
            return Err(PeerError::InvalidInput(
                "display_name must not be empty".into(),
            ));
        }
        let ttl = ttl_ms.unwrap_or(DEFAULT_PAIRING_TTL_MS);
        if ttl <= 0 || ttl > MAX_PAIRING_TTL_MS {
            return Err(PeerError::InvalidInput(format!(
                "pairing ttl_ms must be between 1 and {MAX_PAIRING_TTL_MS}, got {ttl}"
            )));
        }
        let cleaned_endpoints = sanitize_endpoints(endpoints)?;
        let cleaned_relay = sanitize_relay_url(relay_url)?;
        let nonce = generate_nonce_hex()?;
        let expires_at_ms = now_ms.saturating_add(ttl);

        let payload = PairingPayload {
            version: PAIRING_CODE_VERSION,
            host_id: identity.host_id().to_string(),
            display_name,
            cert_sha256: identity.cert_sha256().to_string(),
            endpoints: cleaned_endpoints,
            relay_url: cleaned_relay,
            expires_at_ms,
            nonce: nonce.clone(),
        };
        let code = encode_pairing_code(&payload)?;

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_expired_locked(&mut guard, now_ms);
        guard.issued.insert(
            nonce,
            IssuedNonceEntry {
                payload: payload.clone(),
                consumed: false,
            },
        );

        Ok(IssuedPairingCode { code, payload })
    }

    /// Consumes a locally issued pairing nonce exactly once.
    ///
    /// Rejects unknown nonces, expired nonces, and any replay attempt after first consumption.
    pub fn consume_issued_nonce(
        &self,
        nonce: &str,
        now_ms: i64,
    ) -> Result<PairingPayload, PeerError> {
        let key = nonce.trim();
        if key.is_empty() {
            return Err(PeerError::PairingNonceUnknown);
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = guard.issued.get_mut(key) else {
            return Err(PeerError::PairingNonceUnknown);
        };
        if entry.consumed {
            return Err(PeerError::PairingNonceAlreadyUsed);
        }
        if now_ms >= entry.payload.expires_at_ms {
            guard.issued.remove(key);
            return Err(PeerError::PairingExpired);
        }
        entry.consumed = true;
        Ok(entry.payload.clone())
    }

    /// Verifies and consumes a locally issued pairing code (decoding + signature-of-fields match
    /// + expiry + single-use nonce enforcement).
    pub fn verify_and_consume_issued_code(
        &self,
        code: &str,
        now_ms: i64,
    ) -> Result<PairingPayload, PeerError> {
        let decoded = decode_pairing_code(code)?;
        let expected = self.consume_issued_nonce(&decoded.nonce, now_ms)?;
        if decoded.host_id != expected.host_id || decoded.cert_sha256 != expected.cert_sha256 {
            return Err(PeerError::InvalidInput(
                "pairing code payload does not match registered nonce".into(),
            ));
        }
        Ok(decoded)
    }

    /// Records an incoming remote pairing nonce as consumed so replaying the same remote pairing
    /// code on this host is rejected.
    pub fn mark_incoming_nonce_consumed(
        &self,
        remote_host_id: &str,
        nonce: &str,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> Result<(), PeerError> {
        let key = format!("{}:{}", remote_host_id.trim(), nonce.trim());
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_expired_locked(&mut guard, now_ms);
        if guard.consumed_incoming.contains_key(&key) {
            return Err(PeerError::PairingNonceAlreadyUsed);
        }
        guard.consumed_incoming.insert(key, expires_at_ms);
        Ok(())
    }

    /// Number of currently live (unconsumed and unexpired) locally issued nonces.
    pub fn active_issued_count(&self, now_ms: i64) -> usize {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .issued
            .values()
            .filter(|e| !e.consumed && now_ms < e.payload.expires_at_ms)
            .count()
    }
}

fn prune_expired_locked(state: &mut PairingNonceState, now_ms: i64) {
    state
        .issued
        .retain(|_, entry| now_ms < entry.payload.expires_at_ms);
    state
        .consumed_incoming
        .retain(|_, exp| now_ms < *exp);
}

fn generate_nonce_hex() -> Result<String, PeerError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes)
        .map_err(|_| PeerError::Crypto("OS CSPRNG failed to generate pairing nonce".into()))?;
    Ok(encode_lower_hex(&bytes))
}

fn sanitize_endpoints(endpoints: Vec<String>) -> Result<Vec<String>, PeerError> {
    let mut cleaned = Vec::with_capacity(endpoints.len());
    for ep in endpoints {
        let trimmed = ep.trim();
        if trimmed.is_empty() {
            return Err(PeerError::InvalidInput(
                "pairing endpoint must not be empty".into(),
            ));
        }
        if !cleaned.iter().any(|existing| existing == trimmed) {
            cleaned.push(trimmed.to_string());
        }
    }
    Ok(cleaned)
}

pub(crate) fn sanitize_relay_url(relay_url: Option<String>) -> Result<Option<String>, PeerError> {
    match relay_url {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let normalized = super::relay_client::validate_relay_url(trimmed)?;
            Ok(Some(normalized))
        }
    }
}

/// Encodes a validated [`PairingPayload`] into an `sbpair1:<base64url>` out-of-band pairing string.
pub fn encode_pairing_code(payload: &PairingPayload) -> Result<String, PeerError> {
    validate_pairing_payload(payload)?;
    let json = serde_json::to_vec(payload)
        .map_err(|err| PeerError::InvalidInput(format!("failed to serialize pairing payload: {err}")))?;
    Ok(format!("{PAIRING_CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
}

/// Decodes and structurally validates an `sbpair1:<base64url>` (or legacy `wbpair1:<base64url>`)
/// pairing code string.
pub fn decode_pairing_code(code: &str) -> Result<PairingPayload, PeerError> {
    let trimmed = code.trim();
    if trimmed.len() > MAX_PAIRING_CODE_LEN {
        return Err(PeerError::InvalidInput("pairing code exceeds maximum length".into()));
    }
    let Some(encoded) = trimmed
        .strip_prefix(PAIRING_CODE_PREFIX)
        .or_else(|| trimmed.strip_prefix(LEGACY_PAIRING_CODE_PREFIX))
    else {
        return Err(PeerError::InvalidInput(format!(
            "pairing code must start with '{PAIRING_CODE_PREFIX}' or '{LEGACY_PAIRING_CODE_PREFIX}'"
        )));
    };
    let json_bytes = URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .map_err(|err| PeerError::InvalidInput(format!("invalid pairing code base64url: {err}")))?;
    let mut payload: PairingPayload = serde_json::from_slice(&json_bytes)
        .map_err(|err| PeerError::InvalidInput(format!("invalid pairing code JSON: {err}")))?;
    payload.cert_sha256 = normalize_sha256_hex(&payload.cert_sha256)?;
    payload.host_id = validate_host_id(&payload.host_id)?;
    payload.display_name = payload.display_name.trim().to_string();
    payload.endpoints = sanitize_endpoints(payload.endpoints)?;
    payload.relay_url = sanitize_relay_url(payload.relay_url)?;
    validate_pairing_payload(&payload)?;
    Ok(payload)
}

fn validate_pairing_payload(payload: &PairingPayload) -> Result<(), PeerError> {
    if payload.version != PAIRING_CODE_VERSION {
        return Err(PeerError::InvalidInput(format!(
            "unsupported pairing payload version {}",
            payload.version
        )));
    }
    validate_host_id(&payload.host_id)?;
    if payload.display_name.trim().is_empty() {
        return Err(PeerError::InvalidInput(
            "pairing payload display_name must not be empty".into(),
        ));
    }
    normalize_sha256_hex(&payload.cert_sha256)?;
    if payload.expires_at_ms <= 0 {
        return Err(PeerError::InvalidInput(
            "pairing payload expires_at_ms must be positive".into(),
        ));
    }
    let nonce = payload.nonce.trim();
    if nonce.len() < 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PeerError::InvalidInput(
            "pairing payload nonce must be at least 32 hex characters".into(),
        ));
    }
    Ok(())
}

/// Validates an incoming remote peer's pairing code (expiry, self-pairing check, replay guard)
/// and persists the pinned peer record in SQLite `paired_peers`.
pub fn consume_peer_pairing_code_into_db(
    db: &mut WorkbenchDb,
    local_host_id: &str,
    code: &str,
    nonce_registry: &PairingNonceRegistry,
    now_ms: i64,
) -> Result<PairedPeerRecord, PeerError> {
    let payload = decode_pairing_code(code)?;
    if payload.host_id == local_host_id.trim() {
        return Err(PeerError::SelfPairingForbidden);
    }
    if now_ms >= payload.expires_at_ms {
        return Err(PeerError::PairingExpired);
    }
    nonce_registry.mark_incoming_nonce_consumed(
        &payload.host_id,
        &payload.nonce,
        payload.expires_at_ms,
        now_ms,
    )?;

    let record = PairedPeerRecord {
        host_id: payload.host_id,
        display_name: payload.display_name,
        cert_sha256: payload.cert_sha256,
        endpoints: payload.endpoints,
        relay_url: payload.relay_url,
        paired_at_ms: now_ms,
        revoked: false,
        updated_at_ms: now_ms,
    };
    let saved = db.upsert_paired_peer(&record)?;
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_code_single_use_replay_and_expiry_guards() {
        let host_a = HostIdentity::generate_ephemeral().expect("host A");
        let host_b = HostIdentity::generate_ephemeral().expect("host B");
        let registry_a = PairingNonceRegistry::new();
        let registry_b = PairingNonceRegistry::new();
        let t0 = 1_750_000_000_000_i64;

        let issued = registry_a
            .issue_pairing_code(
                &host_a,
                "Home Desktop",
                vec!["100.64.0.10:41234".into()],
                Some("wss://relay.example.com/ws".into()),
                Some(60_000),
                t0,
            )
            .expect("issue pairing code");
        assert!(issued.code.starts_with(PAIRING_CODE_PREFIX));
        assert_eq!(registry_a.active_issued_count(t0 + 1), 1);

        // Server-side single-use consumption succeeds once and rejects replay.
        let consumed = registry_a
            .verify_and_consume_issued_code(&issued.code, t0 + 10_000)
            .expect("first consume succeeds");
        assert_eq!(consumed.host_id, host_a.host_id());
        assert_eq!(consumed.cert_sha256, host_a.cert_sha256());
        assert_eq!(
            registry_a.verify_and_consume_issued_code(&issued.code, t0 + 10_001),
            Err(PeerError::PairingNonceAlreadyUsed)
        );

        // Expired pairing code is rejected on both issuer side and consumer DB side.
        let short_lived = registry_a
            .issue_pairing_code(
                &host_a,
                "Home Desktop",
                vec!["100.64.0.10:41234".into()],
                None,
                Some(5_000),
                t0,
            )
            .expect("issue short-lived code");
        assert_eq!(
            registry_a.verify_and_consume_issued_code(&short_lived.code, t0 + 5_000),
            Err(PeerError::PairingExpired)
        );

        let mut db_b = WorkbenchDb::open_in_memory().expect("db B");
        assert_eq!(
            consume_peer_pairing_code_into_db(
                &mut db_b,
                host_b.host_id(),
                &short_lived.code,
                &registry_b,
                t0 + 5_000,
            ),
            Err(PeerError::PairingExpired)
        );

        // Self-pairing is rejected.
        assert_eq!(
            consume_peer_pairing_code_into_db(
                &mut db_b,
                host_a.host_id(),
                &issued.code,
                &registry_b,
                t0 + 1_000,
            ),
            Err(PeerError::SelfPairingForbidden)
        );

        // Valid remote pairing code persists into SQLite once and rejects replay on host B.
        let saved = consume_peer_pairing_code_into_db(
            &mut db_b,
            host_b.host_id(),
            &issued.code,
            &registry_b,
            t0 + 1_000,
        )
        .expect("pair host A into host B db");
        assert_eq!(saved.host_id, host_a.host_id());
        assert_eq!(saved.cert_sha256, host_a.cert_sha256());
        assert!(!saved.revoked);

        assert_eq!(
            consume_peer_pairing_code_into_db(
                &mut db_b,
                host_b.host_id(),
                &issued.code,
                &registry_b,
                t0 + 2_000,
            ),
            Err(PeerError::PairingNonceAlreadyUsed)
        );
    }
}
