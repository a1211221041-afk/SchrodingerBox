//! Local Harness protocol adapters (`M1-04` Codex app-server stdio core; `M2-01` Pi RPC stdio core; `M3-01`–`M3-04` agy ACP & background wake core).

pub mod agy;
pub mod agy_background;
pub mod agy_rollback;
pub mod agy_usage;
pub mod bili;
pub mod codex;
pub mod local_sessions;
pub mod pi;
pub mod pricing;

use std::ffi::OsStr;
use std::fmt;
use std::process::Command;
use std::sync::Arc;

use serde_json::Value;

use crate::control::{
    ENV_SB_CLI_PATH, ENV_SB_CONTROL_PIPE, ENV_SB_SESSION_TOKEN, ENV_WORKBENCH_CLI_PATH,
    ENV_WORKBENCH_CONTROL_PIPE, ENV_WORKBENCH_SESSION_TOKEN,
};
use crate::model::ThinkingLevel;
use crate::process::{ENV_SB_PARENT_PID, ENV_WORKBENCH_PARENT_PID};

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

/// Native SchrodingerBox system instructions injected into Pi (`--append-system-prompt`)
/// and agy ACP (`_meta.antigravity.systemPrompt.append`).
///
/// Kept single-line and free of Windows `cmd.exe` batch metacharacters (`|`, `&`, `<`, `>`, `%`,
/// `^`, `!`, `"`) so it survives `.cmd`/`.bat` shims (`pi.cmd`) verbatim without truncation.
pub const WORKBENCH_CLI_SYSTEM_INSTRUCTIONS: &str = concat!(
    "You are running inside SchrodingerBox. ",
    "Session control environment variables SB_CLI_PATH, SB_CONTROL_PIPE, ",
    "SB_SESSION_TOKEN, and SB_PARENT_PID are already configured for this session. ",
    "When the user asks to delegate a task to a sub-agent or child session, or asks to read or message ",
    "another thread (including thread:// or sb://local/threads/ URIs), you MUST run the executable ",
    "at $SB_CLI_PATH (in PowerShell use $env:SB_CLI_PATH) through your shell tool rather than ",
    "any external host CLI. ",
    "Real sb-cli subcommands: ",
    "delegate start --prompt TEXT [--harness codex/pi/agy] [--model ID] [--thinking off/low/medium/high/xhigh/max/ultra] [--request-id ID] [--workspace ID] [--host ID] [--watch true] [--watch-timeout-ms MS]; ",
    "thread status [--delegation-id ID] [--request-id ID] [--thread-id ID] [--limit N]; ",
    "thread read --thread-id ID_OR_URI [--view result/messages] [--at-seq SEQ] [--expected-sha256 HEX] [--host ID] [--workspace ID] [--before-seq SEQ] [--after-seq SEQ] [--limit N] [--max-bytes N]; ",
    "thread send --thread-id ID_OR_URI --message TEXT [--host ID] [--workspace ID]; ",
    "thread watch --thread-id ID_OR_URI [--notify-thread-id ID] [--watch-timeout-ms MS] [--delegation-id ID]; ",
    "thread watches [--thread-id ID] [--notify-thread-id ID] [--state STATE] [--include-terminal] [--limit N]; ",
    "thread cancel [--delegation-id ID] [--request-id ID] [--thread-id ID_OR_URI] [--host ID] [--reason TEXT]. ",
    "Use --format compact for compact JSON or --help for full usage. ",
    "Keep all SB_* and WORKBENCH_* environment variables intact, never print SB_SESSION_TOKEN or WORKBENCH_SESSION_TOKEN, ",
    "and always report the returned child thread_id and delegation_id clearly in your final reply."
);

/// Returns the native SchrodingerBox system prompt instructions for Pi and agy sessions.
pub const fn workbench_cli_system_instructions() -> &'static str {
    WORKBENCH_CLI_SYSTEM_INSTRUCTIONS
}

const SESSION_CONTROL_ENV_KEYS: &[&str] = &[
    ENV_SB_CONTROL_PIPE,
    ENV_SB_SESSION_TOKEN,
    ENV_SB_CLI_PATH,
    ENV_SB_PARENT_PID,
    ENV_WORKBENCH_CONTROL_PIPE,
    ENV_WORKBENCH_SESSION_TOKEN,
    ENV_WORKBENCH_CLI_PATH,
    ENV_WORKBENCH_PARENT_PID,
];

fn is_session_control_env_key(key: &OsStr) -> bool {
    let bytes = key.as_encoded_bytes();
    SESSION_CONTROL_ENV_KEYS.iter().any(|k| {
        let kb = k.as_bytes();
        bytes.len() == kb.len() && bytes.eq_ignore_ascii_case(kb)
    })
}

/// Returns `true` when `key` starts with [`FOREIGN_HOST_ENV_PREFIX`] (ASCII case-insensitive).
pub fn is_foreign_host_env_key(key: &OsStr) -> bool {
    let bytes = key.as_encoded_bytes();
    let prefix = FOREIGN_HOST_ENV_PREFIX.as_bytes();
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Removes every inherited `CODEXHOST_*` environment variable (ASCII case-insensitive) from `cmd`
/// while preserving `SB_*`, `WORKBENCH_*`, and all other environment variables.
pub fn strip_foreign_host_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if is_foreign_host_env_key(&key) {
            cmd.env_remove(&key);
        }
    }
}

/// Removes inherited `SB_*` and `WORKBENCH_*` session control variables from `cmd` so an outer
/// host's control pipe or bearer token never leaks into child subprocesses unless explicitly
/// re-injected via `extra_env`.
pub fn strip_inherited_session_control_env(cmd: &mut Command) {
    for key in SESSION_CONTROL_ENV_KEYS {
        cmd.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if is_session_control_env_key(&key) {
            cmd.env_remove(&key);
        }
    }
}

