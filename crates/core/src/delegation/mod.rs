//! Two-phase delegation state machine & SQLite v4 persistence service (`M4-02`).
//!
//! Enforces:
//! - Idempotent registration keyed by `(caller_principal, request_id)` + `payload_hash`:
//!   - identical `(caller_principal, request_id, payload_hash)` returns the existing record;
//!   - same `(caller_principal, request_id)` with a different `payload_hash` returns
//!     [`DelegationError::IdempotencyConflict`] (HTTP `409 Conflict`).
//! - Strict phase transitions:
//!   - `Registered` -> `Dispatching` | `Failed` | `Cancelled`
//!   - `Dispatching` -> `Accepted` (only with validated [`NativeAcceptanceEvidence`])
//!     | `Failed` | `Cancelled` | `UnknownDispatch`
//!   - `Accepted` -> `Succeeded` | `Failed` | `Cancelled`
//!   - Terminal (`Succeeded` / `Failed` / `Cancelled`) and `UnknownDispatch` NEVER transition
//!     back to `Registered` / `Dispatching` / `Accepted` (zero automatic re-runs).
//! - Crash / disconnect reconciliation (`reconcile_in_flight_delegations`):
//!   - atomically marks all `Dispatching` records lacking persisted native acceptance evidence
//!     as `UnknownDispatch` without re-dispatching them;
//!   - manual retry is only possible via [`create_manual_retry_attempt`], requiring explicit
//!     operator confirmation and a brand-new `request_id`.

pub mod tools;
pub mod worktree;

use std::fmt;

pub use tools::{
    DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES, DEFAULT_THREAD_READ_RESULT_MAX_BYTES,
    MAX_THREAD_READ_MESSAGES_MAX_BYTES, MAX_THREAD_READ_RESULT_MAX_BYTES, ParsedThreadTarget,
    VerifiedToolCaller, execute_dynamic_tool_call, format_prompt_with_thread_references,
    parse_delegate_model_and_thinking, parse_delegate_watch_option, parse_thread_read_pin_args,
    parse_thread_reference_target, resolve_thread_target_with_optional_host,
};
pub use worktree::{
    ProvisionedWorktree, WORKTREE_FORBIDDEN_ERROR_CODE, WorktreeError, WorktreeSpec,
    detect_forbidden_git_worktree_add_command, ensure_worktree_allowed,
    ensure_worktree_allowed_for_path, format_worktree_forbid_instructions, managed_worktrees_root,
    parse_delegate_worktree_spec, provision_managed_worktree, validate_git_ref_arg,
    validate_worktree_spec_parts,
};

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::model::HarnessKind;
use crate::store::WorkbenchDb;

/// Lifecycle phase of a durable delegation attempt persisted in `delegation_requests`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationPhase {
    Registered,
    Dispatching,
    Accepted,
    Succeeded,
    Failed,
    Cancelled,
    UnknownDispatch,
}

impl DelegationPhase {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Dispatching => "dispatching",
            Self::Accepted => "accepted",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::UnknownDispatch => "unknown_dispatch",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "registered" => Some(Self::Registered),
            "dispatching" => Some(Self::Dispatching),
            "accepted" => Some(Self::Accepted),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "unknown_dispatch" => Some(Self::UnknownDispatch),
            _ => None,
        }
    }

    /// Returns `true` for terminal outcomes (`Succeeded`, `Failed`, `Cancelled`).
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }

    /// Returns `true` when transitioning `self -> next` is allowed by the two-phase state machine.
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Registered,
                Self::Dispatching | Self::Failed | Self::Cancelled
            ) | (
                Self::Dispatching,
                Self::Accepted | Self::Failed | Self::Cancelled | Self::UnknownDispatch
            ) | (
                Self::Accepted,
                Self::Succeeded | Self::Failed | Self::Cancelled
            )
        )
    }
}

/// Harness-specific native acceptance proof persisted in `native_acceptance_json`
/// when transitioning `Dispatching -> Accepted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "harness", rename_all = "snake_case")]
pub enum NativeAcceptanceEvidence {
    Codex {
        native_thread_id: String,
        turn_id: String,
        #[serde(default)]
        connection_generation: Option<u64>,
    },
    Pi {
        session_id: String,
        session_file: String,
        #[serde(default)]
        rpc_command_id: Option<String>,
    },
    Agy {
        session_id: String,
        prompt_rpc_id: i64,
    },
    RemotePeer {
        target_host_id: String,
        remote_delegation_id: String,
        remote_child_thread_id: String,
    },
}

