//! Host-side dispatcher for native Codex `dynamicTools` (`item/tool/call`, `M4-03`).
//!
//! Security invariant:
//! - Caller identity (`thread_id`, `workspace_id`, `caller_principal`) is ALWAYS supplied by
//!   `CoreWorker` after verifying the protocol frame's `native_thread_id`, connection generation,
//!   and active turn binding.
//! - Any `caller_thread_id`, `caller_principal`, or `parent_thread_id` field smuggled inside
//!   model-supplied `arguments` is strictly ignored.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::delegation::{
    DelegationListFilter, RegisterDelegationOutcome, RegisterDelegationRequest,
    compute_payload_hash, ensure_worktree_allowed, get_delegation, get_delegation_by_key,
    list_delegations, parse_delegate_worktree_spec, register_delegation,
};
use crate::harness::codex::CodexDynamicToolCallResponse;
use crate::model::{
    DraftAnnotation, HarnessKind, ThinkingLevel, ThreadReference, ThreadRunState,
    format_prompt_with_annotations, sanitize_reference_short_label,
};
use crate::peer::normalize_sha256_hex;
use crate::store::{StoreError, WorkbenchDb};
use crate::watch::{
    InitialTerminalSnapshot, RegisterWatchRequest, WatchListFilter, WatchState,
    WatchTerminalOutcome, list_watches, normalize_watch_timeout_ms, register_watch,
};

/// Default UTF-8 byte budget for `thread_read` (`view = "result"`, `16 KiB`).
pub const DEFAULT_THREAD_READ_RESULT_MAX_BYTES: usize = 16 * 1024;
/// Hard UTF-8 byte cap for `thread_read` (`view = "result"`, `32 KiB`).
pub const MAX_THREAD_READ_RESULT_MAX_BYTES: usize = 32 * 1024;
/// Default UTF-8 byte budget for `thread_read` (`view = "messages"`, `32 KiB`).
pub const DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES: usize = 32 * 1024;
/// Hard UTF-8 byte cap for `thread_read` (`view = "messages"`, `32 KiB`).
pub const MAX_THREAD_READ_MESSAGES_MAX_BYTES: usize = 32 * 1024;
const DEFAULT_THREAD_READ_MESSAGE_LIMIT: usize = 20;
const MAX_THREAD_READ_MESSAGE_LIMIT: usize = 100;

/// Parsed target of a `thread_read` argument accepting raw thread IDs or canonical URIs (`M4-09`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedThreadTarget {
    pub thread_id: String,
    pub host_id: Option<String>,
}

/// Parses a bare thread ID or thread URI:
/// - `<thread_id>` -> local
/// - `thread://<thread_id>` -> local
/// - `thread://<host_id>/<thread_id>` -> remote (or local when `host_id == "local"`)
/// - `sb://local/threads/<thread_id>` / `sb://<host_id>/threads/<thread_id>` -> primary chip URI
/// - `workbench://local/threads/<thread_id>` / `workbench://<host_id>/threads/<thread_id>` -> legacy chip URI
pub fn parse_thread_reference_target(raw: &str) -> Result<ParsedThreadTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("thread reference must not be empty".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("thread://") {
        let rest = rest.trim().trim_matches('/');
        if rest.is_empty() {
            return Err("invalid thread URI: missing thread_id".to_string());
        }
        if let Some((host, tid)) = rest.split_once('/') {
            let host = host.trim();
            let tid = tid.trim();
            if host.is_empty() || tid.is_empty() || tid.contains('/') {
                return Err(format!("invalid thread URI '{trimmed}'"));
            }
            let host_id = (!host.eq_ignore_ascii_case("local")).then(|| host.to_string());
            return Ok(ParsedThreadTarget {
                thread_id: tid.to_string(),
                host_id,
            });
        }
        return Ok(ParsedThreadTarget {
            thread_id: rest.to_string(),
            host_id: None,
        });
    }
    if let Some((scheme, rest)) = trimmed
        .strip_prefix("sb://")
        .map(|rest| ("sb", rest))
        .or_else(|| {
            trimmed
                .strip_prefix("workbench://")
                .map(|rest| ("workbench", rest))
        })
    {
        let rest = rest.trim().trim_matches('/');
        if let Some((host, after_threads)) = rest.split_once("/threads/") {
            let host = host.trim();
            let tid = after_threads.trim().trim_matches('/');
            if host.is_empty() || tid.is_empty() || tid.contains('/') {
                return Err(format!("invalid {scheme} thread URI '{trimmed}'"));
            }
            let host_id = (!host.eq_ignore_ascii_case("local")).then(|| host.to_string());
            return Ok(ParsedThreadTarget {
                thread_id: tid.to_string(),
                host_id,
            });
        }
        return Err(format!("unsupported {scheme} URI '{trimmed}'"));
    }
    if trimmed.contains("://") {
        return Err(format!("unsupported thread URI scheme in '{trimmed}'"));
    }
    Ok(ParsedThreadTarget {
        thread_id: trimmed.to_string(),
        host_id: None,
    })
}