/// Applies explicit per-session environment variables onto `cmd` after stripping inherited
/// `CODEXHOST_*` keys and inherited session control credentials (`SB_*` / `WORKBENCH_*`),
/// also refusing to re-introduce any `CODEXHOST_*` entries from `extra_env`.
///
/// If no explicit proxy is set, use the desktop settings from GNOME, macOS or Windows.
/// On macOS, also extend the child PATH for CLI scripts that resolve node via /usr/bin/env.
pub fn apply_sanitized_harness_env(cmd: &mut Command, extra_env: &[(String, String)]) {
    strip_foreign_host_env(cmd);
    strip_inherited_session_control_env(cmd);
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        if !has_explicit_proxy_env(extra_env) {
            let skip_no_proxy = has_explicit_no_proxy_env(extra_env);
            #[cfg(target_os = "linux")]
            let detected = detect_linux_desktop_proxy_env();
            #[cfg(target_os = "macos")]
            let detected = detect_macos_desktop_proxy_env();
            #[cfg(windows)]
            let detected = detect_windows_desktop_proxy_env();
            for (key, value) in detected {
                if skip_no_proxy && key.eq_ignore_ascii_case("NO_PROXY") {
                    continue;
                }
                cmd.env(key, value);
            }
        }
    }
    for (key, value) in extra_env {
        if !is_foreign_host_env_key(OsStr::new(key)) {
            cmd.env(key, value);
        }
    }
    #[cfg(target_os = "macos")]
    {
        use crate::process::discovery::{harness_search_path, macos_search_path};

        let path = match cmd.get_envs().find(|(key, _)| *key == "PATH") {
            Some((_, value)) => macos_search_path(value, std::env::home_dir().as_deref()),
            None => harness_search_path(),
        };
        if let Some(path) = path {
            cmd.env("PATH", path);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
fn has_explicit_proxy_env(extra_env: &[(String, String)]) -> bool {
    const PROXY_KEYS: &[&str] = &[
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    let in_process_env = PROXY_KEYS.iter().any(|key| {
        std::env::var_os(key)
            .and_then(|v| v.into_string().ok())
            .is_some_and(|v| !v.trim().is_empty())
    });
    if in_process_env {
        return true;
    }
    extra_env.iter().any(|(k, v)| {
        !v.trim().is_empty() && PROXY_KEYS.iter().any(|pk| k.eq_ignore_ascii_case(pk))
    })
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
fn has_explicit_no_proxy_env(extra_env: &[(String, String)]) -> bool {
    const NO_PROXY_KEYS: &[&str] = &["NO_PROXY", "no_proxy"];
    let in_process_env = NO_PROXY_KEYS.iter().any(|key| {
        std::env::var_os(key)
            .and_then(|v| v.into_string().ok())
            .is_some_and(|v| !v.trim().is_empty())
    });
    if in_process_env {
        return true;
    }
    extra_env.iter().any(|(k, v)| {
        !v.trim().is_empty() && NO_PROXY_KEYS.iter().any(|pk| k.eq_ignore_ascii_case(pk))
    })
}

#[cfg(any(windows, test))]
fn normalize_windows_proxy_url(raw: &str, default_scheme: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") {
        Some(trimmed.to_string())
    } else {
        Some(format!("{default_scheme}://{trimmed}"))
    }
}

/// Parses Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings` proxy
/// values (`ProxyEnable`, `ProxyServer`, `ProxyOverride`) into standard proxy environment
/// variables.
#[cfg(any(windows, test))]
pub(crate) fn parse_windows_internet_settings(
    proxy_enable: u32,
    proxy_server: Option<&str>,
    proxy_override: Option<&str>,
) -> Vec<(String, String)> {
    if proxy_enable == 0 {
        return Vec::new();
    }
    let Some(raw_server) = proxy_server.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };

    let mut http_url: Option<String> = None;
    let mut https_url: Option<String> = None;
    let mut socks_url: Option<String> = None;

    if raw_server.contains('=') {
        for entry in raw_server.split(';') {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((proto, addr)) = trimmed.split_once('=') else {
                continue;
            };
            match proto.trim().to_ascii_lowercase().as_str() {
                "http" => http_url = normalize_windows_proxy_url(addr, "http"),
                "https" => https_url = normalize_windows_proxy_url(addr, "http"),
                "socks" | "socks5" => socks_url = normalize_windows_proxy_url(addr, "socks5"),
                "socks4" => socks_url = normalize_windows_proxy_url(addr, "socks4"),
                _ => {}
            }
        }
    } else if let Some(url) = normalize_windows_proxy_url(raw_server, "http") {
        http_url = Some(url.clone());
        https_url = Some(url);
    }

    let mut vars = Vec::new();
    if let Some(url) = http_url {
        vars.push(("HTTP_PROXY".to_string(), url.clone()));
        vars.push(("http_proxy".to_string(), url));
    }
    if let Some(url) = https_url {
        vars.push(("HTTPS_PROXY".to_string(), url.clone()));
        vars.push(("https_proxy".to_string(), url));
    }
    if let Some(url) = socks_url {
        vars.push(("ALL_PROXY".to_string(), url.clone()));
        vars.push(("all_proxy".to_string(), url));
    }
    if !vars.is_empty()
        && let Some(raw_override) = proxy_override
    {
        let bypass: Vec<&str> = raw_override
            .split(';')
            .map(str::trim)
            .filter(|item| !item.is_empty() && !item.eq_ignore_ascii_case("<local>"))
            .collect();
        if !bypass.is_empty() {
            let joined = bypass.join(",");
            vars.push(("NO_PROXY".to_string(), joined.clone()));
            vars.push(("no_proxy".to_string(), joined));
        }
    }
    vars
}

#[cfg(windows)]
fn detect_windows_desktop_proxy_env() -> Vec<(String, String)> {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    type HKey = *mut c_void;
    const HKEY_CURRENT_USER: HKey = -2_147_483_647_i32 as isize as HKey;
    const KEY_READ: u32 = 0x0002_0019;
    const ERROR_SUCCESS: u32 = 0;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: HKey,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut HKey,
        ) -> u32;
        fn RegQueryValueExW(
            hkey: HKey,
            lp_value_name: *const u16,
            lp_reserved: *const u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> u32;
        fn RegCloseKey(hkey: HKey) -> u32;
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn query_reg_dword(hkey: HKey, name: &str) -> Option<u32> {
        let wide_name = to_wide_null(name);
        let mut reg_type: u32 = 0;
        let mut buf = [0u8; 4];
        let mut size: u32 = buf.len() as u32;
        // SAFETY: `hkey` is a valid open registry key; `buf` holds 4 writable bytes.
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                null(),
                &mut reg_type,
                buf.as_mut_ptr(),
                &mut size,
            )
        };
        if rc == ERROR_SUCCESS && reg_type == REG_DWORD && size == 4 {
            Some(u32::from_ne_bytes(buf))
        } else {
            None
        }
    }

    fn query_reg_string(hkey: HKey, name: &str) -> Option<String> {
        let wide_name = to_wide_null(name);
        let mut reg_type: u32 = 0;
        let mut byte_len: u32 = 0;
        // SAFETY: querying value size with `lp_data = null_mut()` is documented by Win32.
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                null(),
                &mut reg_type,
                null_mut(),
                &mut byte_len,
            )
        };
        if rc != ERROR_SUCCESS
            || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ)
            || byte_len == 0
            || byte_len > 65_536
        {
            return None;
        }
        let mut wide_buf = vec![0u16; (byte_len as usize).div_ceil(2) + 1];
        let mut actual_bytes: u32 = (wide_buf.len() * 2) as u32;
        // SAFETY: `wide_buf` is valid writable memory of `actual_bytes` bytes.
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                null(),
                &mut reg_type,
                wide_buf.as_mut_ptr().cast::<u8>(),
                &mut actual_bytes,
            )
        };
        if rc != ERROR_SUCCESS || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ) {
            return None;
        }
        let u16_len = (actual_bytes as usize / 2).min(wide_buf.len());
        let slice = &wide_buf[..u16_len];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..end]);
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut hkey: HKey = null_mut();
    // SAFETY: `subkey` is NUL-terminated UTF-16 and `hkey` receives the opened handle.
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc != ERROR_SUCCESS || hkey.is_null() {
        return Vec::new();
    }

    let proxy_enable = query_reg_dword(hkey, "ProxyEnable").unwrap_or(0);
    let result = if proxy_enable == 0 {
        Vec::new()
    } else {
        let proxy_server = query_reg_string(hkey, "ProxyServer");
        let proxy_override = query_reg_string(hkey, "ProxyOverride");
        parse_windows_internet_settings(
            proxy_enable,
            proxy_server.as_deref(),
            proxy_override.as_deref(),
        )
    };
    // SAFETY: `hkey` was successfully opened by `RegOpenKeyExW` and is closed once here.
    unsafe {
        RegCloseKey(hkey);
    }
    result
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const DESKTOP_PROXY_DETECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

#[cfg(unix)]
fn kill_process_group(pgid: libc::pid_t) {
    if pgid > 1 {
        // SAFETY: child was spawned with `process_group(0)` so `-pgid` targets only its group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
fn run_command_stdout_with_timeout(
    cmd: &mut Command,
    timeout: std::time::Duration,
) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = cmd.spawn().ok()?;
    let pgid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });

    let kill_and_reap = |child: &mut std::process::Child| {
        kill_process_group(pgid);
        let _ = child.kill();
        let _ = child.wait();
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_and_reap(&mut child);
                    break None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                kill_and_reap(&mut child);
                break None;
            }
        }
    };

    let exit_status = status?;
    if !exit_status.success() {
        kill_process_group(pgid);
        return None;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(bytes) => Some(bytes),
        Err(_) => {
            kill_process_group(pgid);
            None
        }
    }
}

