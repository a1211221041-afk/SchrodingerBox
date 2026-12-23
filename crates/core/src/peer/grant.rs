//! Per-peer fine-grained authorization model, `PeerContext`, and `sbpair2:` permissioned
//! pairing code codec (`WO-119A-1` / `WO-130`).
//!
//! Security invariants:
//! - Default-deny: a paired peer without an active [`PeerPermissionGrant`] is denied all
//!   business RPCs.
//! - [`PeerContext`] is constructed exclusively by the server from an authenticated mTLS stream
//!   (`stream.peer()`) and deliberately does NOT implement `Deserialize`.
//! - `sbpair2:` codes carry a 32-byte CSPRNG secret (redacted from `Debug` output) and a
//!   non-leaking count/tag summary + deterministic `grant_digest`; local filesystem paths are
//!   never encoded into pairing codes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::identity::{encode_lower_hex, normalize_sha256_hex, sha256_hex, validate_host_id};
use super::pairing::sanitize_relay_url;
use super::policy::validate_opaque_remote_id;
use super::PeerError;
use crate::model::HarnessKind;

/// String prefix identifying version-2 permissioned out-of-band SchrodingerBox pairing codes.
pub const PAIRING_V2_PREFIX: &str = "sbpair2:";
/// Legacy version-2 pairing code prefix accepted for backward-compatible decoding.
pub const LEGACY_PAIRING_V2_PREFIX: &str = "wbpair2:";
/// Wire schema version embedded inside [`PairingV2Payload`].
pub const PAIRING_V2_VERSION: u8 = 2;
/// Maximum allowed length of an `sbpair2:` pairing code string before decoding (16 KiB).
const MAX_PAIRING_V2_CODE_LEN: usize = 16 * 1024;
/// Maximum allowed model identifier length inside a grant draft.
const MAX_MODEL_ID_LEN: usize = 256;

/// Enumerated fine-grained capability bit checked by `authorize_peer_request`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerCapabilityKind {
    ListThreads,
    ReadThread,
    CreateThread,
    Send,
    Steer,
    Stop,
    ChangeConfig,
    ResolveApproval,
    AnswerQuestion,
    ReadFiles,
    ReadDiff,
    Upload,
    ReadAttachment,
    ReadToolOutput,
    ViewUsage,
    Delegate,
    Watch,
}

impl PeerCapabilityKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::ListThreads => "allow_list_threads",
            Self::ReadThread => "allow_read_thread",
            Self::CreateThread => "allow_create_thread",
            Self::Send => "allow_send",
            Self::Steer => "allow_steer",
            Self::Stop => "allow_stop",
            Self::ChangeConfig => "allow_change_config",
            Self::ResolveApproval => "allow_resolve_approval",
            Self::AnswerQuestion => "allow_answer_question",
            Self::ReadFiles => "allow_read_files",
            Self::ReadDiff => "allow_read_diff",
            Self::Upload => "allow_upload",
            Self::ReadAttachment => "allow_read_attachment",
            Self::ReadToolOutput => "allow_read_tool_output",
            Self::ViewUsage => "allow_view_usage",
            Self::Delegate => "allow_delegate",
            Self::Watch => "allow_watch",
        }
    }
}

/// Fine-grained boolean capability set granted to an inbound remote peer.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerCapabilities {
    pub allow_list_threads: bool,
    pub allow_read_thread: bool,
    pub allow_create_thread: bool,
    pub allow_send: bool,
    pub allow_steer: bool,
    pub allow_stop: bool,
    pub allow_change_config: bool,
    pub allow_resolve_approval: bool,
    pub allow_answer_question: bool,
    pub allow_read_files: bool,
    pub allow_read_diff: bool,
    pub allow_upload: bool,
    pub allow_read_attachment: bool,
    pub allow_read_tool_output: bool,
    pub allow_view_usage: bool,
    pub allow_delegate: bool,
    pub allow_watch: bool,
}

