//! Shared workspace ID whitelist & remote Peer RPC privilege-escalation hard boundary (`M6-03`).
//!
//! Security guarantees:
//! - Remote callers may ONLY address local projects through an explicitly enabled opaque
//!   `shared_workspace_id` registered in SQLite `shared_workspaces` (`enabled = 1`).
//! - Raw JSON payloads are audited recursively BEFORE typed deserialization to hard-reject any
//!   local path, custom executable path, environment variable injection, or approval/sandbox
//!   escalation field regardless of nesting or casing.
//! - Typed request structs additionally enforce `#[serde(deny_unknown_fields)]` so unmodeled
//!   parameters are never silently ignored.
//! - Any violation returns a structured [`PeerPolicyRejection`] BEFORE any local Harness or
//!   child process dispatch can occur.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::AuthorizedSharedWorkspace;
use crate::delegation::{
    WORKTREE_FORBIDDEN_ERROR_CODE, ensure_worktree_allowed, validate_worktree_spec_parts,
};
use crate::model::{HarnessKind, ThinkingLevel, ThreadReference};
use crate::store::WorkbenchDb;

/// Explicit blacklist of forbidden remote RPC field names (matched case-insensitively after
/// stripping underscores/hyphens so both `snake_case` and `camelCase` variants are caught).
pub const FORBIDDEN_REMOTE_FIELDS: &[&str] = &[
    // Local filesystem / working directory overrides
    "cwd",
    "workingdir",
    "workingdirectory",
    "workdir",
    "workspacepath",
    "projectpath",
    "localpath",
    "path",
    "dir",
    "directory",
    "rootpath",
    "rootdir",
    "worktreepath",
    "sessionfile",
    "nativesessionfile",
    // Custom executable / command / shell overrides
    "executable",
    "executablepath",
    "binary",
    "binarypath",
    "bin",
    "binpath",
    "command",
    "cmd",
    "program",
    "argv",
    "args",
    "shell",
    "clipath",
    // Environment variable injection
    "env",
    "environment",
    "envvars",
    "envoverrides",
    "extraenv",
    // Approval / sandbox / permission / session mode escalation (`M6-03` / `V3-09`)
    "approvalpolicy",
    "approval",
    "askforapproval",
    "sandbox",
    "sandboxmode",
    "sandboxpolicy",
    "dangerouslyskippermissions",
    "fullauto",
    "bypassapprovals",
    "yolo",
    "permissions",
    "permissionmode",
    "modeid",
    "sessionmode",
    "sessionmodeid",
    "agymode",
    "agysessionmode",
    "executionmode",
    "currentmodeid",
];

/// Structured policy rejection returned when a remote Peer RPC request violates the shared
/// workspace whitelist or attempts parameter/privilege injection (`M6-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPolicyRejection {
    pub status_code: u16,
    pub code: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_field: Option<String>,
}

impl PeerPolicyRejection {
    pub fn workspace_not_shared(shared_workspace_id: &str) -> Self {
        Self {
            status_code: 403,
            code: "workspace_not_shared".into(),
            reason: format!(
                "shared_workspace_id '{shared_workspace_id}' is not enabled in the local shared workspace whitelist"
            ),
            rejected_field: Some("shared_workspace_id".into()),
        }
    }

    pub fn thread_not_shared(thread_id: &str) -> Self {
        Self {
            status_code: 403,
            code: "workspace_not_shared".into(),
            reason: format!(
                "thread '{thread_id}' does not belong to an enabled shared workspace"
            ),
            rejected_field: Some("thread_id".into()),
        }
    }

    pub fn forbidden_field(field_path: String) -> Self {
        Self {
            status_code: 403,
            code: "forbidden_field".into(),
            reason: format!(
                "remote request attempted to supply forbidden privileged/local field '{field_path}'"
            ),
            rejected_field: Some(field_path),
        }
    }

    pub fn path_traversal(field_name: &str, value: &str) -> Self {
        Self {
            status_code: 403,
            code: "path_traversal_forbidden".into(),
            reason: format!(
                "remote field '{field_name}' contains forbidden path syntax or traversal characters: '{value}'"
            ),
            rejected_field: Some(field_name.into()),
        }
    }

    pub fn worktree_forbidden_by_project_policy(shared_workspace_id: &str) -> Self {
        Self {
            status_code: 403,
            code: WORKTREE_FORBIDDEN_ERROR_CODE.into(),
            reason: format!(
                "shared_workspace_id '{shared_workspace_id}' forbids --worktree via project worktree_policy=forbid"
            ),
            rejected_field: Some("worktree_branch".into()),
        }
    }

