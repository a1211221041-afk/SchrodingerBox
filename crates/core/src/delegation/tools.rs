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
    compute_payload_hash, get_delegation, get_delegation_by_key, list_delegations,
    register_delegation,
};
use crate::harness::codex::CodexDynamicToolCallResponse;
use crate::model::{HarnessKind, ThreadReference, sanitize_reference_short_label};
use crate::store::WorkbenchDb;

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
/// - `workbench://local/threads/<thread_id>` -> local legacy chip URI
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
    if let Some(rest) = trimmed.strip_prefix("workbench://") {
        if let Some(tid) = rest.strip_prefix("local/threads/") {
            let tid = tid.trim().trim_matches('/');
            if tid.is_empty() || tid.contains('/') {
                return Err(format!("invalid workbench thread URI '{trimmed}'"));
            }
            return Ok(ParsedThreadTarget {
                thread_id: tid.to_string(),
                host_id: None,
            });
        }
        return Err(format!("unsupported workbench URI '{trimmed}'"));
    }
    if trimmed.contains("://") {
        return Err(format!("unsupported thread URI scheme in '{trimmed}'"));
    }
    Ok(ParsedThreadTarget {
        thread_id: trimmed.to_string(),
        host_id: None,
    })
}

/// Formats a prompt with lightweight, on-demand thread reference hints (`M4-09`).
///
/// Strictly:
/// - Returns `user_text` unchanged when `references` is empty.
/// - Appends ONLY deduplicated short labels, canonical URIs (`thread://<id>` or
///   `thread://<host>/<id>`), and concise on-demand read instructions (`thread_read` for Codex,
///   `workbench-cli thread read` for Pi/agy).
/// - NEVER inlines referenced transcript history and NEVER fabricates turn counts.
pub fn format_prompt_with_thread_references(
    user_text: &str,
    references: &[ThreadReference],
) -> String {
    if references.is_empty() {
        return user_text.to_string();
    }

    let mut seen: HashSet<(Option<String>, String)> = HashSet::new();
    let mut lines: Vec<String> = Vec::new();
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
        if !seen.insert((host_key, tid.to_string())) {
            continue;
        }
        let short_label = sanitize_reference_short_label(&reference.title);
        let canonical_uri = reference.canonical_uri();
        lines.push(format!(
            "- [{short_label}] ({}) {canonical_uri}",
            reference.harness.label()
        ));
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
        "Read on demand via `thread_read` (Codex) or `workbench-cli thread read --thread-id <uri> --view result|messages` (Pi/agy).",
    );

    if user_text.trim().is_empty() {
        block
    } else {
        format!("{block}\n\n{user_text}")
    }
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
        .unwrap_or_else(|| caller.workspace_id.clone());
    let target_host_id = non_empty_str_arg(arguments, "target_host_id");

    let canonical_payload = json!({
        "workspace_id": workspace_id,
        "harness": harness.code(),
        "target_host_id": target_host_id,
        "prompt": prompt,
    })
    .to_string();
    let payload_hash = compute_payload_hash(&canonical_payload);

    // Strictly use verified protocol-bound caller identity; never read caller_* from `arguments`.
    let req = RegisterDelegationRequest {
        caller_principal: caller.caller_principal.clone(),
        request_id,
        payload_hash,
        parent_thread_id: Some(caller.thread_id.clone()),
        target_host_id,
        workspace_id,
        harness,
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
    let raw_target = match non_empty_str_arg(arguments, "thread_id")
        .or_else(|| non_empty_str_arg(arguments, "uri"))
    {
        Some(v) => v,
        None => {
            return invalid_arg_error(
                caller,
                "thread_read requires non-empty string 'thread_id' (raw ID or thread:// URI)",
            );
        }
    };

    let parsed_target = match parse_thread_reference_target(&raw_target) {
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

        return CodexDynamicToolCallResponse::ok_json(&json!({
            "ok": true,
            "view": "result",
            "caller_thread_id": caller.thread_id,
            "thread_id": meta.id,
            "uri": canonical_uri,
            "title": meta.title,
            "harness": meta.harness.code(),
            "latest_seq": result_view.latest_seq,
            "max_bytes": result_view.max_bytes,
            "result": result_view.result,
        }));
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
