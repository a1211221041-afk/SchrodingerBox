//! Transactional SQLite persistence for `peer_invites`, `peer_grants`, and
//! `peer_grant_workspaces` (`Schema v16`, `WO-119A-1`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::search::escape_like_pattern;
use super::{
    SharedWorkspaceThreadsPage, StoreError, WorkbenchDb, next_unique_id, parse_thread_summary_row,
};
use crate::model::HarnessKind;
use crate::peer::identity::validate_host_id;
use crate::peer::{
    PeerCapabilities, PeerGrantDraft, PeerPermissionGrant, constant_time_eq_ascii,
    hash_pairing_secret_hex, normalize_sha256_hex, sha256_hex, validate_grant_draft,
    validate_opaque_remote_id,
};

/// Lifecycle status of a persisted one-time permissioned pairing invite (`peer_invites.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerInviteStatus {
    Active,
    Redeemed,
    Cancelled,
    Expired,
}

impl PeerInviteStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Redeemed => "redeemed",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Ok(Self::Active),
            "redeemed" => Ok(Self::Redeemed),
            "cancelled" => Ok(Self::Cancelled),
            "expired" => Ok(Self::Expired),
            other => Err(StoreError::InvalidInput(format!(
                "invalid peer_invite status '{other}'"
            ))),
        }
    }
}

/// Persisted row in `peer_invites` (`Schema v16`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInviteRecord {
    pub invite_id: String,
    pub secret_hash: String,
    pub issuer_host_id: String,
    pub issuer_fp: String,
    pub grant_snapshot_json: String,
    pub grant_digest: String,
    pub expires_at_ms: i64,
    pub status: PeerInviteStatus,
    pub redeemed_peer_id: Option<String>,
    pub redeemed_fp: Option<String>,
    pub redeemed_at_ms: Option<i64>,
    pub created_at_ms: i64,
}

/// Parameters for creating a new persisted one-time permissioned pairing invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatePeerInviteParams {
    pub invite_id: String,
    pub secret_hash: String,
    pub issuer_host_id: String,
    pub issuer_fp: String,
    pub draft: PeerGrantDraft,
    pub grant_digest: String,
    pub expires_at_ms: i64,
}

/// Parameters for atomically redeeming a one-time `wbpair2:` invite into a bound peer grant.
#[derive(Clone, PartialEq, Eq)]
pub struct RedeemPeerInviteParams {
    pub invite_id: String,
    pub secret: String,
    pub grant_digest: String,
    pub peer_host_id: String,
    pub peer_display_name: String,
    pub peer_fp: String,
    pub peer_endpoints: Vec<String>,
    pub peer_relay_url: Option<String>,
}

impl fmt::Debug for RedeemPeerInviteParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedeemPeerInviteParams")
            .field("invite_id", &self.invite_id)
            .field("secret", &"<redacted>")
            .field("grant_digest", &self.grant_digest)
            .field("peer_host_id", &self.peer_host_id)
            .field("peer_display_name", &self.peer_display_name)
            .field("peer_fp", &self.peer_fp)
            .field("peer_endpoints", &self.peer_endpoints)
            .field("peer_relay_url", &self.peer_relay_url)
            .finish()
    }
}

struct ResolvedWorkspaceBinding {
    shared_workspace_id: String,
    project_id: String,
    root_identity: String,
}

/// Computes an opaque server-side root identity digest for a local project directory.
/// Never transmitted to remote peers.
fn compute_root_identity(local_path: &str) -> String {
    let p = Path::new(local_path);
    let canonical = std::fs::canonicalize(p)
        .map(|cp| cp.to_string_lossy().into_owned())
        .unwrap_or_else(|_| local_path.trim().to_string());
    sha256_hex(canonical.as_bytes())
}