impl PeerCapabilities {
    /// Zero capabilities (strict default-deny).
    pub const fn none() -> Self {
        Self {
            allow_list_threads: false,
            allow_read_thread: false,
            allow_create_thread: false,
            allow_send: false,
            allow_steer: false,
            allow_stop: false,
            allow_change_config: false,
            allow_resolve_approval: false,
            allow_answer_question: false,
            allow_read_files: false,
            allow_read_diff: false,
            allow_upload: false,
            allow_read_attachment: false,
            allow_read_tool_output: false,
            allow_view_usage: false,
            allow_delegate: false,
            allow_watch: false,
        }
    }

    /// Default safe read-only preset: allows browsing threads, files, diffs, attachments, tool
    /// output, and session usage, while denying execution, config changes, uploads, and approvals.
    pub const fn read_only() -> Self {
        Self {
            allow_list_threads: true,
            allow_read_thread: true,
            allow_create_thread: false,
            allow_send: false,
            allow_steer: false,
            allow_stop: false,
            allow_change_config: false,
            allow_resolve_approval: false,
            allow_answer_question: false,
            allow_read_files: true,
            allow_read_diff: true,
            allow_upload: false,
            allow_read_attachment: true,
            allow_read_tool_output: true,
            allow_view_usage: true,
            allow_delegate: false,
            allow_watch: false,
        }
    }

    /// Full capability preset strictly intended for test fixtures.
    pub const fn full_for_tests() -> Self {
        Self {
            allow_list_threads: true,
            allow_read_thread: true,
            allow_create_thread: true,
            allow_send: true,
            allow_steer: true,
            allow_stop: true,
            allow_change_config: true,
            allow_resolve_approval: true,
            allow_answer_question: true,
            allow_read_files: true,
            allow_read_diff: true,
            allow_upload: true,
            allow_read_attachment: true,
            allow_read_tool_output: true,
            allow_view_usage: true,
            allow_delegate: true,
            allow_watch: true,
        }
    }

    /// Returns `true` iff the capability bit `cap` is enabled.
    pub const fn has(&self, cap: PeerCapabilityKind) -> bool {
        match cap {
            PeerCapabilityKind::ListThreads => self.allow_list_threads,
            PeerCapabilityKind::ReadThread => self.allow_read_thread,
            PeerCapabilityKind::CreateThread => self.allow_create_thread,
            PeerCapabilityKind::Send => self.allow_send,
            PeerCapabilityKind::Steer => self.allow_steer,
            PeerCapabilityKind::Stop => self.allow_stop,
            PeerCapabilityKind::ChangeConfig => self.allow_change_config,
            PeerCapabilityKind::ResolveApproval => self.allow_resolve_approval,
            PeerCapabilityKind::AnswerQuestion => self.allow_answer_question,
            PeerCapabilityKind::ReadFiles => self.allow_read_files,
            PeerCapabilityKind::ReadDiff => self.allow_read_diff,
            PeerCapabilityKind::Upload => self.allow_upload,
            PeerCapabilityKind::ReadAttachment => self.allow_read_attachment,
            PeerCapabilityKind::ReadToolOutput => self.allow_read_tool_output,
            PeerCapabilityKind::ViewUsage => self.allow_view_usage,
            PeerCapabilityKind::Delegate => self.allow_delegate,
            PeerCapabilityKind::Watch => self.allow_watch,
        }
    }

    /// Coarse non-leaking summary tags embedded inside a `wbpair2:` invitation summary.
    pub fn summary_tags(&self) -> Vec<String> {
        let mut tags = Vec::new();
        if self.allow_list_threads
            || self.allow_read_thread
            || self.allow_read_files
            || self.allow_read_diff
            || self.allow_read_attachment
            || self.allow_read_tool_output
            || self.allow_view_usage
        {
            tags.push("browse".to_string());
        }
        if self.allow_create_thread
            || self.allow_send
            || self.allow_steer
            || self.allow_stop
            || self.allow_change_config
            || self.allow_upload
            || self.allow_delegate
            || self.allow_watch
        {
            tags.push("execute".to_string());
        }
        if self.allow_resolve_approval || self.allow_answer_question {
            tags.push("approve".to_string());
        }
        tags
    }
}