/// Resolves a thread target from tool arguments accepting `thread_id`/`target_thread_id`/`uri`
/// combined with an optional explicit `host_id`/`target_host_id` override (`M6-04`).
pub fn resolve_thread_target_with_optional_host(
    arguments: &Value,
) -> Result<ParsedThreadTarget, String> {
    let raw_target = non_empty_str_arg(arguments, "thread_id")
        .or_else(|| non_empty_str_arg(arguments, "target_thread_id"))
        .or_else(|| non_empty_str_arg(arguments, "uri"))
        .ok_or_else(|| {
            "missing non-empty 'thread_id' (raw ID or thread:// URI)".to_string()
        })?;
    let mut parsed = parse_thread_reference_target(&raw_target)?;
    let explicit_host = non_empty_str_arg(arguments, "host_id")
        .or_else(|| non_empty_str_arg(arguments, "target_host_id"))
        .filter(|h| !h.eq_ignore_ascii_case("local"));
    if let Some(explicit) = explicit_host {
        if let Some(ref uri_host) = parsed.host_id
            && uri_host != &explicit
        {
            return Err(format!(
                "conflicting host_id '{explicit}' vs URI host '{uri_host}'"
            ));
        }
        parsed.host_id = Some(explicit);
    }
    Ok(parsed)
}

/// Formats a prompt with lightweight, on-demand thread reference hints (`M4-09`).
///
/// Strictly:
/// - Returns `user_text` unchanged when `references` is empty.
/// - Appends ONLY deduplicated short labels, canonical URIs (`thread://<id>` or
///   `thread://<host>/<id>`), and concise on-demand read instructions (`thread_read` for Codex,
///   `sb-cli thread read` for Pi/agy).
/// - NEVER inlines referenced transcript history and NEVER fabricates turn counts.
pub fn format_prompt_with_thread_references(
    user_text: &str,
    references: &[ThreadReference],
) -> String {
    if references.is_empty() {
        return user_text.to_string();
    }

    let mut seen: HashSet<(Option<String>, String, Option<i64>)> = HashSet::new();
    let mut lines: Vec<String> = Vec::new();
    let mut has_pinned = false;
    for reference in references {
        let tid = reference.thread_id.trim();
        if tid.is_empty() {
            continue;
        }
        let host_key = reference
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
            .map(str::to_string);
        if !seen.insert((host_key, tid.to_string(), reference.pinned_item_seq)) {
            continue;
        }
        let short_label = sanitize_reference_short_label(&reference.title);
        let canonical_uri = reference.canonical_uri();
        if let Some(seq) = reference.pinned_item_seq {
            has_pinned = true;
            lines.push(format!(
                "- [{short_label}] ({}) {canonical_uri} [pinned item_seq=#{seq}]",
                reference.harness.label()
            ));
        } else {
            lines.push(format!(
                "- [{short_label}] ({}) {canonical_uri}",
                reference.harness.label()
            ));
        }
    }

    if lines.is_empty() {
        return user_text.to_string();
    }

    let mut block = String::from(
        "[Referenced Threads (on-demand read only)]\n",
    );
    for line in lines {
        block.push_str(&line);
        block.push('\n');
    }
    block.push_str(
        "Read on demand via `thread_read` (Codex) or `sb-cli thread read --thread-id <uri> --view result|messages` (Pi/agy).",
    );
    if has_pinned {
        block.push_str(
            "\nFor pinned messages, read the exact item via `thread_read(thread_id=\"<uri>\", at_seq=<seq>)` (Codex) or `sb-cli thread read --thread-id <uri> --at-seq <seq>` (Pi/agy).",
        );
    }

    if user_text.trim().is_empty() {
        block
    } else {
        format!("{block}\n\n{user_text}")
    }
}

/// Formats a Harness prompt combining optional on-demand thread references and escaped numbered
/// inline annotations (`[#1]`, `[#2]`...) without altering persisted `UserMessage.content` (`V3-11`).
///
/// Guarantees:
/// - Clean passthrough when both `references` and `annotations` are empty.
/// - Escapes delimiter tags inside annotation quotes/notes so user selections never escape the
///   annotation envelope.
/// - Does NOT pollute SQLite `UserMessage.content`, local FTS5, or `thread read` outputs.
pub fn format_prompt_with_references_and_annotations(
    user_text: &str,
    references: &[ThreadReference],
    annotations: &[DraftAnnotation],
) -> String {
    let with_annotations = format_prompt_with_annotations(user_text, annotations);
    format_prompt_with_thread_references(&with_annotations, references)
}

/// Verified caller identity resolved solely from protocol wire metadata (`native_thread_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedToolCaller {
    pub thread_id: String,
    pub native_thread_id: String,
    pub workspace_id: String,
    pub caller_principal: String,
}

impl VerifiedToolCaller {
    pub fn for_codex(
        thread_id: impl Into<String>,
        native_thread_id: impl Into<String>,
        workspace_id: impl Into<String>,
    ) -> Self {
        let thread_id = thread_id.into();
        let caller_principal = format!("codex:{thread_id}");
        Self {
            thread_id,
            native_thread_id: native_thread_id.into(),
            workspace_id: workspace_id.into(),
            caller_principal,
        }
    }

    /// Constructs a verified caller identity from a validated Named Pipe session bearer token
    /// (`M4-04`), never trusting any client-supplied caller identifier.
    pub fn for_session(
        thread_id: impl Into<String>,
        workspace_id: impl Into<String>,
        caller_principal: impl Into<String>,
    ) -> Self {
        Self {
            thread_id: thread_id.into(),
            native_thread_id: String::new(),
            workspace_id: workspace_id.into(),
            caller_principal: caller_principal.into(),
        }
    }
}