impl NativeAcceptanceEvidence {
    /// Validates required evidence fields and verifies consistency with the delegation's
    /// target harness / host before persisting `Accepted`.
    pub fn validate(
        &self,
        expected_harness: HarnessKind,
        expected_target_host_id: Option<&str>,
    ) -> Result<(), DelegationError> {
        match self {
            Self::Codex {
                native_thread_id,
                turn_id,
                ..
            } => {
                if expected_harness != HarnessKind::Codex {
                    return Err(DelegationError::InvalidAcceptanceEvidence(format!(
                        "codex acceptance evidence cannot satisfy {} delegation",
                        expected_harness.code()
                    )));
                }
                if native_thread_id.trim().is_empty() || turn_id.trim().is_empty() {
                    return Err(DelegationError::InvalidAcceptanceEvidence(
                        "codex acceptance evidence requires non-empty native_thread_id and turn_id"
                            .into(),
                    ));
                }
            }
            Self::Pi {
                session_id,
                session_file,
                ..
            } => {
                if expected_harness != HarnessKind::Pi {
                    return Err(DelegationError::InvalidAcceptanceEvidence(format!(
                        "pi acceptance evidence cannot satisfy {} delegation",
                        expected_harness.code()
                    )));
                }
                if session_id.trim().is_empty() || session_file.trim().is_empty() {
                    return Err(DelegationError::InvalidAcceptanceEvidence(
                        "pi acceptance evidence requires non-empty session_id and session_file"
                            .into(),
                    ));
                }
            }
            Self::Agy {
                session_id,
                prompt_rpc_id,
            } => {
                if expected_harness != HarnessKind::Agy {
                    return Err(DelegationError::InvalidAcceptanceEvidence(format!(
                        "agy acceptance evidence cannot satisfy {} delegation",
                        expected_harness.code()
                    )));
                }
                if session_id.trim().is_empty() || *prompt_rpc_id <= 0 {
                    return Err(DelegationError::InvalidAcceptanceEvidence(
                        "agy acceptance evidence requires non-empty session_id and positive prompt_rpc_id"
                            .into(),
                    ));
                }
            }
            Self::RemotePeer {
                target_host_id,
                remote_delegation_id,
                remote_child_thread_id,
            } => {
                if target_host_id.trim().is_empty()
                    || remote_delegation_id.trim().is_empty()
                    || remote_child_thread_id.trim().is_empty()
                {
                    return Err(DelegationError::InvalidAcceptanceEvidence(
                        "remote peer acceptance evidence requires target_host_id, remote_delegation_id, and remote_child_thread_id"
                            .into(),
                    ));
                }
                if let Some(expected_host) = expected_target_host_id
                    && expected_host.trim() != target_host_id.trim()
                {
                    return Err(DelegationError::InvalidAcceptanceEvidence(format!(
                        "remote peer target_host_id mismatch: expected '{expected_host}', got '{target_host_id}'"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Persisted row from SQLite `delegation_requests` (Schema v4 / v9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationRecord {
    pub id: String,
    pub caller_principal: String,
    pub request_id: String,
    pub payload_hash: String,
    pub parent_thread_id: Option<String>,
    pub child_thread_id: Option<String>,
    pub target_host_id: Option<String>,
    pub workspace_id: String,
    pub harness: HarnessKind,
    pub phase: DelegationPhase,
    pub native_acceptance: Option<NativeAcceptanceEvidence>,
    pub result_cursor_seq: Option<i64>,
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Input payload for idempotently registering a delegation request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterDelegationRequest {
    pub caller_principal: String,
    pub request_id: String,
    pub payload_hash: String,
    pub parent_thread_id: Option<String>,
    pub target_host_id: Option<String>,
    pub workspace_id: String,
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_base_ref: Option<String>,
}

/// Outcome of [`register_delegation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegisterDelegationOutcome {
    /// A brand-new `Registered` delegation record was created.
    Created(DelegationRecord),
    /// Existing record matched `(caller_principal, request_id)` and `payload_hash`.
    Deduplicated(DelegationRecord),
}

impl RegisterDelegationOutcome {
    pub fn record(&self) -> &DelegationRecord {
        match self {
            Self::Created(r) | Self::Deduplicated(r) => r,
        }
    }

    pub const fn is_deduplicated(&self) -> bool {
        matches!(self, Self::Deduplicated(_))
    }
}

/// Filter criteria for querying `delegation_requests`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationListFilter {
    pub parent_thread_id: Option<String>,
    pub child_thread_id: Option<String>,
    pub phase: Option<DelegationPhase>,
    pub limit: Option<usize>,
}

/// Explicit operator-confirmed request to create a brand-new retry attempt from an
/// `UnknownDispatch` (or failed/cancelled) delegation using a fresh `request_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualRetryRequest {
    pub source_delegation_id: String,
    pub new_request_id: String,
    /// Must be explicitly `true`; automatic retries are prohibited by contract.
    pub confirmed_by_operator: bool,
    /// Optional updated payload hash; defaults to the source delegation's `payload_hash`.
    pub override_payload_hash: Option<String>,
}

/// Typed errors returned by the delegation state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegationError {
    /// HTTP `409 Conflict`: same `(caller_principal, request_id)` already exists with a
    /// different `payload_hash`.
    IdempotencyConflict {
        caller_principal: String,
        request_id: String,
        existing_delegation_id: String,
        existing_payload_hash: String,
        incoming_payload_hash: String,
    },
    /// Illegal state transition rejected by the two-phase state machine.
    InvalidTransition {
        delegation_id: String,
        from: DelegationPhase,
        to: DelegationPhase,
        reason: String,
    },
    /// Missing or invalid [`NativeAcceptanceEvidence`] for `Dispatching -> Accepted`.
    InvalidAcceptanceEvidence(String),
    NotFound(String),
    InvalidInput(String),
    Storage(String),
}

impl DelegationError {
    /// HTTP-equivalent status code (`409` for idempotency / state conflict).
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::IdempotencyConflict { .. } | Self::InvalidTransition { .. } => 409,
            Self::NotFound(_) => 404,
            Self::InvalidInput(_) | Self::InvalidAcceptanceEvidence(_) => 400,
            Self::Storage(_) => 500,
        }
    }
}

impl fmt::Display for DelegationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdempotencyConflict {
                caller_principal,
                request_id,
                existing_delegation_id,
                ..
            } => write!(
                f,
                "409 Conflict: delegation key ({caller_principal}, {request_id}) already registered as '{existing_delegation_id}' with a different payload_hash"
            ),
            Self::InvalidTransition {
                delegation_id,
                from,
                to,
                reason,
            } => write!(
                f,
                "invalid delegation transition for '{delegation_id}': {} -> {} ({reason})",
                from.code(),
                to.code()
            ),
            Self::InvalidAcceptanceEvidence(msg) => {
                write!(f, "invalid native acceptance evidence: {msg}")
            }
            Self::NotFound(id) => write!(f, "delegation '{id}' not found"),
            Self::InvalidInput(msg) => write!(f, "invalid delegation input: {msg}"),
            Self::Storage(msg) => write!(f, "delegation storage error: {msg}"),
        }
    }
}

impl std::error::Error for DelegationError {}

impl From<rusqlite::Error> for DelegationError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Storage(value.to_string())
    }
}

impl From<serde_json::Error> for DelegationError {
    fn from(value: serde_json::Error) -> Self {
        Self::Storage(format!("json error: {value}"))
    }
}

/// Computes a deterministic canonical FNV-1a 128-bit hex digest for delegation payload hashing
/// when callers need a dependency-free stable hash.
pub fn compute_payload_hash(canonical_payload: &str) -> String {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET;
    for byte in canonical_payload.as_bytes() {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("fnv1a128:{hash:032x}")
}

/// Atomically registers a delegation request with `(caller_principal, request_id)` + `payload_hash`
/// idempotency enforcement.
pub fn register_delegation(
    db: &mut WorkbenchDb,
    req: &RegisterDelegationRequest,
    now_ms: i64,
) -> Result<RegisterDelegationOutcome, DelegationError> {
    let caller_principal = req.caller_principal.trim();
    let request_id = req.request_id.trim();
    let payload_hash = req.payload_hash.trim();
    let workspace_id = req.workspace_id.trim();

    if caller_principal.is_empty() {
        return Err(DelegationError::InvalidInput(
            "caller_principal must not be empty".into(),
        ));
    }
    if request_id.is_empty() {
        return Err(DelegationError::InvalidInput(
            "request_id must not be empty".into(),
        ));
    }
    if payload_hash.is_empty() {
        return Err(DelegationError::InvalidInput(
            "payload_hash must not be empty".into(),
        ));
    }
    if workspace_id.is_empty() {
        return Err(DelegationError::InvalidInput(
            "workspace_id must not be empty".into(),
        ));
    }

    let parent_thread_id = normalize_optional(req.parent_thread_id.as_deref());
    let target_host_id = normalize_optional(req.target_host_id.as_deref());
    let worktree_branch = normalize_optional(req.worktree_branch.as_deref());
    let worktree_base_ref = normalize_optional(req.worktree_base_ref.as_deref());

    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;

    if let Some(existing) = query_by_key_in_tx(&tx, caller_principal, request_id)? {
        tx.commit()?;
        if existing.payload_hash == payload_hash {
            return Ok(RegisterDelegationOutcome::Deduplicated(existing));
        }
        return Err(DelegationError::IdempotencyConflict {
            caller_principal: caller_principal.to_string(),
            request_id: request_id.to_string(),
            existing_delegation_id: existing.id,
            existing_payload_hash: existing.payload_hash,
            incoming_payload_hash: payload_hash.to_string(),
        });
    }

    let id = WorkbenchDb::next_id("del", now_ms);
    tx.execute(
        "INSERT INTO delegation_requests (
            id, caller_principal, request_id, payload_hash,
            parent_thread_id, child_thread_id, target_host_id,
            workspace_id, harness, phase,
            native_acceptance_json, result_cursor_seq, error_message,
            worktree_branch, worktree_base_ref, worktree_path,
            created_at_ms, updated_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4,
            ?5, NULL, ?6,
            ?7, ?8, ?9,
            NULL, NULL, NULL,
            ?10, ?11, NULL,
            ?12, ?12
         )",
        params![
            id,
            caller_principal,
            request_id,
            payload_hash,
            parent_thread_id,
            target_host_id,
            workspace_id,
            req.harness.code(),
            DelegationPhase::Registered.code(),
            worktree_branch,
            worktree_base_ref,
            now_ms,
        ],
    )?;

    let journal_payload = serde_json::json!({
        "delegation_id": id,
        "caller_principal": caller_principal,
        "request_id": request_id,
        "phase": DelegationPhase::Registered.code(),
        "harness": req.harness.code(),
    })
    .to_string();
    tx.execute(
        "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
         VALUES (?1, 'delegation.registered', ?2, ?3)",
        params![
            journal_thread_id_if_exists(&tx, parent_thread_id.as_deref())?,
            journal_payload,
            now_ms
        ],
    )?;

    let created = query_by_id_in_tx(&tx, &id)?
        .ok_or_else(|| DelegationError::Storage(format!("inserted delegation '{id}' missing")))?;
    tx.commit()?;
    Ok(RegisterDelegationOutcome::Created(created))
}

