//! Local Ed25519 host identity, self-signed X.509 certificate, DER SHA-256 fingerprint,
//! and restricted-permission persistence (`M6-01`).

use std::fmt;
use std::fs;
use std::path::Path;

use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
    PKCS_ED25519, date_time_ymd,
};
use ring::digest::{SHA256, digest};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};

use super::PeerError;

/// File storing the PKCS#8 Ed25519 private key in DER/PEM form (restricted to current user SID).
pub const PEER_KEY_FILE_NAME: &str = "host_key.pkcs8.pem";
/// File storing the self-signed X.509 host certificate in PEM form.
pub const PEER_CERT_FILE_NAME: &str = "host_cert.pem";
/// File storing non-secret identity metadata (`host_id`, `cert_sha256`).
pub const PEER_META_FILE_NAME: &str = "host_identity.json";

/// Public summary of the local host's cryptographic identity (safe to expose to UI & snapshots).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentitySummary {
    pub host_id: String,
    pub cert_sha256: String,
    pub dns_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedIdentityMeta {
    host_id: String,
    cert_sha256: String,
}

/// Local host's Ed25519 private key + self-signed X.509 certificate + pinned DER SHA-256 fingerprint.
#[derive(Clone)]
pub struct HostIdentity {
    host_id: String,
    cert_der: Vec<u8>,
    cert_pem: String,
    key_pkcs8_der: Vec<u8>,
    key_pkcs8_pem: String,
    cert_sha256: String,
}

impl fmt::Debug for HostIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostIdentity")
            .field("host_id", &self.host_id)
            .field("cert_sha256", &self.cert_sha256)
            .field("key_pkcs8_der", &"[redacted]")
            .finish()
    }
}

/// Computes lowercase hexadecimal SHA-256 over `bytes` using `ring`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    encode_lower_hex(sum.as_ref())
}

/// Encodes arbitrary bytes as lowercase hexadecimal.
pub(crate) fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Validates and normalizes a 64-character hexadecimal SHA-256 fingerprint to lowercase.
pub fn normalize_sha256_hex(raw: &str) -> Result<String, PeerError> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PeerError::InvalidInput(format!(
            "cert_sha256 must be 64 hexadecimal characters, got length {}",
            trimmed.len()
        )));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Deterministic RFC-1123 DNS SAN derived from `host_id` for mTLS SNI/subject matching.
pub fn peer_dns_name(host_id: &str) -> String {
    format!("{}.peer.workbench.local", host_id.trim().to_ascii_lowercase())
}

/// Validates that `host_id` is a safe lowercase DNS-label-compatible host identifier.
pub(crate) fn validate_host_id(host_id: &str) -> Result<String, PeerError> {
    let trimmed = host_id.trim();
    if trimmed.is_empty() || trimmed.len() > 63 {
        return Err(PeerError::InvalidInput(
            "host_id must be between 1 and 63 characters".into(),
        ));
    }
    if trimmed.starts_with('-')
        || trimmed.ends_with('-')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(PeerError::InvalidInput(format!(
            "host_id '{trimmed}' must contain only lowercase ASCII letters, digits, or hyphens"
        )));
    }
    Ok(trimmed.to_string())
}

impl HostIdentity {
    /// Generates a brand-new ephemeral Ed25519 host identity in memory (does not touch disk).
    pub fn generate_ephemeral() -> Result<Self, PeerError> {
        let key_pair = KeyPair::generate_for(&PKCS_ED25519)
            .map_err(|err| PeerError::Crypto(format!("Ed25519 key generation failed: {err}")))?;
        Self::from_key_pair(key_pair)
    }

    /// Generates an Ed25519 host identity with custom validity bounds (for deterministic expiry tests).
    #[cfg(test)]
    pub(crate) fn generate_with_validity(
        not_before_ymd: (i32, u8, u8),
        not_after_ymd: (i32, u8, u8),
    ) -> Result<Self, PeerError> {
        let key_pair = KeyPair::generate_for(&PKCS_ED25519)
            .map_err(|err| PeerError::Crypto(format!("Ed25519 key generation failed: {err}")))?;
        Self::from_key_pair_with_validity(key_pair, not_before_ymd, not_after_ymd)
    }

