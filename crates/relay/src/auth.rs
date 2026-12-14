use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};

use crate::error::RelayError;
use crate::protocol::{REGISTER_DOMAIN_PREFIX, RegisterProof};

/// Byte length of each CSPRNG registration challenge.
pub const CHALLENGE_BYTES: usize = 32;
/// Byte length of raw Ed25519 public keys.
pub const ED25519_PUBLIC_KEY_BYTES: usize = 32;
/// Byte length of Ed25519 signatures.
pub const ED25519_SIGNATURE_BYTES: usize = 64;
/// Upper bound on retained challenge records so replay protection never grows unboundedly.
const MAX_TRACKED_CHALLENGES: usize = 16_384;

/// Encodes raw bytes using canonical unpadded URL-safe Base64 (`base64url`).
pub fn encode_b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Decodes unpadded URL-safe Base64 into a fixed-size byte array.
pub fn decode_b64_exact<const N: usize>(raw: &str, label: &str) -> Result<[u8; N], RelayError> {
    let decoded = URL_SAFE_NO_PAD
        .decode(raw.as_bytes())
        .map_err(|err| RelayError::Auth(format!("invalid base64url for {label}: {err}")))?;
    if decoded.len() != N {
        return Err(RelayError::Auth(format!(
            "{label} must decode to exactly {N} bytes, got {}",
            decoded.len()
        )));
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&decoded);
    Ok(out)
}

/// Computes lowercase hexadecimal SHA-256 over `bytes` using `ring`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    encode_lower_hex(sum.as_ref())
}

/// Encodes arbitrary bytes as lowercase hexadecimal.
pub fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Derives the canonical Workbench `host_id` from a 32-byte raw Ed25519 public key.
///
/// Exact match with `crates/core/src/peer/identity.rs`: `format!("wb-{}", &sha256_hex(pub_raw)[..16])`.
pub fn derive_host_id(public_key_raw: &[u8]) -> Result<String, RelayError> {
    if public_key_raw.len() != ED25519_PUBLIC_KEY_BYTES {
        return Err(RelayError::Auth(format!(
            "Ed25519 public key must be {ED25519_PUBLIC_KEY_BYTES} bytes, got {}",
            public_key_raw.len()
        )));
    }
    let pub_hash = sha256_hex(public_key_raw);
    Ok(format!("wb-{}", &pub_hash[..16]))
}

/// Validates a lowercase DNS-label-compatible `host_id` (aligned with `crates/core/src/peer/identity.rs`).
pub fn validate_host_id(host_id: &str) -> Result<String, RelayError> {
    let trimmed = host_id.trim();
    if trimmed.is_empty() || trimmed.len() > 63 {
        return Err(RelayError::Protocol(
            "host_id must be between 1 and 63 characters".into(),
        ));
    }
    if trimmed.starts_with('-')
        || trimmed.ends_with('-')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(RelayError::Protocol(format!(
            "host_id '{trimmed}' must contain only lowercase ASCII letters, digits, or hyphens"
        )));
    }
    Ok(trimmed.to_string())
}

/// Normalizes and validates the `relay_host` identifier used in domain-separated signatures.
pub fn normalize_relay_host(relay_host: &str) -> Result<String, RelayError> {
    let normalized = relay_host.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || normalized.len() > 253 {
        return Err(RelayError::Config(
            "relay_host must be between 1 and 253 characters".into(),
        ));
    }
    if !normalized.bytes().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.' || b == b':'
    }) {
        return Err(RelayError::Config(format!(
            "relay_host '{normalized}' contains invalid characters"
        )));
    }
    Ok(normalized)
}

/// Constructs the canonical domain-separated registration payload signed by Ed25519:
///
/// `"workbench-relay-register-v1\n<relay_host>\n<host_id>\n<challenge_b64>"`
pub fn canonical_register_message(
    relay_host: &str,
    host_id: &str,
    challenge_b64: &str,
) -> Result<String, RelayError> {
    let norm_host = normalize_relay_host(relay_host)?;
    let valid_host_id = validate_host_id(host_id)?;
    let _ = decode_b64_exact::<CHALLENGE_BYTES>(challenge_b64, "challenge_b64")?;
    Ok(format!(
        "{REGISTER_DOMAIN_PREFIX}\n{norm_host}\n{valid_host_id}\n{challenge_b64}"
    ))
}