fn resolve_enabled_workspace_bindings_in_conn(
    conn: &Connection,
    allowed_workspace_ids: &[String],
) -> Result<Vec<ResolvedWorkspaceBinding>, StoreError> {
    let mut bindings = Vec::with_capacity(allowed_workspace_ids.len());
    for sw_id in allowed_workspace_ids {
        let row: Option<(String, String, String)> = conn
            .query_row(
                "SELECT sw.shared_workspace_id, p.id, p.path
                 FROM shared_workspaces sw
                 INNER JOIN projects p ON p.id = sw.project_id
                 WHERE sw.shared_workspace_id = ?1 AND sw.enabled = 1",
                params![sw_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((shared_workspace_id, project_id, local_path)) = row else {
            return Err(StoreError::InvalidInput(format!(
                "workspace_not_shared: shared_workspace_id '{sw_id}' is not enabled"
            )));
        };
        bindings.push(ResolvedWorkspaceBinding {
            shared_workspace_id,
            project_id,
            root_identity: compute_root_identity(&local_path),
        });
    }
    Ok(bindings)
}

fn load_grant_workspaces_in_conn(
    conn: &Connection,
    grant_id: &str,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT pgw.shared_workspace_id
         FROM peer_grant_workspaces pgw
         INNER JOIN shared_workspaces sw
             ON sw.shared_workspace_id = pgw.shared_workspace_id
            AND sw.project_id = pgw.project_id
            AND sw.enabled = 1
         WHERE pgw.grant_id = ?1
         ORDER BY pgw.shared_workspace_id ASC",
    )?;
    let rows = stmt.query_map(params![grant_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn decode_peer_grant_row(
    conn: &Connection,
    row: (
        String,
        String,
        String,
        i64,
        Option<String>,
        String,
        String,
        String,
        Option<i64>,
        Option<i64>,
        i64,
    ),
) -> Result<PeerPermissionGrant, StoreError> {
    let (
        peer_id,
        grant_id,
        bound_fp,
        version,
        source_invite_id,
        capabilities_json,
        allowed_harnesses_json,
        allowed_models_json,
        expires_at_ms,
        revoked_at_ms,
        updated_at_ms,
    ) = row;
    let capabilities: PeerCapabilities = serde_json::from_str(&capabilities_json)?;
    let allowed_harnesses: Vec<HarnessKind> = serde_json::from_str(&allowed_harnesses_json)?;
    let allowed_models: BTreeMap<HarnessKind, Vec<String>> =
        serde_json::from_str(&allowed_models_json)?;
    let allowed_workspace_ids = load_grant_workspaces_in_conn(conn, &grant_id)?;

    Ok(PeerPermissionGrant {
        peer_id,
        grant_id,
        bound_fp,
        version,
        source_invite_id,
        allowed_workspace_ids,
        allowed_harnesses,
        allowed_models,
        capabilities,
        expires_at_ms,
        revoked_at_ms,
        updated_at_ms,
    })
}

fn get_peer_grant_in_conn(
    conn: &Connection,
    peer_id: &str,
) -> Result<Option<PeerPermissionGrant>, StoreError> {
    let row = conn
        .query_row(
            "SELECT peer_id, grant_id, bound_fp, version, source_invite_id,
                    capabilities_json, allowed_harnesses_json, allowed_models_json,
                    expires_at_ms, revoked_at_ms, updated_at_ms
             FROM peer_grants
             WHERE peer_id = ?1",
            params![peer_id.trim()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, i64>(10)?,
                ))
            },
        )
        .optional()?;
    row.map(|r| decode_peer_grant_row(conn, r)).transpose()
}

fn replace_grant_workspaces_in_conn(
    conn: &Connection,
    grant_id: &str,
    bindings: &[ResolvedWorkspaceBinding],
) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM peer_grant_workspaces WHERE grant_id = ?1",
        params![grant_id],
    )?;
    for b in bindings {
        conn.execute(
            "INSERT INTO peer_grant_workspaces (
                grant_id, shared_workspace_id, project_id, root_identity, root_version
             ) VALUES (?1, ?2, ?3, ?4, 1)",
            params![grant_id, b.shared_workspace_id, b.project_id, b.root_identity],
        )?;
    }
    Ok(())
}

/// Invalidates all `peer_grant_workspaces` bindings referencing `shared_workspace_id` and bumps
/// the `version` of every affected `peer_grants` row.
pub(super) fn invalidate_peer_grant_workspaces_for_shared_id_in_conn(
    conn: &Connection,
    shared_workspace_id: &str,
    now_ms: i64,
) -> Result<usize, StoreError> {
    let sw_id = shared_workspace_id.trim();
    if sw_id.is_empty() {
        return Ok(0);
    }
    let grant_ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT grant_id FROM peer_grant_workspaces WHERE shared_workspace_id = ?1",
        )?;
        let rows = stmt.query_map(params![sw_id], |r| r.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for r in rows {
            ids.push(r?);
        }
        ids
    };
    let deleted = conn.execute(
        "DELETE FROM peer_grant_workspaces WHERE shared_workspace_id = ?1",
        params![sw_id],
    )?;
    for grant_id in grant_ids {
        conn.execute(
            "UPDATE peer_grants
             SET version = version + 1, updated_at_ms = ?1
             WHERE grant_id = ?2",
            params![now_ms, grant_id],
        )?;
    }
    Ok(deleted)
}