/// Dispatches a validated dynamic tool call against the local SQLite delegation & transcript store.
pub fn execute_dynamic_tool_call(
    db: &mut WorkbenchDb,
    caller: &VerifiedToolCaller,
    tool: &str,
    arguments: &Value,
    now_ms: i64,
) -> CodexDynamicToolCallResponse {
    match tool.trim() {
        "delegate_start" => handle_delegate_start(db, caller, arguments, now_ms),
        "delegate_status" => handle_delegate_status(db, caller, arguments),
        "thread_read" => handle_thread_read(db, caller, arguments, now_ms),
        "thread_watch" => handle_thread_watch(db, caller, arguments, now_ms),
        "thread_watches" => handle_thread_watches(db, caller, arguments),
        other => CodexDynamicToolCallResponse::err_json(&json!({
            "ok": false,
            "status_code": 404,
            "error": "unknown_tool",
            "message": format!("unsupported dynamic tool '{other}'"),
            "caller_thread_id": caller.thread_id,
        })),
    }
}

fn handle_delegate_start(
    db: &mut WorkbenchDb,
    caller: &VerifiedToolCaller,
    arguments: &Value,
    now_ms: i64,
) -> CodexDynamicToolCallResponse {
    let request_id = match non_empty_str_arg(arguments, "request_id") {
        Some(v) => v,
        None => {
            return invalid_arg_error(caller, "delegate_start requires non-empty string 'request_id'");
        }
    };
    let prompt = match non_empty_str_arg(arguments, "prompt") {
        Some(v) => v,
        None => {
            return invalid_arg_error(caller, "delegate_start requires non-empty string 'prompt'");
        }
    };

    let harness = match arguments.get("harness").and_then(Value::as_str) {
        None => HarnessKind::Codex,
        Some(raw) => match parse_harness(raw) {
            Some(kind) => kind,
            None => {
                return invalid_arg_error(
                    caller,
                    &format!("unsupported harness '{raw}' (expected codex, pi, or agy)"),
                );
            }
        },
    };

    let workspace_id = non_empty_str_arg(arguments, "workspace_id")
        .or_else(|| non_empty_str_arg(arguments, "shared_workspace_id"))
        .unwrap_or_else(|| caller.workspace_id.clone());
    let target_host_id = non_empty_str_arg(arguments, "target_host_id")
        .or_else(|| non_empty_str_arg(arguments, "host_id"))
        .filter(|h| !h.eq_ignore_ascii_case("local"));

    let (model_id, thinking_level) = match parse_delegate_model_and_thinking(arguments) {
        Ok(pair) => pair,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };

    // Validate optional watch arguments upfront before registering delegation.
    if let Err(msg) = parse_delegate_watch_option(arguments) {
        return invalid_arg_error(caller, &msg);
    }

    // V3-07: Strictly validate optional `--worktree <branch> [--base <ref>]` arguments and
    // hard-enforce `projects.worktree_policy == forbid` for local delegations before registering.
    let worktree_spec = match parse_delegate_worktree_spec(arguments) {
        Ok(spec) => spec,
        Err(err) => {
            return CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": err.status_code(),
                "error": err.error_code(),
                "message": err.to_string(),
                "caller_thread_id": caller.thread_id,
                "caller_principal": caller.caller_principal,
            }));
        }
    };
    if target_host_id.is_none()
        && worktree_spec.is_some()
        && let Err(err) = ensure_worktree_allowed(db, &workspace_id)
    {
        return CodexDynamicToolCallResponse::err_json(&json!({
            "ok": false,
            "status_code": err.status_code(),
            "error": err.error_code(),
            "message": err.to_string(),
            "caller_thread_id": caller.thread_id,
            "caller_principal": caller.caller_principal,
            "workspace_id": workspace_id,
        }));
    }

    let worktree_branch = worktree_spec.as_ref().map(|s| s.branch.clone());
    let worktree_base_ref = worktree_spec.as_ref().and_then(|s| s.base_ref.clone());

    let payload_hash = if target_host_id.is_some() {
        crate::peer::rpc::canonical_remote_delegate_payload_hash_with_worktree(
            &workspace_id,
            harness,
            &prompt,
            model_id.as_deref(),
            thinking_level,
            worktree_branch.as_deref(),
            worktree_base_ref.as_deref(),
        )
    } else {
        let canonical_payload = json!({
            "workspace_id": workspace_id,
            "harness": harness.code(),
            "target_host_id": target_host_id,
            "prompt": prompt,
            "model_id": model_id,
            "thinking_level": thinking_level.map(ThinkingLevel::code),
            "worktree_branch": worktree_branch,
            "worktree_base_ref": worktree_base_ref,
        })
        .to_string();
        compute_payload_hash(&canonical_payload)
    };

    // Strictly use verified protocol-bound caller identity; never read caller_* from `arguments`.
    let req = RegisterDelegationRequest {
        caller_principal: caller.caller_principal.clone(),
        request_id,
        payload_hash,
        parent_thread_id: Some(caller.thread_id.clone()),
        target_host_id,
        workspace_id,
        harness,
        worktree_branch: worktree_branch.clone(),
        worktree_base_ref: worktree_base_ref.clone(),
    };

    match register_delegation(db, &req, now_ms) {
        Ok(outcome) => {
            let deduplicated = matches!(outcome, RegisterDelegationOutcome::Deduplicated(_));
            let record = outcome.record();
            CodexDynamicToolCallResponse::ok_json(&json!({
                "ok": true,
                "deduplicated": deduplicated,
                "caller_thread_id": caller.thread_id,
                "caller_principal": caller.caller_principal,
                "model_id": model_id,
                "thinking_level": thinking_level.map(ThinkingLevel::code),
                "worktree_branch": worktree_branch,
                "worktree_base_ref": worktree_base_ref,
                "delegation": record,
            }))
        }
        Err(err) => CodexDynamicToolCallResponse::err_json(&json!({
            "ok": false,
            "status_code": err.status_code(),
            "error": err.to_string(),
            "caller_thread_id": caller.thread_id,
            "caller_principal": caller.caller_principal,
        })),
    }
}