/// Fetches a delegation record by primary `id`.
pub fn get_delegation(
    db: &WorkbenchDb,
    delegation_id: &str,
) -> Result<Option<DelegationRecord>, DelegationError> {
    query_by_id(db.conn(), delegation_id)
}

/// Fetches a delegation record by its idempotency key `(caller_principal, request_id)`.
pub fn get_delegation_by_key(
    db: &WorkbenchDb,
    caller_principal: &str,
    request_id: &str,
) -> Result<Option<DelegationRecord>, DelegationError> {
    query_by_key(db.conn(), caller_principal.trim(), request_id.trim())
}

/// Lists delegation records matching `filter`, ordered by most recently updated first.
pub fn list_delegations(
    db: &WorkbenchDb,
    filter: &DelegationListFilter,
) -> Result<Vec<DelegationRecord>, DelegationError> {
    let limit = filter.limit.unwrap_or(100).max(1) as i64;
    let parent = normalize_optional(filter.parent_thread_id.as_deref());
    let child = normalize_optional(filter.child_thread_id.as_deref());
    let phase = filter.phase.map(DelegationPhase::code);

    let mut stmt = db.conn().prepare(
        "SELECT
            id, caller_principal, request_id, payload_hash,
            parent_thread_id, child_thread_id, target_host_id,
            workspace_id, harness, phase,
            native_acceptance_json, result_cursor_seq, error_message,
            worktree_branch, worktree_base_ref, worktree_path,
            created_at_ms, updated_at_ms
         FROM delegation_requests
         WHERE (?1 IS NULL OR parent_thread_id = ?1)
           AND (?2 IS NULL OR child_thread_id = ?2)
           AND (?3 IS NULL OR phase = ?3)
         ORDER BY updated_at_ms DESC, id ASC
         LIMIT ?4",
    )?;
    let rows = stmt.query_map(params![parent, child, phase, limit], parse_delegation_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Transitions `Registered -> Dispatching` and optionally binds `child_thread_id` + local lineage.
pub fn mark_dispatching(
    db: &mut WorkbenchDb,
    delegation_id: &str,
    child_thread_id: Option<&str>,
    now_ms: i64,
) -> Result<DelegationRecord, DelegationError> {
    let child_tid = normalize_optional(child_thread_id);
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = query_by_id_in_tx(&tx, delegation_id)?
        .ok_or_else(|| DelegationError::NotFound(delegation_id.to_string()))?;

    ensure_transition(&existing, DelegationPhase::Dispatching)?;

    let effective_child = child_tid.or(existing.child_thread_id.clone());
    tx.execute(
        "UPDATE delegation_requests
         SET phase = ?1,
             child_thread_id = ?2,
             updated_at_ms = ?3
         WHERE id = ?4",
        params![
            DelegationPhase::Dispatching.code(),
            effective_child,
            now_ms,
            delegation_id,
        ],
    )?;

    bind_local_child_lineage_in_tx(
        &tx,
        effective_child.as_deref(),
        existing.parent_thread_id.as_deref(),
        delegation_id,
        now_ms,
    )?;

    append_delegation_journal_in_tx(
        &tx,
        existing.parent_thread_id.as_deref(),
        effective_child.as_deref(),
        "delegation.dispatching",
        serde_json::json!({
            "delegation_id": delegation_id,
            "child_thread_id": effective_child,
        }),
        now_ms,
    )?;

    let updated = query_by_id_in_tx(&tx, delegation_id)?
        .ok_or_else(|| DelegationError::NotFound(delegation_id.to_string()))?;
    tx.commit()?;
    Ok(updated)
}

/// Transitions `Dispatching -> Accepted` after validating and persisting `evidence`.
pub fn mark_accepted(
    db: &mut WorkbenchDb,
    delegation_id: &str,
    child_thread_id: Option<&str>,
    evidence: &NativeAcceptanceEvidence,
    now_ms: i64,
) -> Result<DelegationRecord, DelegationError> {
    let child_tid = normalize_optional(child_thread_id);
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = query_by_id_in_tx(&tx, delegation_id)?
        .ok_or_else(|| DelegationError::NotFound(delegation_id.to_string()))?;

    ensure_transition(&existing, DelegationPhase::Accepted)?;
    evidence.validate(existing.harness, existing.target_host_id.as_deref())?;

    let evidence_json = serde_json::to_string(evidence)?;
    let effective_child = child_tid.or(existing.child_thread_id.clone());
    tx.execute(
        "UPDATE delegation_requests
         SET phase = ?1,
             child_thread_id = ?2,
             native_acceptance_json = ?3,
             updated_at_ms = ?4
         WHERE id = ?5",
        params![
            DelegationPhase::Accepted.code(),
            effective_child,
            evidence_json,
            now_ms,
            delegation_id,
        ],
    )?;

    bind_local_child_lineage_in_tx(
        &tx,
        effective_child.as_deref(),
        existing.parent_thread_id.as_deref(),
        delegation_id,
        now_ms,
    )?;

    append_delegation_journal_in_tx(
        &tx,
        existing.parent_thread_id.as_deref(),
        effective_child.as_deref(),
        "delegation.accepted",
        serde_json::json!({
            "delegation_id": delegation_id,
            "child_thread_id": effective_child,
            "evidence": evidence,
        }),
        now_ms,
    )?;

    let updated = query_by_id_in_tx(&tx, delegation_id)?
        .ok_or_else(|| DelegationError::NotFound(delegation_id.to_string()))?;
    tx.commit()?;
    Ok(updated)
}

/// Transitions an eligible delegation to a terminal phase (`Succeeded`, `Failed`, or `Cancelled`).
pub fn mark_terminal(
    db: &mut WorkbenchDb,
    delegation_id: &str,
    terminal_phase: DelegationPhase,
    result_cursor_seq: Option<i64>,
    error_message: Option<&str>,
    now_ms: i64,
) -> Result<DelegationRecord, DelegationError> {
    if !terminal_phase.is_terminal() {
        return Err(DelegationError::InvalidInput(format!(
            "phase '{}' is not a terminal phase",
            terminal_phase.code()
        )));
    }
    let normalized_error = normalize_optional(error_message);
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = query_by_id_in_tx(&tx, delegation_id)?
        .ok_or_else(|| DelegationError::NotFound(delegation_id.to_string()))?;

    ensure_transition(&existing, terminal_phase)?;

    let effective_cursor = result_cursor_seq.or(existing.result_cursor_seq);
    let effective_error = normalized_error.or(existing.error_message.clone());
    tx.execute(
        "UPDATE delegation_requests
         SET phase = ?1,
             result_cursor_seq = ?2,
             error_message = ?3,
             updated_at_ms = ?4
         WHERE id = ?5",
        params![
            terminal_phase.code(),
            effective_cursor,
            effective_error,
            now_ms,
            delegation_id,
        ],
    )?;

    append_delegation_journal_in_tx(
        &tx,
        existing.parent_thread_id.as_deref(),
        existing.child_thread_id.as_deref(),
        "delegation.terminal",
        serde_json::json!({
            "delegation_id": delegation_id,
            "phase": terminal_phase.code(),
            "result_cursor_seq": effective_cursor,
            "error_message": effective_error,
        }),
        now_ms,
    )?;

    let updated = query_by_id_in_tx(&tx, delegation_id)?
        .ok_or_else(|| DelegationError::NotFound(delegation_id.to_string()))?;
    tx.commit()?;
    Ok(updated)
}

/// Marks a single `Dispatching` delegation (with no persisted native acceptance evidence)
/// as `UnknownDispatch` after crash/disconnect.
pub fn mark_unknown_dispatch(
    db: &mut WorkbenchDb,
    delegation_id: &str,
    reason: &str,
    now_ms: i64,
) -> Result<DelegationRecord, DelegationError> {
    let trimmed_reason = reason.trim();
    if trimmed_reason.is_empty() {
        return Err(DelegationError::InvalidInput(
            "unknown_dispatch reason must not be empty".into(),
        ));
    }
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = query_by_id_in_tx(&tx, delegation_id)?
        .ok_or_else(|| DelegationError::NotFound(delegation_id.to_string()))?;

    ensure_transition(&existing, DelegationPhase::UnknownDispatch)?;
    if existing.native_acceptance.is_some() {
        return Err(DelegationError::InvalidTransition {
            delegation_id: existing.id,
            from: existing.phase,
            to: DelegationPhase::UnknownDispatch,
            reason: "record already holds persisted native acceptance evidence".into(),
        });
    }

    tx.execute(
        "UPDATE delegation_requests
         SET phase = ?1,
             error_message = ?2,
             updated_at_ms = ?3
         WHERE id = ?4",
        params![
            DelegationPhase::UnknownDispatch.code(),
            trimmed_reason,
            now_ms,
            delegation_id,
        ],
    )?;

    append_delegation_journal_in_tx(
        &tx,
        existing.parent_thread_id.as_deref(),
        existing.child_thread_id.as_deref(),
        "delegation.unknown_dispatch",
        serde_json::json!({
            "delegation_id": delegation_id,
            "reason": trimmed_reason,
        }),
        now_ms,
    )?;

    let updated = query_by_id_in_tx(&tx, delegation_id)?
        .ok_or_else(|| DelegationError::NotFound(delegation_id.to_string()))?;
    tx.commit()?;
    Ok(updated)
}

/// Atomically reconciles all in-flight `Dispatching` delegations lacking persisted native
/// acceptance evidence by transitioning them to `UnknownDispatch`.
///
/// Strictly NEVER re-dispatches or re-runs any delegation automatically.
pub fn reconcile_in_flight_delegations(
    db: &mut WorkbenchDb,
    reason: &str,
    now_ms: i64,
) -> Result<Vec<DelegationRecord>, DelegationError> {
    let effective_reason = if reason.trim().is_empty() {
        "进程崩溃或连接中断落在派发窗口且缺少精确原生受理证据，已标为 UnknownDispatch（未自动重跑）"
    } else {
        reason.trim()
    };

    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;

    let candidate_ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT id
             FROM delegation_requests
             WHERE phase = 'dispatching'
               AND (native_acceptance_json IS NULL OR TRIM(native_acceptance_json) = '')
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        ids
    };

    let mut reconciled = Vec::with_capacity(candidate_ids.len());
    for id in candidate_ids {
        tx.execute(
            "UPDATE delegation_requests
             SET phase = 'unknown_dispatch',
                 error_message = ?1,
                 updated_at_ms = ?2
             WHERE id = ?3 AND phase = 'dispatching'",
            params![effective_reason, now_ms, id],
        )?;
        if let Some(rec) = query_by_id_in_tx(&tx, &id)? {
            append_delegation_journal_in_tx(
                &tx,
                rec.parent_thread_id.as_deref(),
                rec.child_thread_id.as_deref(),
                "delegation.reconciled_unknown_dispatch",
                serde_json::json!({
                    "delegation_id": rec.id,
                    "reason": effective_reason,
                }),
                now_ms,
            )?;
            reconciled.push(rec);
        }
    }

    tx.commit()?;
    Ok(reconciled)
}

/// Creates a brand-new `Registered` delegation attempt after explicit operator confirmation.
///
/// Leaves the source record untouched (preserving full audit trail) and requires a distinct
/// `new_request_id` so retries are never conflated with the ambiguous/failed original attempt.
pub fn create_manual_retry_attempt(
    db: &mut WorkbenchDb,
    req: &ManualRetryRequest,
    now_ms: i64,
) -> Result<RegisterDelegationOutcome, DelegationError> {
    if !req.confirmed_by_operator {
        return Err(DelegationError::InvalidInput(
            "manual retry attempt requires confirmed_by_operator = true".into(),
        ));
    }
    let new_request_id = req.new_request_id.trim();
    if new_request_id.is_empty() {
        return Err(DelegationError::InvalidInput(
            "new_request_id must not be empty".into(),
        ));
    }

    let source = get_delegation(db, &req.source_delegation_id)?
        .ok_or_else(|| DelegationError::NotFound(req.source_delegation_id.clone()))?;

    if !matches!(
        source.phase,
        DelegationPhase::UnknownDispatch | DelegationPhase::Failed | DelegationPhase::Cancelled
    ) {
        return Err(DelegationError::InvalidTransition {
            delegation_id: source.id,
            from: source.phase,
            to: DelegationPhase::Registered,
            reason:
                "manual retry is only permitted from unknown_dispatch, failed, or cancelled phase"
                    .into(),
        });
    }

    if source.request_id == new_request_id {
        return Err(DelegationError::InvalidInput(
            "manual retry attempt must use a brand-new request_id distinct from the source attempt"
                .into(),
        ));
    }

    let payload_hash = req
        .override_payload_hash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(source.payload_hash);

    let register_req = RegisterDelegationRequest {
        caller_principal: source.caller_principal,
        request_id: new_request_id.to_string(),
        payload_hash,
        parent_thread_id: source.parent_thread_id,
        target_host_id: source.target_host_id,
        workspace_id: source.workspace_id,
        harness: source.harness,
        worktree_branch: source.worktree_branch,
        worktree_base_ref: source.worktree_base_ref,
    };

    let outcome = register_delegation(db, &register_req, now_ms)?;
    if let RegisterDelegationOutcome::Created(ref created) = outcome {
        let _ = db.append_journal_event(
            None,
            "delegation.manual_retry_created",
            &serde_json::json!({
                "source_delegation_id": req.source_delegation_id,
                "new_delegation_id": created.id,
                "new_request_id": created.request_id,
            })
            .to_string(),
            now_ms,
        );
    }
    Ok(outcome)
}

fn ensure_transition(
    existing: &DelegationRecord,
    target: DelegationPhase,
) -> Result<(), DelegationError> {
    if existing.phase.can_transition_to(target) {
        return Ok(());
    }
    let reason = if existing.phase == DelegationPhase::UnknownDispatch {
        "unknown_dispatch records must never be re-dispatched or mutated back into active phases; create an explicit manual retry attempt with a new request_id"
    } else if existing.phase.is_terminal() {
        "terminal delegation phase is immutable"
    } else {
        "transition violates two-phase delegation state machine"
    };
    Err(DelegationError::InvalidTransition {
        delegation_id: existing.id.clone(),
        from: existing.phase,
        to: target,
        reason: reason.to_string(),
    })
}

fn normalize_optional(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn bind_local_child_lineage_in_tx(
    tx: &rusqlite::Transaction<'_>,
    child_thread_id: Option<&str>,
    parent_thread_id: Option<&str>,
    delegation_id: &str,
    now_ms: i64,
) -> Result<(), DelegationError> {
    let Some(child_tid) = child_thread_id else {
        return Ok(());
    };
    let parent_exists: Option<&str> = match parent_thread_id {
        Some(pid) if pid != child_tid => {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1)",
                params![pid],
                |r| r.get(0),
            )?;
            exists.then_some(pid)
        }
        _ => None,
    };
    // Only updates local `threads` row if it exists (remote peer child IDs live on the peer host).
    tx.execute(
        "UPDATE threads
         SET parent_thread_id = COALESCE(?1, parent_thread_id),
             delegation_request_id = ?2,
             updated_at_ms = ?3
         WHERE id = ?4",
        params![parent_exists, delegation_id, now_ms, child_tid],
    )?;
    Ok(())
}

