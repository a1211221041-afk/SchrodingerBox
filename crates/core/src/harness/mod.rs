//! Local Harness protocol adapters (`M1-04` Codex app-server stdio core; reserved for Pi / agy).

pub mod codex;

use std::fmt;
use std::sync::Arc;

use serde_json::Value;

use crate::model::ThinkingLevel;

/// Error returned by a local Harness adapter or its JSON-RPC stdio transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessError {
    pub message: String,
    pub rpc_code: Option<i64>,
}

impl HarnessError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rpc_code: None,
        }
    }

    pub fn rpc(code: i64, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            rpc_code: Some(code),
        }
    }
}

impl fmt::Display for HarnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.rpc_code {
            Some(code) => write!(f, "JSON-RPC error {code}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for HarnessError {}

/// Response produced by a [`ServerRequestHandler`] for a server-initiated JSON-RPC request.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerRequestResponse {
    /// Successful JSON-RPC `result` payload.
    Result(Value),
    /// Protocol-level JSON-RPC `error` reply (e.g. `-32601` Method not found).
    Error {
        code: i64,
        message: String,
        data: Option<Value>,
    },
}

/// Extension callback hook for bidirectional ServerRequests (full 10-method registry arrives in M1-05).
///
/// Arguments are `(request_id, method, params)`.
pub type ServerRequestHandler =
    Arc<dyn Fn(&Value, &str, &Value) -> ServerRequestResponse + Send + Sync>;

/// Standard JSON-RPC `-32601` Method not found error code.
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;

/// Maps workbench [`ThinkingLevel`] to Codex `ReasoningEffort` strings accepted by `turn/start`.
pub const fn codex_reasoning_effort(level: Option<ThinkingLevel>) -> Option<&'static str> {
    match level {
        Some(ThinkingLevel::Off) | None => None,
        Some(ThinkingLevel::Low) => Some("low"),
        Some(ThinkingLevel::Medium) => Some("medium"),
        Some(ThinkingLevel::High) => Some("high"),
        Some(ThinkingLevel::Max) => Some("xhigh"),
    }
}