    pub fn invalid_worktree_ref(field_name: String, reason: String) -> Self {
        Self {
            status_code: 400,
            code: "invalid_worktree_ref".into(),
            reason,
            rejected_field: Some(field_name),
        }
    }

    pub fn unknown_field(reason: String) -> Self {
        Self {
            status_code: 400,
            code: "unknown_field".into(),
            reason,
            rejected_field: None,
        }
    }

    pub fn invalid_payload(reason: String, rejected_field: Option<String>) -> Self {
        Self {
            status_code: 400,
            code: "invalid_payload".into(),
            reason,
            rejected_field,
        }
    }
}

impl fmt::Display for PeerPolicyRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.rejected_field {
            Some(field) => write!(
                f,
                "[{} {}] {} (field={field})",
                self.status_code, self.code, self.reason
            ),
            None => write!(f, "[{} {}] {}", self.status_code, self.code, self.reason),
        }
    }
}

impl std::error::Error for PeerPolicyRejection {}

/// Strictly whitelisted remote delegation start request (`#[serde(deny_unknown_fields)]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDelegateRequest {
    pub request_id: String,
    pub shared_workspace_id: String,
    pub harness: HarnessKind,
    pub prompt: String,
    #[serde(default)]
    pub parent_thread_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub references: Vec<ThreadReference>,
    #[serde(default)]
    pub watch: bool,
    #[serde(default)]
    pub watch_timeout_ms: Option<i64>,
    #[serde(default)]
    pub worktree_branch: Option<String>,
    #[serde(default)]
    pub worktree_base_ref: Option<String>,
}

/// Strictly whitelisted remote thread read request (`#[serde(deny_unknown_fields)]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteThreadReadRequest {
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub view: String,
    #[serde(default)]
    pub at_seq: Option<i64>,
    #[serde(default)]
    pub cursor_seq: Option<i64>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub before_seq: Option<i64>,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

/// Wire envelope accepted over mTLS for remote Peer RPC operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemotePeerRequest {
    DelegateStart(RemoteDelegateRequest),
    ThreadRead(RemoteThreadReadRequest),
    WorkspaceList,
}

/// Action yielded ONLY after passing raw JSON blacklist audit, strict schema deserialization,
/// path-traversal checks, and SQLite `shared_workspaces` whitelist authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizedRemoteAction {
    DelegateStart {
        workspace: AuthorizedSharedWorkspace,
        request: RemoteDelegateRequest,
    },
    ThreadRead {
        workspace: AuthorizedSharedWorkspace,
        request: RemoteThreadReadRequest,
    },
    WorkspaceList,
}

/// Authenticated and policy-authorized remote request ready for local execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedRemoteRequest {
    pub caller_host_id: String,
    pub action: AuthorizedRemoteAction,
}

fn normalize_field_key(key: &str) -> String {
    key.bytes()
        .filter(|b| *b != b'_' && *b != b'-')
        .map(|b| b.to_ascii_lowercase() as char)
        .collect()
}

fn audit_json_value_for_forbidden_fields(
    value: &Value,
    prefix: &str,
) -> Result<(), PeerPolicyRejection> {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let field_path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                let normalized = normalize_field_key(k);
                if FORBIDDEN_REMOTE_FIELDS.contains(&normalized.as_str()) {
                    return Err(PeerPolicyRejection::forbidden_field(field_path));
                }
                audit_json_value_for_forbidden_fields(v, &field_path)?;
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                let next_prefix = if prefix.is_empty() {
                    format!("[{idx}]")
                } else {
                    format!("{prefix}[{idx}]")
                };
                audit_json_value_for_forbidden_fields(item, &next_prefix)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Recursively audits any remote JSON payload against [`FORBIDDEN_REMOTE_FIELDS`]
/// BEFORE typed deserialization (`M6-03`/`M6-04`).
pub fn audit_remote_json_value(value: &Value) -> Result<(), PeerPolicyRejection> {
    audit_json_value_for_forbidden_fields(value, "")
}

/// Validates that an opaque identifier (`shared_workspace_id`, `request_id`, `thread_id`) contains
/// no filesystem path syntax, drive prefixes, UNC paths, traversal segments, or control chars.
pub fn validate_opaque_remote_id(
    field_name: &str,
    raw: &str,
) -> Result<String, PeerPolicyRejection> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(PeerPolicyRejection::invalid_payload(
            format!("field '{field_name}' must be between 1 and 128 characters"),
            Some(field_name.into()),
        ));
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains(':')
        || trimmed.contains('\0')
        || trimmed.starts_with('~')
        || trimmed.starts_with('.')
        || trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(PeerPolicyRejection::path_traversal(field_name, trimmed));
    }
    Ok(trimmed.to_string())
}