    fn from_key_pair(key_pair: KeyPair) -> Result<Self, PeerError> {
        Self::from_key_pair_with_validity(key_pair, (2025, 1, 1), (2040, 1, 1))
    }

    fn from_key_pair_with_validity(
        key_pair: KeyPair,
        not_before_ymd: (i32, u8, u8),
        not_after_ymd: (i32, u8, u8),
    ) -> Result<Self, PeerError> {
        let pub_raw = key_pair.public_key_raw();
        let pub_hash = sha256_hex(pub_raw);
        let host_id = format!("wb-{}", &pub_hash[..16]);
        let dns_name = peer_dns_name(&host_id);

        let mut params = CertificateParams::new(vec![dns_name]).map_err(|err| {
            PeerError::Crypto(format!("failed to build X.509 certificate params: {err}"))
        })?;
        params.distinguished_name.push(DnType::CommonName, host_id.clone());
        params.is_ca = IsCa::NoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        params.not_before = date_time_ymd(not_before_ymd.0, not_before_ymd.1, not_before_ymd.2);
        params.not_after = date_time_ymd(not_after_ymd.0, not_after_ymd.1, not_after_ymd.2);

        let cert = params
            .self_signed(&key_pair)
            .map_err(|err| PeerError::Crypto(format!("self-signed X.509 generation failed: {err}")))?;
        let cert_der = cert.der().as_ref().to_vec();
        let cert_pem = cert.pem();
        let key_pkcs8_der = key_pair.serialize_der();
        let key_pkcs8_pem = key_pair.serialize_pem();
        let cert_sha256 = sha256_hex(&cert_der);

        Ok(Self {
            host_id,
            cert_der,
            cert_pem,
            key_pkcs8_der,
            key_pkcs8_pem,
            cert_sha256,
        })
    }

    /// Loads an existing persisted host identity from `dir`, or generates and persists a new one
    /// with restricted current-user permissions (Windows protected current-user SID DACL).
    pub fn load_or_generate(dir: &Path) -> Result<Self, PeerError> {
        let key_path = dir.join(PEER_KEY_FILE_NAME);
        let cert_path = dir.join(PEER_CERT_FILE_NAME);
        let meta_path = dir.join(PEER_META_FILE_NAME);

        if key_path.exists() && cert_path.exists() && meta_path.exists() {
            return Self::load_existing(&key_path, &cert_path, &meta_path);
        }

        let generated = Self::generate_ephemeral()?;
        generated.persist_to_dir(dir)?;
        Ok(generated)
    }

    fn load_existing(
        key_path: &Path,
        cert_path: &Path,
        meta_path: &Path,
    ) -> Result<Self, PeerError> {
        let key_pkcs8_pem = fs::read_to_string(key_path)?;
        let cert_pem = fs::read_to_string(cert_path)?;
        let meta_raw = fs::read_to_string(meta_path)?;
        let meta: PersistedIdentityMeta = serde_json::from_str(&meta_raw).map_err(|err| {
            PeerError::InvalidInput(format!("corrupted host_identity.json: {err}"))
        })?;

        let key_pair = KeyPair::from_pem(&key_pkcs8_pem)
            .map_err(|err| PeerError::Crypto(format!("failed to parse persisted Ed25519 key: {err}")))?;
        let key_pkcs8_der = key_pair.serialize_der();
        // Verify the private key is genuinely Ed25519 via `ring`.
        let ring_kp = Ed25519KeyPair::from_pkcs8(&key_pkcs8_der)
            .map_err(|err| PeerError::Crypto(format!("persisted key is not valid Ed25519 PKCS#8: {err}")))?;

        let derived_host_id = format!("wb-{}", &sha256_hex(ring_kp.public_key().as_ref())[..16]);
        let host_id = validate_host_id(&meta.host_id)?;
        if host_id != derived_host_id {
            return Err(PeerError::Crypto(format!(
                "persisted host_id '{host_id}' does not match Ed25519 public key '{derived_host_id}'"
            )));
        }

        let cert_der = decode_single_pem_certificate(&cert_pem)?;
        let computed_sha256 = sha256_hex(&cert_der);
        let expected_sha256 = normalize_sha256_hex(&meta.cert_sha256)?;
        if computed_sha256 != expected_sha256 {
            return Err(PeerError::Crypto(format!(
                "persisted cert_sha256 mismatch: expected {expected_sha256}, computed {computed_sha256}"
            )));
        }

        // Verify the persisted certificate parses cleanly as an X.509 DER certificate.
        let cert_ref = CertificateDer::from(cert_der.as_slice());
        webpki::EndEntityCert::try_from(&cert_ref)
            .map_err(|err| PeerError::Crypto(format!("persisted X.509 certificate is invalid: {err:?}")))?;

        Ok(Self {
            host_id,
            cert_der,
            cert_pem,
            key_pkcs8_der,
            key_pkcs8_pem,
            cert_sha256: computed_sha256,
        })
    }

