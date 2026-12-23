//! Reusable `rustls` TLS 1.3 mutual-TLS transport layer (`M6-02`).
//!
//! Security guarantees:
//! - TLS 1.3 only (`&[&rustls::version::TLS13]`), explicit `ring` `CryptoProvider`.
//! - Mutual authentication mandatory on both client and server.
//! - Pinned whole-certificate DER SHA-256 verification against a live [`PeerTrustStore`]
//!   (revoking a peer immediately rejects subsequent handshakes) plus X.509 parsing, validity
//!   window, EKU, SAN, and cryptographic signature verification via `rustls-webpki` + `ring`.
//! - Session resumption disabled on both client (`Resumption::disabled()`) and server
//!   (`NoServerSessionStorage`, `send_tls13_tickets = 0`, disabled `ProducesTickets`).
//! - TLS 1.3 0-RTT early data disabled (`max_early_data_size = 0`, `enable_early_data = false`).
//! - Generic over `AsyncRead + AsyncWrite + Unpin` so M6 Tailscale TCP and M7 cloud Relay WSS
//!   tunnels reuse the exact same handshake and authentication layer without modification.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};

use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls13_signature};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{NoServerSessionStorage, ProducesTickets};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error as TlsError,
    HandshakeKind, PeerIncompatible, ServerConfig, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::{LazyConfigAcceptor, TlsAcceptor, TlsConnector, client, server};
use webpki::{EndEntityCert, KeyUsage, anchor_from_trusted_cert};

use super::identity::{normalize_sha256_hex, peer_dns_name, sha256_hex};
use super::{HostIdentity, PairedPeerRecord, PeerError};
use crate::store::WorkbenchDb;

/// ALPN protocol negotiated for Workbench peer-to-peer mTLS streams.
pub const PEER_ALPN_PROTOCOL: &[u8] = b"workbench-peer/1";
/// ALPN protocol negotiated exclusively for first-time `sbpair2:` remote enrollment streams (`WO-130`).
pub const PAIR_ALPN_PROTOCOL: &[u8] = b"sb-pair/1";

/// RFC 8410 Ed25519 SubjectPublicKeyInfo inner DER prefix (AlgorithmIdentifier + BIT STRING header).
const ED25519_SPKI_INNER_PREFIX: [u8; 10] = [
    0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Derives `(peer_host_id, peer_cert_fp)` directly from a self-signed Ed25519 X.509 certificate.
///
/// Used by `sb-pair/1` remote enrollment so caller identity is cryptographically bound to the
/// verified TLS 1.3 client certificate and never trusted from request JSON.
pub fn derive_peer_identity_from_cert_der(
    cert_der: &CertificateDer<'_>,
) -> Result<(String, String), PeerError> {
    let anchor = anchor_from_trusted_cert(cert_der).map_err(|err| {
        PeerError::TrustRejected(format!("failed to parse peer X.509 certificate: {err:?}"))
    })?;
    let spki = anchor.subject_public_key_info.as_ref();
    if spki.len() != 42 || spki[..10] != ED25519_SPKI_INNER_PREFIX {
        return Err(PeerError::TrustRejected(
            "peer certificate must use an Ed25519 public key".into(),
        ));
    }
    let pub_raw = &spki[10..42];
    let host_id = format!("wb-{}", &sha256_hex(pub_raw)[..16]);
    let cert_fp = sha256_hex(cert_der.as_ref());
    Ok((host_id, cert_fp))
}

/// Authenticated identity of an active (unrevoked) paired peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeer {
    pub host_id: String,
    pub display_name: String,
    pub cert_sha256: String,
}

impl From<&PairedPeerRecord> for TrustedPeer {
    fn from(value: &PairedPeerRecord) -> Self {
        Self {
            host_id: value.host_id.clone(),
            display_name: value.display_name.clone(),
            cert_sha256: value.cert_sha256.clone(),
        }
    }
}

/// Live trust store queried dynamically during every mTLS handshake.
pub trait PeerTrustStore: fmt::Debug + Send + Sync {
    /// Returns the active (non-revoked) peer whose pinned DER SHA-256 matches `cert_sha256`.
    fn lookup_active_peer_by_fingerprint(&self, cert_sha256: &str) -> Option<TrustedPeer>;

    /// Returns the active (non-revoked) peer matching `host_id`.
    fn lookup_active_peer_by_host_id(&self, host_id: &str) -> Option<TrustedPeer>;
}

/// Cloneable thread-safe live trust store synchronized with SQLite `paired_peers`.
#[derive(Clone, Default, Debug)]
pub struct LivePeerTrustStore {
    by_host_id: Arc<RwLock<HashMap<String, TrustedPeer>>>,
}