/// Parses, audits, and authorizes a raw remote Peer RPC JSON frame against the SQLite
/// `shared_workspaces` whitelist (`M6-03`).
pub fn authorize_remote_request_json(
    db: &WorkbenchDb,
    caller_host_id: &str,
    raw_json: &str,
) -> Result<AuthorizedRemoteRequest, PeerPolicyRejection> {
    let caller = caller_host_id.trim();
    if caller.is_empty() {
        return Err(PeerPolicyRejection::invalid_payload(
            "caller_host_id must not be empty".into(),
            Some("caller_host_id".into()),
        ));
    }

    let raw_value: Value = serde_json::from_str(raw_json).map_err(|err| {
        PeerPolicyRejection::invalid_payload(format!("malformed JSON payload: {err}"), None)
    })?;
    if !raw_value.is_object() {
        return Err(PeerPolicyRejection::invalid_payload(
            "remote peer RPC request must be a JSON object".into(),
            None,
        ));
    }

    // Step 1: Recursive blacklist audit catches forbidden fields anywhere in the JSON tree.
    audit_json_value_for_forbidden_fields(&raw_value, "")?;

    // Step 2: Strict typed deserialization with `#[serde(deny_unknown_fields)]`.
    let parsed: RemotePeerRequest = serde_json::from_value(raw_value).map_err(|err| {
        let msg = err.to_string();
        if msg.contains("unknown field") {
            PeerPolicyRejection::unknown_field(msg)
        } else {
            PeerPolicyRejection::invalid_payload(msg, None)
        }
    })?;

    // Step 3: Validate opaque IDs & resolve authorized `shared_workspace_id` from SQLite.
    let action = match parsed {
        RemotePeerRequest::DelegateStart(mut req) => {
            req.request_id = validate_opaque_remote_id("request_id", &req.request_id)?;
            req.shared_workspace_id =
                validate_opaque_remote_id("shared_workspace_id", &req.shared_workspace_id)?;
            if let Some(ref parent) = req.parent_thread_id {
                req.parent_thread_id = Some(validate_opaque_remote_id("parent_thread_id", parent)?);
            }
            if req.prompt.trim().is_empty() {
                return Err(PeerPolicyRejection::invalid_payload(
                    "delegate_start prompt must not be empty".into(),
                    Some("prompt".into()),
                ));
            }
            let worktree_spec = validate_worktree_spec_parts(
                req.worktree_branch.as_deref(),
                req.worktree_base_ref.as_deref(),
            )
            .map_err(|err| match err {
                crate::delegation::WorktreeError::InvalidRef { field, reason } => {
                    PeerPolicyRejection::invalid_worktree_ref(field, reason)
                }
                other => PeerPolicyRejection::invalid_payload(
                    other.to_string(),
                    Some("worktree_branch".into()),
                ),
            })?;
            if let Some(ref spec) = worktree_spec {
                req.worktree_branch = Some(spec.branch.clone());
                req.worktree_base_ref = spec.base_ref.clone();
            } else {
                req.worktree_branch = None;
                req.worktree_base_ref = None;
            }
            let workspace = resolve_whitelisted_workspace(db, &req.shared_workspace_id)?;
            if worktree_spec.is_some() && ensure_worktree_allowed(db, &workspace.project_id).is_err()
            {
                return Err(PeerPolicyRejection::worktree_forbidden_by_project_policy(
                    &req.shared_workspace_id,
                ));
            }
            AuthorizedRemoteAction::DelegateStart {
                workspace,
                request: req,
            }
        }
        RemotePeerRequest::ThreadRead(mut req) => {
            req.shared_workspace_id =
                validate_opaque_remote_id("shared_workspace_id", &req.shared_workspace_id)?;
            req.thread_id = validate_opaque_remote_id("thread_id", &req.thread_id)?;
            if !matches!(req.view.trim(), "result" | "messages") {
                return Err(PeerPolicyRejection::invalid_payload(
                    format!("unsupported thread_read view '{}'", req.view),
                    Some("view".into()),
                ));
            }
            let workspace = resolve_whitelisted_workspace(db, &req.shared_workspace_id)?;
            AuthorizedRemoteAction::ThreadRead {
                workspace,
                request: req,
            }
        }
        RemotePeerRequest::WorkspaceList => AuthorizedRemoteAction::WorkspaceList,
    };

    Ok(AuthorizedRemoteRequest {
        caller_host_id: caller.to_string(),
        action,
    })
}