/// Mutable draft submitted when generating a permissioned pairing code or editing an existing grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerGrantDraft {
    pub allowed_workspace_ids: Vec<String>,
    pub allowed_harnesses: Vec<HarnessKind>,
    pub allowed_models: BTreeMap<HarnessKind, Vec<String>>,
    pub capabilities: PeerCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

impl PeerGrantDraft {
    /// Returns a canonically sorted, trimmed, deduplicated copy of this draft.
    pub fn normalized(&self) -> Self {
        let workspaces: BTreeSet<String> = self
            .allowed_workspace_ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let harnesses: BTreeSet<HarnessKind> = self.allowed_harnesses.iter().copied().collect();
        let mut models = BTreeMap::new();
        for (harness, list) in &self.allowed_models {
            let set: BTreeSet<String> = list
                .iter()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
            models.insert(*harness, set.into_iter().collect());
        }
        Self {
            allowed_workspace_ids: workspaces.into_iter().collect(),
            allowed_harnesses: harnesses.into_iter().collect(),
            allowed_models: models,
            capabilities: self.capabilities.clone(),
            expires_at_ms: self.expires_at_ms,
        }
    }

    /// Computes a deterministic SHA-256 hex digest over the canonicalized grant scope.
    pub fn digest_hex(&self) -> String {
        let norm = self.normalized();
        let harnesses_codes: Vec<&'static str> =
            norm.allowed_harnesses.iter().map(|h| h.code()).collect();
        let mut models_by_code: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
        for (h, ms) in &norm.allowed_models {
            models_by_code.insert(h.code(), ms.clone());
        }
        let canonical = json!({
            "version": 1,
            "allowed_workspace_ids": norm.allowed_workspace_ids,
            "allowed_harnesses": harnesses_codes,
            "allowed_models": models_by_code,
            "capabilities": norm.capabilities,
            "expires_at_ms": norm.expires_at_ms,
        })
        .to_string();
        sha256_hex(canonical.as_bytes())
    }
}

/// Validates and canonicalizes a [`PeerGrantDraft`].
///
/// Enforces:
/// - At least one valid opaque `shared_workspace_id` in `allowed_workspace_ids`.
/// - At least one harness in `allowed_harnesses`.
/// - Every allowed harness has at least one non-empty model ID in `allowed_models`, and no
///   disallowed harness appears in `allowed_models`.
/// - `expires_at_ms`, when present, is strictly positive.
pub fn validate_grant_draft(draft: &PeerGrantDraft) -> Result<PeerGrantDraft, PeerError> {
    if let Some(exp) = draft.expires_at_ms
        && exp <= 0
    {
        return Err(PeerError::InvalidInput(
            "grant expires_at_ms must be positive".into(),
        ));
    }

    let mut clean_workspaces = BTreeSet::new();
    for raw_ws in &draft.allowed_workspace_ids {
        let validated = validate_opaque_remote_id("shared_workspace_id", raw_ws)
            .map_err(|rej| PeerError::InvalidInput(rej.reason))?;
        clean_workspaces.insert(validated);
    }
    if clean_workspaces.is_empty() {
        return Err(PeerError::InvalidInput(
            "grant draft must include at least one shared_workspace_id".into(),
        ));
    }

    let clean_harnesses: BTreeSet<HarnessKind> = draft.allowed_harnesses.iter().copied().collect();
    if clean_harnesses.is_empty() {
        return Err(PeerError::InvalidInput(
            "grant draft must include at least one allowed harness".into(),
        ));
    }

    for harness in draft.allowed_models.keys() {
        if !clean_harnesses.contains(harness) {
            return Err(PeerError::InvalidInput(format!(
                "allowed_models specifies harness '{}' which is not in allowed_harnesses",
                harness.code()
            )));
        }
    }

    let mut clean_models: BTreeMap<HarnessKind, Vec<String>> = BTreeMap::new();
    for harness in &clean_harnesses {
        let Some(raw_models) = draft.allowed_models.get(harness) else {
            return Err(PeerError::InvalidInput(format!(
                "allowed_models must specify at least one model for harness '{}'",
                harness.code()
            )));
        };
        let mut model_set = BTreeSet::new();
        for raw_m in raw_models {
            let trimmed = raw_m.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() > MAX_MODEL_ID_LEN
                || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Err(PeerError::InvalidInput(format!(
                    "invalid model_id for harness '{}'",
                    harness.code()
                )));
            }
            model_set.insert(trimmed.to_string());
        }
        if model_set.is_empty() {
            return Err(PeerError::InvalidInput(format!(
                "allowed_models must contain at least one non-empty model for harness '{}'",
                harness.code()
            )));
        }
        clean_models.insert(*harness, model_set.into_iter().collect());
    }

    Ok(PeerGrantDraft {
        allowed_workspace_ids: clean_workspaces.into_iter().collect(),
        allowed_harnesses: clean_harnesses.into_iter().collect(),
        allowed_models: clean_models,
        capabilities: draft.capabilities.clone(),
        expires_at_ms: draft.expires_at_ms,
    })
}