fn journal_thread_id_if_exists(
    tx: &rusqlite::Transaction<'_>,
    thread_id: Option<&str>,
) -> Result<Option<String>, DelegationError> {
    let Some(tid) = thread_id else {
        return Ok(None);
    };
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1)",
        params![tid],
        |r| r.get(0),
    )?;
    Ok(exists.then(|| tid.to_string()))
}

fn append_delegation_journal_in_tx(
    tx: &rusqlite::Transaction<'_>,
    parent_thread_id: Option<&str>,
    child_thread_id: Option<&str>,
    event_type: &str,
    payload: serde_json::Value,
    now_ms: i64,
) -> Result<(), DelegationError> {
    let linked_tid = match journal_thread_id_if_exists(tx, child_thread_id)? {
        Some(tid) => Some(tid),
        None => journal_thread_id_if_exists(tx, parent_thread_id)?,
    };
    tx.execute(
        "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![linked_tid, event_type, payload.to_string(), now_ms],
    )?;
    Ok(())
}

/// Records the provisioned managed worktree path onto a delegation record (`Schema v9`, `V3-07`).
pub fn set_delegation_worktree_path(
    db: &mut WorkbenchDb,
    delegation_id: &str,
    worktree_path: &str,
    now_ms: i64,
) -> Result<bool, DelegationError> {
    let trimmed = worktree_path.trim();
    if trimmed.is_empty() {
        return Err(DelegationError::InvalidInput(
            "worktree_path must not be empty".into(),
        ));
    }
    let changed = db.conn().execute(
        "UPDATE delegation_requests
         SET worktree_path = ?1,
             updated_at_ms = MAX(updated_at_ms, ?2)
         WHERE id = ?3",
        params![trimmed, now_ms, delegation_id],
    )?;
    Ok(changed > 0)
}