impl LivePeerTrustStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces an active trusted peer entry.
    pub fn upsert_active_peer(&self, peer: TrustedPeer) -> Result<(), PeerError> {
        let cert_sha256 = normalize_sha256_hex(&peer.cert_sha256)?;
        let mut guard = self
            .by_host_id
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            peer.host_id.clone(),
            TrustedPeer {
                host_id: peer.host_id,
                display_name: peer.display_name,
                cert_sha256,
            },
        );
        Ok(())
    }

    /// Removes or revokes a peer by `host_id`, immediately rejecting future handshakes.
    pub fn revoke_host(&self, host_id: &str) -> bool {
        let mut guard = self
            .by_host_id
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(host_id.trim()).is_some()
    }

    /// Replaces the live trust set with all non-revoked entries in SQLite `paired_peers`.
    pub fn sync_from_db(&self, db: &WorkbenchDb) -> Result<usize, PeerError> {
        let active = db.list_paired_peers(false)?;
        let mut next = HashMap::with_capacity(active.len());
        for rec in &active {
            if !rec.revoked {
                next.insert(rec.host_id.clone(), TrustedPeer::from(rec));
            }
        }
        let count = next.len();
        let mut guard = self
            .by_host_id
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = next;
        Ok(count)
    }

    pub fn active_count(&self) -> usize {
        self.by_host_id
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl PeerTrustStore for LivePeerTrustStore {
    fn lookup_active_peer_by_fingerprint(&self, cert_sha256: &str) -> Option<TrustedPeer> {
        let target = cert_sha256.trim().to_ascii_lowercase();
        let guard = self
            .by_host_id
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .values()
            .find(|peer| constant_time_eq_ascii(&peer.cert_sha256, &target))
            .cloned()
    }

    fn lookup_active_peer_by_host_id(&self, host_id: &str) -> Option<TrustedPeer> {
        let guard = self
            .by_host_id
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(host_id.trim()).cloned()
    }
}

fn constant_time_eq_ascii(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[allow(deprecated)]
fn ring_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Converts a peer `host_id` into its expected mTLS `ServerName` (`<host_id>.peer.workbench.local`).
pub fn peer_server_name(host_id: &str) -> Result<ServerName<'static>, PeerError> {
    let dns = peer_dns_name(host_id);
    ServerName::try_from(dns)
        .map_err(|err| PeerError::InvalidInput(format!("invalid peer server name for '{host_id}': {err}")))
}

/// Server ticketer that unconditionally disables TLS session tickets on the server side.
#[derive(Debug)]
struct NoTicketer;

impl ProducesTickets for NoTicketer {
    fn enabled(&self) -> bool {
        false
    }

    fn lifetime(&self) -> u32 {
        0
    }

    fn encrypt(&self, _plain: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn decrypt(&self, _cipher: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

fn verify_self_signed_pinned_cert(
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    now: UnixTime,
    usage: KeyUsage,
    provider: &CryptoProvider,
    expected_server_name: Option<&ServerName<'_>>,
) -> Result<(), TlsError> {
    if !intermediates.is_empty() {
        return Err(TlsError::InvalidCertificate(CertificateError::UnknownIssuer));
    }

    let parsed = EndEntityCert::try_from(end_entity)
        .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
    let anchor = anchor_from_trusted_cert(end_entity)
        .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
    let anchors = [anchor];

    parsed
        .verify_for_usage(
            provider.signature_verification_algorithms.all,
            &anchors,
            &[],
            now,
            usage,
            None,
            None,
        )
        .map_err(map_webpki_error)?;

    if let Some(server_name) = expected_server_name {
        parsed
            .verify_is_valid_for_subject_name(server_name)
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::NotValidForName))?;
    }

    Ok(())
}

fn map_webpki_error(err: webpki::Error) -> TlsError {
    match err {
        webpki::Error::CertExpired { .. } => {
            TlsError::InvalidCertificate(CertificateError::Expired)
        }
        webpki::Error::CertNotValidYet { .. } => {
            TlsError::InvalidCertificate(CertificateError::NotValidYet)
        }
        webpki::Error::InvalidSignatureForPublicKey => {
            TlsError::InvalidCertificate(CertificateError::BadSignature)
        }
        webpki::Error::RequiredEkuNotFoundContext(_) => {
            TlsError::InvalidCertificate(CertificateError::InvalidPurpose)
        }
        webpki::Error::BadDer | webpki::Error::BadDerTime => {
            TlsError::InvalidCertificate(CertificateError::BadEncoding)
        }
        _ => TlsError::InvalidCertificate(CertificateError::UnknownIssuer),
    }
}

/// Custom `ServerCertVerifier` pinning the server's exact DER SHA-256 fingerprint against the
/// live `PeerTrustStore` for `expected_host_id`.
#[derive(Debug)]
struct PinnedServerCertVerifier {
    trust_store: Arc<dyn PeerTrustStore>,
    expected_host_id: String,
    provider: Arc<CryptoProvider>,
}

impl PinnedServerCertVerifier {
    fn new(
        trust_store: Arc<dyn PeerTrustStore>,
        expected_host_id: String,
        provider: Arc<CryptoProvider>,
    ) -> Self {
        Self {
            trust_store,
            expected_host_id,
            provider,
        }
    }
}

impl ServerCertVerifier for PinnedServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual_fp = sha256_hex(end_entity.as_ref());
        let Some(expected_peer) = self
            .trust_store
            .lookup_active_peer_by_host_id(&self.expected_host_id)
        else {
            return Err(TlsError::InvalidCertificate(CertificateError::UnknownIssuer));
        };
        if !constant_time_eq_ascii(&expected_peer.cert_sha256, &actual_fp) {
            return Err(TlsError::InvalidCertificate(CertificateError::UnknownIssuer));
        }

        verify_self_signed_pinned_cert(
            end_entity,
            intermediates,
            now,
            KeyUsage::server_auth(),
            &self.provider,
            Some(server_name),
        )?;

        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::PeerIncompatible(PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Custom `ClientCertVerifier` requiring a valid client certificate whose DER SHA-256 fingerprint
/// matches an active (unrevoked) paired peer in `PeerTrustStore`.
#[derive(Debug)]
struct PinnedClientCertVerifier {
    trust_store: Arc<dyn PeerTrustStore>,
    provider: Arc<CryptoProvider>,
}

impl PinnedClientCertVerifier {
    fn new(trust_store: Arc<dyn PeerTrustStore>, provider: Arc<CryptoProvider>) -> Self {
        Self {
            trust_store,
            provider,
        }
    }
}

impl ClientCertVerifier for PinnedClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        let actual_fp = sha256_hex(end_entity.as_ref());
        let Some(_peer) = self
            .trust_store
            .lookup_active_peer_by_fingerprint(&actual_fp)
        else {
            return Err(TlsError::InvalidCertificate(CertificateError::UnknownIssuer));
        };

        verify_self_signed_pinned_cert(
            end_entity,
            intermediates,
            now,
            KeyUsage::client_auth(),
            &self.provider,
            None,
        )?;

        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::PeerIncompatible(PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Custom `ServerCertVerifier` for first-time `sb-pair/1` enrollment: strictly pins the server's
/// `issuer_host_id` + `issuer_cert_fp` from the decoded `sbpair2:` invite code.
#[derive(Debug)]
struct PinnedFingerprintServerCertVerifier {
    expected_host_id: String,
    expected_cert_fp: String,
    provider: Arc<CryptoProvider>,
}

impl PinnedFingerprintServerCertVerifier {
    fn new(
        expected_host_id: String,
        expected_cert_fp: String,
        provider: Arc<CryptoProvider>,
    ) -> Self {
        Self {
            expected_host_id,
            expected_cert_fp,
            provider,
        }
    }
}

impl ServerCertVerifier for PinnedFingerprintServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual_fp = sha256_hex(end_entity.as_ref());
        if !constant_time_eq_ascii(&self.expected_cert_fp, &actual_fp) {
            return Err(TlsError::InvalidCertificate(CertificateError::UnknownIssuer));
        }
        let expected_name = peer_server_name(&self.expected_host_id)
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::NotValidForName))?;
        if server_name != &expected_name {
            return Err(TlsError::InvalidCertificate(CertificateError::NotValidForName));
        }

        verify_self_signed_pinned_cert(
            end_entity,
            intermediates,
            now,
            KeyUsage::server_auth(),
            &self.provider,
            Some(server_name),
        )?;

        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::PeerIncompatible(PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Custom `ClientCertVerifier` for first-time `sb-pair/1` enrollment: requires a valid SB-format
/// self-signed Ed25519 client certificate and verifies TLS 1.3 `CertificateVerify` proof of key
/// possession without querying `PeerTrustStore` (since the enrolling device is not paired yet).
#[derive(Debug)]
struct EnrollmentClientCertVerifier {
    provider: Arc<CryptoProvider>,
}

impl EnrollmentClientCertVerifier {
    fn new(provider: Arc<CryptoProvider>) -> Self {
        Self { provider }
    }
}

impl ClientCertVerifier for EnrollmentClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        let (derived_host_id, _) = derive_peer_identity_from_cert_der(end_entity)
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
        let expected_name = peer_server_name(&derived_host_id)
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::NotValidForName))?;

        verify_self_signed_pinned_cert(
            end_entity,
            intermediates,
            now,
            KeyUsage::client_auth(),
            &self.provider,
            Some(&expected_name),
        )?;

        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::PeerIncompatible(PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Builds a hardened TLS 1.3-only [`ServerConfig`] for first-time `sb-pair/1` remote enrollment.
pub fn build_pair_enrollment_server_config(
    identity: &HostIdentity,
) -> Result<ServerConfig, PeerError> {
    let provider = ring_crypto_provider();
    let verifier = Arc::new(EnrollmentClientCertVerifier::new(Arc::clone(&provider)));
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| {
            PeerError::Crypto(format!("failed to set TLS 1.3 on pair server config: {err}"))
        })?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert_der()], identity.private_key_der())
        .map_err(|err| {
            PeerError::Crypto(format!("failed to load pair server cert/key: {err}"))
        })?;

    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.ticketer = Arc::new(NoTicketer);
    config.send_tls13_tickets = 0;
    config.max_early_data_size = 0;
    config.alpn_protocols = vec![PAIR_ALPN_PROTOCOL.to_vec()];
    Ok(config)
}