/// Complete merged projection of a persisted peer authorization grant (`peer_grants` +
/// `peer_grant_workspaces`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPermissionGrant {
    pub peer_id: String,
    pub grant_id: String,
    pub bound_fp: String,
    pub version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_invite_id: Option<String>,
    pub allowed_workspace_ids: Vec<String>,
    pub allowed_harnesses: Vec<HarnessKind>,
    pub allowed_models: BTreeMap<HarnessKind, Vec<String>>,
    pub capabilities: PeerCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

impl PeerPermissionGrant {
    /// Returns `true` iff this grant is unrevoked, unexpired at `now_ms`, and strictly bound to
    /// `caller_fp`.
    pub fn is_active(&self, now_ms: i64, caller_fp: &str) -> bool {
        if self.revoked_at_ms.is_some() {
            return false;
        }
        if let Some(exp) = self.expires_at_ms
            && now_ms >= exp
        {
            return false;
        }
        let Ok(norm_caller_fp) = normalize_sha256_hex(caller_fp) else {
            return false;
        };
        let Ok(norm_bound_fp) = normalize_sha256_hex(&self.bound_fp) else {
            return false;
        };
        constant_time_eq_ascii(&norm_bound_fp, &norm_caller_fp)
    }

    /// Returns `true` iff `shared_workspace_id` is explicitly present in this grant's whitelist.
    pub fn allows_workspace(&self, shared_workspace_id: &str) -> bool {
        let trimmed = shared_workspace_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.allowed_workspace_ids.iter().any(|ws| ws == trimmed)
    }

    /// Returns `true` iff `harness` is allowed and `model_id` is a non-empty canonical ID present
    /// in `allowed_models[harness]`. An empty model list or missing/unlisted `model_id` is denied.
    pub fn allows_harness_and_model(&self, harness: HarnessKind, model_id: Option<&str>) -> bool {
        if !self.allowed_harnesses.contains(&harness) {
            return false;
        }
        let Some(models) = self.allowed_models.get(&harness) else {
            return false;
        };
        if models.is_empty() {
            return false;
        }
        let Some(m) = model_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        models.iter().any(|allowed| allowed == m)
    }

    /// Returns the deterministic default model for `harness` within this grant's whitelist, if
    /// `harness` is permitted and has at least one configured allowed model.
    pub fn default_model_for_harness(&self, harness: HarnessKind) -> Option<&str> {
        if !self.allowed_harnesses.contains(&harness) {
            return None;
        }
        self.allowed_models
            .get(&harness)?
            .iter()
            .map(String::as_str)
            .find(|m| !m.trim().is_empty())
    }