#[cfg(target_os = "macos")]
fn detect_macos_desktop_proxy_env() -> Vec<(String, String)> {
    let mut cmd = Command::new("/usr/sbin/scutil");
    cmd.arg("--proxy");
    let Some(stdout) = run_command_stdout_with_timeout(&mut cmd, DESKTOP_PROXY_DETECT_TIMEOUT)
    else {
        return Vec::new();
    };
    parse_scutil_proxy_output(&String::from_utf8_lossy(&stdout))
}

#[cfg(any(target_os = "macos", test))]
fn parse_scutil_proxy_output(output: &str) -> Vec<(String, String)> {
    let mut fields = std::collections::HashMap::new();
    let mut exceptions = Vec::new();
    let mut lines = output.lines().map(str::trim);
    while let Some(line) = lines.next() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if !value.ends_with('{') {
            fields.insert(key, value);
            continue;
        }

        // Only the global settings apply. Ignore nested per-interface dictionaries.
        let mut depth = 1;
        for entry in lines.by_ref() {
            if entry.ends_with('{') {
                depth += 1;
            } else if entry == "}" {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            } else if key == "ExceptionsList"
                && depth == 1
                && let Some((_, host)) = entry.split_once(':')
                && !host.trim().is_empty()
            {
                exceptions.push(host.trim());
            }
        }
    }

    let mut vars = Vec::new();
    for (protocol, scheme, key) in [
        ("HTTP", "http", "HTTP_PROXY"),
        ("HTTPS", "http", "HTTPS_PROXY"),
        ("SOCKS", "socks5", "ALL_PROXY"),
    ] {
        let get = |suffix: &str| fields.get(format!("{protocol}{suffix}").as_str()).copied();
        if get("Enable") == Some("1")
            && let Some(host) = get("Proxy")
            && let Some(port) = get("Port").and_then(|p| p.parse::<u16>().ok())
            && let Some(url) = format_proxy_endpoint(scheme, host, port, None)
        {
            vars.push((key.to_string(), url.clone()));
            vars.push((key.to_ascii_lowercase(), url));
        }
    }
    if !vars.is_empty() && !exceptions.is_empty() {
        let bypass = exceptions.join(",");
        vars.push(("NO_PROXY".into(), bypass.clone()));
        vars.push(("no_proxy".into(), bypass));
    }
    vars
}

#[cfg(target_os = "linux")]
fn detect_linux_desktop_proxy_env() -> Vec<(String, String)> {
    let mut cmd = Command::new("gsettings");
    cmd.args(["list-recursively", "org.gnome.system.proxy"]);
    let Some(stdout) = run_command_stdout_with_timeout(&mut cmd, DESKTOP_PROXY_DETECT_TIMEOUT)
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&stdout);
    parse_gnome_system_proxy_gsettings(&text)
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn percent_encode_userinfo_component(raw: &str) -> String {
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut encoded, "%{byte:02X}");
        }
    }
    encoded
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn format_proxy_endpoint(
    scheme: &str,
    host: &str,
    port: u16,
    auth: Option<(&str, &str)>,
) -> Option<String> {
    let trimmed = host.trim();
    if trimmed.is_empty() || port == 0 {
        return None;
    }
    if trimmed.contains("://") {
        return Some(trimmed.to_string());
    }
    let formatted_host = if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    };
    let credentials = auth
        .filter(|(u, _)| !u.is_empty())
        .map(|(u, p)| {
            let enc_u = percent_encode_userinfo_component(u);
            if p.is_empty() {
                format!("{enc_u}@")
            } else {
                let enc_p = percent_encode_userinfo_component(p);
                format!("{enc_u}:{enc_p}@")
            }
        })
        .unwrap_or_default();
    Some(format!("{scheme}://{credentials}{formatted_host}:{port}"))
}

#[cfg(any(target_os = "linux", test))]
fn unescape_gvariant_string(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = chars.next() else {
            out.push('\\');
            break;
        };
        match esc {
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'f' => out.push('\x0c'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\x0b'),
            'u' | 'U' => {
                let expected = if esc == 'u' { 4 } else { 8 };
                let hex: String = chars.by_ref().take(expected).collect();
                if hex.len() == expected
                    && let Ok(code) = u32::from_str_radix(&hex, 16)
                    && let Some(decoded) = char::from_u32(code)
                {
                    out.push(decoded);
                } else {
                    out.push('\\');
                    out.push(esc);
                    out.push_str(&hex);
                }
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn unquote_gsettings_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        unescape_gvariant_string(&trimmed[1..trimmed.len() - 1])
    } else {
        trimmed.to_string()
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_gsettings_string_array(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
    else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if let Some(q) = quote {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            current.push(ch);
        } else if ch == ',' {
            let parsed = unquote_gsettings_string(&current);
            let trimmed_item = parsed.trim();
            if !trimmed_item.is_empty() {
                items.push(trimmed_item.to_string());
            }
            current.clear();
        } else {
            current.push(ch);
        }
    }
    let parsed = unquote_gsettings_string(&current);
    let trimmed_item = parsed.trim();
    if !trimmed_item.is_empty() {
        items.push(trimmed_item.to_string());
    }
    items
}

/// Parses `gsettings list-recursively org.gnome.system.proxy` output into standard proxy
/// environment variables when GNOME system proxy `mode` is `'manual'`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_gnome_system_proxy_gsettings(output: &str) -> Vec<(String, String)> {
    let mut mode = String::new();
    let mut use_same_proxy = false;
    let mut ignore_hosts: Vec<String> = Vec::new();
    let mut http_host = String::new();
    let mut http_port: u16 = 0;
    let mut http_use_auth = false;
    let mut http_user = String::new();
    let mut http_pass = String::new();
    let mut https_host = String::new();
    let mut https_port: u16 = 0;
    let mut socks_host = String::new();
    let mut socks_port: u16 = 0;

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((schema, rest)) = trimmed.split_once(' ') else {
            continue;
        };
        let Some((key, value)) = rest.trim_start().split_once(' ') else {
            continue;
        };
        let value = value.trim();
        match (schema, key) {
            ("org.gnome.system.proxy", "mode") => mode = unquote_gsettings_string(value),
            ("org.gnome.system.proxy", "use-same-proxy") => use_same_proxy = value == "true",
            ("org.gnome.system.proxy", "ignore-hosts") => {
                ignore_hosts = parse_gsettings_string_array(value);
            }
            ("org.gnome.system.proxy.http", "host") => http_host = unquote_gsettings_string(value),
            ("org.gnome.system.proxy.http", "port") => {
                http_port = value.parse::<u16>().unwrap_or(0);
            }
            ("org.gnome.system.proxy.http", "use-authentication") => {
                http_use_auth = value == "true";
            }
            ("org.gnome.system.proxy.http", "authentication-user") => {
                http_user = unquote_gsettings_string(value);
            }
            ("org.gnome.system.proxy.http", "authentication-password") => {
                http_pass = unquote_gsettings_string(value);
            }
            ("org.gnome.system.proxy.https", "host") => {
                https_host = unquote_gsettings_string(value);
            }
            ("org.gnome.system.proxy.https", "port") => {
                https_port = value.parse::<u16>().unwrap_or(0);
            }
            ("org.gnome.system.proxy.socks", "host") => {
                socks_host = unquote_gsettings_string(value);
            }
            ("org.gnome.system.proxy.socks", "port") => {
                socks_port = value.parse::<u16>().unwrap_or(0);
            }
            _ => {}
        }
    }

    if !mode.eq_ignore_ascii_case("manual") {
        return Vec::new();
    }

    let auth = http_use_auth.then_some((http_user.as_str(), http_pass.as_str()));
    let http_url = format_proxy_endpoint("http", &http_host, http_port, auth);
    let https_url = if use_same_proxy {
        http_url
            .clone()
            .or_else(|| format_proxy_endpoint("http", &https_host, https_port, None))
    } else {
        format_proxy_endpoint("http", &https_host, https_port, None).or_else(|| http_url.clone())
    };
    let socks_url = format_proxy_endpoint("socks5", &socks_host, socks_port, None);

    let mut vars = Vec::new();
    if let Some(url) = http_url {
        vars.push(("HTTP_PROXY".to_string(), url.clone()));
        vars.push(("http_proxy".to_string(), url));
    }
    if let Some(url) = https_url {
        vars.push(("HTTPS_PROXY".to_string(), url.clone()));
        vars.push(("https_proxy".to_string(), url));
    }
    if let Some(url) = socks_url {
        vars.push(("ALL_PROXY".to_string(), url.clone()));
        vars.push(("all_proxy".to_string(), url));
    }
    if !vars.is_empty() && !ignore_hosts.is_empty() {
        let joined = ignore_hosts.join(",");
        vars.push(("NO_PROXY".to_string(), joined.clone()));
        vars.push(("no_proxy".to_string(), joined));
    }
    vars
}

/// Maps workbench [`ThinkingLevel`] to Codex `ReasoningEffort` strings accepted by `turn/start`.
///
/// Explicitly distinguishes `Some(ThinkingLevel::Off)` (`Some("none")`) from `None` (`None`,
/// meaning unspecified so Codex uses the model default), and maps `XHigh` / `Max` / `Ultra`
/// independently (`xhigh` / `max` / `ultra`).
pub const fn codex_reasoning_effort(level: Option<ThinkingLevel>) -> Option<&'static str> {
    match level {
        None => None,
        Some(ThinkingLevel::Off) => Some("none"),
        Some(ThinkingLevel::Low) => Some("low"),
        Some(ThinkingLevel::Medium) => Some("medium"),
        Some(ThinkingLevel::High) => Some("high"),
        Some(ThinkingLevel::XHigh) => Some("xhigh"),
        Some(ThinkingLevel::Max) => Some("max"),
        Some(ThinkingLevel::Ultra) => Some("ultra"),
    }
}