    fn persist_to_dir(&self, dir: &Path) -> Result<(), PeerError> {
        fs::create_dir_all(dir)?;
        restrict_path_to_current_user(dir, true)?;

        let key_path = dir.join(PEER_KEY_FILE_NAME);
        let cert_path = dir.join(PEER_CERT_FILE_NAME);
        let meta_path = dir.join(PEER_META_FILE_NAME);

        write_restricted_secret_file(&key_path, self.key_pkcs8_pem.as_bytes())?;
        fs::write(&cert_path, self.cert_pem.as_bytes())?;

        let meta = PersistedIdentityMeta {
            host_id: self.host_id.clone(),
            cert_sha256: self.cert_sha256.clone(),
        };
        let meta_json = serde_json::to_string_pretty(&meta)
            .map_err(|err| PeerError::Io(format!("failed to serialize host identity meta: {err}")))?;
        fs::write(&meta_path, meta_json.as_bytes())?;

        Ok(())
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn cert_sha256(&self) -> &str {
        &self.cert_sha256
    }

    pub fn dns_name(&self) -> String {
        peer_dns_name(&self.host_id)
    }

    pub fn summary(&self) -> HostIdentitySummary {
        HostIdentitySummary {
            host_id: self.host_id.clone(),
            cert_sha256: self.cert_sha256.clone(),
            dns_name: self.dns_name(),
        }
    }

    pub fn cert_der(&self) -> CertificateDer<'static> {
        CertificateDer::from(self.cert_der.clone())
    }

    pub fn cert_der_bytes(&self) -> &[u8] {
        &self.cert_der
    }

    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    pub fn private_key_der(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8_der.clone()))
    }

    /// Signs a `workbench-relay` `/register` domain-separated challenge using this host's Ed25519
    /// private key (`M7-03`).
    ///
    /// Canonical message: `"workbench-relay-register-v1\n<relay_host>\n<host_id>\n<challenge_b64>"`.
    /// Returns `(public_key_b64, signature_b64)` encoded as unpadded URL-safe Base64.
    pub fn sign_relay_register_challenge(
        &self,
        relay_host: &str,
        challenge_b64: &str,
    ) -> Result<(String, String), PeerError> {
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let norm_host = relay_host.trim().trim_end_matches('.').to_ascii_lowercase();
        if norm_host.is_empty() || norm_host.len() > 253 {
            return Err(PeerError::InvalidInput(
                "relay_host must be between 1 and 253 characters".into(),
            ));
        }
        let decoded_challenge = URL_SAFE_NO_PAD
            .decode(challenge_b64.as_bytes())
            .map_err(|err| PeerError::InvalidInput(format!("invalid relay challenge base64url: {err}")))?;
        if decoded_challenge.len() != 32 {
            return Err(PeerError::InvalidInput(format!(
                "relay challenge must be 32 bytes, got {}",
                decoded_challenge.len()
            )));
        }

        let ring_kp = Ed25519KeyPair::from_pkcs8(&self.key_pkcs8_der).map_err(|err| {
            PeerError::Crypto(format!("failed to parse host Ed25519 PKCS#8 key: {err}"))
        })?;
        let canonical = format!(
            "workbench-relay-register-v1\n{norm_host}\n{}\n{challenge_b64}",
            self.host_id
        );
        let sig = ring_kp.sign(canonical.as_bytes());
        Ok((
            URL_SAFE_NO_PAD.encode(ring_kp.public_key().as_ref()),
            URL_SAFE_NO_PAD.encode(sig.as_ref()),
        ))
    }
}