    /// Returns `true` iff `cap` is enabled in this grant.
    pub const fn has_capability(&self, cap: PeerCapabilityKind) -> bool {
        self.capabilities.has(cap)
    }

    /// Projects this grant's scope back into a [`PeerGrantDraft`].
    pub fn to_draft(&self) -> PeerGrantDraft {
        PeerGrantDraft {
            allowed_workspace_ids: self.allowed_workspace_ids.clone(),
            allowed_harnesses: self.allowed_harnesses.clone(),
            allowed_models: self.allowed_models.clone(),
            capabilities: self.capabilities.clone(),
            expires_at_ms: self.expires_at_ms,
        }
    }

    /// Deterministic SHA-256 hex digest matching [`PeerGrantDraft::digest_hex`].
    pub fn digest_hex(&self) -> String {
        self.to_draft().digest_hex()
    }
}

/// Server-constructed authenticated peer call context.
///
/// MUST ONLY be created internally from an authenticated mTLS stream (`stream.peer()`).
/// Deliberately does NOT implement `Deserialize` so client JSON can never forge caller identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerContext {
    pub caller_host_id: String,
    pub caller_fp: String,
    pub conn_id: u64,
}

/// Non-leaking summary embedded in a `wbpair2:` code (counts + coarse capability tags only;
/// never encodes local directory paths or workspace names).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingV2Summary {
    pub workspace_count: usize,
    pub harness_count: usize,
    pub model_count: usize,
    pub capability_tags: Vec<String>,
}

impl PairingV2Summary {
    pub fn from_draft(draft: &PeerGrantDraft) -> Self {
        let norm = draft.normalized();
        let model_count: usize = norm.allowed_models.values().map(Vec::len).sum();
        Self {
            workspace_count: norm.allowed_workspace_ids.len(),
            harness_count: norm.allowed_harnesses.len(),
            model_count,
            capability_tags: norm.capabilities.summary_tags(),
        }
    }
}

/// Wire payload encoded inside a `wbpair2:<base64url>` permissioned pairing code.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingV2Payload {
    pub version: u8,
    pub invite_id: String,
    pub secret: String,
    pub issuer_host_id: String,
    pub issuer_display_name: String,
    pub issuer_fp: String,
    pub endpoints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub expires_at_ms: i64,
    pub summary: PairingV2Summary,
    pub grant_digest: String,
}

impl fmt::Debug for PairingV2Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingV2Payload")
            .field("version", &self.version)
            .field("invite_id", &self.invite_id)
            .field("secret", &"<redacted>")
            .field("issuer_host_id", &self.issuer_host_id)
            .field("issuer_display_name", &self.issuer_display_name)
            .field("issuer_fp", &self.issuer_fp)
            .field("endpoints", &self.endpoints)
            .field("relay_url", &self.relay_url)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("summary", &self.summary)
            .field("grant_digest", &self.grant_digest)
            .finish()
    }
}

/// Generates a 32-byte OS CSPRNG pairing secret encoded as 64 lowercase hex characters.
pub fn generate_pairing_v2_secret_hex() -> Result<String, PeerError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes)
        .map_err(|_| PeerError::Crypto("OS CSPRNG failed to generate wbpair2 secret".into()))?;
    Ok(encode_lower_hex(&bytes))
}

/// Computes the SHA-256 hex digest persisted in `peer_invites.secret_hash`.
pub fn hash_pairing_secret_hex(secret: &str) -> String {
    sha256_hex(secret.trim().as_bytes())
}