/// Parses a Codex `ReasoningEffort` wire string into a workbench [`ThinkingLevel`].
pub fn thinking_level_from_codex_effort(raw: &str) -> Option<ThinkingLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => Some(ThinkingLevel::Off),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" | "extra_high" | "extra-high" => Some(ThinkingLevel::XHigh),
        "max" => Some(ThinkingLevel::Max),
        "ultra" => Some(ThinkingLevel::Ultra),
        _ => None,
    }
}

/// Derives the UI-selectable [`ThinkingLevel`] list for a Codex model from its
/// `supported_reasoning_efforts` list, deduplicated and ordered canonically by `ThinkingLevel::ALL`.
pub fn codex_supported_thinking_levels(supported_efforts: &[String]) -> Vec<ThinkingLevel> {
    let mut parsed = Vec::new();
    for raw in supported_efforts {
        if let Some(level) = thinking_level_from_codex_effort(raw)
            && !parsed.contains(&level)
        {
            parsed.push(level);
        }
    }
    ThinkingLevel::ALL
        .iter()
        .copied()
        .filter(|lvl| parsed.contains(lvl))
        .collect()
}

/// Validates an explicit Codex [`ThinkingLevel`] against one [`codex::CodexModelInfo`]'s
/// `supported_reasoning_efforts` list (`V3-04` / `WO-058`), returning the exact wire effort string
/// or a descriptive error (never silently downgrading or ignoring unsupported efforts).
///
/// - `XHigh` matches `"xhigh"` / `"extra_high"` / `"extra-high"`.
/// - `Max` matches `"max"` first, falling back to `"xhigh"` / `"extra_high"` / `"extra-high"` ONLY
///   when the model does not advertise `"max"`.
/// - `Ultra` matches `"ultra"`.
pub fn resolve_codex_reasoning_effort_for_model(
    model: &codex::CodexModelInfo,
    level: Option<ThinkingLevel>,
) -> Result<Option<String>, HarnessError> {
    let Some(level) = level else {
        return Ok(None);
    };
    let desired = codex_reasoning_effort(Some(level)).expect("Some(level) maps to wire effort");
    if model.supported_reasoning_efforts.is_empty() {
        if model.default_reasoning_effort.is_none() && level != ThinkingLevel::Off {
            return Err(HarnessError::new(format!(
                "Codex 模型 '{}' 未声明支持思考档位 '{}'",
                model.model,
                level.code()
            )));
        }
        return Ok(Some(desired.to_string()));
    }
    let find_effort = |pred: fn(&str) -> bool| -> Option<&String> {
        model
            .supported_reasoning_efforts
            .iter()
            .find(|candidate| pred(&candidate.trim().to_ascii_lowercase()))
    };
    let matched = match level {
        ThinkingLevel::Off => find_effort(|c| c == "none" || c == "off"),
        ThinkingLevel::Low => find_effort(|c| c == "low"),
        ThinkingLevel::Medium => find_effort(|c| c == "medium"),
        ThinkingLevel::High => find_effort(|c| c == "high"),
        ThinkingLevel::XHigh => {
            find_effort(|c| c == "xhigh" || c == "extra_high" || c == "extra-high")
        }
        ThinkingLevel::Max => find_effort(|c| c == "max")
            .or_else(|| find_effort(|c| c == "xhigh" || c == "extra_high" || c == "extra-high")),
        ThinkingLevel::Ultra => find_effort(|c| c == "ultra"),
    };
    match matched {
        Some(wire) => Ok(Some(wire.clone())),
        None => Err(HarnessError::new(format!(
            "Codex 模型 '{}' 不支持思考档位 '{}'（支持列表：[{}]）",
            model.model,
            level.code(),
            model.supported_reasoning_efforts.join(", ")
        ))),
    }
}

/// Strictly validates optional Codex `model_id` and `thinking_level` against the live model
/// catalog (`V3-04`).
///
/// - When `requested_model` is `Some` and `catalog` is populated, the model must exist in `catalog`.
/// - `requested_thinking == None` defers to the server default (`Ok((_, None))`).
/// - `requested_thinking == Some(level)` is strictly validated against the resolved model's
///   `supported_reasoning_efforts` (including rejecting `ThinkingLevel::Off` when `"none"`/`"off"`
///   is unsupported).
pub fn validate_codex_model_and_effort(
    catalog: &[codex::CodexModelInfo],
    requested_model: Option<&str>,
    requested_thinking: Option<ThinkingLevel>,
) -> Result<(Option<String>, Option<String>), HarnessError> {
    let mut matched_model: Option<&codex::CodexModelInfo> = None;
    let resolved_model = match requested_model {
        None => {
            matched_model = catalog
                .iter()
                .find(|m| m.is_default)
                .or_else(|| (catalog.len() == 1).then(|| &catalog[0]));
            None
        }
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(HarnessError::new("Codex model_id 不能为空"));
            }
            if !catalog.is_empty() {
                let Some(found) = catalog.iter().find(|m| {
                    m.model.eq_ignore_ascii_case(trimmed) || m.id.eq_ignore_ascii_case(trimmed)
                }) else {
                    let available: Vec<&str> = catalog
                        .iter()
                        .filter(|m| !m.hidden)
                        .map(|m| m.model.as_str())
                        .collect();
                    return Err(HarnessError::new(format!(
                        "Codex 模型 '{trimmed}' 不在当前可用模型目录中（可用列表：[{}]）",
                        available.join(", ")
                    )));
                };
                matched_model = Some(found);
                let canonical = if !found.model.trim().is_empty() {
                    found.model.clone()
                } else {
                    found.id.clone()
                };
                Some(canonical)
            } else {
                Some(trimmed.to_string())
            }
        }
    };

    let resolved_effort = match (matched_model, requested_thinking) {
        (_, None) => None,
        (Some(info), Some(level)) => resolve_codex_reasoning_effort_for_model(info, Some(level))?,
        (None, Some(level)) => codex_reasoning_effort(Some(level)).map(str::to_string),
    };

    Ok((resolved_model, resolved_effort))
}