/// Signs a registration challenge using an Ed25519 keypair and returns a ready-to-send [`RegisterProof`].
pub fn sign_register_challenge(
    key_pair: &Ed25519KeyPair,
    relay_host: &str,
    host_id: &str,
    challenge_b64: &str,
) -> Result<RegisterProof, RelayError> {
    let message = canonical_register_message(relay_host, host_id, challenge_b64)?;
    let sig = key_pair.sign(message.as_bytes());
    Ok(RegisterProof {
        host_id: validate_host_id(host_id)?,
        public_key_b64: encode_b64(key_pair.public_key().as_ref()),
        signature_b64: encode_b64(sig.as_ref()),
    })
}

/// Result of verifying the cryptographic Ed25519 signature of a [`RegisterProof`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedRegisterSignature {
    pub claimed_host_id: String,
    pub derived_host_id: String,
    pub public_key: [u8; ED25519_PUBLIC_KEY_BYTES],
}

/// Verifies the Ed25519 signature over the canonical registration payload without yet enforcing
/// `claimed_host_id == derived_host_id` so the server can distinguish slot-preemption attempts
/// (`CLOSE_SLOT_OCCUPIED`) from unbound key spoofing (`CLOSE_AUTH_FAILED`).
pub fn verify_register_signature(
    relay_host: &str,
    challenge_b64: &str,
    proof: &RegisterProof,
) -> Result<VerifiedRegisterSignature, RelayError> {
    let claimed_host_id = validate_host_id(&proof.host_id)?;
    let public_key = decode_b64_exact::<ED25519_PUBLIC_KEY_BYTES>(&proof.public_key_b64, "public_key_b64")?;
    let signature = decode_b64_exact::<ED25519_SIGNATURE_BYTES>(&proof.signature_b64, "signature_b64")?;
    let message = canonical_register_message(relay_host, &claimed_host_id, challenge_b64)?;

    UnparsedPublicKey::new(&ED25519, &public_key)
        .verify(message.as_bytes(), &signature)
        .map_err(|_| RelayError::Auth("Ed25519 registration signature verification failed".into()))?;

    let derived_host_id = derive_host_id(&public_key)?;
    Ok(VerifiedRegisterSignature {
        claimed_host_id,
        derived_host_id,
        public_key,
    })
}

/// Verifies both the Ed25519 signature AND strict `host_id == derive_host_id(public_key)` binding.
pub fn verify_register_proof_strict(
    relay_host: &str,
    challenge_b64: &str,
    proof: &RegisterProof,
) -> Result<VerifiedRegisterSignature, RelayError> {
    let verified = verify_register_signature(relay_host, challenge_b64, proof)?;
    if verified.claimed_host_id != verified.derived_host_id {
        return Err(RelayError::Auth(format!(
            "host_id '{}' does not match Ed25519 public key identity '{}'",
            verified.claimed_host_id, verified.derived_host_id
        )));
    }
    Ok(verified)
}

/// Generates `N` cryptographically random bytes via `ring::rand::SystemRandom`.
pub fn random_bytes<const N: usize>(rng: &SystemRandom) -> Result<[u8; N], RelayError> {
    let mut buf = [0u8; N];
    rng.fill(&mut buf)
        .map_err(|_| RelayError::Auth("CSPRNG failed to generate random bytes".into()))?;
    Ok(buf)
}

/// Current Unix epoch time in milliseconds.
pub fn unix_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Issued one-time registration challenge bound to an expiration deadline.
#[derive(Debug, Clone)]
pub struct IssuedChallenge {
    pub challenge_b64: String,
    pub issued_at_ms: u64,
    pub expires_at: Instant,
}

/// Reason why a challenge failed single-use consumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengeConsumeError {
    Unknown,
    Expired,
    Replayed,
}

#[derive(Debug, Clone, Copy)]
struct ChallengeRecord {
    expires_at: Instant,
    consumed: bool,
}

#[derive(Default)]
struct ChallengeState {
    entries: HashMap<String, ChallengeRecord>,
    order: VecDeque<String>,
}

/// Bounded in-memory registry tracking issued and consumed one-time registration challenges
/// to guarantee single-use semantics and replay resistance without unbounded memory growth.
pub struct ChallengeRegistry {
    rng: SystemRandom,
    replay_retention: Duration,
    state: Mutex<ChallengeState>,
}

impl ChallengeRegistry {
    pub fn new(replay_retention: Duration) -> Self {
        Self {
            rng: SystemRandom::new(),
            replay_retention,
            state: Mutex::new(ChallengeState::default()),
        }
    }