/// Constant-time equality comparison for ASCII/hex strings (fingerprint & secret-hash checks).
pub fn constant_time_eq_ascii(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn sanitize_v2_endpoints(endpoints: Vec<String>) -> Result<Vec<String>, PeerError> {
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

fn validate_pairing_v2_payload(payload: &PairingV2Payload) -> Result<(), PeerError> {
    if payload.version != PAIRING_V2_VERSION {
        return Err(PeerError::InvalidInput(format!(
            "unsupported wbpair2 payload version {}",
            payload.version
        )));
    }
    validate_opaque_remote_id("invite_id", &payload.invite_id)
        .map_err(|rej| PeerError::InvalidInput(rej.reason))?;
    let secret = payload.secret.trim();
    if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PeerError::InvalidInput(
            "wbpair2 secret must be a 32-byte (64-hex-char) random token".into(),
        ));
    }
    validate_host_id(&payload.issuer_host_id)?;
    if payload.issuer_display_name.trim().is_empty() {
        return Err(PeerError::InvalidInput(
            "wbpair2 issuer_display_name must not be empty".into(),
        ));
    }
    normalize_sha256_hex(&payload.issuer_fp)?;
    normalize_sha256_hex(&payload.grant_digest)?;
    if payload.expires_at_ms <= 0 {
        return Err(PeerError::InvalidInput(
            "wbpair2 expires_at_ms must be positive".into(),
        ));
    }
    if payload.summary.workspace_count == 0
        || payload.summary.harness_count == 0
        || payload.summary.model_count == 0
    {
        return Err(PeerError::InvalidInput(
            "wbpair2 summary counts must all be positive".into(),
        ));
    }
    Ok(())
}

/// Single-shot remote enrollment request sent over `sb-pair/1` TLS 1.3 (`WO-130`).
///
/// Security invariant: deliberately omits `peer_host_id` and `peer_cert_fp`; the desktop host
/// derives both exclusively from the verified TLS 1.3 client certificate.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerInviteRedeemRequest {
    pub invite_id: String,
    pub secret_b64: String,
    pub peer_display_name: String,
}

impl fmt::Debug for PeerInviteRedeemRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerInviteRedeemRequest")
            .field("invite_id", &self.invite_id)
            .field("secret_b64", &"<redacted>")
            .field("peer_display_name", &self.peer_display_name)
            .finish()
    }
}

/// Single-shot remote enrollment response returned over `sb-pair/1` TLS 1.3 (`WO-130`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInviteRedeemResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_cert_fp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer_host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl PeerInviteRedeemResponse {
    #[allow(clippy::too_many_arguments)]
    pub fn ok(
        invite_id: String,
        peer_host_id: String,
        peer_cert_fp: String,
        grant_version: i64,
        grant_digest: String,
        issuer_host_id: String,
        issuer_name: String,
    ) -> Self {
        Self {
            ok: true,
            invite_id: Some(invite_id),
            peer_host_id: Some(peer_host_id),
            peer_cert_fp: Some(peer_cert_fp),
            grant_version: Some(grant_version),
            grant_digest: Some(grant_digest),
            issuer_host_id: Some(issuer_host_id),
            issuer_name: Some(issuer_name),
            error_code: None,
            message: None,
        }
    }

    pub fn err(error_code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            invite_id: None,
            peer_host_id: None,
            peer_cert_fp: None,
            grant_version: None,
            grant_digest: None,
            issuer_host_id: None,
            issuer_name: None,
            error_code: Some(error_code.into()),
            message: Some(message.into()),
        }
    }
}

/// Encodes a validated [`PairingV2Payload`] into an `sbpair2:<base64url>` pairing code.
pub fn encode_pairing_v2_code(payload: &PairingV2Payload) -> Result<String, PeerError> {
    let mut normalized = payload.clone();
    normalized.invite_id = normalized.invite_id.trim().to_string();
    normalized.secret = normalized.secret.trim().to_ascii_lowercase();
    normalized.issuer_host_id = validate_host_id(&normalized.issuer_host_id)?;
    normalized.issuer_display_name = normalized.issuer_display_name.trim().to_string();
    normalized.issuer_fp = normalize_sha256_hex(&normalized.issuer_fp)?;
    normalized.grant_digest = normalize_sha256_hex(&normalized.grant_digest)?;
    normalized.endpoints = sanitize_v2_endpoints(normalized.endpoints)?;
    normalized.relay_url = sanitize_relay_url(normalized.relay_url)?;
    validate_pairing_v2_payload(&normalized)?;

    let json = serde_json::to_vec(&normalized).map_err(|err| {
        PeerError::InvalidInput(format!("failed to serialize sbpair2 payload: {err}"))
    })?;
    Ok(format!(
        "{PAIRING_V2_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(json)
    ))
}