fn handle_delegate_status(
    db: &WorkbenchDb,
    caller: &VerifiedToolCaller,
    arguments: &Value,
) -> CodexDynamicToolCallResponse {
    if let Some(delegation_id) = non_empty_str_arg(arguments, "delegation_id") {
        return match get_delegation(db, &delegation_id) {
            Ok(Some(record)) => {
                let authorized = record.caller_principal == caller.caller_principal
                    || record.parent_thread_id.as_deref() == Some(caller.thread_id.as_str());
                if !authorized {
                    return CodexDynamicToolCallResponse::err_json(&json!({
                        "ok": false,
                        "status_code": 403,
                        "error": "forbidden",
                        "message": "delegation belongs to a different caller thread",
                        "caller_thread_id": caller.thread_id,
                    }));
                }
                CodexDynamicToolCallResponse::ok_json(&json!({
                    "ok": true,
                    "caller_thread_id": caller.thread_id,
                    "caller_principal": caller.caller_principal,
                    "delegation": record,
                }))
            }
            Ok(None) => CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": 404,
                "error": "not_found",
                "message": format!("delegation '{delegation_id}' not found"),
                "caller_thread_id": caller.thread_id,
            })),
            Err(err) => CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": err.status_code(),
                "error": err.to_string(),
                "caller_thread_id": caller.thread_id,
            })),
        };
    }

    if let Some(request_id) = non_empty_str_arg(arguments, "request_id") {
        return match get_delegation_by_key(db, &caller.caller_principal, &request_id) {
            Ok(Some(record)) => CodexDynamicToolCallResponse::ok_json(&json!({
                "ok": true,
                "caller_thread_id": caller.thread_id,
                "caller_principal": caller.caller_principal,
                "delegation": record,
            })),
            Ok(None) => CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": 404,
                "error": "not_found",
                "message": format!("delegation for request_id '{request_id}' not found"),
                "caller_thread_id": caller.thread_id,
            })),
            Err(err) => CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": err.status_code(),
                "error": err.to_string(),
                "caller_thread_id": caller.thread_id,
            })),
        };
    }

    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .map(|v| v.clamp(1, MAX_THREAD_READ_MESSAGE_LIMIT))
        .unwrap_or(20);
    let filter = DelegationListFilter {
        parent_thread_id: Some(caller.thread_id.clone()),
        child_thread_id: None,
        phase: None,
        limit: Some(limit),
    };
    match list_delegations(db, &filter) {
        Ok(delegations) => CodexDynamicToolCallResponse::ok_json(&json!({
            "ok": true,
            "caller_thread_id": caller.thread_id,
            "caller_principal": caller.caller_principal,
            "delegations": delegations,
        })),
        Err(err) => CodexDynamicToolCallResponse::err_json(&json!({
            "ok": false,
            "status_code": err.status_code(),
            "error": err.to_string(),
            "caller_thread_id": caller.thread_id,
        })),
    }
}