/// Invalidates all `peer_grant_workspaces` bindings referencing `project_id` and bumps
/// the `version` of every affected `peer_grants` row.
pub(super) fn invalidate_peer_grant_workspaces_for_project_in_conn(
    conn: &Connection,
    project_id: &str,
    now_ms: i64,
) -> Result<usize, StoreError> {
    let pid = project_id.trim();
    if pid.is_empty() {
        return Ok(0);
    }
    let grant_ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT grant_id FROM peer_grant_workspaces WHERE project_id = ?1",
        )?;
        let rows = stmt.query_map(params![pid], |r| r.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for r in rows {
            ids.push(r?);
        }
        ids
    };
    let deleted = conn.execute(
        "DELETE FROM peer_grant_workspaces WHERE project_id = ?1",
        params![pid],
    )?;
    for grant_id in grant_ids {
        conn.execute(
            "UPDATE peer_grants
             SET version = version + 1, updated_at_ms = ?1
             WHERE grant_id = ?2",
            params![now_ms, grant_id],
        )?;
    }
    Ok(deleted)
}

impl WorkbenchDb {
    /// Persists a newly issued one-time permissioned pairing invite (`Schema v16`).
    pub fn create_peer_invite(
        &mut self,
        req: &CreatePeerInviteParams,
        now_ms: i64,
    ) -> Result<PeerInviteRecord, StoreError> {
        let invite_id = validate_opaque_remote_id("invite_id", &req.invite_id)
            .map_err(|rej| StoreError::InvalidInput(rej.reason))?;
        let secret_hash = normalize_sha256_hex(&req.secret_hash)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let issuer_host_id =
            validate_host_id(&req.issuer_host_id).map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let issuer_fp = normalize_sha256_hex(&req.issuer_fp)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let draft = validate_grant_draft(&req.draft)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let expected_digest = draft.digest_hex();
        let supplied_digest = normalize_sha256_hex(&req.grant_digest)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        if !constant_time_eq_ascii(&expected_digest, &supplied_digest) {
            return Err(StoreError::InvalidInput(
                "grant_digest_mismatch: supplied grant_digest does not match draft".into(),
            ));
        }
        if req.expires_at_ms <= now_ms {
            return Err(StoreError::InvalidInput(
                "invite_expired: expires_at_ms must be in the future".into(),
            ));
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let _ = resolve_enabled_workspace_bindings_in_conn(&tx, &draft.allowed_workspace_ids)?;
        let grant_snapshot_json = serde_json::to_string(&draft)?;
        tx.execute(
            "INSERT INTO peer_invites (
                invite_id, secret_hash, issuer_host_id, issuer_fp,
                grant_snapshot_json, grant_digest, expires_at_ms, status,
                redeemed_peer_id, redeemed_fp, redeemed_at_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', NULL, NULL, NULL, ?8)",
            params![
                invite_id,
                secret_hash,
                issuer_host_id,
                issuer_fp,
                grant_snapshot_json,
                expected_digest,
                req.expires_at_ms,
                now_ms
            ],
        )?;
        tx.commit()?;

        self.get_peer_invite(&invite_id)?
            .ok_or_else(|| StoreError::NotFound(format!("peer invite '{invite_id}'")))
    }

    /// Reads one persisted invite by `invite_id`.
    pub fn get_peer_invite(&self, invite_id: &str) -> Result<Option<PeerInviteRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT invite_id, secret_hash, issuer_host_id, issuer_fp,
                        grant_snapshot_json, grant_digest, expires_at_ms, status,
                        redeemed_peer_id, redeemed_fp, redeemed_at_ms, created_at_ms
                 FROM peer_invites
                 WHERE invite_id = ?1",
                params![invite_id.trim()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, Option<i64>>(10)?,
                        row.get::<_, i64>(11)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            invite_id,
            secret_hash,
            issuer_host_id,
            issuer_fp,
            grant_snapshot_json,
            grant_digest,
            expires_at_ms,
            status_raw,
            redeemed_peer_id,
            redeemed_fp,
            redeemed_at_ms,
            created_at_ms,
        )) = row
        else {
            return Ok(None);
        };
        Ok(Some(PeerInviteRecord {
            invite_id,
            secret_hash,
            issuer_host_id,
            issuer_fp,
            grant_snapshot_json,
            grant_digest,
            expires_at_ms,
            status: PeerInviteStatus::parse(&status_raw)?,
            redeemed_peer_id,
            redeemed_fp,
            redeemed_at_ms,
            created_at_ms,
        }))
    }

    /// Cancels an active one-time invite (`active -> cancelled`). Returns `true` if a row was
    /// cancelled, `false` if unknown or already redeemed/cancelled/expired.
    pub fn cancel_peer_invite(&mut self, invite_id: &str, _now_ms: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE peer_invites
             SET status = 'cancelled'
             WHERE invite_id = ?1 AND status = 'active'",
            params![invite_id.trim()],
        )?;
        Ok(changed > 0)
    }

    /// Returns `true` iff at least one unconsumed, unexpired (`status = 'active'` and
    /// `expires_at_ms > now_ms`) permissioned pairing invite exists in `peer_invites` (`WO-130`).
    pub fn has_active_peer_invite(&self, now_ms: i64) -> Result<bool, StoreError> {
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM peer_invites
                 WHERE status = 'active' AND expires_at_ms > ?1
                 LIMIT 1",
                params![now_ms],
                |row| row.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    /// Atomically verifies and redeems a one-time `wbpair2:` invite inside a single write
    /// transaction:
    /// - Validates `status = 'active'`, `now_ms < expires_at_ms`, `secret_hash`, and `grant_digest`.
    /// - Performs conditional `UPDATE peer_invites SET status='redeemed' WHERE status='active'`
    ///   requiring exactly 1 row modified (prevents double-spend / concurrent race).
    /// - Refuses self-redemption, refuses overwriting an existing peer's pinned fingerprint, and
    ///   refuses reviving a revoked peer.
    /// - Binds `paired_peers` + writes `peer_grants` + `peer_grant_workspaces` atomically.
    pub fn redeem_peer_invite_tx(
        &mut self,
        req: &RedeemPeerInviteParams,
        now_ms: i64,
    ) -> Result<PeerPermissionGrant, StoreError> {
        let invite_id = validate_opaque_remote_id("invite_id", &req.invite_id)
            .map_err(|rej| StoreError::InvalidInput(rej.reason))?;
        let peer_host_id = validate_host_id(&req.peer_host_id)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let peer_fp = normalize_sha256_hex(&req.peer_fp)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let supplied_digest = normalize_sha256_hex(&req.grant_digest)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let peer_display_name = req.peer_display_name.trim().to_string();
        if peer_display_name.is_empty() {
            return Err(StoreError::InvalidInput(
                "peer_display_name must not be empty".into(),
            ));
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let invite_row = tx
            .query_row(
                "SELECT secret_hash, issuer_host_id, issuer_fp, grant_snapshot_json,
                        grant_digest, expires_at_ms, status
                 FROM peer_invites
                 WHERE invite_id = ?1",
                params![invite_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, String>(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            secret_hash,
            issuer_host_id,
            issuer_fp,
            grant_snapshot_json,
            grant_digest,
            expires_at_ms,
            status_raw,
        )) = invite_row
        else {
            return Err(StoreError::NotFound(format!(
                "invite_not_found: peer invite '{invite_id}' not found"
            )));
        };

        let status = PeerInviteStatus::parse(&status_raw)?;
        match status {
            PeerInviteStatus::Active => {}
            PeerInviteStatus::Redeemed => {
                return Err(StoreError::InvalidInput(
                    "invite_already_redeemed: pairing invite has already been redeemed".into(),
                ));
            }
            PeerInviteStatus::Cancelled => {
                return Err(StoreError::InvalidInput(
                    "invite_cancelled: pairing invite has been cancelled".into(),
                ));
            }
            PeerInviteStatus::Expired => {
                return Err(StoreError::InvalidInput(
                    "invite_expired: pairing invite has expired".into(),
                ));
            }
        }

        if now_ms >= expires_at_ms {
            return Err(StoreError::InvalidInput(
                "invite_expired: pairing invite has expired".into(),
            ));
        }

        let actual_secret_hash = hash_pairing_secret_hex(&req.secret);
        if !constant_time_eq_ascii(&secret_hash, &actual_secret_hash) {
            return Err(StoreError::InvalidInput(
                "invite_secret_mismatch: invalid pairing invite secret".into(),
            ));
        }

        if !constant_time_eq_ascii(&grant_digest, &supplied_digest) {
            return Err(StoreError::InvalidInput(
                "grant_digest_mismatch: invite grant_digest mismatch".into(),
            ));
        }

        if peer_host_id == issuer_host_id || constant_time_eq_ascii(&peer_fp, &issuer_fp) {
            return Err(StoreError::InvalidInput(
                "self_pairing_forbidden: issuer cannot redeem its own invite".into(),
            ));
        }

        let draft: PeerGrantDraft = serde_json::from_str(&grant_snapshot_json)?;
        let validated_draft = validate_grant_draft(&draft)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        if !constant_time_eq_ascii(&validated_draft.digest_hex(), &grant_digest) {
            return Err(StoreError::InvalidInput(
                "grant_digest_mismatch: stored invite snapshot does not match grant_digest".into(),
            ));
        }

        // Strict identity binding checks: never overwrite a different fingerprint and never
        // revive a revoked peer.
        let existing_by_id: Option<(String, i64)> = tx
            .query_row(
                "SELECT cert_sha256, revoked FROM paired_peers WHERE host_id = ?1",
                params![peer_host_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((existing_fp, revoked)) = existing_by_id.as_ref() {
            if *revoked != 0 {
                return Err(StoreError::InvalidInput(format!(
                    "peer_revoked: cannot revive revoked peer '{peer_host_id}'"
                )));
            }
            if !constant_time_eq_ascii(existing_fp, &peer_fp) {
                return Err(StoreError::InvalidInput(format!(
                    "peer_fingerprint_mismatch: peer '{peer_host_id}' is already bound to a different certificate fingerprint"
                )));
            }
        }

        let existing_by_fp: Option<String> = tx
            .query_row(
                "SELECT host_id FROM paired_peers WHERE cert_sha256 = ?1",
                params![peer_fp],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(bound_host_id) = existing_by_fp
            && bound_host_id != peer_host_id
        {
            return Err(StoreError::InvalidInput(format!(
                "peer_fingerprint_conflict: certificate fingerprint is already bound to host '{bound_host_id}'"
            )));
        }

        let workspace_bindings =
            resolve_enabled_workspace_bindings_in_conn(&tx, &validated_draft.allowed_workspace_ids)?;

        // Atomic single-use transition: MUST match exactly 1 active row.
        let redeemed_rows = tx.execute(
            "UPDATE peer_invites
             SET status = 'redeemed',
                 redeemed_peer_id = ?1,
                 redeemed_fp = ?2,
                 redeemed_at_ms = ?3
             WHERE invite_id = ?4 AND status = 'active'",
            params![peer_host_id, peer_fp, now_ms, invite_id],
        )?;
        if redeemed_rows != 1 {
            return Err(StoreError::InvalidInput(
                "invite_already_redeemed: pairing invite was already consumed".into(),
            ));
        }

        let endpoints_json = serde_json::to_string(&req.peer_endpoints)?;
        let relay_url = req
            .peer_relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if existing_by_id.is_some() {
            tx.execute(
                "UPDATE paired_peers
                 SET display_name = ?1,
                     endpoints_json = ?2,
                     relay_url = ?3,
                     updated_at_ms = ?4
                 WHERE host_id = ?5 AND cert_sha256 = ?6 AND revoked = 0",
                params![
                    peer_display_name,
                    endpoints_json,
                    relay_url,
                    now_ms,
                    peer_host_id,
                    peer_fp
                ],
            )?;
        } else {
            tx.execute(
                "INSERT INTO paired_peers (
                    host_id, display_name, cert_sha256, endpoints_json, relay_url,
                    paired_at_ms, revoked, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?6)",
                params![
                    peer_host_id,
                    peer_display_name,
                    peer_fp,
                    endpoints_json,
                    relay_url,
                    now_ms
                ],
            )?;
        }

        let capabilities_json = serde_json::to_string(&validated_draft.capabilities)?;
        let allowed_harnesses_json = serde_json::to_string(&validated_draft.allowed_harnesses)?;
        let allowed_models_json = serde_json::to_string(&validated_draft.allowed_models)?;

        let existing_grant: Option<(String, String)> = tx
            .query_row(
                "SELECT grant_id, bound_fp FROM peer_grants WHERE peer_id = ?1",
                params![peer_host_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        let grant_id = if let Some((existing_grant_id, existing_bound_fp)) = existing_grant {
            if !constant_time_eq_ascii(&existing_bound_fp, &peer_fp) {
                return Err(StoreError::InvalidInput(format!(
                    "peer_fingerprint_mismatch: existing grant for '{peer_host_id}' has a different bound fingerprint"
                )));
            }
            tx.execute(
                "UPDATE peer_grants
                 SET version = version + 1,
                     source_invite_id = ?1,
                     capabilities_json = ?2,
                     allowed_harnesses_json = ?3,
                     allowed_models_json = ?4,
                     expires_at_ms = ?5,
                     revoked_at_ms = NULL,
                     updated_at_ms = ?6
                 WHERE peer_id = ?7",
                params![
                    invite_id,
                    capabilities_json,
                    allowed_harnesses_json,
                    allowed_models_json,
                    validated_draft.expires_at_ms,
                    now_ms,
                    peer_host_id
                ],
            )?;
            existing_grant_id
        } else {
            let new_grant_id = next_unique_id("pgr", now_ms);
            tx.execute(
                "INSERT INTO peer_grants (
                    peer_id, grant_id, bound_fp, version, source_invite_id,
                    capabilities_json, allowed_harnesses_json, allowed_models_json,
                    expires_at_ms, revoked_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, NULL, ?9)",
                params![
                    peer_host_id,
                    new_grant_id,
                    peer_fp,
                    invite_id,
                    capabilities_json,
                    allowed_harnesses_json,
                    allowed_models_json,
                    validated_draft.expires_at_ms,
                    now_ms
                ],
            )?;
            new_grant_id
        };

        replace_grant_workspaces_in_conn(&tx, &grant_id, &workspace_bindings)?;
        let grant = get_peer_grant_in_conn(&tx, &peer_host_id)?
            .ok_or_else(|| StoreError::NotFound(format!("peer grant for '{peer_host_id}'")))?;
        tx.commit()?;
        Ok(grant)
    }

    /// Reads the merged [`PeerPermissionGrant`] projection for `peer_id` (if any).
    pub fn get_peer_grant(&self, peer_id: &str) -> Result<Option<PeerPermissionGrant>, StoreError> {
        get_peer_grant_in_conn(&self.conn, peer_id)
    }

    /// Lists all persisted [`PeerPermissionGrant`] projections ordered by `updated_at_ms DESC`.
    pub fn list_peer_grants(&self) -> Result<Vec<PeerPermissionGrant>, StoreError> {
        let rows = {
            let mut stmt = self.conn.prepare(
                "SELECT peer_id, grant_id, bound_fp, version, source_invite_id,
                        capabilities_json, allowed_harnesses_json, allowed_models_json,
                        expires_at_ms, revoked_at_ms, updated_at_ms
                 FROM peer_grants
                 ORDER BY updated_at_ms DESC, peer_id ASC",
            )?;
            let mapped = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, i64>(10)?,
                ))
            })?;
            let mut list = Vec::new();
            for r in mapped {
                list.push(r?);
            }
            list
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(decode_peer_grant_row(&self.conn, row)?);
        }
        Ok(out)
    }

    /// Creates (when `expected_version == 0` and no row exists) or optimistically updates
    /// (`expected_version == current_version`) a peer's permission grant, incrementing `version`.
    pub fn upsert_peer_grant_with_version(
        &mut self,
        peer_id: &str,
        expected_version: i64,
        draft: &PeerGrantDraft,
        now_ms: i64,
    ) -> Result<PeerPermissionGrant, StoreError> {
        let peer_id = peer_id.trim();
        if peer_id.is_empty() {
            return Err(StoreError::InvalidInput("peer_id must not be empty".into()));
        }
        if expected_version < 0 {
            return Err(StoreError::InvalidInput(
                "version_conflict: expected_version must be non-negative".into(),
            ));
        }
        let validated_draft = validate_grant_draft(draft)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let peer_row: Option<(String, i64)> = tx
            .query_row(
                "SELECT cert_sha256, revoked FROM paired_peers WHERE host_id = ?1",
                params![peer_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((peer_fp, revoked)) = peer_row else {
            return Err(StoreError::NotFound(format!(
                "paired peer '{peer_id}' not found"
            )));
        };
        if revoked != 0 {
            return Err(StoreError::InvalidInput(format!(
                "peer_revoked: cannot grant permissions to revoked peer '{peer_id}'"
            )));
        }

        let workspace_bindings =
            resolve_enabled_workspace_bindings_in_conn(&tx, &validated_draft.allowed_workspace_ids)?;

        let capabilities_json = serde_json::to_string(&validated_draft.capabilities)?;
        let allowed_harnesses_json = serde_json::to_string(&validated_draft.allowed_harnesses)?;
        let allowed_models_json = serde_json::to_string(&validated_draft.allowed_models)?;

        let existing: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT grant_id, bound_fp, version FROM peer_grants WHERE peer_id = ?1",
                params![peer_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        let grant_id = match existing {
            None => {
                if expected_version != 0 {
                    return Err(StoreError::InvalidInput(format!(
                        "version_conflict: grant for '{peer_id}' does not exist (expected version {expected_version}, actual 0)"
                    )));
                }
                let new_grant_id = next_unique_id("pgr", now_ms);
                tx.execute(
                    "INSERT INTO peer_grants (
                        peer_id, grant_id, bound_fp, version, source_invite_id,
                        capabilities_json, allowed_harnesses_json, allowed_models_json,
                        expires_at_ms, revoked_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, 1, NULL, ?4, ?5, ?6, ?7, NULL, ?8)",
                    params![
                        peer_id,
                        new_grant_id,
                        peer_fp,
                        capabilities_json,
                        allowed_harnesses_json,
                        allowed_models_json,
                        validated_draft.expires_at_ms,
                        now_ms
                    ],
                )?;
                new_grant_id
            }
            Some((existing_grant_id, bound_fp, current_version)) => {
                if !constant_time_eq_ascii(&bound_fp, &peer_fp) {
                    return Err(StoreError::InvalidInput(format!(
                        "peer_fingerprint_mismatch: grant bound_fp does not match paired peer '{peer_id}'"
                    )));
                }
                if current_version != expected_version {
                    return Err(StoreError::InvalidInput(format!(
                        "version_conflict: expected version {expected_version}, actual version {current_version}"
                    )));
                }
                let updated = tx.execute(
                    "UPDATE peer_grants
                     SET version = version + 1,
                         capabilities_json = ?1,
                         allowed_harnesses_json = ?2,
                         allowed_models_json = ?3,
                         expires_at_ms = ?4,
                         revoked_at_ms = NULL,
                         updated_at_ms = ?5
                     WHERE peer_id = ?6 AND version = ?7",
                    params![
                        capabilities_json,
                        allowed_harnesses_json,
                        allowed_models_json,
                        validated_draft.expires_at_ms,
                        now_ms,
                        peer_id,
                        expected_version
                    ],
                )?;
                if updated != 1 {
                    return Err(StoreError::InvalidInput(format!(
                        "version_conflict: concurrent update detected for '{peer_id}'"
                    )));
                }
                existing_grant_id
            }
        };

        replace_grant_workspaces_in_conn(&tx, &grant_id, &workspace_bindings)?;
        let grant = get_peer_grant_in_conn(&tx, peer_id)?
            .ok_or_else(|| StoreError::NotFound(format!("peer grant for '{peer_id}'")))?;
        tx.commit()?;
        Ok(grant)
    }

    /// Revokes a peer's inbound permission grant immediately (`revoked_at_ms = now_ms`,
    /// bumping `version`). Does not delete `paired_peers` so outbound trust/reverse direction stays intact.
    pub fn revoke_peer_grant(&mut self, peer_id: &str, now_ms: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE peer_grants
             SET revoked_at_ms = ?1,
                 version = version + 1,
                 updated_at_ms = ?1
             WHERE peer_id = ?2",
            params![now_ms, peer_id.trim()],
        )?;
        Ok(changed > 0)
    }

    /// Paginates thread summaries strictly scoped to workspaces, harnesses, and models permitted
    /// by `grant`. Authorization filtering executes BEFORE `limit`, `has_more`, and `next_cursor`
    /// computation so unauthorized threads never leak via counts or pagination cursors.
    pub fn list_granted_shared_workspace_threads(
        &self,
        grant: &PeerPermissionGrant,
        shared_workspace_id: Option<&str>,
        search: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        now_ms: i64,
    ) -> Result<SharedWorkspaceThreadsPage, StoreError> {
        let limit = limit.clamp(1, 100);
        let allowed_ws: BTreeSet<&str> = grant
            .allowed_workspace_ids
            .iter()
            .map(String::as_str)
            .collect();
        if allowed_ws.is_empty() || grant.allowed_harnesses.is_empty() {
            return Ok(SharedWorkspaceThreadsPage {
                threads: Vec::new(),
                next_cursor: None,
                has_more: false,
            });
        }

        let sw_filter = shared_workspace_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(sw) = sw_filter
            && !allowed_ws.contains(sw)
        {
            return Ok(SharedWorkspaceThreadsPage {
                threads: Vec::new(),
                next_cursor: None,
                has_more: false,
            });
        }

        let search_trimmed = search.map(str::trim).filter(|s| !s.is_empty());
        let like_pattern = search_trimmed.map(|q| format!("%{}%", escape_like_pattern(q)));

        let parsed_cursor: Option<(i64, String)> = match cursor.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(raw) => {
                let Some((ts_str, id_str)) = raw.split_once(':') else {
                    return Err(StoreError::InvalidInput(format!(
                        "invalid thread pagination cursor '{raw}'"
                    )));
                };
                let ts = ts_str.parse::<i64>().map_err(|_| {
                    StoreError::InvalidInput(format!("invalid cursor timestamp in '{raw}'"))
                })?;
                if id_str.is_empty() {
                    return Err(StoreError::InvalidInput(format!(
                        "invalid cursor thread id in '{raw}'"
                    )));
                }
                Some((ts, id_str.to_string()))
            }
        };

        let cursor_ts = parsed_cursor.as_ref().map(|(ts, _)| *ts);
        let cursor_id = parsed_cursor.as_ref().map(|(_, id)| id.as_str());

        let mut stmt = self.conn.prepare(
            "SELECT
                t.id, t.project_id, t.title, t.harness, t.native_session_id,
                t.model_id, t.thinking_level, t.status_kind, t.status_summary,
                t.pending_interactions_json, t.elapsed_secs,
                t.context_used_tokens, t.context_window_tokens, t.updated_at_ms,
                (SELECT COUNT(*) FROM transcript_items ti WHERE ti.thread_id = t.id),
                t.has_unread_changes,
                t.parent_thread_id,
                t.delegation_request_id,
                (SELECT dr.phase
                 FROM delegation_requests dr
                 WHERE (t.delegation_request_id IS NOT NULL
                        AND (dr.id = t.delegation_request_id OR dr.request_id = t.delegation_request_id))
                    OR dr.child_thread_id = t.id
                 ORDER BY dr.updated_at_ms DESC
                 LIMIT 1),
                t.permission_mode,
                sw.shared_workspace_id
             FROM threads t
             INNER JOIN shared_workspaces sw ON sw.project_id = t.project_id AND sw.enabled = 1
             INNER JOIN peer_grant_workspaces pgw
                 ON pgw.grant_id = ?1
                AND pgw.shared_workspace_id = sw.shared_workspace_id
                AND pgw.project_id = sw.project_id
             WHERE t.archived_at_ms IS NULL
               AND (?2 IS NULL OR sw.shared_workspace_id = ?2)
               AND (?3 IS NULL OR t.title LIKE ?3 ESCAPE '\\' COLLATE NOCASE)
               AND (?4 IS NULL OR (t.updated_at_ms < ?4 OR (t.updated_at_ms = ?4 AND t.id > ?5)))
             ORDER BY t.updated_at_ms DESC, t.id ASC",
        )?;

        let rows = stmt.query_map(
            params![&grant.grant_id, sw_filter, like_pattern, cursor_ts, cursor_id],
            |row| {
                let summary = parse_thread_summary_row(row, now_ms)?;
                let shared_ws_id: String = row.get(20)?;
                Ok((shared_ws_id, summary))
            },
        )?;

        let mut items = Vec::with_capacity(limit);
        let mut has_more = false;
        for row in rows {
            let (sw_id, summary) = row?;
            if !grant.allows_workspace(&sw_id)
                || !grant.allows_harness_and_model(summary.harness, summary.model_id.as_deref())
            {
                continue;
            }
            if items.len() >= limit {
                has_more = true;
                break;
            }
            items.push((sw_id, summary));
        }

        let next_cursor = if has_more {
            items
                .last()
                .map(|(_, s)| format!("{}:{}", s.updated_at_ms, s.id))
        } else {
            None
        };

        Ok(SharedWorkspaceThreadsPage {
            threads: items,
            next_cursor,
            has_more,
        })
    }
}