fn query_by_id(
    conn: &rusqlite::Connection,
    delegation_id: &str,
) -> Result<Option<DelegationRecord>, DelegationError> {
    conn.query_row(
        "SELECT
            id, caller_principal, request_id, payload_hash,
            parent_thread_id, child_thread_id, target_host_id,
            workspace_id, harness, phase,
            native_acceptance_json, result_cursor_seq, error_message,
            worktree_branch, worktree_base_ref, worktree_path,
            created_at_ms, updated_at_ms
         FROM delegation_requests
         WHERE id = ?1",
        params![delegation_id],
        parse_delegation_row,
    )
    .optional()
    .map_err(DelegationError::from)
}

fn query_by_id_in_tx(
    tx: &rusqlite::Transaction<'_>,
    delegation_id: &str,
) -> Result<Option<DelegationRecord>, DelegationError> {
    query_by_id(tx, delegation_id)
}

fn query_by_key(
    conn: &rusqlite::Connection,
    caller_principal: &str,
    request_id: &str,
) -> Result<Option<DelegationRecord>, DelegationError> {
    conn.query_row(
        "SELECT
            id, caller_principal, request_id, payload_hash,
            parent_thread_id, child_thread_id, target_host_id,
            workspace_id, harness, phase,
            native_acceptance_json, result_cursor_seq, error_message,
            worktree_branch, worktree_base_ref, worktree_path,
            created_at_ms, updated_at_ms
         FROM delegation_requests
         WHERE caller_principal = ?1 AND request_id = ?2",
        params![caller_principal, request_id],
        parse_delegation_row,
    )
    .optional()
    .map_err(DelegationError::from)
}

fn query_by_key_in_tx(
    tx: &rusqlite::Transaction<'_>,
    caller_principal: &str,
    request_id: &str,
) -> Result<Option<DelegationRecord>, DelegationError> {
    query_by_key(tx, caller_principal, request_id)
}

fn parse_delegation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DelegationRecord> {
    let harness_code: String = row.get(8)?;
    let phase_code: String = row.get(9)?;
    let evidence_json: Option<String> = row.get(10)?;

    let harness = HarnessKind::from_code(&harness_code).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            8,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown harness '{harness_code}'"),
            )),
        )
    })?;
    let phase = DelegationPhase::from_code(&phase_code).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            9,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown delegation phase '{phase_code}'"),
            )),
        )
    })?;
    let native_acceptance = match evidence_json {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed = serde_json::from_str::<NativeAcceptanceEvidence>(&raw).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    10,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })?;
            Some(parsed)
        }
        _ => None,
    };

    Ok(DelegationRecord {
        id: row.get(0)?,
        caller_principal: row.get(1)?,
        request_id: row.get(2)?,
        payload_hash: row.get(3)?,
        parent_thread_id: row.get(4)?,
        child_thread_id: row.get(5)?,
        target_host_id: row.get(6)?,
        workspace_id: row.get(7)?,
        harness,
        phase,
        native_acceptance,
        result_cursor_seq: row.get(11)?,
        error_message: row.get(12)?,
        worktree_branch: row.get(13)?,
        worktree_base_ref: row.get(14)?,
        worktree_path: row.get(15)?,
        created_at_ms: row.get(16)?,
        updated_at_ms: row.get(17)?,
    })
}