/// Builds a hardened TLS 1.3-only [`ClientConfig`] for first-time `sb-pair/1` remote enrollment,
/// strictly pinning the desktop issuer's `expected_host_id` and `expected_cert_fp`.
pub fn build_pair_enrollment_client_config(
    identity: &HostIdentity,
    expected_host_id: &str,
    expected_cert_fp: &str,
) -> Result<ClientConfig, PeerError> {
    let expected_host_id = super::identity::validate_host_id(expected_host_id)?;
    let expected_cert_fp = normalize_sha256_hex(expected_cert_fp)?;
    let provider = ring_crypto_provider();
    let verifier = Arc::new(PinnedFingerprintServerCertVerifier::new(
        expected_host_id,
        expected_cert_fp,
        Arc::clone(&provider),
    ));
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| {
            PeerError::Crypto(format!("failed to set TLS 1.3 on pair client config: {err}"))
        })?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.cert_der()], identity.private_key_der())
        .map_err(|err| {
            PeerError::Crypto(format!("failed to load pair client cert/key: {err}"))
        })?;

    config.resumption = Resumption::disabled();
    config.enable_early_data = false;
    config.alpn_protocols = vec![PAIR_ALPN_PROTOCOL.to_vec()];
    Ok(config)
}

/// Builds a hardened TLS 1.3-only mTLS [`ServerConfig`] with pinned client fingerprint checking,
/// disabled session resumption, and disabled 0-RTT early data.
pub fn build_mtls_server_config(
    identity: &HostIdentity,
    trust_store: Arc<dyn PeerTrustStore>,
) -> Result<ServerConfig, PeerError> {
    let provider = ring_crypto_provider();
    let verifier = Arc::new(PinnedClientCertVerifier::new(
        trust_store,
        Arc::clone(&provider),
    ));
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| PeerError::Crypto(format!("failed to set TLS 1.3 on server config: {err}")))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert_der()], identity.private_key_der())
        .map_err(|err| PeerError::Crypto(format!("failed to load server mTLS cert/key: {err}")))?;

    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.ticketer = Arc::new(NoTicketer);
    config.send_tls13_tickets = 0;
    config.max_early_data_size = 0;
    config.alpn_protocols = vec![PEER_ALPN_PROTOCOL.to_vec()];
    Ok(config)
}