/// Validates whether the resolved Codex model supports image attachments (`V3-14`).
///
/// Only rejects when the catalog explicitly declares `supports_image == Some(false)` (never
/// guesses or silently drops images).
pub fn validate_codex_model_supports_images(
    catalog: &[codex::CodexModelInfo],
    resolved_model: Option<&str>,
) -> Result<(), HarnessError> {
    let target = match resolved_model.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => catalog
            .iter()
            .find(|m| m.model.eq_ignore_ascii_case(name) || m.id.eq_ignore_ascii_case(name)),
        None => catalog
            .iter()
            .find(|m| m.is_default)
            .or_else(|| (catalog.len() == 1).then(|| &catalog[0])),
    };
    if let Some(info) = target
        && info.supports_image == Some(false)
    {
        return Err(HarnessError::new(format!(
            "Codex 模型 '{}' 不支持视觉/图像输入，已拒绝发送图片附件（绝不丢图降级为纯文本）",
            info.model
        )));
    }
    Ok(())
}

/// Validates whether the resolved Pi model supports image attachments (`V3-14`).
pub fn validate_pi_model_supports_images(
    catalog: &[pi::PiNativeModel],
    model_ref: Option<&str>,
) -> Result<(), HarnessError> {
    let target = match model_ref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            if let Some((provider, id)) = raw.split_once('/') {
                catalog.iter().find(|m| {
                    m.provider.eq_ignore_ascii_case(provider.trim())
                        && m.id.eq_ignore_ascii_case(id.trim())
                })
            } else {
                catalog
                    .iter()
                    .find(|m| m.id.eq_ignore_ascii_case(raw) || m.model_ref().eq_ignore_ascii_case(raw))
            }
        }
        None => (catalog.len() == 1).then(|| &catalog[0]),
    };
    if let Some(info) = target
        && info.supports_image == Some(false)
    {
        return Err(HarnessError::new(format!(
            "Pi 模型 '{}' 不支持视觉/图像输入，已拒绝发送图片附件（绝不丢图降级为纯文本）",
            info.model_ref()
        )));
    }
    Ok(())
}

/// Validates whether an `agy` ACP session and selected model support image attachments (`V3-14`).
pub fn validate_agy_supports_images(
    prompt_supports_image: Option<bool>,
    config_options: &[agy::AgyConfigOption],
    available_models: &[agy::AgyAvailableModel],
    effective_model: Option<&str>,
) -> Result<(), HarnessError> {
    if prompt_supports_image == Some(false) {
        return Err(HarnessError::new(
            "当前 agy ACP 代理声明不支持图像输入（promptCapabilities.image = false），已拒绝发送图片附件（绝不丢图降级为纯文本）",
        ));
    }
    let needle = effective_model.map(str::trim).filter(|s| !s.is_empty());
    if let Some(target) = needle {
        if let Some(model_opt) = config_options
            .iter()
            .find(|opt| opt.category.as_deref() == Some("model") || opt.id == "model")
            && let Some(choice) = model_opt.options.iter().find(|c| {
                c.value.eq_ignore_ascii_case(target) || c.name.eq_ignore_ascii_case(target)
            })
            && choice.supports_image == Some(false)
        {
            return Err(HarnessError::new(format!(
                "agy 模型 '{}' 不支持视觉/图像输入，已拒绝发送图片附件（绝不丢图降级为纯文本）",
                choice.value
            )));
        }
        if let Some(avail) = available_models.iter().find(|m| {
            m.model_id.eq_ignore_ascii_case(target) || m.name.eq_ignore_ascii_case(target)
        }) && avail.supports_image == Some(false)
        {
            return Err(HarnessError::new(format!(
                "agy 模型 '{}' 不支持视觉/图像输入，已拒绝发送图片附件（绝不丢图降级为纯文本）",
                avail.model_id
            )));
        }
    }
    Ok(())
}

/// Maps workbench [`ThinkingLevel`] to Pi RPC `set_thinking_level` wire values.
pub const fn pi_thinking_level_str(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::XHigh | ThinkingLevel::Max | ThinkingLevel::Ultra => "xhigh",
    }
}

/// Parses Pi RPC thinking-level strings (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`).
pub fn thinking_level_from_pi(raw: &str) -> Option<ThinkingLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Some(ThinkingLevel::Off),
        "minimal" | "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" | "max" => Some(ThinkingLevel::Max),
        "ultra" => Some(ThinkingLevel::Ultra),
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
        ThinkingLevel::XHigh | ThinkingLevel::Max | ThinkingLevel::Ultra => "xhigh",
    }
}