    pub fn issue(&self, now: Instant, ttl: Duration) -> Result<IssuedChallenge, RelayError> {
        let raw = random_bytes::<CHALLENGE_BYTES>(&self.rng)?;
        let challenge_b64 = encode_b64(&raw);
        let issued_at_ms = unix_epoch_ms();
        let expires_at = now + ttl;

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut guard, now);
        guard.entries.insert(
            challenge_b64.clone(),
            ChallengeRecord {
                expires_at,
                consumed: false,
            },
        );
        guard.order.push_back(challenge_b64.clone());

        Ok(IssuedChallenge {
            challenge_b64,
            issued_at_ms,
            expires_at,
        })
    }

    pub fn consume(&self, challenge_b64: &str, now: Instant) -> Result<(), ChallengeConsumeError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut guard, now);

        let Some(rec) = guard.entries.get_mut(challenge_b64) else {
            return Err(ChallengeConsumeError::Unknown);
        };
        if rec.consumed {
            return Err(ChallengeConsumeError::Replayed);
        }
        if now > rec.expires_at {
            rec.consumed = true;
            rec.expires_at = now + self.replay_retention;
            return Err(ChallengeConsumeError::Expired);
        }
        rec.consumed = true;
        rec.expires_at = now + self.replay_retention;
        Ok(())
    }

    fn prune_locked(&self, state: &mut ChallengeState, now: Instant) {
        while let Some(front) = state.order.front() {
            let expired = state
                .entries
                .get(front)
                .map(|r| now > r.expires_at)
                .unwrap_or(true);
            if expired || state.entries.len() >= MAX_TRACKED_CHALLENGES {
                if let Some(key) = state.order.pop_front() {
                    state.entries.remove(&key);
                }
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gen_keypair() -> Ed25519KeyPair {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate pkcs8");
        Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse pkcs8")
    }

    #[test]
    fn host_id_derivation_and_canonical_signature_verify_strictly() {
        let kp = gen_keypair();
        let host_id = derive_host_id(kp.public_key().as_ref()).unwrap();
        assert!(host_id.starts_with("wb-"));
        assert_eq!(host_id.len(), 19);

        let registry = ChallengeRegistry::new(Duration::from_secs(60));
        let now = Instant::now();
        let issued = registry.issue(now, Duration::from_secs(10)).unwrap();

        let proof = sign_register_challenge(&kp, "Relay.Example.COM.", &host_id, &issued.challenge_b64)
            .unwrap();
        let verified =
            verify_register_proof_strict("relay.example.com", &issued.challenge_b64, &proof)
                .unwrap();
        assert_eq!(verified.claimed_host_id, host_id);
        assert_eq!(verified.derived_host_id, host_id);

        // Wrong relay_host must fail verification.
        assert!(
            verify_register_proof_strict("other.example.com", &issued.challenge_b64, &proof)
                .is_err()
        );

        // Tampered signature must fail verification.
        let mut tampered = proof.clone();
        let mut sig_bytes = decode_b64_exact::<64>(&tampered.signature_b64, "sig").unwrap();
        sig_bytes[0] ^= 0x01;
        tampered.signature_b64 = encode_b64(&sig_bytes);
        assert!(
            verify_register_proof_strict("relay.example.com", &issued.challenge_b64, &tampered)
                .is_err()
        );

        // Claiming a different host_id with a valid signature by kp must fail strict binding.
        let spoofed = sign_register_challenge(
            &kp,
            "relay.example.com",
            "wb-0000000000000000",
            &issued.challenge_b64,
        )
        .unwrap();
        assert!(
            verify_register_proof_strict("relay.example.com", &issued.challenge_b64, &spoofed)
                .is_err()
        );
    }

    #[test]
    fn challenge_registry_rejects_replay_and_expiry() {
        let registry = ChallengeRegistry::new(Duration::from_secs(60));
        let t0 = Instant::now();
        let c1 = registry.issue(t0, Duration::from_secs(10)).unwrap();
        assert_eq!(registry.consume(&c1.challenge_b64, t0 + Duration::from_secs(1)), Ok(()));
        assert_eq!(
            registry.consume(&c1.challenge_b64, t0 + Duration::from_secs(2)),
            Err(ChallengeConsumeError::Replayed)
        );

        let c2 = registry.issue(t0, Duration::from_secs(5)).unwrap();
        assert_eq!(
            registry.consume(&c2.challenge_b64, t0 + Duration::from_secs(6)),
            Err(ChallengeConsumeError::Expired)
        );
        assert_eq!(
            registry.consume("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", t0),
            Err(ChallengeConsumeError::Unknown)
        );
    }
}