/// Builds a hardened TLS 1.3-only mTLS [`ClientConfig`] pinned to `expected_host_id` with
/// disabled session resumption (`Resumption::disabled()`) and disabled 0-RTT early data.
pub fn build_mtls_client_config(
    identity: &HostIdentity,
    trust_store: Arc<dyn PeerTrustStore>,
    expected_host_id: &str,
) -> Result<ClientConfig, PeerError> {
    let provider = ring_crypto_provider();
    let verifier = Arc::new(PinnedServerCertVerifier::new(
        trust_store,
        expected_host_id.trim().to_string(),
        Arc::clone(&provider),
    ));
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| PeerError::Crypto(format!("failed to set TLS 1.3 on client config: {err}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.cert_der()], identity.private_key_der())
        .map_err(|err| PeerError::Crypto(format!("failed to load client mTLS cert/key: {err}")))?;

    config.resumption = Resumption::disabled();
    config.enable_early_data = false;
    config.alpn_protocols = vec![PEER_ALPN_PROTOCOL.to_vec()];
    Ok(config)
}

/// Authenticated server-side mTLS stream over any `AsyncRead + AsyncWrite + Unpin` transport.
pub struct AuthenticatedServerStream<S> {
    inner: server::TlsStream<S>,
    peer: TrustedPeer,
}

impl<S> AuthenticatedServerStream<S> {
    pub fn peer(&self) -> &TrustedPeer {
        &self.peer
    }

    pub fn handshake_kind(&self) -> Option<HandshakeKind> {
        self.inner.get_ref().1.handshake_kind()
    }

    pub fn into_inner(self) -> server::TlsStream<S> {
        self.inner
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for AuthenticatedServerStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for AuthenticatedServerStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Authenticated client-side mTLS stream over any `AsyncRead + AsyncWrite + Unpin` transport.
pub struct AuthenticatedClientStream<S> {
    inner: client::TlsStream<S>,
    peer: TrustedPeer,
}

impl<S> AuthenticatedClientStream<S> {
    pub fn peer(&self) -> &TrustedPeer {
        &self.peer
    }

    pub fn handshake_kind(&self) -> Option<HandshakeKind> {
        self.inner.get_ref().1.handshake_kind()
    }

    pub fn into_inner(self) -> client::TlsStream<S> {
        self.inner
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for AuthenticatedClientStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for AuthenticatedClientStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Result of ALPN-routed TLS server acceptance (`WO-130`).
pub enum AcceptedPeerStream<S> {
    /// Authenticated everyday `workbench-peer/1` mTLS stream.
    PeerRpc(AuthenticatedServerStream<S>),
    /// First-time `sb-pair/1` remote enrollment stream with cryptographically verified client cert.
    PairEnrollment {
        stream: server::TlsStream<S>,
        peer_host_id: String,
        peer_cert_fp: String,
    },
}

/// Reusable server-side mTLS acceptor (supports both Tailscale TCP and Relay WSS byte streams).
#[derive(Clone)]
pub struct PeerMtlsAcceptor {
    config: Arc<ServerConfig>,
    pair_config: Arc<ServerConfig>,
    acceptor: TlsAcceptor,
    trust_store: Arc<dyn PeerTrustStore>,
}

impl PeerMtlsAcceptor {
    pub fn new(
        identity: &HostIdentity,
        trust_store: Arc<dyn PeerTrustStore>,
    ) -> Result<Self, PeerError> {
        let config = Arc::new(build_mtls_server_config(identity, Arc::clone(&trust_store))?);
        let pair_config = Arc::new(build_pair_enrollment_server_config(identity)?);
        let acceptor = TlsAcceptor::from(Arc::clone(&config));
        Ok(Self {
            config,
            pair_config,
            acceptor,
            trust_store,
        })
    }

    pub fn server_config(&self) -> &ServerConfig {
        &self.config
    }

    pub fn pair_server_config(&self) -> &ServerConfig {
        &self.pair_config
    }

    /// Performs a TLS 1.3 mTLS server handshake over any generic async byte stream `S`.
    pub async fn accept<S>(&self, stream: S) -> Result<AuthenticatedServerStream<S>, PeerError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let tls = self
            .acceptor
            .accept(stream)
            .await
            .map_err(|err| PeerError::TrustRejected(format!("mTLS server handshake failed: {err}")))?;

        let cert = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
            .ok_or_else(|| {
                PeerError::TrustRejected("client presented no certificate during mTLS".into())
            })?;
        let fp = sha256_hex(cert.as_ref());
        let peer = self
            .trust_store
            .lookup_active_peer_by_fingerprint(&fp)
            .ok_or_else(|| {
                PeerError::TrustRejected(format!(
                    "client certificate fingerprint {fp} is not an active paired peer"
                ))
            })?;

        Ok(AuthenticatedServerStream { inner: tls, peer })
    }

    /// Reads the TLS `ClientHello` via [`LazyConfigAcceptor`] and strictly routes by ALPN:
    /// - `workbench-peer/1` -> everyday mTLS (`PeerTrustStore` enforced; never falls back to pairing)
    /// - `sb-pair/1` -> first-time enrollment ONLY when `allow_pair_enrollment()` returns `true`
    /// - any other or missing ALPN -> immediately rejected and closed.
    pub async fn accept_alpn<S, F, Fut>(
        &self,
        stream: S,
        allow_pair_enrollment: F,
    ) -> Result<AcceptedPeerStream<S>, PeerError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
        F: FnOnce() -> Fut,
        Fut: Future<Output = bool>,
    {
        let start = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream)
            .await
            .map_err(|err| {
                PeerError::TrustRejected(format!("TLS ClientHello inspection failed: {err}"))
            })?;

        let (has_peer_alpn, has_pair_alpn) = {
            let ch = start.client_hello();
            let mut peer = false;
            let mut pair = false;
            if let Some(alpns) = ch.alpn() {
                for proto in alpns {
                    if proto == PEER_ALPN_PROTOCOL {
                        peer = true;
                    } else if proto == PAIR_ALPN_PROTOCOL {
                        pair = true;
                    }
                }
            }
            (peer, pair)
        };

        if has_peer_alpn {
            let tls = start
                .into_stream(Arc::clone(&self.config))
                .await
                .map_err(|err| {
                    PeerError::TrustRejected(format!("mTLS server handshake failed: {err}"))
                })?;

            let cert = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .ok_or_else(|| {
                    PeerError::TrustRejected("client presented no certificate during mTLS".into())
                })?;
            let fp = sha256_hex(cert.as_ref());
            let peer = self
                .trust_store
                .lookup_active_peer_by_fingerprint(&fp)
                .ok_or_else(|| {
                    PeerError::TrustRejected(format!(
                        "client certificate fingerprint {fp} is not an active paired peer"
                    ))
                })?;

            return Ok(AcceptedPeerStream::PeerRpc(AuthenticatedServerStream {
                inner: tls,
                peer,
            }));
        }

        if has_pair_alpn {
            if !allow_pair_enrollment().await {
                return Err(PeerError::TrustRejected(
                    "sb-pair/1 rejected: no active pairing invite available".into(),
                ));
            }
            let tls = start
                .into_stream(Arc::clone(&self.pair_config))
                .await
                .map_err(|err| {
                    PeerError::TrustRejected(format!(
                        "sb-pair/1 enrollment handshake failed: {err}"
                    ))
                })?;

            let cert = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .ok_or_else(|| {
                    PeerError::TrustRejected(
                        "client presented no certificate during sb-pair/1 enrollment".into(),
                    )
                })?;
            let (peer_host_id, peer_cert_fp) = derive_peer_identity_from_cert_der(cert)?;
            return Ok(AcceptedPeerStream::PairEnrollment {
                stream: tls,
                peer_host_id,
                peer_cert_fp,
            });
        }

        Err(PeerError::TrustRejected(
            "TLS connection rejected: missing or unsupported ALPN protocol".into(),
        ))
    }
}

/// Reusable client-side mTLS connector (supports both Tailscale TCP and Relay WSS byte streams).
#[derive(Clone)]
pub struct PeerMtlsConnector {
    identity: HostIdentity,
    trust_store: Arc<dyn PeerTrustStore>,
}

impl PeerMtlsConnector {
    pub fn new(identity: HostIdentity, trust_store: Arc<dyn PeerTrustStore>) -> Self {
        Self {
            identity,
            trust_store,
        }
    }

    pub fn build_client_config_for(&self, expected_host_id: &str) -> Result<ClientConfig, PeerError> {
        build_mtls_client_config(&self.identity, Arc::clone(&self.trust_store), expected_host_id)
    }

    /// Performs a TLS 1.3 mTLS client handshake pinned to `expected_host_id` over any stream `S`.
    pub async fn connect<S>(
        &self,
        expected_host_id: &str,
        stream: S,
    ) -> Result<AuthenticatedClientStream<S>, PeerError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let config = Arc::new(self.build_client_config_for(expected_host_id)?);
        let connector = TlsConnector::from(config);
        let server_name = peer_server_name(expected_host_id)?;

        let tls = connector.connect(server_name, stream).await.map_err(|err| {
            let is_tls_error = err
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<TlsError>())
                .is_some();
            if is_tls_error {
                PeerError::TrustRejected(format!("mTLS client handshake failed: {err}"))
            } else {
                PeerError::Io(format!("mTLS client transport failed during handshake: {err}"))
            }
        })?;

        let peer = self
            .trust_store
            .lookup_active_peer_by_host_id(expected_host_id)
            .ok_or_else(|| {
                PeerError::TrustRejected(format!(
                    "expected server '{expected_host_id}' is not an active paired peer"
                ))
            })?;

        Ok(AuthenticatedClientStream { inner: tls, peer })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::tailnet::bind_peer_tcp_listener;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    fn pair_in_memory(
        id_a: &HostIdentity,
        trust_a: &LivePeerTrustStore,
        id_b: &HostIdentity,
        trust_b: &LivePeerTrustStore,
    ) {
        trust_a
            .upsert_active_peer(TrustedPeer {
                host_id: id_b.host_id().to_string(),
                display_name: "Host B".into(),
                cert_sha256: id_b.cert_sha256().to_string(),
            })
            .unwrap();
        trust_b
            .upsert_active_peer(TrustedPeer {
                host_id: id_a.host_id().to_string(),
                display_name: "Host A".into(),
                cert_sha256: id_a.cert_sha256().to_string(),
            })
            .unwrap();
    }

    #[tokio::test]
    async fn mtls_loopback_handshake_succeeds_and_disables_resumption_and_zero_rtt() {
        let host_a = HostIdentity::generate_ephemeral().unwrap();
        let host_b = HostIdentity::generate_ephemeral().unwrap();
        let trust_a = LivePeerTrustStore::new();
        let trust_b = LivePeerTrustStore::new();
        pair_in_memory(&host_a, &trust_a, &host_b, &trust_b);

        let acceptor = PeerMtlsAcceptor::new(&host_b, Arc::new(trust_b.clone())).unwrap();
        let connector = PeerMtlsConnector::new(host_a.clone(), Arc::new(trust_a.clone()));

        // Verify explicit TLS hardening invariants on both configs.
        assert_eq!(acceptor.server_config().send_tls13_tickets, 0);
        assert_eq!(acceptor.server_config().max_early_data_size, 0);
        assert!(!acceptor.server_config().ticketer.enabled());

        let client_cfg = connector.build_client_config_for(host_b.host_id()).unwrap();
        assert!(!client_cfg.enable_early_data);
        // Verify Resumption::disabled() produces no stored sessions across reconnects below.

        let mut listener = bind_peer_tcp_listener(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            true,
        )
        .await
        .expect("bind loopback listener for test");
        let addr = listener.local_addr().unwrap();

        // Even if a peer client enables an in-memory resumption cache + early data, the server
        // MUST NEVER issue tickets or resume a session (`HandshakeKind::Full` on every reconnect).
        let mut eager_client_cfg = build_mtls_client_config(
            &host_a,
            Arc::new(trust_a.clone()),
            host_b.host_id(),
        )
        .unwrap();
        eager_client_cfg.resumption = Resumption::in_memory_sessions(16);
        eager_client_cfg.enable_early_data = true;
        let eager_connector = TlsConnector::from(Arc::new(eager_client_cfg));

        for round in 0..2 {
            let acceptor_clone = acceptor.clone();
            let host_b_id = host_b.host_id().to_string();
            let host_a_id = host_a.host_id().to_string();

            let server_task = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut stream = acceptor_clone.accept(tcp).await.expect("mTLS accept");
                assert_eq!(stream.peer().host_id, host_a_id);
                assert_eq!(stream.handshake_kind(), Some(HandshakeKind::Full));
                let mut buf = [0u8; 32];
                let n = stream.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"ping-mtls");
                stream.write_all(b"pong-mtls").await.unwrap();
                stream.flush().await.unwrap();
                (listener, stream.handshake_kind())
            });

            let tcp = TcpStream::connect(addr).await.unwrap();
            if round == 0 {
                let mut client_stream = connector
                    .connect(&host_b_id, tcp)
                    .await
                    .expect("mTLS connect round 0");
                assert_eq!(client_stream.peer().host_id, host_b_id);
                assert_eq!(client_stream.handshake_kind(), Some(HandshakeKind::Full));
                client_stream.write_all(b"ping-mtls").await.unwrap();
                client_stream.flush().await.unwrap();
                let mut reply = [0u8; 32];
                let n = client_stream.read(&mut reply).await.unwrap();
                assert_eq!(&reply[..n], b"pong-mtls");
            } else {
                // Attempt reconnect with resumption-enabled client; server must still force Full handshake.
                let mut client_stream = eager_connector
                    .connect(peer_server_name(&host_b_id).unwrap(), tcp)
                    .await
                    .expect("mTLS connect round 1");
                assert_eq!(
                    client_stream.get_ref().1.handshake_kind(),
                    Some(HandshakeKind::Full),
                    "server must never allow TLS session resumption or 0-RTT"
                );
                assert!(!client_stream.get_ref().1.is_early_data_accepted());
                client_stream.write_all(b"ping-mtls").await.unwrap();
                client_stream.flush().await.unwrap();
                let mut reply = [0u8; 32];
                let n = client_stream.read(&mut reply).await.unwrap();
                assert_eq!(&reply[..n], b"pong-mtls");
            }

            let (returned_listener, server_kind) = server_task.await.unwrap();
            assert_eq!(server_kind, Some(HandshakeKind::Full));
            listener = returned_listener;
        }
    }

    #[tokio::test]
    async fn mtls_rejects_unpaired_tampered_fingerprint_expired_and_revoked_peers() {
        let host_a = HostIdentity::generate_ephemeral().unwrap();
        let host_b = HostIdentity::generate_ephemeral().unwrap();
        let host_unpaired = HostIdentity::generate_ephemeral().unwrap();
        let host_expired =
            HostIdentity::generate_with_validity((2020, 1, 1), (2021, 1, 1)).unwrap();

        let trust_a = LivePeerTrustStore::new();
        let trust_b = LivePeerTrustStore::new();
        pair_in_memory(&host_a, &trust_a, &host_b, &trust_b);

        let acceptor_b = PeerMtlsAcceptor::new(&host_b, Arc::new(trust_b.clone())).unwrap();
        let listener = bind_peer_tcp_listener(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            true,
        )
        .await
        .unwrap();
        let addr = listener.local_addr().unwrap();

        // 1. Unpaired client is rejected by server.
        let trust_unpaired = LivePeerTrustStore::new();
        trust_unpaired
            .upsert_active_peer(TrustedPeer {
                host_id: host_b.host_id().to_string(),
                display_name: "Host B".into(),
                cert_sha256: host_b.cert_sha256().to_string(),
            })
            .unwrap();
        let unpaired_connector =
            PeerMtlsConnector::new(host_unpaired, Arc::new(trust_unpaired));
        let (srv_res, cli_res) = tokio::join!(
            async {
                let (tcp, _) = listener.accept().await.unwrap();
                acceptor_b.accept(tcp).await
            },
            async {
                let tcp = TcpStream::connect(addr).await.unwrap();
                unpaired_connector.connect(host_b.host_id(), tcp).await
            }
        );
        assert!(srv_res.is_err(), "server must reject unpaired client cert");
        // Client either fails during handshake or upon reading TLS alert.
        if let Ok(mut stream) = cli_res {
            let mut b = [0u8; 8];
            let read_res = stream.read(&mut b).await;
            assert!(
                read_res.is_err() || matches!(read_res, Ok(0)),
                "unpaired client must not establish live application stream"
            );
        }

        // 2. Tampered pinned server fingerprint is rejected by client.
        let trust_tampered = LivePeerTrustStore::new();
        trust_tampered
            .upsert_active_peer(TrustedPeer {
                host_id: host_b.host_id().to_string(),
                display_name: "Host B".into(),
                cert_sha256: "f".repeat(64),
            })
            .unwrap();
        let tampered_connector =
            PeerMtlsConnector::new(host_a.clone(), Arc::new(trust_tampered));
        let (srv_res, cli_res) = tokio::join!(
            async {
                let (tcp, _) = listener.accept().await.unwrap();
                acceptor_b.accept(tcp).await
            },
            async {
                let tcp = TcpStream::connect(addr).await.unwrap();
                tampered_connector.connect(host_b.host_id(), tcp).await
            }
        );
        assert!(cli_res.is_err(), "client must reject mismatched server fingerprint");
        assert!(srv_res.is_err(), "server handshake must abort when client rejects cert");

        // 3. Expired certificate is rejected even if pinned in trust store.
        trust_b
            .upsert_active_peer(TrustedPeer {
                host_id: host_expired.host_id().to_string(),
                display_name: "Expired".into(),
                cert_sha256: host_expired.cert_sha256().to_string(),
            })
            .unwrap();
        let trust_for_expired = LivePeerTrustStore::new();
        trust_for_expired
            .upsert_active_peer(TrustedPeer {
                host_id: host_b.host_id().to_string(),
                display_name: "Host B".into(),
                cert_sha256: host_b.cert_sha256().to_string(),
            })
            .unwrap();
        let expired_connector =
            PeerMtlsConnector::new(host_expired, Arc::new(trust_for_expired));
        let (srv_res, _cli_res) = tokio::join!(
            async {
                let (tcp, _) = listener.accept().await.unwrap();
                acceptor_b.accept(tcp).await
            },
            async {
                let tcp = TcpStream::connect(addr).await.unwrap();
                expired_connector.connect(host_b.host_id(), tcp).await
            }
        );
        assert!(srv_res.is_err(), "server must reject expired client cert");

        // 4. Live revocation immediately rejects previously paired host A on new connection.
        assert!(trust_b.revoke_host(host_a.host_id()));
        let connector_a = PeerMtlsConnector::new(host_a, Arc::new(trust_a));
        let (srv_res, _cli_res) = tokio::join!(
            async {
                let (tcp, _) = listener.accept().await.unwrap();
                acceptor_b.accept(tcp).await
            },
            async {
                let tcp = TcpStream::connect(addr).await.unwrap();
                connector_a.connect(host_b.host_id(), tcp).await
            }
        );
        assert!(
            srv_res.is_err(),
            "revoking host A in live trust store must immediately reject new mTLS connections"
        );
    }
}