fn handle_thread_read(
    db: &WorkbenchDb,
    caller: &VerifiedToolCaller,
    arguments: &Value,
    now_ms: i64,
) -> CodexDynamicToolCallResponse {
    let parsed_target = match resolve_thread_target_with_optional_host(arguments) {
        Ok(t) => t,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };

    if let Some(remote_host) = parsed_target.host_id {
        return CodexDynamicToolCallResponse::err_json(&json!({
            "ok": false,
            "status_code": 501,
            "error": "remote_host_offline",
            "message": format!(
                "remote host '{remote_host}' is unavailable locally; use the manual excerpt button in the composer if needed"
            ),
            "caller_thread_id": caller.thread_id,
            "host_id": remote_host,
            "thread_id": parsed_target.thread_id,
        }));
    }

    let target_thread_id = parsed_target.thread_id;

    let view = arguments
        .get("view")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "result".to_string());
    if view != "result" && view != "messages" {
        return invalid_arg_error(
            caller,
            &format!("unsupported view '{view}' (expected 'result' or 'messages')"),
        );
    }

    let meta = match db.get_thread_metadata(&target_thread_id, now_ms) {
        Ok(Some(meta)) => meta,
        Ok(None) => {
            return CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": 404,
                "error": "not_found",
                "message": format!("thread '{target_thread_id}' not found"),
                "caller_thread_id": caller.thread_id,
            }));
        }
        Err(err) => {
            return CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": 500,
                "error": err.to_string(),
                "caller_thread_id": caller.thread_id,
            }));
        }
    };

    let canonical_uri = format!("thread://{}", meta.id);
    let (pinned_seq, expected_sha256) = match parse_thread_read_pin_args(arguments) {
        Ok(pair) => pair,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };

    if let Some(target_seq) = pinned_seq {
        let before_seq = match optional_i64_arg(arguments, "before_seq") {
            Ok(v) => v,
            Err(msg) => return invalid_arg_error(caller, &msg),
        };
        let after_seq = match optional_i64_arg(arguments, "after_seq") {
            Ok(v) => v,
            Err(msg) => return invalid_arg_error(caller, &msg),
        };
        if before_seq.is_some() || after_seq.is_some() {
            return invalid_arg_error(
                caller,
                "thread_read 'at_seq'/'cursor_seq' cannot be combined with 'before_seq' or 'after_seq'",
            );
        }
        let (default_budget, hard_cap) = if view == "messages" {
            (
                DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES,
                MAX_THREAD_READ_MESSAGES_MAX_BYTES,
            )
        } else {
            (
                DEFAULT_THREAD_READ_RESULT_MAX_BYTES,
                MAX_THREAD_READ_RESULT_MAX_BYTES,
            )
        };
        let max_bytes = match optional_positive_usize_arg(
            arguments,
            "max_bytes",
            default_budget,
            hard_cap,
        ) {
            Ok(v) => v,
            Err(msg) => return invalid_arg_error(caller, &msg),
        };
        let pinned_view = match db.read_thread_item_at_seq(&meta.id, target_seq, max_bytes) {
            Ok(v) => v,
            Err(StoreError::InvalidInput(msg)) => {
                return CodexDynamicToolCallResponse::err_json(&json!({
                    "ok": false,
                    "status_code": 409,
                    "error": "item_not_readable",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "thread_id": meta.id,
                    "uri": canonical_uri,
                    "item_seq": target_seq,
                }));
            }
            Err(err) => {
                return CodexDynamicToolCallResponse::err_json(&json!({
                    "ok": false,
                    "status_code": 500,
                    "error": err.to_string(),
                    "caller_thread_id": caller.thread_id,
                }));
            }
        };
        let Some(item) = pinned_view.item else {
            return CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": 404,
                "error": "not_found",
                "message": format!("item_seq {target_seq} not found in thread '{}'", meta.id),
                "caller_thread_id": caller.thread_id,
                "thread_id": meta.id,
                "uri": canonical_uri,
                "item_seq": target_seq,
                "latest_seq": pinned_view.latest_seq,
            }));
        };
        if let Some(ref expected) = expected_sha256
            && expected != &item.content_sha256
        {
            return CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": 409,
                "error": "content_drift_detected",
                "message": format!(
                    "content drift detected at item_seq {}: expected sha256 {}, actual {}",
                    item.item_seq, expected, item.content_sha256
                ),
                "drifted": true,
                "checksum_verified": false,
                "caller_thread_id": caller.thread_id,
                "thread_id": meta.id,
                "uri": canonical_uri,
                "item_seq": item.item_seq,
                "latest_seq": pinned_view.latest_seq,
                "expected_sha256": expected,
                "actual_sha256": item.content_sha256,
                "content_sha256": item.content_sha256,
            }));
        }
        let checksum_verified = expected_sha256.is_some();
        if view == "messages" {
            let item_seq = item.item_seq;
            let content_sha256 = item.content_sha256.clone();
            let total_bytes = item.byte_len;
            let truncated = item.truncated;
            return CodexDynamicToolCallResponse::ok_json(&json!({
                "ok": true,
                "view": "messages",
                "caller_thread_id": caller.thread_id,
                "thread_id": meta.id,
                "uri": canonical_uri,
                "title": meta.title,
                "harness": meta.harness.code(),
                "pinned_seq": target_seq,
                "item_seq": item_seq,
                "content_sha256": content_sha256,
                "checksum_verified": checksum_verified,
                "drifted": false,
                "earliest_seq": Some(item_seq),
                "latest_seq": pinned_view.latest_seq,
                "next_before_seq": Value::Null,
                "next_after_seq": Some(item_seq),
                "has_more": false,
                "total_bytes": total_bytes,
                "max_bytes": pinned_view.max_bytes,
                "truncated": truncated,
                "messages": [item],
            }));
        }
        return CodexDynamicToolCallResponse::ok_json(&json!({
            "ok": true,
            "view": "result",
            "caller_thread_id": caller.thread_id,
            "thread_id": meta.id,
            "uri": canonical_uri,
            "title": meta.title,
            "harness": meta.harness.code(),
            "pinned_seq": target_seq,
            "item_seq": item.item_seq,
            "content_sha256": item.content_sha256,
            "checksum_verified": checksum_verified,
            "drifted": false,
            "latest_seq": pinned_view.latest_seq,
            "max_bytes": pinned_view.max_bytes,
            "result": item,
        }));
    }

    if view == "result" {
        let max_bytes = match optional_positive_usize_arg(
            arguments,
            "max_bytes",
            DEFAULT_THREAD_READ_RESULT_MAX_BYTES,
            MAX_THREAD_READ_RESULT_MAX_BYTES,
        ) {
            Ok(v) => v,
            Err(msg) => return invalid_arg_error(caller, &msg),
        };

        let result_view = match db.read_thread_result(&meta.id, max_bytes) {
            Ok(v) => v,
            Err(err) => {
                return CodexDynamicToolCallResponse::err_json(&json!({
                    "ok": false,
                    "status_code": 500,
                    "error": err.to_string(),
                    "caller_thread_id": caller.thread_id,
                }));
            }
        };

        if let Some(ref expected) = expected_sha256 {
            match result_view.result.as_ref() {
                None => {
                    return CodexDynamicToolCallResponse::err_json(&json!({
                        "ok": false,
                        "status_code": 409,
                        "error": "content_drift_detected",
                        "message": format!(
                            "no finalized assistant result in thread '{}' to match expected sha256 {expected}",
                            meta.id
                        ),
                        "drifted": true,
                        "checksum_verified": false,
                        "caller_thread_id": caller.thread_id,
                        "thread_id": meta.id,
                        "uri": canonical_uri,
                        "latest_seq": result_view.latest_seq,
                        "expected_sha256": expected,
                    }));
                }
                Some(res) if &res.content_sha256 != expected => {
                    return CodexDynamicToolCallResponse::err_json(&json!({
                        "ok": false,
                        "status_code": 409,
                        "error": "content_drift_detected",
                        "message": format!(
                            "content drift detected at item_seq {}: expected sha256 {}, actual {}",
                            res.item_seq, expected, res.content_sha256
                        ),
                        "drifted": true,
                        "checksum_verified": false,
                        "caller_thread_id": caller.thread_id,
                        "thread_id": meta.id,
                        "uri": canonical_uri,
                        "item_seq": res.item_seq,
                        "latest_seq": result_view.latest_seq,
                        "expected_sha256": expected,
                        "actual_sha256": res.content_sha256,
                        "content_sha256": res.content_sha256,
                    }));
                }
                Some(_) => {}
            }
        }

        let item_seq = result_view.result.as_ref().map(|r| r.item_seq);
        let content_sha256 = result_view.result.as_ref().map(|r| r.content_sha256.clone());

        return CodexDynamicToolCallResponse::ok_json(&json!({
            "ok": true,
            "view": "result",
            "caller_thread_id": caller.thread_id,
            "thread_id": meta.id,
            "uri": canonical_uri,
            "title": meta.title,
            "harness": meta.harness.code(),
            "item_seq": item_seq,
            "content_sha256": content_sha256,
            "checksum_verified": expected_sha256.is_some(),
            "drifted": false,
            "latest_seq": result_view.latest_seq,
            "max_bytes": result_view.max_bytes,
            "result": result_view.result,
        }));
    }

    if expected_sha256.is_some() {
        return invalid_arg_error(
            caller,
            "thread_read 'expected_sha256' in 'messages' view requires 'at_seq' or 'cursor_seq'",
        );
    }

    // `messages` view: SQLite `item_seq` cursor pagination with strict UTF-8 byte budget.
    let before_seq = match optional_i64_arg(arguments, "before_seq") {
        Ok(v) => v,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };
    let after_seq = match optional_i64_arg(arguments, "after_seq") {
        Ok(v) => v,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };
    if before_seq.is_some() && after_seq.is_some() {
        return invalid_arg_error(
            caller,
            "thread_read 'before_seq' and 'after_seq' cannot be specified together",
        );
    }

    let limit = match optional_positive_usize_arg(
        arguments,
        "limit",
        DEFAULT_THREAD_READ_MESSAGE_LIMIT,
        MAX_THREAD_READ_MESSAGE_LIMIT,
    ) {
        Ok(v) => v,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };
    let max_bytes = match optional_positive_usize_arg(
        arguments,
        "max_bytes",
        DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES,
        MAX_THREAD_READ_MESSAGES_MAX_BYTES,
    ) {
        Ok(v) => v,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };

    let page = match db.read_thread_messages(&meta.id, before_seq, after_seq, limit, max_bytes) {
        Ok(p) => p,
        Err(err) => {
            return CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": 500,
                "error": err.to_string(),
                "caller_thread_id": caller.thread_id,
            }));
        }
    };

    CodexDynamicToolCallResponse::ok_json(&json!({
        "ok": true,
        "view": "messages",
        "caller_thread_id": caller.thread_id,
        "thread_id": meta.id,
        "uri": canonical_uri,
        "title": meta.title,
        "harness": meta.harness.code(),
        "earliest_seq": page.earliest_seq,
        "latest_seq": page.latest_seq,
        "next_before_seq": page.next_before_seq,
        "next_after_seq": page.next_after_seq,
        "has_more": page.has_more,
        "total_bytes": page.total_bytes,
        "max_bytes": page.max_bytes,
        "truncated": page.truncated,
        "messages": page.messages,
    }))
}