/// Parses agy ACP `thought_level` values (`off`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`).
pub fn thinking_level_from_agy(raw: &str) -> Option<ThinkingLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(ThinkingLevel::Off),
        "minimal" | "low" => Some(ThinkingLevel::Low),
        "medium" | "med" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" | "max" => Some(ThinkingLevel::Max),
        "ultra" => Some(ThinkingLevel::Ultra),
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
            ("SB_CONTROL_PIPE", r"\\.\pipe\test-ctrl"),
            ("SB_SESSION_TOKEN", "sb-tok-123"),
            ("SB_CLI_PATH", r"C:\sb\sb-cli.exe"),
            ("SB_PARENT_PID", "4242"),
            ("WORKBENCH_CONTROL_PIPE", r"\\.\pipe\test-ctrl"),
            ("WORKBENCH_SESSION_TOKEN", "sb-tok-123"),
            ("WORKBENCH_CLI_PATH", r"C:\sb\sb-cli.exe"),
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
            ("SB_SESSION_TOKEN", "outer-sb-secret-must-not-leak"),
            ("WORKBENCH_SESSION_TOKEN", "outer-wb-secret-must-not-leak"),
            ("SB_HOST_INHERITED", "keep-sb"),
            ("WORKBENCH_HOST_INHERITED", "keep-me"),
        ]);

        // When extra_env is empty, inherited SB_* and WORKBENCH_* session tokens must be stripped
        // so outer host credentials never leak into child subprocesses.
        let mut clean_cmd = Command::new("node");
        apply_sanitized_harness_env(&mut clean_cmd, &[]);
        for stripped in [
            "SB_CONTROL_PIPE",
            "SB_SESSION_TOKEN",
            "SB_CLI_PATH",
            "SB_PARENT_PID",
            "WORKBENCH_CONTROL_PIPE",
            "WORKBENCH_SESSION_TOKEN",
            "WORKBENCH_CLI_PATH",
            "WORKBENCH_PARENT_PID",
        ] {
            let found = clean_cmd
                .get_envs()
                .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(stripped));
            assert!(
                matches!(found, Some((_, None))),
                "expected inherited '{stripped}' to be removed when not in extra_env, got: {found:?}"
            );
        }

        let extra_env = vec![
            (
                "SB_CONTROL_PIPE".to_string(),
                r"\\.\pipe\test-ctrl".to_string(),
            ),
            ("SB_SESSION_TOKEN".to_string(), "sb-tok-123".to_string()),
            ("SB_CLI_PATH".to_string(), r"C:\sb\sb-cli.exe".to_string()),
            ("SB_PARENT_PID".to_string(), "4242".to_string()),
            (
                "WORKBENCH_CONTROL_PIPE".to_string(),
                r"\\.\pipe\test-ctrl".to_string(),
            ),
            (
                "WORKBENCH_SESSION_TOKEN".to_string(),
                "sb-tok-123".to_string(),
            ),
            (
                "WORKBENCH_CLI_PATH".to_string(),
                r"C:\sb\sb-cli.exe".to_string(),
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
            child_env.get("SB_CONTROL_PIPE").and_then(Value::as_str),
            Some(r"\\.\pipe\test-ctrl")
        );
        assert_eq!(
            child_env.get("SB_SESSION_TOKEN").and_then(Value::as_str),
            Some("sb-tok-123")
        );
        assert_eq!(
            child_env.get("SB_CLI_PATH").and_then(Value::as_str),
            Some(r"C:\sb\sb-cli.exe")
        );
        assert_eq!(
            child_env.get("SB_PARENT_PID").and_then(Value::as_str),
            Some("4242")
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
            Some("sb-tok-123")
        );
        assert_eq!(
            child_env.get("WORKBENCH_CLI_PATH").and_then(Value::as_str),
            Some(r"C:\sb\sb-cli.exe")
        );
        assert_eq!(
            child_env
                .get("WORKBENCH_PARENT_PID")
                .and_then(Value::as_str),
            Some("4242")
        );
        assert_eq!(
            child_env.get("SB_HOST_INHERITED").and_then(Value::as_str),
            Some("keep-sb")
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
        assert!(
            !prompt.contains("GPUI Harness Workbench"),
            "native instructions must use SchrodingerBox instead of GPUI Harness Workbench"
        );
        assert!(
            !prompt.contains("workbench-cli"),
            "native instructions must use sb-cli instead of workbench-cli"
        );
        for required in [
            "SchrodingerBox",
            "SB_CLI_PATH",
            "SB_CONTROL_PIPE",
            "SB_SESSION_TOKEN",
            "SB_PARENT_PID",
            "Real sb-cli subcommands:",
            "thread://",
            "sb://local/threads/",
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

    #[test]
    fn v3_04_codex_reasoning_effort_distinguishes_off_vs_none_and_validates_supported_efforts() {
        assert_eq!(codex_reasoning_effort(None), None);
        assert_eq!(codex_reasoning_effort(Some(ThinkingLevel::Off)), Some("none"));
        assert_eq!(codex_reasoning_effort(Some(ThinkingLevel::Low)), Some("low"));
        assert_eq!(
            codex_reasoning_effort(Some(ThinkingLevel::Medium)),
            Some("medium")
        );
        assert_eq!(
            codex_reasoning_effort(Some(ThinkingLevel::High)),
            Some("high")
        );
        assert_eq!(
            codex_reasoning_effort(Some(ThinkingLevel::XHigh)),
            Some("xhigh")
        );
        assert_eq!(
            codex_reasoning_effort(Some(ThinkingLevel::Max)),
            Some("max")
        );
        assert_eq!(
            codex_reasoning_effort(Some(ThinkingLevel::Ultra)),
            Some("ultra")
        );

        let catalog = vec![
            codex::CodexModelInfo {
                id: "gpt-5.3-codex".into(),
                model: "gpt-5.3-codex".into(),
                display_name: "GPT-5.3 Codex".into(),
                description: String::new(),
                default_reasoning_effort: Some("high".into()),
                supported_reasoning_efforts: vec!["low".into(), "medium".into(), "high".into()],
                supports_image: Some(true),
                is_default: true,
                hidden: false,
            },
            codex::CodexModelInfo {
                id: "gpt-5.4-fast".into(),
                model: "gpt-5.4-fast".into(),
                display_name: "GPT-5.4 Fast".into(),
                description: String::new(),
                default_reasoning_effort: Some("none".into()),
                supported_reasoning_efforts: vec!["none".into(), "low".into()],
                supports_image: Some(true),
                is_default: false,
                hidden: false,
            },
        ];

        // Unspecified thinking level (`None`) defers to default even when `Off` is unsupported.
        assert_eq!(
            validate_codex_model_and_effort(&catalog, Some("gpt-5.3-codex"), None).unwrap(),
            (Some("gpt-5.3-codex".into()), None)
        );
        // Explicit `Off` on model that does NOT support `"none"` MUST fail.
        let err_off = validate_codex_model_and_effort(
            &catalog,
            Some("gpt-5.3-codex"),
            Some(ThinkingLevel::Off),
        )
        .expect_err("gpt-5.3-codex does not support Off");
        assert!(err_off.message.contains("off"));

        // Explicit `Max` on model that only supports low/medium/high MUST fail.
        let err_max = validate_codex_model_and_effort(
            &catalog,
            Some("gpt-5.3-codex"),
            Some(ThinkingLevel::Max),
        )
        .expect_err("gpt-5.3-codex does not support Max");
        assert!(err_max.message.contains("max"));

        // Explicit `Off` on model supporting `"none"` succeeds with `"none"`.
        assert_eq!(
            validate_codex_model_and_effort(
                &catalog,
                Some("gpt-5.4-fast"),
                Some(ThinkingLevel::Off),
            )
            .unwrap(),
            (Some("gpt-5.4-fast".into()), Some("none".into()))
        );

        // Unknown model MUST fail.
        let err_unknown = validate_codex_model_and_effort(
            &catalog,
            Some("gpt-nonexistent"),
            Some(ThinkingLevel::High),
        )
        .expect_err("unknown codex model must fail");
        assert!(err_unknown.message.contains("gpt-nonexistent"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_child_path_keeps_session_override_before_system_bins() {
        let mut cmd = Command::new("node");
        apply_sanitized_harness_env(
            &mut cmd,
            &[
                ("PATH".into(), "/session/bin:/bin".into()),
                ("HTTP_PROXY".into(), "http://localhost:8080".into()),
            ],
        );
        let path = cmd
            .get_envs()
            .find(|(key, _)| *key == "PATH")
            .unwrap()
            .1
            .unwrap();
        let dirs: Vec<_> = std::env::split_paths(path).collect();
        assert_eq!(dirs[0], PathBuf::from("/session/bin"));
        assert_eq!(dirs[1], PathBuf::from("/bin"));
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(dirs.contains(&PathBuf::from("/usr/bin")));
    }

    #[test]
    fn scutil_http_https_and_exceptions() {
        let vars = parse_scutil_proxy_output(
            "<dictionary> {
                ExceptionsList : <array> {
                    0 : *.local
                    1 : 169.254/16
                    2 : ::1
                }
                HTTPEnable : 1
                HTTPPort : 8080
                HTTPProxy : proxy.local
                HTTPSEnable : 1
                HTTPSProxy : ::1
                HTTPSPort : 8443
                __SCOPED__ : <dictionary> {
                    en0 : <dictionary> {
                        HTTPProxy : scoped.local
                    }
                }
            }",
        );
        assert!(vars.contains(&("HTTP_PROXY".into(), "http://proxy.local:8080".into())));
        assert!(vars.contains(&("HTTPS_PROXY".into(), "http://[::1]:8443".into())));
        assert!(vars.contains(&("NO_PROXY".into(), "*.local,169.254/16,::1".into())));
    }

    #[test]
    fn scutil_socks_only() {
        let vars =
            parse_scutil_proxy_output("SOCKSEnable : 1\nSOCKSProxy : 127.0.0.1\nSOCKSPort : 1080");
        assert_eq!(
            vars,
            vec![
                ("ALL_PROXY".into(), "socks5://127.0.0.1:1080".into()),
                ("all_proxy".into(), "socks5://127.0.0.1:1080".into()),
            ]
        );
    }

    #[test]
    fn scutil_disabled_proxies_ignore_stale_settings_and_exceptions() {
        let vars = parse_scutil_proxy_output(
            "HTTPEnable : 0\nHTTPProxy : stale\nHTTPPort : 80\nHTTPSEnable : 0\n\
             SOCKSEnable : 0\nExceptionsList : <array> {\n0 : localhost\n}",
        );
        assert!(vars.is_empty());
    }

    #[test]
    fn wo001_parse_gnome_system_proxy_gsettings_handles_manual_none_ipv6_and_auth() {
        // Real Clash Verge / GNOME 3+ output where `mode` is 'manual' while deprecated
        // `org.gnome.system.proxy.http enabled` remains `false`.
        let sample = "\
org.gnome.system.proxy autoconfig-url 'http://127.0.0.1:38099/commands/pac'
org.gnome.system.proxy ignore-hosts ['localhost', '127.0.0.1', '192.168.0.0/16', '::1']
org.gnome.system.proxy mode 'manual'
org.gnome.system.proxy use-same-proxy true
org.gnome.system.proxy.http authentication-password ''
org.gnome.system.proxy.http authentication-user ''
org.gnome.system.proxy.http enabled false
org.gnome.system.proxy.http host '127.0.0.1'
org.gnome.system.proxy.http port 7897
org.gnome.system.proxy.http use-authentication false
org.gnome.system.proxy.https host '127.0.0.1'
org.gnome.system.proxy.https port 7897
org.gnome.system.proxy.socks host '127.0.0.1'
org.gnome.system.proxy.socks port 7897
";
        let vars = parse_gnome_system_proxy_gsettings(sample);
        let map: std::collections::HashMap<String, String> = vars.into_iter().collect();
        assert_eq!(map.get("HTTP_PROXY").map(String::as_str), Some("http://127.0.0.1:7897"));
        assert_eq!(map.get("http_proxy").map(String::as_str), Some("http://127.0.0.1:7897"));
        assert_eq!(map.get("HTTPS_PROXY").map(String::as_str), Some("http://127.0.0.1:7897"));
        assert_eq!(map.get("https_proxy").map(String::as_str), Some("http://127.0.0.1:7897"));
        assert_eq!(map.get("ALL_PROXY").map(String::as_str), Some("socks5://127.0.0.1:7897"));
        assert_eq!(map.get("all_proxy").map(String::as_str), Some("socks5://127.0.0.1:7897"));
        assert_eq!(
            map.get("NO_PROXY").map(String::as_str),
            Some("localhost,127.0.0.1,192.168.0.0/16,::1")
        );

        // `mode = 'none'` MUST emit zero proxy variables even when stale host/port remain.
        let disabled = "\
org.gnome.system.proxy mode 'none'
org.gnome.system.proxy.http host '127.0.0.1'
org.gnome.system.proxy.http port 7897
";
        assert!(parse_gnome_system_proxy_gsettings(disabled).is_empty());

        // Separate HTTPS host (IPv6) + HTTP auth credentials with special characters and GVariant escapes.
        let split_auth = r"
org.gnome.system.proxy mode 'manual'
org.gnome.system.proxy use-same-proxy false
org.gnome.system.proxy.http host '10.0.0.2'
org.gnome.system.proxy.http port 8080
org.gnome.system.proxy.http use-authentication true
org.gnome.system.proxy.http authentication-user 'alice@corp/dev'
org.gnome.system.proxy.http authentication-password 'p:a/s@s%w\'o\\rd'
org.gnome.system.proxy.https host '::1'
org.gnome.system.proxy.https port 8443
";
        let split_map: std::collections::HashMap<String, String> =
            parse_gnome_system_proxy_gsettings(split_auth).into_iter().collect();
        assert_eq!(
            split_map.get("HTTP_PROXY").map(String::as_str),
            Some("http://alice%40corp%2Fdev:p%3Aa%2Fs%40s%25w%27o%5Crd@10.0.0.2:8080")
        );
        assert_eq!(
            split_map.get("HTTPS_PROXY").map(String::as_str),
            Some("http://[::1]:8443")
        );
    }

    #[test]
    fn wo001_has_explicit_proxy_and_no_proxy_env_respects_extra_env_and_process_env() {
        let _lock = ENV_TEST_LOCK.lock().unwrap();
        let saved: Vec<(OsString, Option<OsString>)> = [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
        ]
        .into_iter()
        .map(|k| {
            let key = OsString::from(k);
            let prev = std::env::var_os(&key);
            // SAFETY: guarded by `ENV_TEST_LOCK`.
            unsafe {
                std::env::remove_var(k);
            }
            (key, prev)
        })
        .collect();

        assert!(!has_explicit_proxy_env(&[]));
        assert!(has_explicit_proxy_env(&[(
            "https_proxy".to_string(),
            "http://127.0.0.1:9999".to_string()
        )]));
        assert!(!has_explicit_no_proxy_env(&[]));
        assert!(has_explicit_no_proxy_env(&[(
            "NO_PROXY".to_string(),
            "localhost,.internal".to_string()
        )]));

        // Explicit NO_PROXY in process env must survive `apply_sanitized_harness_env` untouched.
        // SAFETY: guarded by `ENV_TEST_LOCK`.
        unsafe {
            std::env::set_var("NO_PROXY", "custom.local");
        }
        assert!(has_explicit_no_proxy_env(&[]));
        let mut cmd = Command::new("true");
        apply_sanitized_harness_env(&mut cmd, &[]);
        assert!(
            !cmd.get_envs()
                .any(|(k, v)| k.to_string_lossy().eq_ignore_ascii_case("NO_PROXY") && v.is_some()),
            "explicit process NO_PROXY must not be overwritten by desktop proxy fallback"
        );

        for (k, prev) in saved {
            // SAFETY: guarded by `ENV_TEST_LOCK`.
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(&k, v),
                    None => std::env::remove_var(&k),
                }
            }
        }
    }

    #[test]
    fn wo052_parse_windows_internet_settings_handles_disabled_single_per_protocol_and_override() {
        // ProxyEnable = 0 MUST return empty even when stale ProxyServer / ProxyOverride exist.
        assert!(
            parse_windows_internet_settings(
                0,
                Some("127.0.0.1:7897"),
                Some("localhost;127.*;<local>"),
            )
            .is_empty()
        );

        // ProxyEnable = 1 with empty/missing ProxyServer MUST return empty (no stray NO_PROXY).
        assert!(parse_windows_internet_settings(1, None, Some("localhost")).is_empty());
        assert!(parse_windows_internet_settings(1, Some("   "), Some("localhost")).is_empty());

        // Single host:port populates HTTP_PROXY/http_proxy/HTTPS_PROXY/https_proxy with http://.
        let single: std::collections::HashMap<String, String> = parse_windows_internet_settings(
            1,
            Some("127.0.0.1:7897"),
            Some("localhost;127.*;10.*;<local>;*.corp.internal;"),
        )
        .into_iter()
        .collect();
        assert_eq!(
            single.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            single.get("http_proxy").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            single.get("HTTPS_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            single.get("https_proxy").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert!(!single.contains_key("ALL_PROXY"));
        assert_eq!(
            single.get("NO_PROXY").map(String::as_str),
            Some("localhost,127.*,10.*,*.corp.internal")
        );
        assert_eq!(
            single.get("no_proxy").map(String::as_str),
            Some("localhost,127.*,10.*,*.corp.internal")
        );

        // Single proxy with explicit scheme must not double-prefix.
        let with_scheme: std::collections::HashMap<String, String> =
            parse_windows_internet_settings(1, Some("http://10.0.0.1:8080"), Some("<LOCAL>"))
                .into_iter()
                .collect();
        assert_eq!(
            with_scheme.get("HTTP_PROXY").map(String::as_str),
            Some("http://10.0.0.1:8080")
        );
        assert_eq!(
            with_scheme.get("HTTPS_PROXY").map(String::as_str),
            Some("http://10.0.0.1:8080")
        );
        assert!(
            !with_scheme.contains_key("NO_PROXY"),
            "override containing only <local> must not emit NO_PROXY"
        );

        // Per-protocol format maps http -> HTTP_PROXY, https -> HTTPS_PROXY, socks -> ALL_PROXY.
        let per_proto: std::collections::HashMap<String, String> = parse_windows_internet_settings(
            1,
            Some("http=127.0.0.1:7897;https=127.0.0.1:7898;socks=127.0.0.1:7899;ftp=127.0.0.1:2121"),
            Some("127.0.0.1;localhost;<local>"),
        )
        .into_iter()
        .collect();
        assert_eq!(
            per_proto.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            per_proto.get("http_proxy").map(String::as_str),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            per_proto.get("HTTPS_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7898")
        );
        assert_eq!(
            per_proto.get("https_proxy").map(String::as_str),
            Some("http://127.0.0.1:7898")
        );
        assert_eq!(
            per_proto.get("ALL_PROXY").map(String::as_str),
            Some("socks5://127.0.0.1:7899")
        );
        assert_eq!(
            per_proto.get("all_proxy").map(String::as_str),
            Some("socks5://127.0.0.1:7899")
        );
        assert_eq!(
            per_proto.get("NO_PROXY").map(String::as_str),
            Some("127.0.0.1,localhost")
        );

        // Per-protocol with explicit schemes preserves them verbatim.
        let per_proto_schemes: std::collections::HashMap<String, String> =
            parse_windows_internet_settings(
                1,
                Some("http=http://10.0.0.1:8080;https=https://10.0.0.1:8443;socks=socks5h://10.0.0.1:1080"),
                None,
            )
            .into_iter()
            .collect();
        assert_eq!(
            per_proto_schemes.get("HTTP_PROXY").map(String::as_str),
            Some("http://10.0.0.1:8080")
        );
        assert_eq!(
            per_proto_schemes.get("HTTPS_PROXY").map(String::as_str),
            Some("https://10.0.0.1:8443")
        );
        assert_eq!(
            per_proto_schemes.get("ALL_PROXY").map(String::as_str),
            Some("socks5h://10.0.0.1:1080")
        );

        // Explicit NO_PROXY in extra_env is recognized so fallback never overwrites it.
        let _lock = ENV_TEST_LOCK.lock().unwrap();
        let extra = vec![("no_proxy".to_string(), "internal.corp".to_string())];
        assert!(has_explicit_no_proxy_env(&extra));
        let mut cmd = Command::new("true");
        apply_sanitized_harness_env(&mut cmd, &extra);
        let no_proxy_entries: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .filter(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("NO_PROXY"))
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            no_proxy_entries,
            vec![("no_proxy".to_string(), Some("internal.corp".to_string()))]
        );
    }

    #[cfg(unix)]
    #[test]
    fn wo001_run_command_stdout_with_timeout_kills_hanging_child_and_returns_stdout_when_fast() {
        use std::time::{Duration, Instant};

        let mut fast = Command::new("sh");
        fast.args(["-c", "printf 'hello-gsettings'"]);
        let out = run_command_stdout_with_timeout(&mut fast, Duration::from_secs(2))
            .expect("fast command must return stdout");
        assert_eq!(out, b"hello-gsettings");

        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 30"]);
        let started = Instant::now();
        let timed_out = run_command_stdout_with_timeout(&mut slow, Duration::from_millis(120));
        assert!(timed_out.is_none(), "hanging command must time out and degrade to None");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timed out command must be killed & reaped promptly, took {:?}",
            started.elapsed()
        );

        // Root exits immediately with status 0 while a background descendant keeps stdout open.
        let mut leaky_descendant = Command::new("sh");
        leaky_descendant.args(["-c", "printf ok; sleep 10 & exit 0"]);
        let started = Instant::now();
        let leaked =
            run_command_stdout_with_timeout(&mut leaky_descendant, Duration::from_millis(150));
        assert!(
            leaked.is_none(),
            "descendant holding stdout past deadline must time out and return None"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stdout read must honor the same deadline instead of blocking on descendant, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn wo_058_codex_xhigh_max_ultra_independent_mapping_dynamic_levels_and_legacy_fallback() {
        let astra = codex::CodexModelInfo {
            id: "gpt-6.3-astra".into(),
            model: "gpt-6.3-astra".into(),
            display_name: "GPT-6.3 Astra".into(),
            description: String::new(),
            default_reasoning_effort: Some("high".into()),
            supported_reasoning_efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
                "ultra".into(),
            ],
            supports_image: Some(true),
            is_default: true,
            hidden: false,
        };
        let legacy_xhigh_only = codex::CodexModelInfo {
            id: "gpt-5.3-codex-legacy".into(),
            model: "gpt-5.3-codex-legacy".into(),
            display_name: "GPT-5.3 Codex Legacy".into(),
            description: String::new(),
            default_reasoning_effort: Some("high".into()),
            supported_reasoning_efforts: vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
            ],
            supports_image: Some(true),
            is_default: false,
            hidden: false,
        };
        let three_level = codex::CodexModelInfo {
            id: "gpt-5.2-codex".into(),
            model: "gpt-5.2-codex".into(),
            display_name: "GPT-5.2 Codex".into(),
            description: String::new(),
            default_reasoning_effort: Some("medium".into()),
            supported_reasoning_efforts: vec!["low".into(), "medium".into(), "high".into()],
            supports_image: Some(true),
            is_default: false,
            hidden: false,
        };
        let catalog = vec![
            astra.clone(),
            legacy_xhigh_only.clone(),
            three_level.clone(),
        ];

        // 1. GPT-6.3 Astra maps XHigh / Max / Ultra independently without `xhigh` preempting `max`.
        assert_eq!(
            validate_codex_model_and_effort(
                &catalog,
                Some("gpt-6.3-astra"),
                Some(ThinkingLevel::XHigh),
            )
            .unwrap(),
            (Some("gpt-6.3-astra".into()), Some("xhigh".into()))
        );
        assert_eq!(
            validate_codex_model_and_effort(
                &catalog,
                Some("gpt-6.3-astra"),
                Some(ThinkingLevel::Max),
            )
            .unwrap(),
            (Some("gpt-6.3-astra".into()), Some("max".into()))
        );
        assert_eq!(
            validate_codex_model_and_effort(
                &catalog,
                Some("gpt-6.3-astra"),
                Some(ThinkingLevel::Ultra),
            )
            .unwrap(),
            (Some("gpt-6.3-astra".into()), Some("ultra".into()))
        );

        // 2. Dynamic ModelOption thinking levels reflect exact model/list capabilities.
        assert_eq!(
            astra.to_model_option().supported_thinking_levels,
            vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max,
                ThinkingLevel::Ultra,
            ]
        );
        assert_eq!(
            three_level.to_model_option().supported_thinking_levels,
            vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ]
        );

        // 3. Legacy model with only `xhigh` (no `max`) maps XHigh -> xhigh and safely falls back Max -> xhigh.
        assert_eq!(
            validate_codex_model_and_effort(
                &catalog,
                Some("gpt-5.3-codex-legacy"),
                Some(ThinkingLevel::XHigh),
            )
            .unwrap(),
            (Some("gpt-5.3-codex-legacy".into()), Some("xhigh".into()))
        );
        assert_eq!(
            validate_codex_model_and_effort(
                &catalog,
                Some("gpt-5.3-codex-legacy"),
                Some(ThinkingLevel::Max),
            )
            .unwrap(),
            (Some("gpt-5.3-codex-legacy".into()), Some("xhigh".into()))
        );
        assert!(
            validate_codex_model_and_effort(
                &catalog,
                Some("gpt-5.3-codex-legacy"),
                Some(ThinkingLevel::Ultra),
            )
            .is_err()
        );

        // 4. Pi & agy retain their original xhigh <-> Max mapping untouched.
        assert_eq!(pi_thinking_level_str(ThinkingLevel::Max), "xhigh");
        assert_eq!(thinking_level_from_pi("xhigh"), Some(ThinkingLevel::Max));
        assert_eq!(agy_thought_level_str(ThinkingLevel::Max), "xhigh");
        assert_eq!(thinking_level_from_agy("xhigh"), Some(ThinkingLevel::Max));
    }
}
