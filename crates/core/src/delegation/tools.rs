//! Host-side dispatcher for native Codex `dynamicTools` (`item/tool/call`, `M4-03`).
//!
//! Security invariant:
//! - Caller identity (`thread_id`, `workspace_id`, `caller_principal`) is ALWAYS supplied by
//!   `CoreWorker` after verifying the protocol frame's `native_thread_id`, connection generation,
//!   and active turn binding.
//! - Any `caller_thread_id`, `caller_principal`, or `parent_thread_id` field smuggled inside
//!   model-supplied `arguments` is strictly ignored.

use serde_json::{Value, json};

use crate::delegation::{
    DelegationListFilter, RegisterDelegationOutcome, RegisterDelegationRequest,
    compute_payload_hash, get_delegation, get_delegation_by_key, list_delegations,
    register_delegation,
};
use crate::harness::codex::CodexDynamicToolCallResponse;
use crate::model::{HarnessKind, TranscriptItem};
use crate::store::WorkbenchDb;

/// Default UTF-8 byte cap for minimal `thread_read` (`view = "result"`) before `M4-09` adds
/// caller-configurable pagination cursors and explicit byte budgets.
const DEFAULT_THREAD_READ_RESULT_MAX_BYTES: usize = 32 * 1024;
const DEFAULT_THREAD_READ_MESSAGE_LIMIT: usize = 20;
const MAX_THREAD_READ_MESSAGE_LIMIT: usize = 100;
const MAX_RESULT_SCAN_PAGES: usize = 8;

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
    let target_thread_id = match non_empty_str_arg(arguments, "thread_id") {
        Some(v) => v,
        None => {
            return invalid_arg_error(caller, "thread_read requires non-empty string 'thread_id'");
        }
    };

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

    if view == "result" {
        let mut page = match db.load_transcript_tail(&target_thread_id, 64) {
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
        let latest_seq = page.latest_seq;
        let mut found: Option<Value> = None;

        for _ in 0..MAX_RESULT_SCAN_PAGES {
            for seq_item in page.items.iter().rev() {
                if let TranscriptItem::AssistantMessage {
                    id,
                    content,
                    timestamp,
                    is_streaming: false,
                    ..
                } = &seq_item.item
                {
                    let (snippet, truncated) =
                        truncate_utf8(content, DEFAULT_THREAD_READ_RESULT_MAX_BYTES);
                    found = Some(json!({
                        "item_seq": seq_item.item_seq,
                        "item_id": id,
                        "content": snippet,
                        "timestamp": timestamp,
                        "truncated": truncated,
                    }));
                    break;
                }
            }
            if found.is_some() || !page.has_more {
                break;
            }
            let Some(earliest) = page.earliest_seq else {
                break;
            };
            match db.load_transcript_before(&target_thread_id, earliest, 64) {
                Ok(prev) if !prev.items.is_empty() => page = prev,
                _ => break,
            }
        }

        return CodexDynamicToolCallResponse::ok_json(&json!({
            "ok": true,
            "view": "result",
            "caller_thread_id": caller.thread_id,
            "thread_id": meta.id,
            "title": meta.title,
            "harness": meta.harness.code(),
            "latest_seq": latest_seq,
            "result": found,
        }));
    }

    // Minimal `messages` view (user & finalized assistant messages ordered ascending by `item_seq`).
    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .map(|v| v.clamp(1, MAX_THREAD_READ_MESSAGE_LIMIT))
        .unwrap_or(DEFAULT_THREAD_READ_MESSAGE_LIMIT);
    let fetch_size = (limit * 3).clamp(32, 300);
    let page = match db.load_transcript_tail(&target_thread_id, fetch_size) {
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

    let mut messages: Vec<Value> = page
        .items
        .into_iter()
        .filter_map(|seq_item| match seq_item.item {
            TranscriptItem::UserMessage {
                id,
                content,
                timestamp,
            } => Some(json!({
                "item_seq": seq_item.item_seq,
                "item_id": id,
                "role": "user",
                "content": content,
                "timestamp": timestamp,
            })),
            TranscriptItem::AssistantMessage {
                id,
                content,
                timestamp,
                is_streaming: false,
                ..
            } => Some(json!({
                "item_seq": seq_item.item_seq,
                "item_id": id,
                "role": "assistant",
                "content": content,
                "timestamp": timestamp,
            })),
            _ => None,
        })
        .collect();

    let trimmed_for_limit = messages.len() > limit;
    if trimmed_for_limit {
        let keep_from = messages.len() - limit;
        messages.drain(..keep_from);
    }
    let earliest_seq = messages
        .first()
        .and_then(|m| m.get("item_seq"))
        .and_then(Value::as_i64);
    let latest_seq = messages
        .last()
        .and_then(|m| m.get("item_seq"))
        .and_then(Value::as_i64);

    CodexDynamicToolCallResponse::ok_json(&json!({
        "ok": true,
        "view": "messages",
        "caller_thread_id": caller.thread_id,
        "thread_id": meta.id,
        "title": meta.title,
        "harness": meta.harness.code(),
        "earliest_seq": earliest_seq,
        "latest_seq": latest_seq,
        "has_more": page.has_more || trimmed_for_limit,
        "messages": messages,
    }))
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

fn truncate_utf8(input: &str, max_bytes: usize) -> (&str, bool) {
    if input.len() <= max_bytes {
        return (input, false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (&input[..end], true)
}