/// Parses and strictly validates optional `(model_id, thinking_level)` arguments on
/// `delegate_start` (`V3-04`).
pub fn parse_delegate_model_and_thinking(
    arguments: &Value,
) -> Result<(Option<String>, Option<ThinkingLevel>), String> {
    let raw_model = arguments
        .get("model_id")
        .or_else(|| arguments.get("model"));
    let model_id = match raw_model {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err("argument 'model_id' must not be empty".to_string());
            }
            Some(trimmed.to_string())
        }
        Some(_) => return Err("argument 'model_id' must be a string".to_string()),
    };

    let raw_thinking = arguments
        .get("thinking_level")
        .or_else(|| arguments.get("thinking"));
    let thinking_level = match raw_thinking {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err("argument 'thinking_level' must not be empty".to_string());
            }
            let parsed = ThinkingLevel::from_code(trimmed).ok_or_else(|| {
                format!(
                    "unsupported thinking_level '{trimmed}' (expected off, low, medium, high, xhigh, max, or ultra)"
                )
            })?;
            Some(parsed)
        }
        Some(_) => return Err("argument 'thinking_level' must be a string".to_string()),
    };

    Ok((model_id, thinking_level))
}

/// Parses optional pinned-read arguments `(at_seq/cursor_seq, expected_sha256)` on `thread_read`
/// (`V3-05`).
pub fn parse_thread_read_pin_args(
    arguments: &Value,
) -> Result<(Option<i64>, Option<String>), String> {
    let at_seq = optional_i64_arg(arguments, "at_seq")?;
    let cursor_seq = optional_i64_arg(arguments, "cursor_seq")?;
    if let (Some(a), Some(c)) = (at_seq, cursor_seq)
        && a != c
    {
        return Err(format!(
            "conflicting 'at_seq' ({a}) and 'cursor_seq' ({c})"
        ));
    }
    let pinned_seq = at_seq.or(cursor_seq);

    let expected_sha256 = match arguments.get("expected_sha256") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let normalized = normalize_sha256_hex(s).map_err(|_| {
                format!(
                    "invalid 'expected_sha256' '{}' (expected 64-character hex SHA-256 digest)",
                    s.trim()
                )
            })?;
            Some(normalized)
        }
        Some(_) => return Err("argument 'expected_sha256' must be a string".to_string()),
    };

    Ok((pinned_seq, expected_sha256))
}

