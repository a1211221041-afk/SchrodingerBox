use std::fs;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

use crate::error::RelayError;

/// Loads a `rustls::ServerConfig` (ring provider) from PEM certificate chain and private key files.
pub fn load_server_config_from_pem_files(
    cert_path: &Path,
    key_path: &Path,
) -> Result<Arc<ServerConfig>, RelayError> {
    let cert_pem = fs::read(cert_path).map_err(|err| {
        RelayError::Tls(format!(
            "failed to read TLS certificate '{}': {err}",
            cert_path.display()
        ))
    })?;
    let key_pem = fs::read(key_path).map_err(|err| {
        RelayError::Tls(format!(
            "failed to read TLS private key '{}': {err}",
            key_path.display()
        ))
    })?;
    load_server_config_from_pem_bytes(&cert_pem, &key_pem)
}

/// Builds a `rustls::ServerConfig` (ring provider) from PEM-encoded certificate chain and key bytes.
pub fn load_server_config_from_pem_bytes(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<ServerConfig>, RelayError> {
    let mut cert_reader = BufReader::new(cert_pem);
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| RelayError::Tls(format!("failed to parse PEM certificate chain: {err}")))?;
    if certs.is_empty() {
        return Err(RelayError::Tls(
            "TLS certificate PEM contains no CERTIFICATE blocks".into(),
        ));
    }

    let mut key_reader = BufReader::new(key_pem);
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|err| RelayError::Tls(format!("failed to parse PEM private key: {err}")))?
        .ok_or_else(|| RelayError::Tls("TLS private key PEM contains no private key".into()))?;

    build_server_config_from_der(certs, key)
}

#[allow(deprecated)]
fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Builds a `rustls::ServerConfig` directly from DER certificate chain and private key.
pub fn build_server_config_from_der(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<ServerConfig>, RelayError> {
    let provider = ring_crypto_provider();
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| RelayError::Tls(format!("failed to configure TLS protocol versions: {err}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|err| RelayError::Tls(format!("invalid TLS server cert/key pair: {err}")))?;
    Ok(Arc::new(config))
}

/// Builds a `rustls::ClientConfig` trusting a single pinned root/self-signed DER certificate
/// (useful for self-signed WSS deployment and integration tests).
pub fn build_client_config_with_root_cert(
    cert_der: CertificateDer<'static>,
) -> Result<Arc<ClientConfig>, RelayError> {
    let mut roots = RootCertStore::empty();
    roots
        .add(cert_der)
        .map_err(|err| RelayError::Tls(format!("failed to add root certificate: {err}")))?;
    let provider = ring_crypto_provider();
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| RelayError::Tls(format!("failed to configure client TLS versions: {err}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}
