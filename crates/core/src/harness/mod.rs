//! Local Harness protocol adapters (`M1-04` Codex app-server stdio core; `M2-01` Pi RPC stdio core; `M3-01`–`M3-04` agy ACP & background wake core).

pub mod agy;
pub mod agy_background;
pub mod codex;
pub mod pi;

use std::ffi::OsStr;
use std::fmt;
use std::process::Command;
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

/// Foreign host environment variable prefix stripped from all spawned Harness child processes
/// (`WO-031`) so inherited external-host control variables never hijack local workbench delegations.
pub const FOREIGN_HOST_ENV_PREFIX: &str = "CODEXHOST_";

/// Native GPUI Harness Workbench system instructions injected into Pi (`--append-system-prompt`)
/// and agy ACP (`_meta.antigravity.systemPrompt.append`).
///
/// Kept single-line and free of Windows `cmd.exe` batch metacharacters (`|`, `&`, `<`, `>`, `%`,
/// `^`, `!`, `"`) so it survives `.cmd`/`.bat` shims (`pi.cmd`) verbatim without truncation.
pub const WORKBENCH_CLI_SYSTEM_INSTRUCTIONS: &str = concat!(
    "You are running inside GPUI Harness Workbench. ",
    "Session control environment variables WORKBENCH_CLI_PATH, WORKBENCH_CONTROL_PIPE, ",
    "WORKBENCH_SESSION_TOKEN, and WORKBENCH_PARENT_PID are already configured for this session. ",
    "When the user asks to delegate a task to a sub-agent or child session, or asks to read or message ",
    "another thread (including thread:// or workbench://local/threads/ URIs), you MUST run the executable ",
    "at $WORKBENCH_CLI_PATH (in PowerShell use $env:WORKBENCH_CLI_PATH) through your shell tool rather than ",
    "any external host CLI. ",
    "Real workbench-cli subcommands: ",
    "delegate start --prompt TEXT [--harness codex/pi/agy] [--request-id ID] [--workspace ID] [--host ID] [--watch true] [--watch-timeout-ms MS]; ",
    "thread status [--delegation-id ID] [--request-id ID] [--thread-id ID] [--limit N]; ",
    "thread read --thread-id ID_OR_URI [--view result/messages] [--host ID] [--workspace ID] [--before-seq SEQ] [--after-seq SEQ] [--limit N] [--max-bytes N]; ",
    "thread send --thread-id ID_OR_URI --message TEXT [--host ID] [--workspace ID]; ",
    "thread watch --thread-id ID_OR_URI [--notify-thread-id ID] [--watch-timeout-ms MS] [--delegation-id ID]; ",
    "thread watches [--thread-id ID] [--notify-thread-id ID] [--state STATE] [--include-terminal] [--limit N]; ",
    "thread cancel [--delegation-id ID] [--request-id ID] [--thread-id ID_OR_URI] [--host ID] [--reason TEXT]. ",
    "Use --format compact for compact JSON or --help for full usage. ",
    "Keep all WORKBENCH_* environment variables intact, never print WORKBENCH_SESSION_TOKEN, ",
    "and always report the returned child thread_id and delegation_id clearly in your final reply."
);

/// Returns the native GPUI Harness Workbench system prompt instructions for Pi and agy sessions.
pub const fn workbench_cli_system_instructions() -> &'static str {
    WORKBENCH_CLI_SYSTEM_INSTRUCTIONS
}

/// Returns `true` when `key` starts with [`FOREIGN_HOST_ENV_PREFIX`] (ASCII case-insensitive).
pub fn is_foreign_host_env_key(key: &OsStr) -> bool {
    let bytes = key.as_encoded_bytes();
    let prefix = FOREIGN_HOST_ENV_PREFIX.as_bytes();
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Removes every inherited `CODEXHOST_*` environment variable (ASCII case-insensitive) from `cmd`
/// while preserving `WORKBENCH_*` and all other environment variables.
pub fn strip_foreign_host_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if is_foreign_host_env_key(&key) {
            cmd.env_remove(&key);
        }
    }
}

/// Applies explicit per-session environment variables onto `cmd` after stripping inherited
/// `CODEXHOST_*` keys, also refusing to re-introduce any `CODEXHOST_*` entries from `extra_env`.
pub fn apply_sanitized_harness_env(cmd: &mut Command, extra_env: &[(String, String)]) {
    strip_foreign_host_env(cmd);
    for (key, value) in extra_env {
        if !is_foreign_host_env_key(OsStr::new(key)) {
            cmd.env(key, value);
        }
    }
}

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

/// Maps workbench [`ThinkingLevel`] to Pi RPC `set_thinking_level` wire values.
pub const fn pi_thinking_level_str(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Max => "xhigh",
    }
}

/// Parses Pi RPC thinking-level strings (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
pub fn thinking_level_from_pi(raw: &str) -> Option<ThinkingLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Some(ThinkingLevel::Off),
        "minimal" | "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" | "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