/// Parses optional `(watch, watch_timeout_ms)` flags on `delegate_start`.
///
/// Returns:
/// - `Ok(None)` when no watch should be registered;
/// - `Ok(Some(None))` when a lifecycle-bound watch should be registered (`watch: true` without
///   an explicit `watch_timeout_ms`, `WO-032`);
/// - `Ok(Some(Some(timeout_ms)))` when a watch with an explicit normalized timeout should be
///   registered.
pub fn parse_delegate_watch_option(arguments: &Value) -> Result<Option<Option<i64>>, String> {
    let watch_flag = match arguments.get("watch") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("argument 'watch' must be a boolean".to_string()),
    };
    let timeout_raw = match arguments.get("watch_timeout_ms") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .ok_or_else(|| "argument 'watch_timeout_ms' must be an integer".to_string())?,
        ),
    };
    if watch_flag == Some(false) && timeout_raw.is_some() {
        return Err("'watch_timeout_ms' cannot be combined with 'watch: false'".to_string());
    }
    if watch_flag == Some(true) || timeout_raw.is_some() {
        let normalized = normalize_watch_timeout_ms(timeout_raw).map_err(|e| e.to_string())?;
        Ok(Some(normalized))
    } else {
        Ok(None)
    }
}

fn handle_thread_watch(
    db: &mut WorkbenchDb,
    caller: &VerifiedToolCaller,
    arguments: &Value,
    now_ms: i64,
) -> CodexDynamicToolCallResponse {
    let raw_target = match non_empty_str_arg(arguments, "target_thread_id")
        .or_else(|| non_empty_str_arg(arguments, "thread_id"))
        .or_else(|| non_empty_str_arg(arguments, "uri"))
    {
        Some(v) => v,
        None => {
            return invalid_arg_error(
                caller,
                "thread_watch requires non-empty 'target_thread_id' or 'thread_id'",
            );
        }
    };
    let parsed_target = match parse_thread_reference_target(&raw_target) {
        Ok(t) => t,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };
    let notify_thread_id = non_empty_str_arg(arguments, "notify_thread_id")
        .unwrap_or_else(|| caller.thread_id.clone());
    let timeout_ms = match optional_i64_arg(arguments, "timeout_ms")
        .and_then(|opt| match opt {
            Some(v) => Ok(Some(v)),
            None => optional_i64_arg(arguments, "watch_timeout_ms"),
        }) {
        Ok(v) => v,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };
    let delegation_request_id = non_empty_str_arg(arguments, "delegation_request_id")
        .or_else(|| non_empty_str_arg(arguments, "delegation_id"));

    let target_meta = match db.get_thread_metadata(&parsed_target.thread_id, now_ms) {
        Ok(Some(meta)) => meta,
        Ok(None) => {
            return CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": 404,
                "error": "not_found",
                "message": format!("target thread '{}' not found", parsed_target.thread_id),
                "caller_thread_id": caller.thread_id,
            }));
        }
        Err(err) => {
            return CodexDynamicToolCallResponse::err_json(&json!({
                "ok": false,
                "status_code": 500,
                "error": err.to_string(),
                "caller_thread_id": caller.thread_id,
            }));
        }
    };

    // Pure SQLite fallback terminal check (`needsInput` NEVER settles a watch).
    let initial_terminal = if !target_meta.has_pending_interactions()
        && target_meta.state == ThreadRunState::Completed
        && target_meta.harness != HarnessKind::Agy
    {
        let cursor = db
            .read_thread_result(&target_meta.id, 64)
            .ok()
            .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq));
        Some(InitialTerminalSnapshot {
            outcome: WatchTerminalOutcome::Succeeded,
            result_cursor_seq: cursor,
            failure_reason: None,
        })
    } else {
        None
    };

    let req = RegisterWatchRequest {
        delegation_request_id: delegation_request_id.or(target_meta.delegation_request_id),
        target_thread_id: target_meta.id,
        target_host_id: parsed_target.host_id,
        notify_thread_id,
        timeout_ms,
    };

    match register_watch(db, &req, initial_terminal.as_ref(), now_ms) {
        Ok(outcome) => {
            let deduplicated = outcome.is_existing();
            let watch = outcome.record();
            let already_terminal = watch.state == WatchState::PendingDelivery;
            CodexDynamicToolCallResponse::ok_json(&json!({
                "ok": true,
                "deduplicated": deduplicated,
                "already_terminal": already_terminal,
                "caller_thread_id": caller.thread_id,
                "watch": watch,
            }))
        }
        Err(err) => CodexDynamicToolCallResponse::err_json(&json!({
            "ok": false,
            "status_code": err.status_code(),
            "error": err.to_string(),
            "caller_thread_id": caller.thread_id,
        })),
    }
}