/// Decodes and structurally validates an `sbpair2:<base64url>` (or legacy `wbpair2:<base64url>`)
/// permissioned pairing code.
pub fn decode_pairing_v2_code(code: &str) -> Result<PairingV2Payload, PeerError> {
    let trimmed = code.trim();
    if trimmed.len() > MAX_PAIRING_V2_CODE_LEN {
        return Err(PeerError::InvalidInput(
            "sbpair2 pairing code exceeds maximum length".into(),
        ));
    }
    let Some(encoded) = trimmed
        .strip_prefix(PAIRING_V2_PREFIX)
        .or_else(|| trimmed.strip_prefix(LEGACY_PAIRING_V2_PREFIX))
    else {
        return Err(PeerError::InvalidInput(format!(
            "sbpair2 pairing code must start with '{PAIRING_V2_PREFIX}' or '{LEGACY_PAIRING_V2_PREFIX}'"
        )));
    };
    let json_bytes = URL_SAFE_NO_PAD.decode(encoded.as_bytes()).map_err(|err| {
        PeerError::InvalidInput(format!("invalid sbpair2 base64url payload: {err}"))
    })?;
    let mut payload: PairingV2Payload = serde_json::from_slice(&json_bytes)
        .map_err(|err| PeerError::InvalidInput(format!("invalid sbpair2 JSON: {err}")))?;
    payload.invite_id = payload.invite_id.trim().to_string();
    payload.secret = payload.secret.trim().to_ascii_lowercase();
    payload.issuer_host_id = validate_host_id(&payload.issuer_host_id)?;
    payload.issuer_display_name = payload.issuer_display_name.trim().to_string();
    payload.issuer_fp = normalize_sha256_hex(&payload.issuer_fp)?;
    payload.grant_digest = normalize_sha256_hex(&payload.grant_digest)?;
    payload.endpoints = sanitize_v2_endpoints(payload.endpoints)?;
    payload.relay_url = sanitize_relay_url(payload.relay_url)?;
    validate_pairing_v2_payload(&payload)?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::HostIdentity;

    fn sample_draft() -> PeerGrantDraft {
        let mut allowed_models = BTreeMap::new();
        allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".into()]);
        PeerGrantDraft {
            allowed_workspace_ids: vec!["sws-alpha".into()],
            allowed_harnesses: vec![HarnessKind::Codex],
            allowed_models,
            capabilities: PeerCapabilities::read_only(),
            expires_at_ms: Some(1_900_000_000_000),
        }
    }

    #[test]
    fn wo_119a_grant_draft_validation_rejects_empty_whitelists_and_missing_models() {
        let mut empty_ws = sample_draft();
        empty_ws.allowed_workspace_ids.clear();
        assert!(validate_grant_draft(&empty_ws).is_err());

        let mut empty_harness = sample_draft();
        empty_harness.allowed_harnesses.clear();
        assert!(validate_grant_draft(&empty_harness).is_err());

        let mut empty_models = sample_draft();
        empty_models
            .allowed_models
            .insert(HarnessKind::Codex, Vec::new());
        assert!(validate_grant_draft(&empty_models).is_err());

        let mut extra_harness_models = sample_draft();
        extra_harness_models
            .allowed_models
            .insert(HarnessKind::Pi, vec!["claude-sonnet".into()]);
        assert!(validate_grant_draft(&extra_harness_models).is_err());

        let ok = validate_grant_draft(&sample_draft()).expect("valid draft");
        assert_eq!(ok.allowed_workspace_ids, vec!["sws-alpha"]);
    }

    #[test]
    fn wo_119a_permission_grant_predicates_enforce_fp_expiry_revocation_and_model_id() {
        let fp = "a".repeat(64);
        let other_fp = "b".repeat(64);
        let mut draft = sample_draft();
        draft.expires_at_ms = Some(2_000);
        let grant = PeerPermissionGrant {
            peer_id: "wb-peer-1".into(),
            grant_id: "pgr-1".into(),
            bound_fp: fp.clone(),
            version: 1,
            source_invite_id: None,
            allowed_workspace_ids: draft.allowed_workspace_ids.clone(),
            allowed_harnesses: draft.allowed_harnesses.clone(),
            allowed_models: draft.allowed_models.clone(),
            capabilities: draft.capabilities.clone(),
            expires_at_ms: draft.expires_at_ms,
            revoked_at_ms: None,
            updated_at_ms: 1_000,
        };

        assert!(grant.is_active(1_500, &fp));
        assert!(!grant.is_active(2_000, &fp));
        assert!(!grant.is_active(1_500, &other_fp));

        let mut revoked = grant.clone();
        revoked.revoked_at_ms = Some(1_400);
        assert!(!revoked.is_active(1_500, &fp));

        assert!(grant.allows_workspace("sws-alpha"));
        assert!(!grant.allows_workspace("sws-beta"));
        assert!(grant.allows_harness_and_model(HarnessKind::Codex, Some("gpt-5.4")));
        assert!(!grant.allows_harness_and_model(HarnessKind::Codex, None));
        assert!(!grant.allows_harness_and_model(HarnessKind::Codex, Some("gpt-5.3")));
        assert!(!grant.allows_harness_and_model(HarnessKind::Pi, Some("gpt-5.4")));

        assert!(grant.has_capability(PeerCapabilityKind::ReadThread));
        assert!(!grant.has_capability(PeerCapabilityKind::Send));
        assert_eq!(grant.digest_hex(), draft.digest_hex());
    }

    #[test]
    fn wo_119a_wbpair2_codec_redacts_secret_and_hides_local_paths() {
        let host = HostIdentity::generate_ephemeral().expect("host identity");
        let draft = sample_draft();
        let secret = generate_pairing_v2_secret_hex().expect("secret");
        assert_eq!(secret.len(), 64);

        let payload = PairingV2Payload {
            version: PAIRING_V2_VERSION,
            invite_id: "inv-1001".into(),
            secret: secret.clone(),
            issuer_host_id: host.host_id().to_string(),
            issuer_display_name: "Studio Host".into(),
            issuer_fp: host.cert_sha256().to_string(),
            endpoints: vec!["100.64.0.10:41234".into()],
            relay_url: Some("wss://relay.example.com/ws".into()),
            expires_at_ms: 1_900_000_000_000,
            summary: PairingV2Summary::from_draft(&draft),
            grant_digest: draft.digest_hex(),
        };

        let dbg = format!("{payload:?}");
        assert!(!dbg.contains(&secret), "Debug output must redact secret");
        assert!(dbg.contains("<redacted>"));

        let code = encode_pairing_v2_code(&payload).expect("encode wbpair2");
        assert!(code.starts_with(PAIRING_V2_PREFIX));

        let decoded = decode_pairing_v2_code(&code).expect("decode wbpair2");
        assert_eq!(decoded, payload);
        assert_eq!(decoded.summary.workspace_count, 1);
        assert_eq!(decoded.summary.harness_count, 1);
        assert_eq!(decoded.summary.model_count, 1);
        assert_eq!(decoded.summary.capability_tags, vec!["browse"]);

        // Ensure raw JSON inside the code does not contain workspace IDs or local paths.
        let b64 = code.strip_prefix(PAIRING_V2_PREFIX).unwrap();
        let raw_json = String::from_utf8(URL_SAFE_NO_PAD.decode(b64).unwrap()).unwrap();
        assert!(!raw_json.contains("sws-alpha"));
        assert!(!raw_json.contains("gpt-5.4"));
    }
}
