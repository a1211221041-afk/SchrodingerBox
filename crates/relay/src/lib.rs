//! `workbench-relay`: Minimal cross-platform opaque WSS relay server (`M7-01` & `M7-02`).
//!
//! Designed with zero GPUI, zero `workbench-core`, and zero SQLite dependencies so it can be
//! compiled and deployed standalone on Linux (`x86_64`/`aarch64`) or Windows cloud servers
//! while staying well within the `<= 25 MiB` resident memory baseline.
//!
//! Exposes stable protocol, Ed25519 challenge-signature authentication, TLS, and embedded
//! server primitives for direct reuse by `workbench-core` (`029`) client integration and
//! malicious-relay adversarial tests.

pub mod auth;
pub mod config;
pub mod error;
pub mod limiter;
pub mod protocol;
pub mod server;
pub mod tls;

pub use auth::{
    CHALLENGE_BYTES, ChallengeConsumeError, ChallengeRegistry, ED25519_PUBLIC_KEY_BYTES,
    ED25519_SIGNATURE_BYTES, IssuedChallenge, VerifiedRegisterSignature,
    canonical_register_message, decode_b64_exact, derive_host_id, encode_b64, encode_lower_hex,
    normalize_relay_host, sha256_hex, sign_register_challenge, validate_host_id,
    verify_register_proof_strict, verify_register_signature,
};
pub use config::{RelayConfig, RelayTlsMode, default_burst_bytes};
pub use error::RelayError;
pub use limiter::TokenBucket;
pub use protocol::{
    ControlClientMessage, ControlServerMessage, HEADER_TUNNEL_TOKEN, PATH_DIAL, PATH_REGISTER,
    PATH_TUNNEL_PREFIX, REGISTER_DOMAIN_PREFIX, RegisterProof, RelayRoute, TunnelControlMessage,
    close_codes, parse_request_route,
};
pub use server::{RelayHandle, RelayMetricsSnapshot, RelayServer, RelayStream};
pub use tls::{
    build_client_config_with_root_cert, build_server_config_from_der,
    load_server_config_from_pem_bytes, load_server_config_from_pem_files,
};