fn decode_single_pem_certificate(cert_pem: &str) -> Result<Vec<u8>, PeerError> {
    use base64::Engine as _;

    let mut in_block = false;
    let mut b64 = String::new();
    for line in cert_pem.lines() {
        let trimmed = line.trim();
        if trimmed == "-----BEGIN CERTIFICATE-----" {
            in_block = true;
            continue;
        }
        if trimmed == "-----END CERTIFICATE-----" {
            if in_block && !b64.is_empty() {
                return base64::engine::general_purpose::STANDARD
                    .decode(b64.as_bytes())
                    .map_err(|err| PeerError::Crypto(format!("invalid PEM base64 in cert: {err}")));
            }
            break;
        }
        if in_block {
            b64.push_str(trimmed);
        }
    }
    Err(PeerError::Crypto(
        "PEM file does not contain a valid CERTIFICATE block".into(),
    ))
}

fn write_restricted_secret_file(path: &Path, contents: &[u8]) -> Result<(), PeerError> {
    #[cfg(windows)]
    {
        windows_acl::create_restricted_file_and_write(path, contents)
    }
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(contents)?;
        f.sync_all()?;
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    {
        fs::write(path, contents)?;
        Ok(())
    }
}

fn restrict_path_to_current_user(path: &Path, is_dir: bool) -> Result<(), PeerError> {
    #[cfg(windows)]
    {
        windows_acl::apply_current_user_only_dacl(path, is_dir)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = if is_dir { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (path, is_dir);
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) mod windows_acl {
    use std::ffi::{OsStr, OsString, c_void};
    use std::mem::size_of;
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use super::PeerError;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const SDDL_REVISION_1: u32 = 1;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    const SE_FILE_OBJECT: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;

    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CREATE_ALWAYS: u32 = 2;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *const c_void, string_sid: *mut *mut u16) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorDacl(
            p_security_descriptor: *const c_void,
            lpb_dacl_present: *mut i32,
            p_dacl: *mut *mut c_void,
            lpb_dacl_defaulted: *mut i32,
        ) -> i32;
        fn SetNamedSecurityInfoW(
            p_object_name: *const u16,
            object_type: u32,
            security_info: u32,
            psid_owner: *mut c_void,
            psid_group: *mut c_void,
            p_dacl: *mut c_void,
            p_sacl: *mut c_void,
        ) -> u32;
        #[cfg(test)]
        fn GetNamedSecurityInfoW(
            p_object_name: *const u16,
            object_type: u32,
            security_info: u32,
            ppsid_owner: *mut *mut c_void,
            ppsid_group: *mut *mut c_void,
            pp_dacl: *mut *mut c_void,
            pp_sacl: *mut *mut c_void,
            pp_security_descriptor: *mut *mut c_void,
        ) -> u32;
        #[cfg(test)]
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            security_descriptor: *const c_void,
            requested_string_sd_revision: u32,
            security_information: u32,
            string_security_descriptor: *mut *mut u16,
            string_security_descriptor_len: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn WriteFile(
            h_file: *mut c_void,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn FlushFileBuffers(h_file: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        let mut len = 0usize;
        unsafe {
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            OsString::from_wide(slice).to_string_lossy().into_owned()
        }
    }

    pub(crate) fn current_user_sid_string() -> Result<String, PeerError> {
        let mut token: *mut c_void = null_mut();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 || token.is_null() {
            let err = unsafe { GetLastError() };
            return Err(PeerError::Io(format!(
                "OpenProcessToken(TOKEN_QUERY) failed with Win32 error {err}"
            )));
        }

        let mut needed: u32 = 0;
        let _ = unsafe { GetTokenInformation(token, TOKEN_USER_CLASS, null_mut(), 0, &mut needed) };
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER || needed == 0 {
            unsafe {
                let _ = CloseHandle(token);
            }
            return Err(PeerError::Io(format!(
                "GetTokenInformation(TokenUser, size) failed with Win32 error {err}"
            )));
        }

        let mut buf = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        unsafe {
            let _ = CloseHandle(token);
        }
        if ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(PeerError::Io(format!(
                "GetTokenInformation(TokenUser) failed with Win32 error {err}"
            )));
        }

        let user = unsafe { &*(buf.as_ptr().cast::<SidAndAttributes>()) };
        let mut sid_wide: *mut u16 = null_mut();
        let ok = unsafe { ConvertSidToStringSidW(user.sid, &mut sid_wide) };
        if ok == 0 || sid_wide.is_null() {
            let err = unsafe { GetLastError() };
            return Err(PeerError::Io(format!(
                "ConvertSidToStringSidW failed with Win32 error {err}"
            )));
        }
        let sid_str = unsafe { wide_ptr_to_string(sid_wide) };
        unsafe {
            let _ = LocalFree(sid_wide.cast());
        }
        Ok(sid_str)
    }

    struct OwnedSd(*mut c_void);

    impl OwnedSd {
        fn current_user_only(is_dir: bool) -> Result<Self, PeerError> {
            let sid = current_user_sid_string()?;
            let sddl = if is_dir {
                format!("D:P(A;OICI;FA;;;{sid})")
            } else {
                format!("D:P(A;;FA;;;{sid})")
            };
            let sddl_wide = to_wide_null(OsStr::new(&sddl));
            let mut raw: *mut c_void = null_mut();
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut raw,
                    null_mut(),
                )
            };
            if ok == 0 || raw.is_null() {
                let err = unsafe { GetLastError() };
                return Err(PeerError::Io(format!(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW failed with Win32 error {err}"
                )));
            }
            Ok(Self(raw))
        }
    }

    impl Drop for OwnedSd {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = LocalFree(self.0);
                }
                self.0 = null_mut();
            }
        }
    }

    pub(crate) fn apply_current_user_only_dacl(path: &Path, is_dir: bool) -> Result<(), PeerError> {
        let sd = OwnedSd::current_user_only(is_dir)?;
        let mut dacl_present: i32 = 0;
        let mut dacl: *mut c_void = null_mut();
        let mut dacl_defaulted: i32 = 0;
        let ok = unsafe {
            GetSecurityDescriptorDacl(sd.0, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
        };
        if ok == 0 || dacl_present == 0 || dacl.is_null() {
            let err = unsafe { GetLastError() };
            return Err(PeerError::Io(format!(
                "GetSecurityDescriptorDacl failed with Win32 error {err}"
            )));
        }
        let path_wide = to_wide_null(path.as_os_str());
        let rc = unsafe {
            SetNamedSecurityInfoW(
                path_wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                dacl,
                null_mut(),
            )
        };
        if rc != 0 {
            return Err(PeerError::Io(format!(
                "SetNamedSecurityInfoW('{}') failed with Win32 error {rc}",
                path.display()
            )));
        }
        Ok(())
    }

    pub(crate) fn create_restricted_file_and_write(
        path: &Path,
        contents: &[u8],
    ) -> Result<(), PeerError> {
        let sd = OwnedSd::current_user_only(false)?;
        let sa = SecurityAttributes {
            n_length: size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: sd.0,
            b_inherit_handle: 0,
        };
        let path_wide = to_wide_null(path.as_os_str());
        let handle = unsafe {
            CreateFileW(
                path_wide.as_ptr(),
                GENERIC_WRITE,
                0,
                (&sa as *const SecurityAttributes).cast(),
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            let err = unsafe { GetLastError() };
            return Err(PeerError::Io(format!(
                "CreateFileW('{}') failed with Win32 error {err}",
                path.display()
            )));
        }

        let mut remaining = contents;
        let mut write_err: Option<PeerError> = None;
        while !remaining.is_empty() {
            let mut written: u32 = 0;
            let chunk = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
            let ok = unsafe {
                WriteFile(
                    handle,
                    remaining.as_ptr().cast(),
                    chunk,
                    &mut written,
                    null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                write_err = Some(PeerError::Io(format!(
                    "WriteFile('{}') failed with Win32 error {err}",
                    path.display()
                )));
                break;
            }
            if written == 0 {
                write_err = Some(PeerError::Io(format!(
                    "WriteFile('{}') wrote 0 bytes",
                    path.display()
                )));
                break;
            }
            remaining = &remaining[written as usize..];
        }
        unsafe {
            let _ = FlushFileBuffers(handle);
            let _ = CloseHandle(handle);
        }
        if let Some(err) = write_err {
            return Err(err);
        }
        // Re-apply protected DACL in case the file already existed and `CREATE_ALWAYS` preserved its old ACL.
        apply_current_user_only_dacl(path, false)?;
        let _ = null::<c_void>();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn query_file_dacl_sddl(path: &Path) -> Result<String, PeerError> {
        let path_wide = to_wide_null(path.as_os_str());
        let mut sd_ptr: *mut c_void = null_mut();
        let rc = unsafe {
            GetNamedSecurityInfoW(
                path_wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd_ptr,
            )
        };
        if rc != 0 || sd_ptr.is_null() {
            return Err(PeerError::Io(format!(
                "GetNamedSecurityInfoW('{}') failed with Win32 error {rc}",
                path.display()
            )));
        }
        let mut sddl_ptr: *mut u16 = null_mut();
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd_ptr,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut sddl_ptr,
                null_mut(),
            )
        };
        unsafe {
            let _ = LocalFree(sd_ptr);
        }
        if ok == 0 || sddl_ptr.is_null() {
            let err = unsafe { GetLastError() };
            return Err(PeerError::Io(format!(
                "ConvertSecurityDescriptorToStringSecurityDescriptorW failed with Win32 error {err}"
            )));
        }
        let sddl = unsafe { wide_ptr_to_string(sddl_ptr) };
        unsafe {
            let _ = LocalFree(sddl_ptr.cast());
        }
        Ok(sddl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_identity_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "workbench-peer-id-{tag}-{}-{}",
            std::process::id(),
            crate::store::unix_epoch_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn ed25519_host_identity_persists_and_reloads_identically_with_restricted_acl() {
        let dir = temp_identity_dir("persist-reload");
        let first = HostIdentity::load_or_generate(&dir).expect("generate and persist identity");
        assert!(first.host_id().starts_with("wb-"));
        assert_eq!(first.cert_sha256().len(), 64);
        assert!(
            first
                .cert_sha256()
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_eq!(first.cert_sha256(), sha256_hex(first.cert_der_bytes()));

        #[cfg(windows)]
        {
            let sid = windows_acl::current_user_sid_string().expect("current user SID");
            let key_sddl = windows_acl::query_file_dacl_sddl(&dir.join(PEER_KEY_FILE_NAME))
                .expect("query private key DACL");
            assert!(
                key_sddl.contains(&sid),
                "private key DACL must grant access to current user SID {sid}, got {key_sddl}"
            );
            assert!(
                !key_sddl.contains(";WD)")
                    && !key_sddl.contains(";AU)")
                    && !key_sddl.contains(";BU)"),
                "private key DACL must exclude Everyone/AuthenticatedUsers/BuiltinUsers, got {key_sddl}"
            );
        }

        let reloaded = HostIdentity::load_or_generate(&dir).expect("reload persisted identity");
        assert_eq!(reloaded.host_id(), first.host_id());
        assert_eq!(reloaded.cert_sha256(), first.cert_sha256());
        assert_eq!(reloaded.cert_der_bytes(), first.cert_der_bytes());

        let _ = fs::remove_dir_all(&dir);
    }
}