/// Counts non-terminal child delegations (`registered` / `dispatching` / `accepted`) owned by
/// `parent_thread_id` whose child thread is actually running, so idle-reclaim never kills a
/// parent session while delegated child sessions are actively executing.
pub fn count_active_delegations_for_parent(db: &WorkbenchDb, parent_thread_id: &str) -> usize {
    db.conn()
        .query_row(
            "SELECT COUNT(*) FROM delegation_requests d
             INNER JOIN threads t ON t.id = d.child_thread_id
             WHERE d.parent_thread_id = ?1
               AND d.phase IN ('registered', 'dispatching', 'accepted')
               AND t.status_kind = 'running'",
            params![parent_thread_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        .max(0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_register_req(request_id: &str, payload: &str) -> RegisterDelegationRequest {
        RegisterDelegationRequest {
            caller_principal: "codex:thr-parent".to_string(),
            request_id: request_id.to_string(),
            payload_hash: compute_payload_hash(payload),
            parent_thread_id: Some("thr-parent".to_string()),
            target_host_id: None,
            workspace_id: "ws-1".to_string(),
            harness: HarnessKind::Codex,
            worktree_branch: None,
            worktree_base_ref: None,
        }
    }

    #[test]
    fn idempotent_registration_deduplicates_identical_payload_and_returns_409_on_payload_conflict() {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_750_000_000_000_i64;
        let req = sample_register_req("req-001", r#"{"prompt":"inspect store"}"#);

        let first = register_delegation(&mut db, &req, t0).expect("first register");
        assert!(!first.is_deduplicated());
        assert_eq!(first.record().phase, DelegationPhase::Registered);

        // Same (caller_principal, request_id) + identical payload_hash => idempotent return.
        let dup = register_delegation(&mut db, &req, t0 + 50).expect("idempotent duplicate");
        assert!(dup.is_deduplicated());
        assert_eq!(dup.record().id, first.record().id);

        // Same (caller_principal, request_id) + different payload_hash => 409 Conflict.
        let conflicting = sample_register_req("req-001", r#"{"prompt":"tampered payload"}"#);
        let err = register_delegation(&mut db, &conflicting, t0 + 100)
            .expect_err("different payload must trigger 409 conflict");
        assert_eq!(err.status_code(), 409);
        assert!(matches!(
            err,
            DelegationError::IdempotencyConflict {
                ref caller_principal,
                ref request_id,
                ref existing_delegation_id,
                ..
            } if caller_principal == "codex:thr-parent"
                && request_id == "req-001"
                && existing_delegation_id == &first.record().id
        ));
    }

    #[test]
    fn delegation_state_machine_enforces_valid_transitions_acceptance_evidence_and_terminal_immutability()
    {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_750_000_000_000_i64;
        let project = db.open_or_create_project(r"D:\demo-repo", t0).unwrap();
        let parent = db
            .create_thread(&project.id, "Parent", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let child = db
            .create_thread(&project.id, "Child", HarnessKind::Codex, None, None, None, t0 + 1)
            .unwrap();

        let req = RegisterDelegationRequest {
            caller_principal: format!("codex:{}", parent.id),
            request_id: "req-happy-1".to_string(),
            payload_hash: compute_payload_hash("run audit"),
            parent_thread_id: Some(parent.id.clone()),
            target_host_id: None,
            workspace_id: project.id.clone(),
            harness: HarnessKind::Codex,
            worktree_branch: None,
            worktree_base_ref: None,
        };
        let created = register_delegation(&mut db, &req, t0 + 2).unwrap();
        let del_id = created.record().id.clone();

        // Illegal skip: Registered -> Accepted must fail.
        let codex_evidence = NativeAcceptanceEvidence::Codex {
            native_thread_id: "codex-native-child".into(),
            turn_id: "turn-1".into(),
            connection_generation: Some(1),
        };
        let skip_err = mark_accepted(&mut db, &del_id, Some(&child.id), &codex_evidence, t0 + 3)
            .expect_err("skipping Dispatching must fail");
        assert_eq!(skip_err.status_code(), 409);

        // Registered -> Dispatching binds local thread lineage atomically.
        let dispatching = mark_dispatching(&mut db, &del_id, Some(&child.id), t0 + 4).unwrap();
        assert_eq!(dispatching.phase, DelegationPhase::Dispatching);
        assert_eq!(dispatching.child_thread_id.as_deref(), Some(child.id.as_str()));
        let lineage = db.get_thread_lineage(&child.id).unwrap().unwrap();
        assert_eq!(lineage.parent_thread_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(lineage.delegation_request_id.as_deref(), Some(del_id.as_str()));

        // Wrong-harness or empty evidence rejected before transitioning to Accepted.
        let wrong_harness_ev = NativeAcceptanceEvidence::Pi {
            session_id: "pi-1".into(),
            session_file: "pi.jsonl".into(),
            rpc_command_id: None,
        };
        let ev_err = mark_accepted(&mut db, &del_id, None, &wrong_harness_ev, t0 + 5)
            .expect_err("pi evidence must not satisfy codex delegation");
        assert_eq!(ev_err.status_code(), 400);

        let empty_ev = NativeAcceptanceEvidence::Codex {
            native_thread_id: "   ".into(),
            turn_id: "turn-1".into(),
            connection_generation: None,
        };
        assert_eq!(
            mark_accepted(&mut db, &del_id, None, &empty_ev, t0 + 6)
                .unwrap_err()
                .status_code(),
            400
        );

        // Valid Dispatching -> Accepted persists native acceptance evidence.
        let accepted = mark_accepted(&mut db, &del_id, None, &codex_evidence, t0 + 7).unwrap();
        assert_eq!(accepted.phase, DelegationPhase::Accepted);
        assert_eq!(accepted.native_acceptance, Some(codex_evidence));

        // Accepted -> Succeeded persists result_cursor_seq.
        let succeeded = mark_terminal(
            &mut db,
            &del_id,
            DelegationPhase::Succeeded,
            Some(42),
            None,
            t0 + 8,
        )
        .unwrap();
        assert_eq!(succeeded.phase, DelegationPhase::Succeeded);
        assert_eq!(succeeded.result_cursor_seq, Some(42));

        // Terminal states are strictly immutable.
        assert_eq!(
            mark_dispatching(&mut db, &del_id, None, t0 + 9)
                .unwrap_err()
                .status_code(),
            409
        );
        assert_eq!(
            mark_terminal(&mut db, &del_id, DelegationPhase::Failed, None, Some("late"), t0 + 10)
                .unwrap_err()
                .status_code(),
            409
        );
    }

    #[test]
    fn crash_reconciliation_marks_dispatching_as_unknown_dispatch_never_auto_retries_and_requires_explicit_manual_retry()
    {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_750_000_000_000_i64;

        // 1) In-flight Dispatching (Codex) without native acceptance evidence -> must become UnknownDispatch.
        let del_in_flight = register_delegation(&mut db, &sample_register_req("req-crash-1", "job-a"), t0)
            .unwrap()
            .record()
            .id
            .clone();
        mark_dispatching(&mut db, &del_in_flight, None, t0 + 1).unwrap();

        // 2) Accepted (Pi) with persisted native evidence -> must remain Accepted.
        let pi_req = RegisterDelegationRequest {
            caller_principal: "pi:thr-parent".into(),
            request_id: "req-pi-accepted".into(),
            payload_hash: compute_payload_hash("job-b"),
            parent_thread_id: Some("thr-parent".into()),
            target_host_id: None,
            workspace_id: "ws-1".into(),
            harness: HarnessKind::Pi,
            worktree_branch: None,
            worktree_base_ref: None,
        };
        let del_accepted = register_delegation(&mut db, &pi_req, t0 + 2)
            .unwrap()
            .record()
            .id
            .clone();
        mark_dispatching(&mut db, &del_accepted, None, t0 + 3).unwrap();
        mark_accepted(
            &mut db,
            &del_accepted,
            None,
            &NativeAcceptanceEvidence::Pi {
                session_id: "pi-sess-7".into(),
                session_file: r"C:\pi\pi-sess-7.jsonl".into(),
                rpc_command_id: Some("cmd-7".into()),
            },
            t0 + 4,
        )
        .unwrap();

        // 3) Still Registered -> must remain Registered.
        let del_registered = register_delegation(&mut db, &sample_register_req("req-reg-only", "job-c"), t0 + 5)
            .unwrap()
            .record()
            .id
            .clone();

        // Simulate crash/restart reconciliation.
        let reconciled = reconcile_in_flight_delegations(
            &mut db,
            "simulated crash during Dispatching window",
            t0 + 100,
        )
        .unwrap();
        assert_eq!(reconciled.len(), 1);
        assert_eq!(reconciled[0].id, del_in_flight);
        assert_eq!(reconciled[0].phase, DelegationPhase::UnknownDispatch);
        assert_eq!(reconciled[0].native_acceptance, None);
        assert!(
            reconciled[0]
                .error_message
                .as_deref()
                .unwrap_or_default()
                .contains("simulated crash")
        );

        // Accepted and Registered records were untouched.
        assert_eq!(
            get_delegation(&db, &del_accepted).unwrap().unwrap().phase,
            DelegationPhase::Accepted
        );
        assert_eq!(
            get_delegation(&db, &del_registered).unwrap().unwrap().phase,
            DelegationPhase::Registered
        );

        // Running reconcile again is idempotent (0 records affected, zero auto-retries).
        assert!(
            reconcile_in_flight_delegations(&mut db, "second pass", t0 + 110)
                .unwrap()
                .is_empty()
        );

        // UnknownDispatch CANNOT transition back to Dispatching / Accepted / Succeeded.
        assert_eq!(
            mark_dispatching(&mut db, &del_in_flight, None, t0 + 120)
                .unwrap_err()
                .status_code(),
            409
        );
        assert_eq!(
            mark_accepted(
                &mut db,
                &del_in_flight,
                None,
                &NativeAcceptanceEvidence::Codex {
                    native_thread_id: "t".into(),
                    turn_id: "u".into(),
                    connection_generation: None,
                },
                t0 + 121,
            )
            .unwrap_err()
            .status_code(),
            409
        );

        // Manual retry rejected without operator confirmation or when reusing request_id.
        assert_eq!(
            create_manual_retry_attempt(
                &mut db,
                &ManualRetryRequest {
                    source_delegation_id: del_in_flight.clone(),
                    new_request_id: "req-crash-1-retry".into(),
                    confirmed_by_operator: false,
                    override_payload_hash: None,
                },
                t0 + 130,
            )
            .unwrap_err()
            .status_code(),
            400
        );
        assert_eq!(
            create_manual_retry_attempt(
                &mut db,
                &ManualRetryRequest {
                    source_delegation_id: del_in_flight.clone(),
                    new_request_id: "req-crash-1".into(),
                    confirmed_by_operator: true,
                    override_payload_hash: None,
                },
                t0 + 131,
            )
            .unwrap_err()
            .status_code(),
            400
        );

        // Explicit operator-confirmed manual retry with a brand-new request_id succeeds.
        let retry_outcome = create_manual_retry_attempt(
            &mut db,
            &ManualRetryRequest {
                source_delegation_id: del_in_flight.clone(),
                new_request_id: "req-crash-1-attempt-2".into(),
                confirmed_by_operator: true,
                override_payload_hash: None,
            },
            t0 + 140,
        )
        .unwrap();
        assert!(!retry_outcome.is_deduplicated());
        let retry_rec = retry_outcome.record();
        assert_ne!(retry_rec.id, del_in_flight);
        assert_eq!(retry_rec.request_id, "req-crash-1-attempt-2");
        assert_eq!(retry_rec.phase, DelegationPhase::Registered);
        assert_eq!(retry_rec.payload_hash, reconciled[0].payload_hash);

        // Original UnknownDispatch record remains intact for auditability.
        assert_eq!(
            get_delegation(&db, &del_in_flight).unwrap().unwrap().phase,
            DelegationPhase::UnknownDispatch
        );
    }

    #[test]
    fn v3_04_delegate_start_model_thinking_idempotency_conflict_and_dynamic_tool_schema() {
        use crate::harness::codex::default_workbench_dynamic_tools;
        use serde_json::{Value, json};

        // 1. Codex dynamicTools JSON Schema exposes V3-04 & V3-05 fields.
        let tools = default_workbench_dynamic_tools();
        let delegate_schema = &tools
            .iter()
            .find(|t| t.name == "delegate_start")
            .expect("delegate_start tool")
            .input_schema["properties"];
        assert!(delegate_schema.get("model_id").is_some());
        assert!(delegate_schema.get("thinking_level").is_some());
        assert_eq!(
            delegate_schema["thinking_level"]["enum"],
            json!(["off", "low", "medium", "high", "xhigh", "max", "ultra"])
        );

        let read_schema = &tools
            .iter()
            .find(|t| t.name == "thread_read")
            .expect("thread_read tool")
            .input_schema["properties"];
        assert!(read_schema.get("at_seq").is_some());
        assert!(read_schema.get("cursor_seq").is_some());
        assert!(read_schema.get("expected_sha256").is_some());

        // 2. Local delegate_start hashes model_id & thinking_level into payload_hash.
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_700_000_000_000_i64;
        let ws = db.open_or_create_project(r"D:\v3-04-del", t0).unwrap();
        let parent = db
            .create_thread(&ws.id, "Parent", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let caller = VerifiedToolCaller::for_codex(&parent.id, "native-p1", &ws.id);

        let parse_body = |resp: crate::harness::codex::CodexDynamicToolCallResponse| -> Value {
            let crate::harness::codex::CodexDynamicToolOutputItem::InputText { text } =
                &resp.content_items[0];
            serde_json::from_str(text).unwrap()
        };

        // Invalid thinking_level is rejected immediately with 400.
        let bad = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "delegate_start",
            &json!({
                "request_id": "req-bad-thinking",
                "prompt": "do work",
                "harness": "codex",
                "thinking_level": "turbo"
            }),
            t0 + 1,
        );
        assert!(!bad.success);
        assert_eq!(parse_body(bad)["status_code"], 400);

        // WO-058: `xhigh` and `ultra` are valid first-class thinking levels.
        let xhigh_reg = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "delegate_start",
            &json!({
                "request_id": "req-wo058-xhigh",
                "prompt": "do work at xhigh",
                "harness": "codex",
                "model_id": "gpt-6.3-astra",
                "thinking_level": "xhigh"
            }),
            t0 + 1,
        );
        assert!(xhigh_reg.success);
        assert_eq!(parse_body(xhigh_reg)["thinking_level"], "xhigh");

        let ultra_reg = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "delegate_start",
            &json!({
                "request_id": "req-wo058-ultra",
                "prompt": "do work at ultra",
                "harness": "codex",
                "model_id": "gpt-6.3-astra",
                "thinking_level": "ultra"
            }),
            t0 + 1,
        );
        assert!(ultra_reg.success);
        assert_eq!(parse_body(ultra_reg)["thinking_level"], "ultra");

        // First registration with model_id + thinking_level succeeds.
        let first = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "delegate_start",
            &json!({
                "request_id": "req-model-conflict",
                "prompt": "do work",
                "harness": "codex",
                "model_id": "gpt-5.3-codex",
                "thinking_level": "high"
            }),
            t0 + 2,
        );
        assert!(first.success);
        let first_body = parse_body(first);
        assert_eq!(first_body["deduplicated"], false);
        assert_eq!(first_body["model_id"], "gpt-5.3-codex");
        assert_eq!(first_body["thinking_level"], "high");

        // Exact same payload deduplicates cleanly.
        let dup = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "delegate_start",
            &json!({
                "request_id": "req-model-conflict",
                "prompt": "do work",
                "harness": "codex",
                "model_id": "gpt-5.3-codex",
                "thinking_level": "high"
            }),
            t0 + 3,
        );
        assert!(dup.success);
        assert_eq!(parse_body(dup)["deduplicated"], true);

        // Same request_id with different model_id MUST return 409 Conflict.
        let diff_model = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "delegate_start",
            &json!({
                "request_id": "req-model-conflict",
                "prompt": "do work",
                "harness": "codex",
                "model_id": "gpt-5.2-codex",
                "thinking_level": "high"
            }),
            t0 + 4,
        );
        assert!(!diff_model.success);
        assert_eq!(parse_body(diff_model)["status_code"], 409);

        // Same request_id with different thinking_level MUST return 409 Conflict.
        let diff_thinking = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "delegate_start",
            &json!({
                "request_id": "req-model-conflict",
                "prompt": "do work",
                "harness": "codex",
                "model_id": "gpt-5.3-codex",
                "thinking_level": "low"
            }),
            t0 + 5,
        );
        assert!(!diff_thinking.success);
        assert_eq!(parse_body(diff_thinking)["status_code"], 409);
    }

    #[test]
    fn v3_05_pinned_thread_read_resists_append_and_detects_in_place_update_drift() {
        use crate::model::TranscriptItem;
        use serde_json::{Value, json};

        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let t0 = 1_700_000_000_000_i64;
        let ws = db.open_or_create_project(r"D:\v3-05-read", t0).unwrap();
        let parent = db
            .create_thread(&ws.id, "Reviewer", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let child = db
            .create_thread(&ws.id, "Worker", HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        let caller = VerifiedToolCaller::for_codex(&parent.id, "native-rev", &ws.id);

        let parse_body = |resp: crate::harness::codex::CodexDynamicToolCallResponse| -> Value {
            let crate::harness::codex::CodexDynamicToolOutputItem::InputText { text } =
                &resp.content_items[0];
            serde_json::from_str(text).unwrap()
        };

        let orig_text = "DELIVERABLE_V1: full report payload with trailing token ALPHA";
        let (seq_v1, _) = db
            .upsert_transcript_item(
                &child.id,
                &TranscriptItem::assistant("asst-pinned-1", orig_text, "刚刚", false),
                t0 + 10,
            )
            .unwrap();
        let pinned_seq = seq_v1.item_seq;

        // 1. Pinned read at `at_seq` returns exact item_seq & full-content SHA-256 even when truncated.
        let r1 = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &json!({
                "thread_id": child.id,
                "at_seq": pinned_seq,
                "max_bytes": 20
            }),
            t0 + 20,
        );
        assert!(r1.success);
        let b1 = parse_body(r1);
        assert_eq!(b1["pinned_seq"], pinned_seq);
        assert_eq!(b1["item_seq"], pinned_seq);
        assert_eq!(b1["result"]["truncated"], true);
        assert_eq!(b1["result"]["full_byte_len"], orig_text.len());
        let hash_v1 = b1["content_sha256"]
            .as_str()
            .expect("content_sha256")
            .to_string();
        assert_eq!(hash_v1, crate::peer::sha256_hex(orig_text.as_bytes()));

        // 2. Subsequent appended messages advance `latest_seq`, but pinned read stays anchored to `pinned_seq`.
        let seq_later = db
            .append_transcript_item(
                &child.id,
                &TranscriptItem::assistant("asst-later-2", "NEWER_MESSAGE_V2", "刚刚", false),
                t0 + 30,
            )
            .unwrap();
        assert!(seq_later > pinned_seq);

        let r2 = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &json!({
                "thread_id": child.id,
                "cursor_seq": pinned_seq,
                "expected_sha256": hash_v1
            }),
            t0 + 40,
        );
        assert!(r2.success);
        let b2 = parse_body(r2);
        assert_eq!(b2["item_seq"], pinned_seq);
        assert_eq!(b2["latest_seq"], seq_later);
        assert_eq!(b2["checksum_verified"], true);
        assert_eq!(b2["drifted"], false);
        assert_eq!(b2["result"]["content"], orig_text);

        // 3. In-place UPDATE of the same `item_seq` (even past the 20-byte truncation window)
        //    changes `content_sha256` and triggers 409 `content_drift_detected` when verified.
        let mutated_text = "DELIVERABLE_V1: full report payload with trailing token BETA!";
        let (seq_mutated, _) = db
            .upsert_transcript_item(
                &child.id,
                &TranscriptItem::assistant("asst-pinned-1", mutated_text, "刚刚", false),
                t0 + 50,
            )
            .unwrap();
        assert_eq!(seq_mutated.item_seq, pinned_seq);

        let r_drift = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &json!({
                "thread_id": child.id,
                "at_seq": pinned_seq,
                "expected_sha256": hash_v1,
                "max_bytes": 20
            }),
            t0 + 60,
        );
        assert!(!r_drift.success);
        let b_drift = parse_body(r_drift);
        assert_eq!(b_drift["status_code"], 409);
        assert_eq!(b_drift["error"], "content_drift_detected");
        assert_eq!(b_drift["drifted"], true);
        assert_eq!(b_drift["checksum_verified"], false);
        assert_eq!(b_drift["expected_sha256"], hash_v1);
        assert_eq!(
            b_drift["actual_sha256"],
            crate::peer::sha256_hex(mutated_text.as_bytes())
        );
    }
}