/// Maps workbench [`ThinkingLevel`] to agy ACP `thought_level` config option values.
pub const fn agy_thought_level_str(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Max => "xhigh",
    }
}

/// Parses agy ACP `thought_level` values (`off`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
pub fn thinking_level_from_agy(raw: &str) -> Option<ThinkingLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(ThinkingLevel::Off),
        "minimal" | "low" => Some(ThinkingLevel::Low),
        "medium" | "med" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" | "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Mutex;

    use super::*;
    use crate::harness::agy::{self, AgyLaunchConfig};
    use crate::harness::codex::{self, CodexLaunchConfig};
    use crate::harness::pi::{self, PiLaunchConfig};

    static ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct ScopedEnvVars {
        saved: Vec<(OsString, Option<OsString>)>,
    }

    impl ScopedEnvVars {
        fn set(pairs: &[(&str, &str)]) -> Self {
            let mut saved = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                let key = OsString::from(k);
                let prev = std::env::var_os(&key);
                saved.push((key, prev));
                // SAFETY: guarded by `ENV_TEST_LOCK` within unit tests.
                unsafe {
                    std::env::set_var(k, v);
                }
            }
            Self { saved }
        }
    }

    impl Drop for ScopedEnvVars {
        fn drop(&mut self) {
            for (k, prev) in self.saved.drain(..).rev() {
                // SAFETY: guarded by `ENV_TEST_LOCK` within unit tests.
                unsafe {
                    match prev {
                        Some(v) => std::env::set_var(&k, v),
                        None => std::env::remove_var(&k),
                    }
                }
            }
        }
    }

    fn assert_command_strips_codexhost_and_keeps_workbench(cmd: &Command) {
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        for injected in [
            "CODEXHOST_CLI_PATH",
            "codexhost_runtime_token",
            "CodexHost_Thread_Id",
        ] {
            let found = envs
                .iter()
                .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(injected));
            assert!(
                matches!(found, Some((_, None))),
                "expected '{injected}' to be explicitly removed on Command, got: {found:?}"
            );
        }
        // Explicitly passed CODEXHOST_* in config.env must also never survive.
        assert!(
            !envs.iter().any(|(k, v)| {
                v.is_some()
                    && k.to_string_lossy()
                        .eq_ignore_ascii_case("CODEXHOST_SMUGGLED")
            }),
            "smuggled CODEXHOST_* in extra_env must never be set on Command"
        );
        for (expected_k, expected_v) in [
            ("WORKBENCH_CONTROL_PIPE", r"\\.\pipe\test-ctrl"),
            ("WORKBENCH_SESSION_TOKEN", "wb-tok-123"),
            ("WORKBENCH_CLI_PATH", r"C:\wb\workbench-cli.exe"),
            ("WORKBENCH_PARENT_PID", "4242"),
        ] {
            let found = envs
                .iter()
                .find(|(k, _)| k.to_string_lossy() == expected_k);
            assert_eq!(
                found.and_then(|(_, v)| *v).map(|v| v.to_string_lossy()),
                Some(std::borrow::Cow::Borrowed(expected_v)),
                "expected {expected_k} to remain intact on Command"
            );
        }
    }

    #[test]
    fn strip_foreign_host_env_removes_all_codexhost_case_insensitively_and_preserves_workbench() {
        let _lock = ENV_TEST_LOCK.lock().unwrap();
        let _guard = ScopedEnvVars::set(&[
            ("CODEXHOST_CLI_PATH", r"C:\foreign\codexhost.exe"),
            ("codexhost_runtime_token", "foreign-secret"),
            ("CodexHost_Thread_Id", "foreign-thread-1"),
            ("WORKBENCH_HOST_INHERITED", "keep-me"),
        ]);

        let extra_env = vec![
            (
                "WORKBENCH_CONTROL_PIPE".to_string(),
                r"\\.\pipe\test-ctrl".to_string(),
            ),
            (
                "WORKBENCH_SESSION_TOKEN".to_string(),
                "wb-tok-123".to_string(),
            ),
            (
                "WORKBENCH_CLI_PATH".to_string(),
                r"C:\wb\workbench-cli.exe".to_string(),
            ),
            ("WORKBENCH_PARENT_PID".to_string(), "4242".to_string()),
            (
                "CODEXHOST_SMUGGLED".to_string(),
                "must-not-pass".to_string(),
            ),
        ];

        let pi_cfg = PiLaunchConfig::for_binary(PathBuf::from("node")).with_env_vars(&extra_env);
        let pi_cmd = pi::build_spawn_command(&pi_cfg);
        assert_command_strips_codexhost_and_keeps_workbench(&pi_cmd);

        let agy_cfg = AgyLaunchConfig::for_binary(PathBuf::from("node")).with_env_vars(&extra_env);
        let agy_cmd = agy::build_spawn_command(&agy_cfg);
        assert_command_strips_codexhost_and_keeps_workbench(&agy_cmd);

        let mut codex_cfg = CodexLaunchConfig::for_binary(PathBuf::from("node"));
        codex_cfg.env = extra_env.clone();
        let codex_cmd = codex::build_spawn_command(&codex_cfg);
        assert_command_strips_codexhost_and_keeps_workbench(&codex_cmd);

        // End-to-end OS child process check: verify actual spawned child sees zero CODEXHOST_*
        // and all WORKBENCH_* variables.
        let probe_cfg = CodexLaunchConfig {
            program: PathBuf::from("node"),
            args: vec![
                "-e".to_string(),
                "process.stdout.write(JSON.stringify(process.env))".to_string(),
            ],
            cwd: None,
            env: extra_env,
        };
        let mut probe_cmd = codex::build_spawn_command(&probe_cfg);
        let output = probe_cmd.output().expect("spawn node env probe");
        assert!(output.status.success(), "node env probe exited non-zero");
        let child_env: serde_json::Map<String, Value> =
            serde_json::from_slice(&output.stdout).expect("parse child process.env JSON");
        assert!(
            !child_env
                .keys()
                .any(|k| k.to_ascii_uppercase().starts_with(FOREIGN_HOST_ENV_PREFIX)),
            "spawned child must not inherit any CODEXHOST_* env vars, got keys: {:?}",
            child_env
                .keys()
                .filter(|k| k.to_ascii_uppercase().starts_with(FOREIGN_HOST_ENV_PREFIX))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            child_env
                .get("WORKBENCH_CONTROL_PIPE")
                .and_then(Value::as_str),
            Some(r"\\.\pipe\test-ctrl")
        );
        assert_eq!(
            child_env
                .get("WORKBENCH_SESSION_TOKEN")
                .and_then(Value::as_str),
            Some("wb-tok-123")
        );
        assert_eq!(
            child_env.get("WORKBENCH_CLI_PATH").and_then(Value::as_str),
            Some(r"C:\wb\workbench-cli.exe")
        );
        assert_eq!(
            child_env
                .get("WORKBENCH_PARENT_PID")
                .and_then(Value::as_str),
            Some("4242")
        );
        assert_eq!(
            child_env
                .get("WORKBENCH_HOST_INHERITED")
                .and_then(Value::as_str),
            Some("keep-me")
        );
    }

    #[test]
    fn workbench_cli_system_instructions_are_cmd_safe_and_free_of_foreign_host_references() {
        let prompt = workbench_cli_system_instructions();
        assert!(!prompt.trim().is_empty());
        assert!(
            !prompt.to_ascii_lowercase().contains("codexhost"),
            "native workbench instructions must never mention CodexHost"
        );
        for forbidden in ['\n', '\r', '|', '&', '<', '>', '%', '^', '!', '"'] {
            assert!(
                !prompt.contains(forbidden),
                "native workbench instructions must avoid cmd.exe metacharacter {forbidden:?}"
            );
        }
        for required in [
            "GPUI Harness Workbench",
            "WORKBENCH_CLI_PATH",
            "WORKBENCH_CONTROL_PIPE",
            "WORKBENCH_SESSION_TOKEN",
            "WORKBENCH_PARENT_PID",
            "thread://",
            "workbench://local/threads/",
            "delegate start --prompt",
            "thread status",
            "thread read --thread-id",
            "thread send --thread-id",
            "thread watch --thread-id",
            "thread watches",
            "thread cancel",
            "thread_id",
        ] {
            assert!(
                prompt.contains(required),
                "native workbench instructions missing required guidance token: {required}"
            );
        }

        // Verify verbatim survival through a real Windows `.cmd` batch shim (`cmd.exe /d /v:off /c`).
        #[cfg(windows)]
        {
            let dir = std::env::temp_dir().join(format!(
                "gpui-workbench-cmd-shim-test-{}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            let js_path = dir.join("echo-argv.mjs");
            let cmd_path = dir.join("fake-pi.cmd");
            std::fs::write(
                &js_path,
                "process.stdout.write(JSON.stringify(process.argv.slice(2)));",
            )
            .unwrap();
            std::fs::write(
                &cmd_path,
                format!("@ECHO off\r\nnode \"{}\" %*\r\n", js_path.display()),
            )
            .unwrap();

            let cfg = PiLaunchConfig::for_binary(cmd_path.clone())
                .with_append_system_prompt(workbench_cli_system_instructions());
            let mut cmd = pi::build_spawn_command(&cfg);
            let out = cmd.output().expect("spawn fake-pi.cmd shim");
            assert!(out.status.success(), "fake-pi.cmd shim failed");
            let argv: Vec<String> =
                serde_json::from_slice(&out.stdout).expect("parse argv JSON from cmd shim");
            let flag_idx = argv
                .iter()
                .position(|a| a == "--append-system-prompt")
                .expect("--append-system-prompt missing from argv");
            assert_eq!(
                argv.get(flag_idx + 1).map(String::as_str),
                Some(workbench_cli_system_instructions()),
                "system prompt text must survive Windows .cmd shim verbatim"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