fn handle_thread_watches(
    db: &WorkbenchDb,
    caller: &VerifiedToolCaller,
    arguments: &Value,
) -> CodexDynamicToolCallResponse {
    let target_thread_id = non_empty_str_arg(arguments, "target_thread_id")
        .or_else(|| non_empty_str_arg(arguments, "thread_id"));
    let explicit_notify = non_empty_str_arg(arguments, "notify_thread_id");
    let notify_thread_id = if explicit_notify.is_some() {
        explicit_notify
    } else if target_thread_id.is_none() {
        Some(caller.thread_id.clone())
    } else {
        None
    };
    let state = match non_empty_str_arg(arguments, "state") {
        None => None,
        Some(raw) => match WatchState::from_code(&raw) {
            Some(s) => Some(s),
            None => {
                return invalid_arg_error(
                    caller,
                    &format!("unsupported watch state '{raw}'"),
                );
            }
        },
    };
    let include_terminal = arguments
        .get("include_terminal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = match optional_positive_usize_arg(
        arguments,
        "limit",
        50,
        MAX_THREAD_READ_MESSAGE_LIMIT,
    ) {
        Ok(v) => v,
        Err(msg) => return invalid_arg_error(caller, &msg),
    };
    let filter = WatchListFilter {
        target_thread_id,
        notify_thread_id,
        delegation_request_id: non_empty_str_arg(arguments, "delegation_request_id"),
        state,
        include_terminal,
        limit: Some(limit),
    };
    match list_watches(db, &filter) {
        Ok(watches) => CodexDynamicToolCallResponse::ok_json(&json!({
            "ok": true,
            "caller_thread_id": caller.thread_id,
            "caller_principal": caller.caller_principal,
            "watches": watches,
        })),
        Err(err) => CodexDynamicToolCallResponse::err_json(&json!({
            "ok": false,
            "status_code": err.status_code(),
            "error": err.to_string(),
            "caller_thread_id": caller.thread_id,
        })),
    }
}

fn optional_i64_arg(args: &Value, key: &str) -> Result<Option<i64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("argument '{key}' must be an integer")),
    }
}

fn optional_positive_usize_arg(
    args: &Value,
    key: &str,
    default_val: usize,
    max_val: usize,
) -> Result<usize, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default_val),
        Some(v) => {
            let raw = v
                .as_u64()
                .ok_or_else(|| format!("argument '{key}' must be a positive integer"))?;
            if raw == 0 {
                return Err(format!("argument '{key}' must be >= 1"));
            }
            let parsed = usize::try_from(raw).unwrap_or(max_val);
            Ok(parsed.clamp(1, max_val))
        }
    }
}

fn non_empty_str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_harness(raw: &str) -> Option<HarnessKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "codex" => Some(HarnessKind::Codex),
        "pi" => Some(HarnessKind::Pi),
        "agy" => Some(HarnessKind::Agy),
        _ => None,
    }
}

fn invalid_arg_error(caller: &VerifiedToolCaller, message: &str) -> CodexDynamicToolCallResponse {
    CodexDynamicToolCallResponse::err_json(&json!({
        "ok": false,
        "status_code": 400,
        "error": "invalid_arguments",
        "message": message,
        "caller_thread_id": caller.thread_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wo_111_thread_uri_parser_supports_sb_and_legacy_workbench_schemes() {
        assert_eq!(
            ThreadReference::local_uri("thr-111"),
            "sb://local/threads/thr-111"
        );

        for uri in [
            "thr-111",
            "thread://thr-111",
            "thread://local/thr-111",
            "sb://local/threads/thr-111",
            "workbench://local/threads/thr-111",
        ] {
            let parsed = parse_thread_reference_target(uri)
                .unwrap_or_else(|err| panic!("expected local URI '{uri}' to parse: {err}"));
            assert_eq!(parsed.thread_id, "thr-111", "{uri}");
            assert_eq!(parsed.host_id, None, "{uri}");
        }

        for uri in [
            "thread://office-pc/rthr-42",
            "sb://office-pc/threads/rthr-42",
            "workbench://office-pc/threads/rthr-42",
        ] {
            let parsed = parse_thread_reference_target(uri)
                .unwrap_or_else(|err| panic!("expected remote URI '{uri}' to parse: {err}"));
            assert_eq!(parsed.thread_id, "rthr-42", "{uri}");
            assert_eq!(parsed.host_id.as_deref(), Some("office-pc"), "{uri}");
        }

        for bad in [
            "",
            "thread://",
            "sb://local/threads/",
            "workbench://local/threads/",
            "sb://local/threads/a/b",
            "workbench://local/threads/a/b",
            "sb://unknown/foo",
            "http://example.com/threads/thr-1",
        ] {
            assert!(
                parse_thread_reference_target(bad).is_err(),
                "expected invalid URI '{bad}' to be rejected"
            );
        }

        let reference = ThreadReference::local("thr-111", "参考会话", HarnessKind::Pi);
        let formatted = format_prompt_with_thread_references("继续", &[reference]);
        assert!(formatted.contains("sb-cli thread read"));
        assert!(!formatted.contains("workbench-cli"));
    }
}