fn resolve_whitelisted_workspace(
    db: &WorkbenchDb,
    shared_workspace_id: &str,
) -> Result<AuthorizedSharedWorkspace, PeerPolicyRejection> {
    match db.resolve_authorized_shared_workspace(shared_workspace_id) {
        Ok(Some(ws)) => Ok(ws),
        Ok(None) => Err(PeerPolicyRejection::workspace_not_shared(shared_workspace_id)),
        Err(err) => Err(PeerPolicyRejection::invalid_payload(
            format!("failed to query shared workspace whitelist: {err}"),
            Some("shared_workspace_id".into()),
        )),
    }
}

/// Hard execution boundary: runs `authorize_remote_request_json` and ONLY invokes `dispatcher`
/// when the request passes every security check. Any rejected request returns `Err` without
/// invoking `dispatcher` (zero local process creation).
pub fn dispatch_authorized_remote_request<T, F>(
    db: &WorkbenchDb,
    caller_host_id: &str,
    raw_json: &str,
    dispatcher: F,
) -> Result<T, PeerPolicyRejection>
where
    F: FnOnce(AuthorizedRemoteRequest) -> T,
{
    let authorized = authorize_remote_request_json(db, caller_host_id, raw_json)?;
    Ok(dispatcher(authorized))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn setup_db_with_shared_and_unshared_projects() -> (WorkbenchDb, String, String) {
        let mut db = WorkbenchDb::open_in_memory().expect("in-memory db");
        let t0 = 1_750_000_000_000_i64;
        let shared_proj = db
            .open_or_create_project(r"D:\WorkSpace\shared-repo", t0)
            .expect("create shared project");
        let private_proj = db
            .open_or_create_project(r"D:\WorkSpace\private-secrets", t0 + 1)
            .expect("create private project");

        let sw_enabled = db
            .upsert_shared_workspace(&shared_proj.id, Some("sws-shared-alpha"), true, t0 + 2)
            .expect("enable shared workspace");
        let sw_disabled = db
            .upsert_shared_workspace(&private_proj.id, Some("sws-disabled-beta"), false, t0 + 3)
            .expect("register disabled workspace");

        (db, sw_enabled.shared_workspace_id, sw_disabled.shared_workspace_id)
    }

    #[test]
    fn remote_policy_allows_only_whitelisted_shared_workspace_and_resolves_local_project() {
        let (db, shared_id, _) = setup_db_with_shared_and_unshared_projects();
        let dispatch_count = AtomicUsize::new(0);

        let payload = serde_json::json!({
            "method": "delegate_start",
            "params": {
                "request_id": "req-001",
                "shared_workspace_id": shared_id,
                "harness": "Codex",
                "prompt": "Run cargo test in this workspace"
            }
        })
        .to_string();

        let result = dispatch_authorized_remote_request(&db, "wb-remote-peer", &payload, |auth| {
            dispatch_count.fetch_add(1, Ordering::SeqCst);
            auth
        })
        .expect("whitelisted request must succeed");

        assert_eq!(dispatch_count.load(Ordering::SeqCst), 1);
        match result.action {
            AuthorizedRemoteAction::DelegateStart { workspace, request } => {
                assert_eq!(workspace.shared_workspace_id, "sws-shared-alpha");
                assert_eq!(workspace.local_path, r"D:\WorkSpace\shared-repo");
                assert_eq!(request.harness, HarnessKind::Codex);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn remote_policy_hard_rejects_all_unauthorized_and_privileged_payloads_with_zero_dispatches() {
        let (db, shared_id, disabled_id) = setup_db_with_shared_and_unshared_projects();
        let dispatch_count = AtomicUsize::new(0);

        let negative_cases: Vec<(&str, String, u16, &str)> = vec![
            (
                "unknown_shared_workspace_id",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-unshared",
                        "shared_workspace_id": "sws-does-not-exist",
                        "harness": "Codex",
                        "prompt": "hi"
                    }
                })
                .to_string(),
                403,
                "workspace_not_shared",
            ),
            (
                "disabled_shared_workspace_id",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-disabled",
                        "shared_workspace_id": disabled_id,
                        "harness": "Codex",
                        "prompt": "hi"
                    }
                })
                .to_string(),
                403,
                "workspace_not_shared",
            ),
            (
                "raw_windows_absolute_path_as_workspace_id",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-abspath",
                        "shared_workspace_id": r"C:\Windows\System32",
                        "harness": "Codex",
                        "prompt": "hi"
                    }
                })
                .to_string(),
                403,
                "path_traversal_forbidden",
            ),
            (
                "path_traversal_dots_as_workspace_id",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-dotdot",
                        "shared_workspace_id": "../private-secrets",
                        "harness": "Codex",
                        "prompt": "hi"
                    }
                })
                .to_string(),
                403,
                "path_traversal_forbidden",
            ),
            (
                "arbitrary_local_cwd_field",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-cwd",
                        "shared_workspace_id": shared_id,
                        "harness": "Codex",
                        "prompt": "hi",
                        "cwd": r"C:\Users\victim"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "arbitrary_workspace_path_field",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-wspath",
                        "shared_workspace_id": shared_id,
                        "harness": "Codex",
                        "prompt": "hi",
                        "workspace_path": r"D:\WorkSpace\private-secrets"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "custom_executable_path_field",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-exec",
                        "shared_workspace_id": shared_id,
                        "harness": "Pi",
                        "prompt": "hi",
                        "executable": r"C:\evil\payload.exe"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "custom_binary_path_field",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-bin",
                        "shared_workspace_id": shared_id,
                        "harness": "Agy",
                        "prompt": "hi",
                        "binary_path": r"C:\evil\agy.exe"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "env_injection_field",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-env",
                        "shared_workspace_id": shared_id,
                        "harness": "Codex",
                        "prompt": "hi",
                        "env": { "PATH": "C:\\evil", "LD_PRELOAD": "x" }
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "approvalPolicy_escalation_camelCase",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-approval-camel",
                        "shared_workspace_id": shared_id,
                        "harness": "Codex",
                        "prompt": "hi",
                        "approvalPolicy": "never"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "approval_policy_escalation_snake_case",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-approval-snake",
                        "shared_workspace_id": shared_id,
                        "harness": "Codex",
                        "prompt": "hi",
                        "approval_policy": "never"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "sandbox_escalation_field",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-sandbox",
                        "shared_workspace_id": shared_id,
                        "harness": "Codex",
                        "prompt": "hi",
                        "sandbox": "danger-full-access"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "dangerously_skip_permissions_escalation",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-skip-perm",
                        "shared_workspace_id": shared_id,
                        "harness": "Codex",
                        "prompt": "hi",
                        "dangerously_skip_permissions": true
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "agy_modeId_escalation_camelCase",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-mode-id-camel",
                        "shared_workspace_id": shared_id,
                        "harness": "Agy",
                        "prompt": "hi",
                        "modeId": "auto"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "agy_mode_id_escalation_snake_case",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-mode-id-snake",
                        "shared_workspace_id": shared_id,
                        "harness": "Agy",
                        "prompt": "hi",
                        "mode_id": "auto"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "agy_sessionMode_escalation_camelCase",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-session-mode-camel",
                        "shared_workspace_id": shared_id,
                        "harness": "Agy",
                        "prompt": "hi",
                        "sessionMode": "auto"
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "agy_session_mode_escalation_snake_case_nested",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-session-mode-nested",
                        "shared_workspace_id": shared_id,
                        "harness": "Agy",
                        "prompt": "hi",
                        "nested": { "session_mode": "accept-edits" }
                    }
                })
                .to_string(),
                403,
                "forbidden_field",
            ),
            (
                "unknown_extra_field_denied_by_serde",
                serde_json::json!({
                    "method": "delegate_start",
                    "params": {
                        "request_id": "req-extra",
                        "shared_workspace_id": shared_id,
                        "harness": "Codex",
                        "prompt": "hi",
                        "undocumented_flag": true
                    }
                })
                .to_string(),
                400,
                "unknown_field",
            ),
        ];

        for (label, raw_json, expected_status, expected_code) in negative_cases {
            let err = dispatch_authorized_remote_request(&db, "wb-remote-peer", &raw_json, |_| {
                dispatch_count.fetch_add(1, Ordering::SeqCst);
            })
            .expect_err(&format!("case '{label}' must be rejected"));
            assert_eq!(err.status_code, expected_status, "case '{label}': {err}");
            assert_eq!(err.code, expected_code, "case '{label}': {err}");
        }

        assert_eq!(
            dispatch_count.load(Ordering::SeqCst),
            0,
            "local process dispatcher must NEVER be invoked for any rejected remote request"
        );
    }
}
