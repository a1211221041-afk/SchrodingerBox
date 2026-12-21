//! `billion-context` (`bili`) binary discovery, Pi native plugin inspection/installation,
//! managed sidecar lifecycle, direct loopback HTTP telemetry client, `combined-ca.pem` validation,
//! and per-process Harness environment injection (`WO-022`).
//!
//! Architectural red lines enforced by this module:
//! 1. NEVER calls process-global `std::env::set_var` for proxy variables (`HTTPS_PROXY`,
//!    `SSL_CERT_FILE`, `CLOUD_CODE_URL`, `BILI_PROXY_URL`); every variable is injected solely into
//!    the target Harness's `LaunchConfig.env` → `apply_sanitized_harness_env`.
//! 2. Codex `SSL_CERT_FILE` MUST point to `<bili_data_dir>/ca/combined-ca.pem`; falling back to
//!    `root-ca.pem` is strictly forbidden.
//! 3. Direct TCP loopback HTTP observation explicitly bypasses all system proxy environment
//!    variables and enforces a bounded 1500ms timeout.
//! 4. Permissive JSON parsing preserves strict honesty: unmeasured fields remain `None` and are
//!    never fabricated as `0` or `0%`.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::harness::agy::AgyLaunchConfig;
use crate::harness::codex::CodexLaunchConfig;
use crate::harness::pi::PiLaunchConfig;
use crate::harness::{HarnessError, apply_sanitized_harness_env};
use crate::model::{
    BILI_COMBINED_CA_FILENAME, BILI_ROOT_CA_FILENAME, BiliBinarySource, BiliConfig,
    BiliEnvFingerprint, BiliOffloadStats, BiliPiPluginStatus, BiliRouteState, BiliRunMode,
    BiliServiceStatus, BiliSessionOffload, DEFAULT_CLOUD_CODE_UPSTREAM_URL, DiscoveredBiliBinary,
    HarnessKind, parse_bili_endpoint_host_port, recommended_bili_install_command,
    validate_bili_endpoint,
};
use crate::process::ManagedProcessTree;
use crate::process::discovery::{executable_file, harness_search_path};

/// Default bounded timeout for direct loopback HTTP probes against `bili`.
pub const DEFAULT_BILI_HTTP_TIMEOUT: Duration = Duration::from_millis(1500);

/// Default bounded timeout for running `bili plugin install pi`.
pub const DEFAULT_BILI_PLUGIN_INSTALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Environment variable passed to managed `bili start` so its watchdog exits if Workbench dies.
pub const ENV_BILI_PARENT_PID: &str = "BILI_PARENT_PID";

/// Safety cap on loopback HTTP response body size (2 MiB).
const MAX_BILI_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Maximum stderr lines retained from a managed `bili start` child process for diagnostics.
const MAX_BILI_STDERR_LINES: usize = 32;

// ---------------------------------------------------------------------------
// 1. Binary discovery
// ---------------------------------------------------------------------------

/// Discovers the best available local `bili` executable path.
pub fn discover_bili_binary(override_path: Option<&Path>) -> Option<PathBuf> {
    discover_bili_binary_detailed(override_path).map(|found| found.path)
}

/// Discovers the best available local `bili` executable together with its resolution source.
///
/// Precedence:
/// 1. Explicit `override_path` (`BiliConfig.binary_override`)
/// 2. `WORKBENCH_BILI_PATH` environment variable
/// 3. `PATH` lookup
/// 4. `~/.local/bin/bili` (Unix) / `%USERPROFILE%\.local\bin\bili.{exe,cmd,bat}` (Windows)
/// 5. `%APPDATA%\npm\bili.cmd` / `bili.exe` / `bili.bat` (Windows)
pub fn discover_bili_binary_detailed(override_path: Option<&Path>) -> Option<DiscoveredBiliBinary> {
    let env_override = std::env::var_os("WORKBENCH_BILI_PATH")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let path_var = harness_search_path();
    let appdata = std::env::var_os("APPDATA")
        .filter(|v| cfg!(windows) && !v.is_empty())
        .map(PathBuf::from);
    let user_profile = std::env::home_dir();

    discover_bili_with_inputs(
        override_path,
        env_override.as_deref(),
        path_var.as_deref(),
        appdata.as_deref(),
        user_profile.as_deref(),
    )
}

/// Deterministic, side-effect-free `bili` binary discovery helper for unit testing.
pub fn discover_bili_with_inputs(
    override_path: Option<&Path>,
    env_override: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
    appdata: Option<&Path>,
    user_profile: Option<&Path>,
) -> Option<DiscoveredBiliBinary> {
    if let Some(p) = override_path
        && executable_file(p)
    {
        return Some(DiscoveredBiliBinary {
            path: p.to_path_buf(),
            source: BiliBinarySource::ExplicitOverride,
        });
    }

    if let Some(p) = env_override
        && executable_file(p)
    {
        return Some(DiscoveredBiliBinary {
            path: p.to_path_buf(),
            source: BiliBinarySource::EnvOverride,
        });
    }

    if let Some(found) = find_bili_in_path(path_var, bili_path_candidates()) {
        return Some(DiscoveredBiliBinary {
            path: found,
            source: BiliBinarySource::PathLookup,
        });
    }

    if let Some(home) = user_profile {
        let local_bin = home.join(".local").join("bin");
        for name in bili_path_candidates() {
            let candidate = local_bin.join(name);
            if executable_file(&candidate) {
                return Some(DiscoveredBiliBinary {
                    path: candidate,
                    source: BiliBinarySource::UserLocalBin,
                });
            }
        }
    }

    if let Some(appdata_dir) = appdata {
        let npm_dir = appdata_dir.join("npm");
        for name in bili_npm_candidates() {
            let candidate = npm_dir.join(name);
            if executable_file(&candidate) {
                return Some(DiscoveredBiliBinary {
                    path: candidate,
                    source: BiliBinarySource::AppDataNpm,
                });
            }
        }
    }

    None
}

fn bili_path_candidates() -> &'static [&'static str] {
    if cfg!(windows) {
        &["bili.exe", "bili.cmd", "bili.bat"]
    } else {
        &["bili"]
    }
}

fn bili_npm_candidates() -> &'static [&'static str] {
    if cfg!(windows) {
        &["bili.cmd", "bili.exe", "bili.bat"]
    } else {
        &["bili"]
    }
}

fn find_bili_in_path(path_var: Option<&std::ffi::OsStr>, candidates: &[&str]) -> Option<PathBuf> {
    let raw = path_var?;
    for dir in std::env::split_paths(raw) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in candidates {
            let candidate = dir.join(name);
            if executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 2. Pi native plugin read-only detection & installation
// ---------------------------------------------------------------------------

/// Default path to Pi's agent settings JSON (`~/.pi/agent/settings.json`).
pub fn default_pi_settings_path() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".pi").join("agent").join("settings.json"))
}

/// Inspects `~/.pi/agent/settings.json` in read-only mode (zero subprocesses spawned)
/// to determine whether `billion-context` is registered in `packages` or `extensions`.
pub fn inspect_pi_plugin_status(settings_path_override: Option<&Path>) -> BiliPiPluginStatus {
    let Some(path) = settings_path_override
        .map(Path::to_path_buf)
        .or_else(default_pi_settings_path)
    else {
        return BiliPiPluginStatus {
            installed: None,
            settings_path: None,
            matched_entry: None,
            detail: Some("无法定位用户主目录以读取 ~/.pi/agent/settings.json".to_string()),
        };
    };

    if !path.is_file() {
        return BiliPiPluginStatus {
            installed: Some(false),
            settings_path: Some(path),
            matched_entry: None,
            detail: Some("未找到 Pi 配置文件 ~/.pi/agent/settings.json".to_string()),
        };
    }

    match std::fs::read_to_string(&path) {
        Ok(raw) => inspect_pi_plugin_json(&raw, Some(path)),
        Err(err) => BiliPiPluginStatus {
            installed: None,
            settings_path: Some(path),
            matched_entry: None,
            detail: Some(format!("读取 Pi 配置文件失败：{err}")),
        },
    }
}

/// Pure JSON parser checking `packages` and `extensions` arrays for `billion-context`.
pub fn inspect_pi_plugin_json(raw: &str, settings_path: Option<PathBuf>) -> BiliPiPluginStatus {
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(val) => val,
        Err(err) => {
            return BiliPiPluginStatus {
                installed: None,
                settings_path,
                matched_entry: None,
                detail: Some(format!("解析 Pi settings.json 失败：{err}")),
            };
        }
    };

    for field in ["packages", "extensions"] {
        if let Some(arr) = parsed.get(field).and_then(Value::as_array) {
            for entry in arr {
                if let Some(matched) = match_billion_context_entry(entry) {
                    return BiliPiPluginStatus {
                        installed: Some(true),
                        settings_path,
                        matched_entry: Some(matched),
                        detail: None,
                    };
                }
            }
        }
    }

    BiliPiPluginStatus {
        installed: Some(false),
        settings_path,
        matched_entry: None,
        detail: None,
    }
}

fn match_billion_context_entry(entry: &Value) -> Option<String> {
    if let Some(s) = entry.as_str() {
        if s.to_ascii_lowercase().contains("billion-context") {
            return Some(s.to_string());
        }
        return None;
    }
    if let Some(obj) = entry.as_object() {
        for key in ["source", "package", "name", "path", "id", "spec"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str)
                && s.to_ascii_lowercase().contains("billion-context")
            {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// Runs `bili plugin install pi` inside a bounded [`ManagedProcessTree`].
///
/// Intended to be invoked on a background worker thread (never blocking `CoreWorker` or GPUI).
pub fn install_bili_pi_plugin(
    binary_override: Option<&Path>,
    timeout: Duration,
) -> Result<String, HarnessError> {
    let Some(binary) = discover_bili_binary(binary_override) else {
        return Err(HarnessError::new(format!(
            "未在本机找到 bili 可执行文件，请先安装：{}",
            recommended_bili_install_command()
        )));
    };

    let mut cmd = Command::new(&binary);
    cmd.args(["plugin", "install", "pi"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_sanitized_harness_env(&mut cmd, &[]);

    let mut tree = ManagedProcessTree::spawn(&mut cmd)
        .map_err(|err| HarnessError::new(format!("启动 bili plugin install pi 失败：{err}")))?;
    let (_stdin, stdout, stderr) = tree.take_stdio();

    let (stdout_tx, stdout_rx) = flume::bounded::<String>(1);
    let stdout_handle = stdout.map(|mut r| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            let text = String::from_utf8_lossy(&buf).trim().to_string();
            let _ = stdout_tx.send(text);
        })
    });
    let (stderr_tx, stderr_rx) = flume::bounded::<String>(1);
    let stderr_handle = stderr.map(|mut r| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            let text = String::from_utf8_lossy(&buf).trim().to_string();
            let _ = stderr_tx.send(text);
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match tree.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    break None;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = tree.terminate_and_wait(Duration::from_secs(2));
                drop(tree);
                return Err(HarnessError::new(format!(
                    "等待 bili plugin install pi 退出失败：{err}"
                )));
            }
        }
    };

    // Always clean up any residual descendant processes BEFORE collecting pipe readers so a
    // grandchild holding stdout/stderr open can never deadlock the install thread.
    let _ = tree.terminate_and_wait(Duration::from_secs(2));
    drop(tree);

    let pipe_join_timeout = Duration::from_millis(300);
    let out_text = match stdout_handle {
        Some(h) => match stdout_rx.recv_timeout(pipe_join_timeout) {
            Ok(text) => {
                let _ = h.join();
                text
            }
            Err(_) => String::new(),
        },
        None => String::new(),
    };
    let err_text = match stderr_handle {
        Some(h) => match stderr_rx.recv_timeout(pipe_join_timeout) {
            Ok(text) => {
                let _ = h.join();
                text
            }
            Err(_) => String::new(),
        },
        None => String::new(),
    };

    let Some(exit_status) = status else {
        return Err(HarnessError::new(format!(
            "执行 bili plugin install pi 超时（>{}s）",
            timeout.as_secs()
        )));
    };

    if exit_status.success() {
        let summary = if !out_text.is_empty() {
            format!("已安装 Pi 原生插件：{}", first_non_empty_line(&out_text))
        } else {
            "已执行 bili plugin install pi，Pi 原生插件安装完成".to_string()
        };
        Ok(summary)
    } else {
        let detail = if !err_text.is_empty() {
            first_non_empty_line(&err_text).to_string()
        } else if !out_text.is_empty() {
            first_non_empty_line(&out_text).to_string()
        } else {
            format!("退出状态 {exit_status}")
        };
        Err(HarnessError::new(format!(
            "安装 Pi 原生插件失败：{detail}"
        )))
    }
}

fn first_non_empty_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(text.trim())
}

// ---------------------------------------------------------------------------
// 3. Codex combined-ca.pem strict validation & resolution (Red Line #2)
// ---------------------------------------------------------------------------

/// Result of resolving Codex's required `<bili_data_dir>/ca/combined-ca.pem`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CodexCaResolution {
    pub combined_ca_path: Option<PathBuf>,
    pub missing_reason: Option<String>,
}

/// Validates that `path` points strictly to an existing, non-empty `combined-ca.pem` file.
///
/// Architectural Red Line #2: explicitly rejects `root-ca.pem` or any other filename.
pub fn validate_combined_ca_file(path: &Path) -> Result<PathBuf, String> {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err("无效的 CA 证书路径（缺少文件名）".to_string());
    };
    if file_name.eq_ignore_ascii_case(BILI_ROOT_CA_FILENAME) {
        return Err(format!(
            "拒绝将 {BILI_ROOT_CA_FILENAME} 用作 Codex SSL_CERT_FILE（必须使用 {BILI_COMBINED_CA_FILENAME}）"
        ));
    }
    if !file_name.eq_ignore_ascii_case(BILI_COMBINED_CA_FILENAME) {
        return Err(format!(
            "Codex SSL_CERT_FILE 必须指向 {BILI_COMBINED_CA_FILENAME}，实际为 {file_name}"
        ));
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => Ok(path.to_path_buf()),
        Ok(meta) if meta.is_file() => Err(format!(
            "combined-ca.pem 文件为空：{}",
            path.display()
        )),
        Ok(_) => Err(format!(
            "combined-ca.pem 路径不是常规文件：{}",
            path.display()
        )),
        Err(_) => Err(format!(
            "未找到 combined-ca.pem：{}",
            path.display()
        )),
    }
}

/// Returns standard candidate `bili` data directories for the current OS user.
pub fn default_bili_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !dirs.contains(&p) {
            dirs.push(p);
        }
    };

    if let Some(env_dir) = std::env::var_os("BILI_DATA_DIR").filter(|v| !v.is_empty()) {
        push_unique(PathBuf::from(env_dir));
    }
    if let Some(home) = std::env::home_dir() {
        push_unique(home.join(".billion-context"));
        push_unique(home.join(".bili"));
        #[cfg(target_os = "macos")]
        {
            push_unique(home.join("Library/Application Support/billion-context"));
            push_unique(home.join("Library/Caches/billion-context"));
        }
        if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            push_unique(PathBuf::from(xdg_data).join("billion-context"));
        } else {
            push_unique(home.join(".local").join("share").join("billion-context"));
        }
        if let Some(xdg_config) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            push_unique(PathBuf::from(xdg_config).join("billion-context"));
        } else {
            push_unique(home.join(".config").join("billion-context"));
        }
    }
    if cfg!(windows) {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            push_unique(PathBuf::from(local_app_data).join("billion-context"));
        }
        if let Some(app_data) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            push_unique(PathBuf::from(app_data).join("billion-context"));
        }
    }
    dirs
}

/// Resolves and strictly validates `<bili_data_dir>/ca/combined-ca.pem` for Codex MITM.
///
/// Never falls back to `root-ca.pem`. When missing, returns `combined_ca_path: None` with a
/// truthful, actionable `missing_reason`.
pub fn resolve_codex_combined_ca(
    reported_ca_path: Option<&Path>,
    reported_data_dir: Option<&Path>,
    candidate_data_dirs: &[PathBuf],
) -> CodexCaResolution {
    let mut rejected_root_ca_seen = false;
    let mut explicit_rejection: Option<String> = None;

    if let Some(reported) = reported_ca_path {
        match validate_combined_ca_file(reported) {
            Ok(valid) => {
                return CodexCaResolution {
                    combined_ca_path: Some(valid),
                    missing_reason: None,
                };
            }
            Err(reason) => {
                if reported
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(BILI_ROOT_CA_FILENAME))
                {
                    rejected_root_ca_seen = true;
                }
                explicit_rejection = Some(reason);
            }
        }
    }

    let mut data_dirs: Vec<&Path> = Vec::new();
    if let Some(dir) = reported_data_dir {
        data_dirs.push(dir);
    }
    for dir in candidate_data_dirs {
        if !data_dirs.contains(&dir.as_path()) {
            data_dirs.push(dir.as_path());
        }
    }

    for dir in &data_dirs {
        let combined = dir.join("ca").join(BILI_COMBINED_CA_FILENAME);
        if let Ok(valid) = validate_combined_ca_file(&combined) {
            return CodexCaResolution {
                combined_ca_path: Some(valid),
                missing_reason: None,
            };
        }
        let root_only = dir.join("ca").join(BILI_ROOT_CA_FILENAME);
        if root_only.is_file() {
            rejected_root_ca_seen = true;
        }
    }

    let missing_reason = if rejected_root_ca_seen {
        format!(
            "仅检测到 {BILI_ROOT_CA_FILENAME}，缺少 {BILI_COMBINED_CA_FILENAME}；严禁将 {BILI_ROOT_CA_FILENAME} 注入 Codex SSL_CERT_FILE，已跳过 Codex 代理注入"
        )
    } else if let Some(reason) = explicit_rejection {
        reason
    } else {
        format!(
            "未找到 <bili_data_dir>/ca/{BILI_COMBINED_CA_FILENAME}，已跳过 Codex MITM 注入（请确认 bili 已完成 CA 初始化）"
        )
    };

    CodexCaResolution {
        combined_ca_path: None,
        missing_reason: Some(missing_reason),
    }
}

// ---------------------------------------------------------------------------
// 4. Direct loopback HTTP telemetry client (1500ms timeout, bypasses system proxy)
// ---------------------------------------------------------------------------

/// Parsed response from `GET /__bili/health`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BiliHealthProbe {
    Starting {
        reason: Option<String>,
    },
    Healthy {
        port: u16,
        version: String,
        pid: Option<u32>,
        data_dir: Option<PathBuf>,
        combined_ca_path: Option<PathBuf>,
    },
    Unhealthy(String),
}

/// Parsed response from `GET /__bili/status`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BiliStatusProbe {
    pub storage_degraded: bool,
    pub storage_reason: Option<String>,
    pub ingest_failures: Option<u64>,
    pub data_dir: Option<PathBuf>,
    pub combined_ca_path: Option<PathBuf>,
}

/// Aggregated result of probing an endpoint (`/__bili/health` + `/__bili/status`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BiliEndpointProbe {
    pub endpoint: String,
    pub status: BiliServiceStatus,
    pub data_dir: Option<PathBuf>,
    pub combined_ca_path: Option<PathBuf>,
    pub error: Option<String>,
}

struct RawHttpResponse {
    status_code: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawHttpResponse {
    fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Percent-encodes a query parameter value according to RFC 3986 unreserved characters.
pub fn percent_encode_query_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Performs a direct HTTP/1.1 `GET` over raw `TcpStream` (explicitly bypassing any system
/// `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` environment variables) with an end-to-end deadline.
///
/// Strictly enforces local loopback addresses only (`127.0.0.1`, `localhost`, `[::1]`) both on
/// the endpoint string AND on every resolved [`SocketAddr`] before opening a TCP socket.
fn http_get_direct(
    endpoint: &str,
    path_and_query: &str,
    timeout: Duration,
) -> Result<RawHttpResponse, HarnessError> {
    let normalized = validate_bili_endpoint(endpoint).map_err(HarnessError::new)?;
    let (host, port) = parse_bili_endpoint_host_port(&normalized)
        .ok_or_else(|| HarnessError::new(format!("无法解析 bili 地址端口：{endpoint}")))?;

    let deadline = Instant::now() + timeout;
    let mut addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|err| HarnessError::new(format!("解析 {host}:{port} 失败：{err}")))?
        .filter(|addr| addr.ip().is_loopback())
        .collect();
    if addrs.is_empty() {
        return Err(HarnessError::new(format!(
            "安全策略拒绝连接非本机回环地址：{host}:{port}"
        )));
    }
    // Prefer IPv4 loopback first when resolving `localhost` so dual-stack hosts match `127.0.0.1`.
    addrs.sort_by_key(|a| u8::from(a.is_ipv6()));

    let mut last_connect_err: Option<std::io::Error> = None;
    let mut stream_opt: Option<TcpStream> = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(err) => {
                last_connect_err = Some(err);
            }
        }
    }

    let mut stream = stream_opt.ok_or_else(|| {
        let detail = last_connect_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "连接超时".to_string());
        HarnessError::new(format!("连接 {normalized} 失败：{detail}"))
    })?;

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HarnessError::new(format!("请求 {normalized}{path_and_query} 超时")));
    }
    let _ = stream.set_write_timeout(Some(remaining));
    let _ = stream.set_read_timeout(Some(remaining));

    let host_header = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: application/json\r\nUser-Agent: gpui-harness-workbench\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|err| HarnessError::new(format!("发送请求到 {normalized} 失败：{err}")))?;
    let _ = stream.flush();

    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(HarnessError::new(format!(
                "读取 {normalized}{path_and_query} 响应超时"
            )));
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len().saturating_add(n) > MAX_BILI_HTTP_RESPONSE_BYTES {
                    return Err(HarnessError::new(format!(
                        "{normalized}{path_and_query} 响应超过大小上限"
                    )));
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(HarnessError::new(format!(
                    "读取 {normalized}{path_and_query} 响应失败：{err}"
                )));
            }
        }
    }

    parse_raw_http_response(&raw)
}

fn parse_raw_http_response(raw: &[u8]) -> Result<RawHttpResponse, HarnessError> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| HarnessError::new("bili HTTP 响应缺少头部结束分隔符"))?;
    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| HarnessError::new("bili HTTP 响应头包含非法 UTF-8"))?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| HarnessError::new("bili HTTP 响应缺少状态行"))?;
    let status_code = status_line
        .split_ascii_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| HarnessError::new(format!("无法解析 HTTP 状态行：{status_line}")))?;

    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let body_slice = &raw[header_end + 4..];
    let is_chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding")
            && v.to_ascii_lowercase().contains("chunked")
    });
    let body = if is_chunked {
        decode_chunked_body(body_slice)?
    } else {
        body_slice.to_vec()
    };

    Ok(RawHttpResponse {
        status_code,
        headers,
        body,
    })
}

fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>, HarnessError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_crlf])
            .map_err(|_| HarnessError::new("chunked 长度行非 UTF-8"))?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| HarnessError::new(format!("非法 chunked 长度：{size_line}")))?;
        pos += rel_crlf + 2;
        if size == 0 {
            break;
        }
        if pos.saturating_add(size) > raw.len() {
            return Err(HarnessError::new("chunked 响应体被截断"));
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

/// Parses a `/__bili/health` JSON response into [`BiliHealthProbe`].
pub fn parse_bili_health_json(status_code: u16, body: &[u8], port: u16) -> BiliHealthProbe {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let reason = parsed
        .as_ref()
        .and_then(|v| v.get("reason").or_else(|| v.get("error")).or_else(|| v.get("message")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if status_code == 503 {
        if reason
            .as_deref()
            .is_none_or(|r| r.to_ascii_lowercase().contains("start"))
        {
            return BiliHealthProbe::Starting { reason };
        }
        return BiliHealthProbe::Unhealthy(
            reason.unwrap_or_else(|| "bili 服务暂不可用 (HTTP 503)".to_string()),
        );
    }

    let Some(json) = parsed else {
        return BiliHealthProbe::Unhealthy(format!(
            "/__bili/health 返回无效 JSON (HTTP {status_code})"
        ));
    };

    if status_code == 200 {
        let ok = json.get("ok").and_then(Value::as_bool);
        if ok == Some(false) {
            if reason
                .as_deref()
                .is_some_and(|r| r.to_ascii_lowercase().contains("start"))
            {
                return BiliHealthProbe::Starting { reason };
            }
            return BiliHealthProbe::Unhealthy(
                reason.unwrap_or_else(|| "/__bili/health 返回 ok=false".to_string()),
            );
        }
        let version = json
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let pid = json
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok());
        let data_dir = extract_data_dir_from_json(&json);
        let combined_ca_path = extract_combined_ca_path_from_json(&json);
        return BiliHealthProbe::Healthy {
            port,
            version,
            pid,
            data_dir,
            combined_ca_path,
        };
    }

    BiliHealthProbe::Unhealthy(
        reason.unwrap_or_else(|| format!("/__bili/health 返回 HTTP {status_code}")),
    )
}

/// Parses a `/__bili/status` JSON response, extracting `storage.degraded` and optional CA/data paths.
pub fn parse_bili_status_json(
    status_code: u16,
    body: &[u8],
) -> Result<BiliStatusProbe, HarnessError> {
    if status_code != 200 {
        return Err(HarnessError::new(format!(
            "/__bili/status 返回 HTTP {status_code}"
        )));
    }
    let json: Value = serde_json::from_slice(body)
        .map_err(|err| HarnessError::new(format!("解析 /__bili/status JSON 失败：{err}")))?;

    let storage = json.get("storage");
    let storage_degraded = storage
        .and_then(|s| s.get("degraded"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let storage_reason = storage
        .and_then(|s| {
            s.get("reason")
                .or_else(|| s.get("sidecarLastError"))
                .or_else(|| s.get("sidecar_last_error"))
                .or_else(|| s.get("error"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let ingest_failures = storage
        .and_then(|s| s.get("ingestFailures").or_else(|| s.get("ingest_failures")))
        .and_then(Value::as_u64);

    Ok(BiliStatusProbe {
        storage_degraded,
        storage_reason,
        ingest_failures,
        data_dir: extract_data_dir_from_json(&json),
        combined_ca_path: extract_combined_ca_path_from_json(&json),
    })
}

fn extract_data_dir_from_json(json: &Value) -> Option<PathBuf> {
    let candidates = [
        json.get("dataDir"),
        json.get("data_dir"),
        json.get("storage").and_then(|s| s.get("dataDir")),
        json.get("storage").and_then(|s| s.get("data_dir")),
        json.get("config").and_then(|c| c.get("dataDir")),
        json.get("config").and_then(|c| c.get("data_dir")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(s) = candidate.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(s));
        }
    }
    None
}

fn extract_combined_ca_path_from_json(json: &Value) -> Option<PathBuf> {
    let candidates = [
        json.get("combinedCaPath"),
        json.get("combined_ca_path"),
        json.get("ca").and_then(|c| c.get("combinedPath")),
        json.get("ca").and_then(|c| c.get("combinedCaPath")),
        json.get("ca").and_then(|c| c.get("combined_ca_path")),
        json.get("ca").and_then(|c| c.get("combined")),
        json.get("tls").and_then(|t| t.get("combinedCaPath")),
        json.get("tls").and_then(|t| t.get("combined_ca_path")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(s) = candidate.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(s));
        }
    }
    None
}

/// Permissively parses `/__bili/plugin/status?conversationId=<native_id>` JSON while strictly
/// enforcing honesty invariants: missing fields stay `None` and are never fabricated as `0`/`0%`.
///
/// HTTP 404 is treated as an unknown / not-yet-observed session (`route: None`, `stats: None`),
/// allowing the frontend to render `待首轮` rather than an error.
pub fn parse_bili_session_offload_json(
    status_code: u16,
    body: &[u8],
    native_conversation_id: &str,
    sampled_at: String,
    source_endpoint: String,
) -> Result<BiliSessionOffload, HarnessError> {
    if status_code == 404 {
        return Ok(BiliSessionOffload {
            route: None,
            stats: None,
            sampled_at: Some(sampled_at),
            phase: None,
            native_session_id: Some(native_conversation_id.to_string()),
            source_endpoint: Some(source_endpoint),
        });
    }
    if status_code != 200 {
        return Err(HarnessError::new(format!(
            "/__bili/plugin/status 返回 HTTP {status_code}"
        )));
    }
    let json: Value = serde_json::from_slice(body).map_err(|err| {
        HarnessError::new(format!("解析 /__bili/plugin/status JSON 失败：{err}"))
    })?;

    let phase = json
        .get("phase")
        .or_else(|| json.get("panel").and_then(|p| p.get("phase")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let scopes = collect_metric_scopes(&json);
    let tokens_before = find_u64_in_scopes(
        &scopes,
        &[
            "tokensBefore",
            "tokens_before",
            "originalTokens",
            "original_tokens",
            "rawTokens",
            "raw_tokens",
            "uncompressedTokens",
            "uncompressed_tokens",
            "beforeTokens",
            "before_tokens",
        ],
    );
    let mut tokens_after = find_u64_in_scopes(
        &scopes,
        &[
            "tokensAfter",
            "tokens_after",
            "compressedTokens",
            "compressed_tokens",
            "effectiveTokens",
            "effective_tokens",
            "sentTokens",
            "sent_tokens",
            "afterTokens",
            "after_tokens",
        ],
    );
    // Only consider generic `contextTokens` as `tokens_after` when `tokens_before` is also
    // explicitly present, avoiding false compression stats from raw un-offloaded context counts.
    if tokens_after.is_none() && tokens_before.is_some() {
        tokens_after = find_u64_in_scopes(&scopes, &["contextTokens", "context_tokens"]);
    }

    let folded_ranges = find_folded_ranges_in_scopes(&scopes);
    let prefix_cache_hit_permille = find_prefix_cache_hit_permille_in_scopes(&scopes);

    let stats_candidate = BiliOffloadStats {
        tokens_before,
        tokens_after,
        folded_ranges,
        prefix_cache_hit_permille,
    };
    let stats = (!stats_candidate.is_empty()).then_some(stats_candidate);
    let route = infer_bili_route_state(&json, phase.as_deref(), stats.is_some());

    Ok(BiliSessionOffload {
        route,
        stats,
        sampled_at: Some(sampled_at),
        phase,
        native_session_id: Some(native_conversation_id.to_string()),
        source_endpoint: Some(source_endpoint),
    })
}

fn collect_metric_scopes<'a>(root: &'a Value) -> Vec<&'a Value> {
    let mut scopes = Vec::with_capacity(6);
    for key in ["stats", "offload", "compression", "panel", "metrics"] {
        if let Some(sub) = root.get(key) {
            if let Some(nested) = sub.get("stats") {
                scopes.push(nested);
            }
            scopes.push(sub);
        }
    }
    scopes.push(root);
    scopes
}

fn find_u64_in_scopes(scopes: &[&Value], keys: &[&str]) -> Option<u64> {
    for scope in scopes {
        for &key in keys {
            if let Some(val) = scope.get(key) {
                if let Some(n) = val.as_u64() {
                    return Some(n);
                }
                if let Some(f) = val.as_f64()
                    && f.is_finite()
                    && f >= 0.0
                    && f.fract() == 0.0
                {
                    return Some(f as u64);
                }
            }
        }
    }
    None
}

fn find_folded_ranges_in_scopes(scopes: &[&Value]) -> Option<u32> {
    const KEYS: &[&str] = &[
        "foldedRanges",
        "folded_ranges",
        "foldedRangeCount",
        "folded_range_count",
        "compressedRanges",
        "compressed_ranges",
        "segmentCount",
        "segment_count",
    ];
    for scope in scopes {
        for &key in KEYS {
            if let Some(val) = scope.get(key) {
                if let Some(n) = val.as_u64().and_then(|v| u32::try_from(v).ok()) {
                    return Some(n);
                }
                if let Some(arr) = val.as_array() {
                    return u32::try_from(arr.len()).ok();
                }
            }
        }
    }
    None
}

fn find_prefix_cache_hit_permille_in_scopes(scopes: &[&Value]) -> Option<u16> {
    const PERMILLE_KEYS: &[&str] = &[
        "prefixCacheHitPermille",
        "prefix_cache_hit_permille",
        "cacheHitPermille",
        "cache_hit_permille",
    ];
    const FRACTION_KEYS: &[&str] = &[
        "prefixCacheHitRate",
        "prefix_cache_hit_rate",
        "prefixCacheHitRatio",
        "prefix_cache_hit_ratio",
        "cacheHitRate",
        "cache_hit_rate",
    ];
    const PERCENT_KEYS: &[&str] = &[
        "prefixCacheHitPercent",
        "prefix_cache_hit_percent",
        "cacheHitPercent",
        "cache_hit_percent",
    ];

    for scope in scopes {
        for &key in PERMILLE_KEYS {
            if let Some(n) = scope.get(key).and_then(Value::as_u64)
                && n <= 1000
            {
                return Some(n as u16);
            }
        }
    }
    for scope in scopes {
        for &key in FRACTION_KEYS {
            if let Some(v) = scope.get(key).and_then(Value::as_f64) {
                if (0.0..=1.0).contains(&v) {
                    return BiliOffloadStats::fraction_to_permille(v);
                }
                if (1.0..=100.0).contains(&v) {
                    return BiliOffloadStats::percent_to_permille(v);
                }
            }
        }
    }
    for scope in scopes {
        for &key in PERCENT_KEYS {
            if let Some(v) = scope.get(key).and_then(Value::as_f64) {
                return BiliOffloadStats::percent_to_permille(v);
            }
        }
    }
    None
}

fn infer_bili_route_state(
    root: &Value,
    phase: Option<&str>,
    has_stats: bool,
) -> Option<BiliRouteState> {
    let route_str = root
        .get("route")
        .or_else(|| root.get("routeState"))
        .or_else(|| root.get("route_state"))
        .or_else(|| root.get("panel").and_then(|p| p.get("route")))
        .and_then(Value::as_str);
    if let Some(raw) = route_str {
        match raw.trim().to_ascii_lowercase().as_str() {
            "routed" | "proxied" | "active" => return Some(BiliRouteState::Routed),
            "not_routed" | "notrouted" | "direct" | "bypassed" | "unrouted" => {
                return Some(BiliRouteState::NotRouted);
            }
            "tools_only" | "toolsonly" => return Some(BiliRouteState::ToolsOnly),
            "remote_unsupported" | "remoteunsupported" => {
                return Some(BiliRouteState::RemoteUnsupported);
            }
            _ => {}
        }
    }

    if root
        .get("toolsOnly")
        .or_else(|| root.get("tools_only"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some(BiliRouteState::ToolsOnly);
    }

    if let Some(routed) = root.get("routed").and_then(Value::as_bool) {
        return Some(if routed {
            BiliRouteState::Routed
        } else {
            BiliRouteState::NotRouted
        });
    }

    if let Some(p) = phase {
        match p.trim().to_ascii_lowercase().as_str() {
            "not_routed" | "notrouted" | "bypassed" => return Some(BiliRouteState::NotRouted),
            "tools_only" | "toolsonly" => return Some(BiliRouteState::ToolsOnly),
            "active" | "idle" | "ready" | "compressing" | "compressed" | "routed" => {
                return Some(BiliRouteState::Routed);
            }
            _ => {}
        }
    }

    if has_stats {
        return Some(BiliRouteState::Routed);
    }

    None
}

/// Calls `GET /__bili/health` directly (bypassing system proxy, loopback-only).
pub fn fetch_bili_health(
    endpoint: &str,
    timeout: Duration,
) -> Result<BiliHealthProbe, HarnessError> {
    let normalized = validate_bili_endpoint(endpoint).map_err(HarnessError::new)?;
    let (_, port) = parse_bili_endpoint_host_port(&normalized)
        .ok_or_else(|| HarnessError::new(format!("无法解析 bili 端口：{endpoint}")))?;
    let resp = http_get_direct(&normalized, "/__bili/health", timeout)?;
    let _ = resp.header_value("content-type");
    Ok(parse_bili_health_json(resp.status_code, &resp.body, port))
}

/// Calls `GET /__bili/status` directly (bypassing system proxy, loopback-only).
pub fn fetch_bili_status(
    endpoint: &str,
    timeout: Duration,
) -> Result<BiliStatusProbe, HarnessError> {
    let resp = http_get_direct(endpoint, "/__bili/status", timeout)?;
    parse_bili_status_json(resp.status_code, &resp.body)
}

/// Calls `GET /__bili/plugin/status?conversationId=<native_id>` directly (bypassing system proxy, loopback-only).
pub fn fetch_bili_session_offload(
    endpoint: &str,
    native_conversation_id: &str,
    sampled_at: String,
    timeout: Duration,
) -> Result<BiliSessionOffload, HarnessError> {
    let normalized = validate_bili_endpoint(endpoint).map_err(HarnessError::new)?;
    let query = format!(
        "/__bili/plugin/status?conversationId={}",
        percent_encode_query_value(native_conversation_id)
    );
    let resp = http_get_direct(&normalized, &query, timeout)?;
    parse_bili_session_offload_json(
        resp.status_code,
        &resp.body,
        native_conversation_id,
        sampled_at,
        format!("{normalized}/__bili/plugin/status"),
    )
}

/// Performs a complete health + status probe against a loopback-validated `endpoint`.
pub fn probe_bili_endpoint(endpoint: &str, timeout: Duration) -> BiliEndpointProbe {
    let normalized = match validate_bili_endpoint(endpoint) {
        Ok(norm) => norm,
        Err(msg) => {
            return BiliEndpointProbe {
                endpoint: endpoint.to_string(),
                status: BiliServiceStatus::Unreachable(msg.clone()),
                data_dir: None,
                combined_ca_path: None,
                error: Some(msg),
            };
        }
    };

    match fetch_bili_health(&normalized, timeout) {
        Ok(BiliHealthProbe::Starting { .. }) => BiliEndpointProbe {
            endpoint: normalized,
            status: BiliServiceStatus::Starting,
            data_dir: None,
            combined_ca_path: None,
            error: None,
        },
        Ok(BiliHealthProbe::Healthy {
            port,
            version,
            data_dir,
            combined_ca_path,
            ..
        }) => {
            let mut merged_data_dir = data_dir;
            let mut merged_ca = combined_ca_path;
            match fetch_bili_status(&normalized, timeout) {
                Ok(st) => {
                    if st.data_dir.is_some() {
                        merged_data_dir = st.data_dir;
                    }
                    if st.combined_ca_path.is_some() {
                        merged_ca = st.combined_ca_path;
                    }
                    if st.storage_degraded {
                        let reason = st
                            .storage_reason
                            .unwrap_or_else(|| "bili 存储处于降级模式".to_string());
                        BiliEndpointProbe {
                            endpoint: normalized,
                            status: BiliServiceStatus::Degraded(reason.clone()),
                            data_dir: merged_data_dir,
                            combined_ca_path: merged_ca,
                            error: Some(reason),
                        }
                    } else {
                        BiliEndpointProbe {
                            endpoint: normalized,
                            status: BiliServiceStatus::Running { port, version },
                            data_dir: merged_data_dir,
                            combined_ca_path: merged_ca,
                            error: None,
                        }
                    }
                }
                Err(_) => BiliEndpointProbe {
                    endpoint: normalized,
                    status: BiliServiceStatus::Running { port, version },
                    data_dir: merged_data_dir,
                    combined_ca_path: merged_ca,
                    error: None,
                },
            }
        }
        Ok(BiliHealthProbe::Unhealthy(reason)) => BiliEndpointProbe {
            endpoint: normalized,
            status: BiliServiceStatus::Unreachable(reason.clone()),
            data_dir: None,
            combined_ca_path: None,
            error: Some(reason),
        },
        Err(err) => BiliEndpointProbe {
            endpoint: normalized,
            status: BiliServiceStatus::Unreachable(err.message.clone()),
            data_dir: None,
            combined_ca_path: None,
            error: Some(err.message),
        },
    }
}

// ---------------------------------------------------------------------------
// 5. Per-process Harness environment injection & fingerprinting (Red Lines #1 & #2)
// ---------------------------------------------------------------------------

/// Runtime context snapshot used by Harness launch factories to compute per-process `bili` env.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BiliLaunchContext {
    pub config: BiliConfig,
    pub service_status: BiliServiceStatus,
    pub pi_plugin_installed: bool,
    pub codex_combined_ca_path: Option<PathBuf>,
}

/// Computed per-process environment variables and matching spawn-time fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BiliLaunchInjection {
    pub env: Vec<(String, String)>,
    pub fingerprint: BiliEnvFingerprint,
}

/// Builds the `CLOUD_CODE_URL` value for `agy` by wrapping either a custom upstream URL or
/// [`DEFAULT_CLOUD_CODE_UPSTREAM_URL`] with `<proxy_endpoint>/bili/<upstream>`.
pub fn build_agy_cloud_code_relay_url(
    proxy_endpoint: &str,
    upstream_override: Option<&str>,
) -> String {
    let base = proxy_endpoint.trim().trim_end_matches('/');
    let upstream = upstream_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            // Avoid double-wrapping if an existing value already contains `/bili/<upstream>`.
            let unwrapped = if let Some((_, after)) = raw.split_once("/bili/") {
                after.trim()
            } else {
                raw
            };
            unwrapped.trim_end_matches('/')
        })
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_CLOUD_CODE_UPSTREAM_URL);
    format!("{base}/bili/{upstream}")
}

/// Ensures `127.0.0.1` and `localhost` are present in `NO_PROXY` without losing existing entries.
pub fn merge_codex_no_proxy(existing: Option<&str>) -> String {
    let mut entries: Vec<String> = Vec::new();
    let mut push_unique = |item: &str| {
        let trimmed = item.trim();
        if !trimmed.is_empty()
            && !entries
                .iter()
                .any(|e| e.eq_ignore_ascii_case(trimmed))
        {
            entries.push(trimmed.to_string());
        }
    };
    if let Some(raw) = existing {
        for part in raw.split(',') {
            push_unique(part);
        }
    }
    push_unique("127.0.0.1");
    push_unique("localhost");
    entries.join(",")
}

/// Resolves the validated local-loopback target `(endpoint, port)` from `config`.
///
/// Returns `None` if an External endpoint is invalid or non-loopback (preventing any
/// off-box injection into child Harness environments).
pub fn resolve_target_bili_endpoint(config: &BiliConfig) -> Option<(String, u16)> {
    match &config.mode {
        BiliRunMode::Managed => {
            let port = config.effective_managed_port();
            let ep = validate_bili_endpoint(&format!("http://127.0.0.1:{port}")).ok()?;
            Some((ep, port))
        }
        BiliRunMode::External { endpoint } => {
            let norm = validate_bili_endpoint(endpoint).ok()?;
            let (_, port) = parse_bili_endpoint_host_port(&norm)?;
            Some((norm, port))
        }
    }
}

/// Pure function computing the exact per-process environment variables and [`BiliEnvFingerprint`]
/// to inject for `harness` under `ctx` (following design doc §2.2).
///
/// Enforces:
/// - Never mutates process-global environment variables.
/// - Strictly validates local loopback target endpoints (`127.0.0.1`, `localhost`, `[::1]`).
/// - Strictly separates **target config** (`ctx.config.mode` / `managed_port` / `endpoint`) from
///   **actual running status** (`ctx.service_status`): only treats the service as live for
///   injection when `Running.port` matches the target port, never injecting a stale port after
///   mode switch or managed port change.
/// - For Codex, strictly validates `combined-ca.pem` via [`validate_combined_ca_file`] and
///   refuses to inject anything if missing or invalid (never falling back to `root-ca.pem`).
pub fn build_bili_launch_injection(
    harness: HarnessKind,
    ctx: &BiliLaunchContext,
    existing_env: &[(String, String)],
    host_cloud_code_url: Option<&str>,
) -> BiliLaunchInjection {
    if !ctx.config.enabled || !ctx.config.is_harness_enabled(harness) {
        return BiliLaunchInjection {
            env: Vec::new(),
            fingerprint: BiliEnvFingerprint::inactive(),
        };
    }

    let Some((target_ep, target_port)) = resolve_target_bili_endpoint(&ctx.config) else {
        return BiliLaunchInjection {
            env: Vec::new(),
            fingerprint: BiliEnvFingerprint::inactive(),
        };
    };

    let running_matching_target = match &ctx.service_status {
        BiliServiceStatus::Running {
            port: running_port, ..
        } if *running_port == target_port => Some((target_ep.clone(), target_port)),
        _ => None,
    };

    match harness {
        HarnessKind::Pi => {
            if !ctx.pi_plugin_installed && running_matching_target.is_none() {
                return BiliLaunchInjection {
                    env: Vec::new(),
                    fingerprint: BiliEnvFingerprint::inactive(),
                };
            }
            let (endpoint, port) = running_matching_target.unwrap_or((target_ep, target_port));
            BiliLaunchInjection {
                env: vec![("BILI_PROXY_URL".to_string(), endpoint.clone())],
                fingerprint: BiliEnvFingerprint {
                    enabled: true,
                    port: Some(port),
                    endpoint: Some(endpoint),
                    strategy_enabled: true,
                    combined_ca_path: None,
                },
            }
        }
        HarnessKind::Agy => {
            let Some((endpoint, port)) = running_matching_target else {
                return BiliLaunchInjection {
                    env: Vec::new(),
                    fingerprint: BiliEnvFingerprint::inactive(),
                };
            };
            let existing_cloud_code = existing_env
                .iter()
                .rev()
                .find(|(k, v)| k.eq_ignore_ascii_case("CLOUD_CODE_URL") && !v.trim().is_empty())
                .map(|(_, v)| v.as_str())
                .or_else(|| host_cloud_code_url.map(str::trim).filter(|s| !s.is_empty()));
            let relay_url = build_agy_cloud_code_relay_url(&endpoint, existing_cloud_code);
            BiliLaunchInjection {
                env: vec![("CLOUD_CODE_URL".to_string(), relay_url)],
                fingerprint: BiliEnvFingerprint {
                    enabled: true,
                    port: Some(port),
                    endpoint: Some(endpoint),
                    strategy_enabled: true,
                    combined_ca_path: None,
                },
            }
        }
        HarnessKind::Codex => {
            let Some((endpoint, port)) = running_matching_target else {
                return BiliLaunchInjection {
                    env: Vec::new(),
                    fingerprint: BiliEnvFingerprint::inactive(),
                };
            };
            let Some(ref raw_ca_path) = ctx.codex_combined_ca_path else {
                return BiliLaunchInjection {
                    env: Vec::new(),
                    fingerprint: BiliEnvFingerprint::inactive(),
                };
            };
            // Defense-in-depth for Red Line #2: strictly verify `combined-ca.pem` right before injection.
            let Ok(valid_ca_path) = validate_combined_ca_file(raw_ca_path) else {
                return BiliLaunchInjection {
                    env: Vec::new(),
                    fingerprint: BiliEnvFingerprint::inactive(),
                };
            };
            let existing_no_proxy = existing_env
                .iter()
                .rev()
                .find(|(k, v)| k.eq_ignore_ascii_case("NO_PROXY") && !v.trim().is_empty())
                .map(|(_, v)| v.as_str());
            let no_proxy = merge_codex_no_proxy(existing_no_proxy);
            BiliLaunchInjection {
                env: vec![
                    ("HTTPS_PROXY".to_string(), endpoint.clone()),
                    (
                        "SSL_CERT_FILE".to_string(),
                        valid_ca_path.to_string_lossy().into_owned(),
                    ),
                    ("NO_PROXY".to_string(), no_proxy),
                ],
                fingerprint: BiliEnvFingerprint {
                    enabled: true,
                    port: Some(port),
                    endpoint: Some(endpoint),
                    strategy_enabled: true,
                    combined_ca_path: Some(valid_ca_path),
                },
            }
        }
    }
}

/// Thread-safe injector shared between `CoreWorker` and Harness launch factories.
#[derive(Clone, Default)]
pub struct BiliLaunchInjector {
    inner: Arc<Mutex<BiliLaunchContext>>,
}

impl BiliLaunchInjector {
    pub fn new(ctx: BiliLaunchContext) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ctx)),
        }
    }

    pub fn update(&self, ctx: BiliLaunchContext) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = ctx;
        }
    }

    pub fn snapshot(&self) -> BiliLaunchContext {
        self.inner
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Computes the target [`BiliEnvFingerprint`] for `harness` under the current context.
    pub fn target_fingerprint(&self, harness: HarnessKind) -> BiliEnvFingerprint {
        let ctx = self.snapshot();
        build_bili_launch_injection(harness, &ctx, &[], None).fingerprint
    }

    /// Applies isolated `bili` env variables onto a [`CodexLaunchConfig`] (single-process only).
    pub fn apply_to_codex_launch(&self, launch: &mut CodexLaunchConfig) -> BiliEnvFingerprint {
        let ctx = self.snapshot();
        let injection = build_bili_launch_injection(HarnessKind::Codex, &ctx, &launch.env, None);
        if !injection.env.is_empty() {
            let owned = std::mem::replace(launch, CodexLaunchConfig::for_binary(PathBuf::new()));
            *launch = owned.with_env_vars(&injection.env);
        }
        injection.fingerprint
    }

    /// Applies isolated `bili` env variables onto a [`PiLaunchConfig`] (single-process only).
    pub fn apply_to_pi_launch(&self, launch: &mut PiLaunchConfig) -> BiliEnvFingerprint {
        let ctx = self.snapshot();
        let injection = build_bili_launch_injection(HarnessKind::Pi, &ctx, &launch.env, None);
        if !injection.env.is_empty() {
            let owned = std::mem::replace(launch, PiLaunchConfig::for_binary(PathBuf::new()));
            *launch = owned.with_env_vars(&injection.env);
        }
        injection.fingerprint
    }

    /// Applies isolated `bili` env variables onto an [`AgyLaunchConfig`] (single-process only).
    pub fn apply_to_agy_launch(&self, launch: &mut AgyLaunchConfig) -> BiliEnvFingerprint {
        let ctx = self.snapshot();
        let host_cloud_code_url = std::env::var("CLOUD_CODE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let injection = build_bili_launch_injection(
            HarnessKind::Agy,
            &ctx,
            &launch.env,
            host_cloud_code_url.as_deref(),
        );
        if !injection.env.is_empty() {
            let owned = std::mem::replace(launch, AgyLaunchConfig::for_binary(PathBuf::new()));
            *launch = owned.with_env_vars(&injection.env);
        }
        injection.fingerprint
    }
}

// ---------------------------------------------------------------------------
// 6. Managed `bili` process lifecycle manager
// ---------------------------------------------------------------------------

/// Live state of the workbench-managed `bili` subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedBiliProcessState {
    NotRunning,
    Alive { port: u16, root_pid: u32 },
    Exited { port: u16, detail: String },
}

/// Bounded grace period when joining the stderr drain thread after terminating the process tree.
/// Prevents `CoreWorker` from ever deadlocking even if an escaped descendant still holds stderr.
const BILI_STDERR_JOIN_TIMEOUT: Duration = Duration::from_millis(300);

struct ManagedBiliChild {
    tree: ManagedProcessTree,
    port: u16,
    binary_path: PathBuf,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    stderr_done_rx: Option<flume::Receiver<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl ManagedBiliChild {
    /// Terminates and drops the entire managed process tree FIRST so any descendant holding the
    /// stderr pipe write end is closed before joining the drain thread (bounded, deadlock-free).
    fn teardown_and_reap(mut self, terminate_timeout: Duration) -> (Result<(), crate::process::JobError>, Option<String>) {
        let term_res = self.tree.terminate_and_wait(terminate_timeout);
        // Drop the tree before waiting on stderr EOF so all OS handles owned by the tree are released.
        drop(self.tree);

        if let Some(handle) = self.stderr_thread.take() {
            let drained = match self.stderr_done_rx.take() {
                Some(rx) => rx.recv_timeout(BILI_STDERR_JOIN_TIMEOUT).is_ok(),
                None => handle.is_finished(),
            };
            if drained || handle.is_finished() {
                let _ = handle.join();
            }
            // If an escaped setsid grandchild still holds stderr open past the bounded wait,
            // leave the drain thread detached so CoreWorker/shutdown can NEVER deadlock.
        }

        let last_stderr = self
            .stderr_lines
            .lock()
            .ok()
            .and_then(|lines| lines.back().cloned());
        (term_res, last_stderr)
    }
}

/// Manages the lifecycle of an optional workbench-owned `bili` subprocess.
pub struct BiliManager {
    child: Option<ManagedBiliChild>,
}

impl Default for BiliManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BiliManager {
    pub const fn new() -> Self {
        Self { child: None }
    }

    /// Returns the port of the currently managed `bili` child, if spawned.
    pub fn managed_port(&self) -> Option<u16> {
        self.child.as_ref().map(|c| c.port)
    }

    /// Checks whether the managed `bili` child process is still alive (reaping if exited).
    ///
    /// When the root process has exited, terminates and drops any residual descendant process tree
    /// BEFORE bounded-joining the stderr drain thread so a grandchild holding stderr can never
    /// deadlock `CoreWorker`.
    pub fn check_managed_state(&mut self) -> ManagedBiliProcessState {
        let Some(ref mut child) = self.child else {
            return ManagedBiliProcessState::NotRunning;
        };
        match child.tree.try_wait() {
            Ok(None) => ManagedBiliProcessState::Alive {
                port: child.port,
                root_pid: child.tree.root_pid(),
            },
            Ok(Some(status)) => {
                let exited = self.child.take().expect("child present");
                let port = exited.port;
                let (_, stderr_excerpt) = exited.teardown_and_reap(Duration::from_secs(2));
                let detail = match stderr_excerpt {
                    Some(line) if !line.is_empty() => {
                        format!("托管 bili 进程已退出（{status}）：{line}")
                    }
                    _ => format!("托管 bili 进程已退出（{status}）"),
                };
                ManagedBiliProcessState::Exited { port, detail }
            }
            Err(err) => {
                let port = child.port;
                let _ = self.stop_managed();
                ManagedBiliProcessState::Exited {
                    port,
                    detail: format!("检查托管 bili 进程状态失败：{err}"),
                }
            }
        }
    }

    /// Spawns `bili start --host 127.0.0.1 --port <port>` inside a [`ManagedProcessTree`] with
    /// `BILI_PARENT_PID=<workbench_pid>` so `bili` exits automatically if Workbench terminates.
    pub fn start_managed(&mut self, config: &BiliConfig) -> Result<u16, HarnessError> {
        let desired_port = config.effective_managed_port();
        let Some(binary) = discover_bili_binary(config.binary_override.as_deref()) else {
            return Err(HarnessError::new(format!(
                "未在本机找到 bili 可执行文件，无法启动托管服务（建议安装：{}）",
                recommended_bili_install_command()
            )));
        };

        if let ManagedBiliProcessState::Alive { port, .. } = self.check_managed_state() {
            let same_binary = self
                .child
                .as_ref()
                .is_some_and(|c| c.binary_path == binary);
            if port == desired_port && same_binary {
                return Ok(port);
            }
            let _ = self.stop_managed();
        }

        let mut cmd = Command::new(&binary);
        cmd.args([
            "start",
            "--host",
            "127.0.0.1",
            "--port",
            &desired_port.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

        let extra_env = vec![(
            ENV_BILI_PARENT_PID.to_string(),
            std::process::id().to_string(),
        )];
        apply_sanitized_harness_env(&mut cmd, &extra_env);

        let mut tree = ManagedProcessTree::spawn(&mut cmd)
            .map_err(|err| HarnessError::new(format!("启动托管 bili 进程失败：{err}")))?;
        let (_, _, stderr) = tree.take_stdio();
        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_BILI_STDERR_LINES)));
        let (stderr_done_rx, stderr_thread) = match stderr {
            Some(err_pipe) => {
                let buf = Arc::clone(&stderr_lines);
                let (done_tx, done_rx) = flume::bounded::<()>(1);
                let handle = thread::Builder::new()
                    .name("bili-stderr-drain".to_string())
                    .spawn(move || {
                        let reader = BufReader::new(err_pipe);
                        for line in reader.lines().map_while(Result::ok) {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            if let Ok(mut guard) = buf.lock() {
                                if guard.len() >= MAX_BILI_STDERR_LINES {
                                    guard.pop_front();
                                }
                                guard.push_back(trimmed.to_string());
                            }
                        }
                        let _ = done_tx.try_send(());
                    })
                    .ok();
                (handle.as_ref().map(|_| done_rx), handle)
            }
            None => (None, None),
        };

        self.child = Some(ManagedBiliChild {
            tree,
            port: desired_port,
            binary_path: binary,
            stderr_lines,
            stderr_done_rx,
            stderr_thread,
        });
        Ok(desired_port)
    }

    /// Terminates any workbench-managed `bili` process tree and safely reaps the stderr drain
    /// thread without ever risking deadlock on Stop/Shutdown.
    pub fn stop_managed(&mut self) -> Result<bool, HarnessError> {
        let Some(child) = self.child.take() else {
            return Ok(false);
        };
        let (term_res, _) = child.teardown_and_reap(Duration::from_secs(3));
        term_res.map_err(|err| HarnessError::new(format!("停止托管 bili 进程树失败：{err}")))?;
        Ok(true)
    }
}

impl Drop for BiliManager {
    fn drop(&mut self) {
        let _ = self.stop_managed();
    }
}

/// Formats the current wall-clock time as `HH:MM:SS` (local time on Unix and Windows, UTC fallback elsewhere).
pub fn format_hms_now() -> String {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        #[allow(dead_code)]
        struct WinSystemTime {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLocalTime(lp_system_time: *mut WinSystemTime);
        }
        let mut st = WinSystemTime::default();
        // SAFETY: `GetLocalTime` writes a valid `SYSTEMTIME` struct in-place.
        unsafe {
            GetLocalTime(&mut st);
        }
        return format!("{:02}:{:02}:{:02}", st.hour, st.minute, st.second);
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        #[cfg(unix)]
        {
            let t = secs as libc::time_t;
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            let ptr = unsafe { libc::localtime_r(&t, &mut tm) };
            if !ptr.is_null() {
                return format!(
                    "{:02}:{:02}:{:02}",
                    tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32
                );
            }
        }
        let day_secs = secs % 86_400;
        let hh = day_secs / 3600;
        let mm = (day_secs % 3600) / 60;
        let ss = day_secs % 60;
        format!("{hh:02}:{mm:02}:{ss:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn unique_temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let dir = std::env::temp_dir().join(format!(
            "wb-bili-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn write_executable_stub(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create stub parent");
        }
        std::fs::write(path, body).expect("write executable stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).expect("stub meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).expect("chmod +x");
        }
    }

    fn extract_prod_source(raw: &str) -> &str {
        if let Some(idx) = raw.find("#[cfg(test)]") {
            &raw[..idx]
        } else {
            raw
        }
    }

    fn collect_prod_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == "tests")
                {
                    continue;
                }
                collect_prod_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs")
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_none_or(|n| n != "tests.rs")
            {
                out.push(path);
            }
        }
    }

    fn find_forbidden_global_proxy_set_var_violations(source: &str, label: &str) -> Vec<String> {
        const FORBIDDEN_KEYS: &[&str] = &[
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "SSL_CERT_FILE",
            "CLOUD_CODE_URL",
            "BILI_PROXY_URL",
        ];
        let mut violations = Vec::new();
        let needle = "set_var(";
        let mut search_from = 0usize;
        while let Some(rel) = source[search_from..].find(needle) {
            let pos = search_from + rel;
            let line_no = source[..pos].bytes().filter(|&b| b == b'\n').count() + 1;
            let call_end = source[pos..]
                .find(')')
                .map(|i| pos + i + 1)
                .unwrap_or(source.len());
            let snippet = &source[pos..call_end];
            let upper = snippet.to_ascii_uppercase();
            for &key in FORBIDDEN_KEYS {
                if upper.contains(key) {
                    violations.push(format!(
                        "{label}:{line_no}: forbidden process-global set_var for `{key}`: {snippet}"
                    ));
                }
            }
            search_from = pos + needle.len();
        }
        violations
    }

    #[test]
    fn red_line_1_source_scan_forbids_global_set_var_for_proxy_vars() {
        // Self-check that the scanner catches real violations and ignores safe env vars.
        assert!(!find_forbidden_global_proxy_set_var_violations(
            r#"unsafe { std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:8787"); }"#,
            "self"
        )
        .is_empty());
        assert!(!find_forbidden_global_proxy_set_var_violations(
            r#"env::set_var("ssl_cert_file", "/tmp/combined-ca.pem");"#,
            "self"
        )
        .is_empty());
        assert!(!find_forbidden_global_proxy_set_var_violations(
            r#"std::env::set_var("CLOUD_CODE_URL", "http://127.0.0.1:18787/bili/x");"#,
            "self"
        )
        .is_empty());
        assert!(!find_forbidden_global_proxy_set_var_violations(
            r#"std::env::set_var("BILI_PROXY_URL", "http://127.0.0.1:18787");"#,
            "self"
        )
        .is_empty());
        assert!(find_forbidden_global_proxy_set_var_violations(
            r#"std::env::set_var("WORKBENCH_CODEX_PATH", "/usr/bin/codex");"#,
            "self"
        )
        .is_empty());

        let core_manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let crates_dir = core_manifest
            .parent()
            .expect("crates/ parent of workbench-core");
        let mut files = Vec::new();
        collect_prod_rs_files(&core_manifest.join("src"), &mut files);
        let app_src = crates_dir.join("app").join("src");
        if app_src.is_dir() {
            collect_prod_rs_files(&app_src, &mut files);
        }
        files.sort();
        assert!(
            files.len() >= 25,
            "expected to scan production Rust files across core and app, got {}",
            files.len()
        );

        let mut all_violations = Vec::new();
        for path in files {
            let raw = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let prod = extract_prod_source(&raw);
            let rel = path
                .strip_prefix(crates_dir)
                .unwrap_or(&path)
                .display()
                .to_string();
            all_violations.extend(find_forbidden_global_proxy_set_var_violations(prod, &rel));
        }
        assert!(
            all_violations.is_empty(),
            "Red Line #1 violation: global set_var used for proxy/bili env vars:\n{}",
            all_violations.join("\n")
        );
    }

    #[test]
    fn default_bili_config_keeps_agy_and_codex_disabled_by_default() {
        let cfg = BiliConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.mode, BiliRunMode::Managed);
        assert_eq!(cfg.managed_port, crate::model::DEFAULT_BILI_MANAGED_PORT);
        assert_eq!(cfg.managed_port, 18787);
        assert_eq!(cfg.binary_override, None);
        assert!(cfg.is_harness_enabled(HarnessKind::Pi));
        assert!(!cfg.is_harness_enabled(HarnessKind::Agy));
        assert!(!cfg.is_harness_enabled(HarnessKind::Codex));
        assert_eq!(cfg.harness_enabled.get(&HarnessKind::Pi), Some(&true));
        assert_eq!(cfg.harness_enabled.get(&HarnessKind::Agy), Some(&false));
        assert_eq!(cfg.harness_enabled.get(&HarnessKind::Codex), Some(&false));
    }

    #[test]
    fn bili_binary_discovery_respects_precedence() {
        let root = unique_temp_dir("discover");
        let bin_name = bili_path_candidates()[0];
        let npm_name = bili_npm_candidates()[0];

        let override_bin = root.join("override").join(bin_name);
        let env_bin = root.join("env").join(bin_name);
        let path_dir = root.join("path-dir");
        let path_bin = path_dir.join(bin_name);
        let home_dir = root.join("home");
        let local_bin = home_dir.join(".local").join("bin").join(bin_name);
        let appdata_dir = root.join("appdata");
        let npm_bin = appdata_dir.join("npm").join(npm_name);

        for p in [&override_bin, &env_bin, &path_bin, &local_bin, &npm_bin] {
            write_executable_stub(p, "#!/bin/sh\nexit 0\n");
        }

        let path_os = std::env::join_paths([&path_dir]).unwrap();

        let found1 = discover_bili_with_inputs(
            Some(&override_bin),
            Some(&env_bin),
            Some(path_os.as_os_str()),
            Some(&appdata_dir),
            Some(&home_dir),
        )
        .unwrap();
        assert_eq!(found1.source, BiliBinarySource::ExplicitOverride);
        assert_eq!(found1.path, override_bin);

        let found2 = discover_bili_with_inputs(
            None,
            Some(&env_bin),
            Some(path_os.as_os_str()),
            Some(&appdata_dir),
            Some(&home_dir),
        )
        .unwrap();
        assert_eq!(found2.source, BiliBinarySource::EnvOverride);
        assert_eq!(found2.path, env_bin);

        let found3 = discover_bili_with_inputs(
            None,
            None,
            Some(path_os.as_os_str()),
            Some(&appdata_dir),
            Some(&home_dir),
        )
        .unwrap();
        assert_eq!(found3.source, BiliBinarySource::PathLookup);
        assert_eq!(found3.path, path_bin);

        let found4 = discover_bili_with_inputs(
            None,
            None,
            None,
            Some(&appdata_dir),
            Some(&home_dir),
        )
        .unwrap();
        assert_eq!(found4.source, BiliBinarySource::UserLocalBin);
        assert_eq!(found4.path, local_bin);

        let found5 = discover_bili_with_inputs(None, None, None, Some(&appdata_dir), None).unwrap();
        assert_eq!(found5.source, BiliBinarySource::AppDataNpm);
        assert_eq!(found5.path, npm_bin);

        assert!(discover_bili_with_inputs(None, None, None, None, None).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_plugin_read_only_detection_handles_packages_extensions_missing_and_malformed_json() {
        let root = unique_temp_dir("pi-settings");

        let missing = inspect_pi_plugin_status(Some(&root.join("missing.json")));
        assert_eq!(missing.installed, Some(false));

        let pkg_file = root.join("packages.json");
        std::fs::write(&pkg_file, r#"{"packages":["npm:billion-context"]}"#).unwrap();
        let pkg_status = inspect_pi_plugin_status(Some(&pkg_file));
        assert_eq!(pkg_status.installed, Some(true));
        assert_eq!(
            pkg_status.matched_entry.as_deref(),
            Some("npm:billion-context")
        );

        let ext_file = root.join("extensions.json");
        std::fs::write(
            &ext_file,
            r#"{"extensions":[{"source":"/opt/plugins/billion-context/index.js"}]}"#,
        )
        .unwrap();
        let ext_status = inspect_pi_plugin_status(Some(&ext_file));
        assert_eq!(ext_status.installed, Some(true));
        assert_eq!(
            ext_status.matched_entry.as_deref(),
            Some("/opt/plugins/billion-context/index.js")
        );

        let clean_file = root.join("clean.json");
        std::fs::write(&clean_file, r#"{"packages":["other-pkg"],"extensions":[]}"#).unwrap();
        let clean_status = inspect_pi_plugin_status(Some(&clean_file));
        assert_eq!(clean_status.installed, Some(false));
        assert_eq!(clean_status.matched_entry, None);

        // Malformed JSON must report `None` (honest unknown), never fabricate `false`.
        let bad_file = root.join("bad.json");
        std::fs::write(&bad_file, "{not valid json").unwrap();
        let bad_status = inspect_pi_plugin_status(Some(&bad_file));
        assert_eq!(bad_status.installed, None);
        assert!(bad_status.detail.is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn red_line_2_combined_ca_validation_strictly_rejects_root_ca_pem() {
        let root = unique_temp_dir("ca-check");
        let ca_dir = root.join("ca");
        std::fs::create_dir_all(&ca_dir).unwrap();

        let root_ca = ca_dir.join("root-ca.pem");
        std::fs::write(
            &root_ca,
            "-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n",
        )
        .unwrap();

        // Direct validation MUST reject root-ca.pem.
        let err = validate_combined_ca_file(&root_ca).unwrap_err();
        assert!(err.contains("root-ca.pem") && err.contains("combined-ca.pem"));

        // Resolution over a directory containing ONLY root-ca.pem MUST return None + explicit reason.
        let res_only_root = resolve_codex_combined_ca(None, Some(&root), &[]);
        assert_eq!(res_only_root.combined_ca_path, None);
        let reason = res_only_root.missing_reason.unwrap();
        assert!(reason.contains("root-ca.pem"));
        assert!(reason.contains("combined-ca.pem"));

        // Even if server erroneously reports `root-ca.pem`, resolution rejects it.
        let res_reported_root = resolve_codex_combined_ca(Some(&root_ca), None, &[]);
        assert_eq!(res_reported_root.combined_ca_path, None);
        assert!(res_reported_root.missing_reason.is_some());

        // Empty combined-ca.pem is also rejected.
        let combined_ca = ca_dir.join("combined-ca.pem");
        std::fs::write(&combined_ca, "").unwrap();
        assert!(validate_combined_ca_file(&combined_ca).is_err());

        // Valid non-empty combined-ca.pem passes.
        std::fs::write(
            &combined_ca,
            "-----BEGIN CERTIFICATE-----\nCOMBINED\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let res_ok = resolve_codex_combined_ca(None, Some(&root), &[]);
        assert_eq!(res_ok.combined_ca_path, Some(combined_ca));
        assert_eq!(res_ok.missing_reason, None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn per_process_env_injection_is_isolated_across_codex_pi_and_agy() {
        let root = unique_temp_dir("env-inject");
        let ca_dir = root.join("ca");
        std::fs::create_dir_all(&ca_dir).unwrap();
        let combined_ca = ca_dir.join("combined-ca.pem");
        let root_ca = ca_dir.join("root-ca.pem");
        std::fs::write(&combined_ca, "CERT-COMBINED").unwrap();
        std::fs::write(&root_ca, "CERT-ROOT").unwrap();

        let mut cfg = BiliConfig::default();
        cfg.enabled = true;
        cfg.set_harness_enabled(HarnessKind::Pi, true);
        cfg.set_harness_enabled(HarnessKind::Agy, true);
        cfg.set_harness_enabled(HarnessKind::Codex, true);

        let ctx = BiliLaunchContext {
            config: cfg.clone(),
            service_status: BiliServiceStatus::Running {
                port: 18787,
                version: "0.4.2".to_string(),
            },
            pi_plugin_installed: true,
            codex_combined_ca_path: Some(combined_ca.clone()),
        };
        let injector = BiliLaunchInjector::new(ctx.clone());

        // 1. Codex receives ONLY HTTPS_PROXY + SSL_CERT_FILE(combined-ca.pem) + NO_PROXY.
        let mut codex_launch = CodexLaunchConfig::for_binary(PathBuf::from("codex"));
        let codex_fp = injector.apply_to_codex_launch(&mut codex_launch);
        assert!(codex_fp.is_active());
        assert_eq!(codex_fp.port, Some(18787));
        assert_eq!(codex_fp.combined_ca_path, Some(combined_ca.clone()));
        assert!(
            codex_launch
                .env
                .iter()
                .any(|(k, v)| k == "HTTPS_PROXY" && v == "http://127.0.0.1:18787")
        );
        assert!(codex_launch.env.iter().any(|(k, v)| {
            k == "SSL_CERT_FILE" && v == combined_ca.to_string_lossy().as_ref()
        }));
        assert!(
            codex_launch
                .env
                .iter()
                .any(|(k, v)| k == "NO_PROXY" && v == "127.0.0.1,localhost")
        );
        assert!(!codex_launch.env.iter().any(|(k, _)| k == "CLOUD_CODE_URL"));
        assert!(!codex_launch.env.iter().any(|(k, _)| k == "BILI_PROXY_URL"));

        // 2. Pi receives ONLY BILI_PROXY_URL (zero MITM / zero CA / zero CLOUD_CODE_URL).
        let mut pi_launch = PiLaunchConfig::for_binary(PathBuf::from("pi"));
        let pi_fp = injector.apply_to_pi_launch(&mut pi_launch);
        assert!(pi_fp.is_active());
        assert!(
            pi_launch
                .env
                .iter()
                .any(|(k, v)| k == "BILI_PROXY_URL" && v == "http://127.0.0.1:18787")
        );
        assert!(!pi_launch.env.iter().any(|(k, _)| k == "HTTPS_PROXY"));
        assert!(!pi_launch.env.iter().any(|(k, _)| k == "SSL_CERT_FILE"));
        assert!(!pi_launch.env.iter().any(|(k, _)| k == "CLOUD_CODE_URL"));

        // 3. agy receives ONLY CLOUD_CODE_URL (default upstream + custom upstream relay chaining).
        let agy_default = build_bili_launch_injection(HarnessKind::Agy, &ctx, &[], None);
        assert!(agy_default.fingerprint.is_active());
        assert_eq!(
            agy_default.env,
            vec![(
                "CLOUD_CODE_URL".to_string(),
                "http://127.0.0.1:18787/bili/https://daily-cloudcode-pa.googleapis.com".to_string()
            )]
        );
        let agy_custom = build_bili_launch_injection(
            HarnessKind::Agy,
            &ctx,
            &[],
            Some("https://custom-cloudcode.internal/"),
        );
        assert_eq!(
            agy_custom.env,
            vec![(
                "CLOUD_CODE_URL".to_string(),
                "http://127.0.0.1:18787/bili/https://custom-cloudcode.internal".to_string()
            )]
        );
        // Never double-wrap an already wrapped `/bili/` URL.
        let agy_rewrap = build_bili_launch_injection(
            HarnessKind::Agy,
            &ctx,
            &[(
                "CLOUD_CODE_URL".to_string(),
                "http://127.0.0.1:8787/bili/https://custom-cloudcode.internal".to_string(),
            )],
            None,
        );
        assert_eq!(
            agy_rewrap.env,
            vec![(
                "CLOUD_CODE_URL".to_string(),
                "http://127.0.0.1:18787/bili/https://custom-cloudcode.internal".to_string()
            )]
        );

        // 4. Codex refuses injection if given `root-ca.pem` instead of `combined-ca.pem`.
        let mut bad_ca_ctx = ctx.clone();
        bad_ca_ctx.codex_combined_ca_path = Some(root_ca);
        let codex_blocked = build_bili_launch_injection(HarnessKind::Codex, &bad_ca_ctx, &[], None);
        assert!(codex_blocked.env.is_empty());
        assert_eq!(codex_blocked.fingerprint, BiliEnvFingerprint::inactive());

        // 5. Codex refuses injection if `bili` is not Running.
        let mut stopped_ctx = ctx.clone();
        stopped_ctx.service_status = BiliServiceStatus::Stopped;
        assert!(
            build_bili_launch_injection(HarnessKind::Codex, &stopped_ctx, &[], None)
                .env
                .is_empty()
        );
        assert!(
            build_bili_launch_injection(HarnessKind::Agy, &stopped_ctx, &[], None)
                .env
                .is_empty()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn loopback_http_client_and_permissive_parsers_preserve_honesty_invariants() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock bili server");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let mode = Arc::new(AtomicUsize::new(0)); // 0=starting, 1=healthy, 2=degraded
        let mode_srv = Arc::clone(&mode);

        let srv = thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req_text = String::from_utf8_lossy(&buf[..n]);
                        let target = req_text
                            .lines()
                            .next()
                            .and_then(|l| l.split_ascii_whitespace().nth(1))
                            .unwrap_or("/");
                        let cur_mode = mode_srv.load(Ordering::Acquire);
                        let (status, headers, body): (&str, &str, String) = match target {
                            "/__bili/health" => match cur_mode {
                                0 => (
                                    "503 Service Unavailable",
                                    "Content-Type: application/json\r\n",
                                    r#"{"ok":false,"reason":"starting"}"#.to_string(),
                                ),
                                _ => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n",
                                    r#"{"ok":true,"version":"0.4.2","pid":4242}"#.to_string(),
                                ),
                            },
                            "/__bili/status" => match cur_mode {
                                2 => (
                                    "200 OK",
                                    "Content-Type: application/json\r\n",
                                    r#"{"storage":{"degraded":true,"reason":"sqlite busy","ingestFailures":3}}"#
                                        .to_string(),
                                ),
                                _ => {
                                    // Test chunked transfer encoding on `/__bili/status`.
                                    let payload = r#"{"storage":{"degraded":false,"ingestFailures":0}}"#;
                                    let chunked = format!("{:x}\r\n{payload}\r\n0\r\n\r\n", payload.len());
                                    (
                                        "200 OK",
                                        "Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n",
                                        chunked,
                                    )
                                }
                            },
                            "/__bili/plugin/status?conversationId=native-full" => (
                                "200 OK",
                                "Content-Type: application/json\r\n",
                                r#"{"ok":true,"phase":"active","panel":{"tokensBefore":412000,"tokensAfter":156000,"foldedRanges":7,"prefixCacheHitRate":0.974}}"#
                                    .to_string(),
                            ),
                            "/__bili/plugin/status?conversationId=native-partial" => (
                                "200 OK",
                                "Content-Type: application/json\r\n",
                                r#"{"ok":true,"routed":true,"stats":{"tokensBefore":412000}}"#
                                    .to_string(),
                            ),
                            "/__bili/plugin/status?conversationId=native-growth" => (
                                "200 OK",
                                "Content-Type: application/json\r\n",
                                r#"{"ok":true,"route":"routed","stats":{"tokens_before":1000,"tokens_after":1100,"folded_ranges":0}}"#
                                    .to_string(),
                            ),
                            "/__bili/plugin/status?conversationId=native-missing" => (
                                "404 Not Found",
                                "Content-Type: application/json\r\n",
                                r#"{"ok":false,"error":"unknown session"}"#.to_string(),
                            ),
                            _ => (
                                "404 Not Found",
                                "Content-Type: application/json\r\n",
                                "{}".to_string(),
                            ),
                        };
                        let resp = format!("HTTP/1.1 {status}\r\n{headers}Connection: close\r\n\r\n{body}");
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let ep = format!("http://127.0.0.1:{port}");

        // 1. 503 starting -> BiliServiceStatus::Starting
        let p0 = probe_bili_endpoint(&ep, DEFAULT_BILI_HTTP_TIMEOUT);
        assert_eq!(p0.status, BiliServiceStatus::Starting);

        // 2. 200 healthy + chunked /status healthy -> Running
        mode.store(1, Ordering::Release);
        let p1 = probe_bili_endpoint(&ep, DEFAULT_BILI_HTTP_TIMEOUT);
        assert_eq!(
            p1.status,
            BiliServiceStatus::Running {
                port,
                version: "0.4.2".to_string()
            }
        );

        // 3. /status storage.degraded=true -> Degraded
        mode.store(2, Ordering::Release);
        let p2 = probe_bili_endpoint(&ep, DEFAULT_BILI_HTTP_TIMEOUT);
        assert_eq!(
            p2.status,
            BiliServiceStatus::Degraded("sqlite busy".to_string())
        );

        // 4. Full session stats
        let full =
            fetch_bili_session_offload(&ep, "native-full", "14:52:30".into(), DEFAULT_BILI_HTTP_TIMEOUT)
                .unwrap();
        assert_eq!(full.route, Some(BiliRouteState::Routed));
        assert_eq!(full.phase.as_deref(), Some("active"));
        let st = full.stats.unwrap();
        assert_eq!(st.tokens_before, Some(412_000));
        assert_eq!(st.tokens_after, Some(156_000));
        assert_eq!(st.folded_ranges, Some(7));
        assert_eq!(st.prefix_cache_hit_permille, Some(974));
        assert_eq!(st.saved_permille_signed(), Some(621));
        assert_eq!(st.after_ratio_permille(), Some(379));

        // 5. Partial session stats: missing fields MUST remain None (never fabricated as 0 / 0%).
        let partial = fetch_bili_session_offload(
            &ep,
            "native-partial",
            "14:52:31".into(),
            DEFAULT_BILI_HTTP_TIMEOUT,
        )
        .unwrap();
        assert_eq!(partial.route, Some(BiliRouteState::Routed));
        let pst = partial.stats.unwrap();
        assert_eq!(pst.tokens_before, Some(412_000));
        assert_eq!(pst.tokens_after, None);
        assert_eq!(pst.folded_ranges, None);
        assert_eq!(pst.prefix_cache_hit_permille, None);
        assert_eq!(pst.saved_permille_signed(), None);
        assert_eq!(pst.after_ratio_permille(), None);

        // 6. Explicit zero folded_ranges is preserved as Some(0); net expansion is negative permille.
        let growth = fetch_bili_session_offload(
            &ep,
            "native-growth",
            "14:52:32".into(),
            DEFAULT_BILI_HTTP_TIMEOUT,
        )
        .unwrap();
        let gst = growth.stats.unwrap();
        assert_eq!(gst.folded_ranges, Some(0));
        assert_eq!(gst.saved_permille_signed(), Some(-100));

        // 7. HTTP 404 -> honest unknown session (`route: None`, `stats: None`), not an error.
        let missing = fetch_bili_session_offload(
            &ep,
            "native-missing",
            "14:52:33".into(),
            DEFAULT_BILI_HTTP_TIMEOUT,
        )
        .unwrap();
        assert_eq!(missing.route, None);
        assert_eq!(missing.stats, None);

        stop.store(true, Ordering::Release);
        let _ = srv.join();
    }

    #[cfg(unix)]
    #[test]
    fn bili_manager_spawns_with_parent_pid_and_cleans_up_process_tree() {
        let root = unique_temp_dir("manager");
        let args_log = root.join("args.txt");
        let fake_bili = root.join("bili");
        let script = format!(
            "#!/bin/sh\nprintf '%s|%s\\n' \"$*\" \"$BILI_PARENT_PID\" > \"{}\"\nsleep 30\n",
            args_log.display()
        );
        write_executable_stub(&fake_bili, &script);

        let mut cfg = BiliConfig::default();
        cfg.enabled = true;
        cfg.managed_port = 18891;
        cfg.binary_override = Some(fake_bili);

        let mut mgr = BiliManager::new();
        let port = mgr.start_managed(&cfg).expect("start managed bili");
        assert_eq!(port, 18891);
        assert!(matches!(
            mgr.check_managed_state(),
            ManagedBiliProcessState::Alive { port: 18891, .. }
        ));

        // Wait briefly for the shell stub to flush its args + BILI_PARENT_PID record.
        let mut logged = String::new();
        for _ in 0..40 {
            if let Ok(content) = std::fs::read_to_string(&args_log)
                && !content.trim().is_empty()
            {
                logged = content;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let expected_pid = std::process::id().to_string();
        assert_eq!(
            logged.trim(),
            format!("start --host 127.0.0.1 --port 18891|{expected_pid}")
        );

        assert!(mgr.stop_managed().expect("stop managed bili"));
        assert_eq!(mgr.check_managed_state(), ManagedBiliProcessState::NotRunning);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn p1_loopback_only_validation_enforced_across_endpoint_http_and_env_injection() {
        use crate::model::{is_loopback_bili_host, validate_bili_endpoint};

        // 1. Endpoint validation accepts strictly 127.0.0.1 / localhost / [::1].
        assert!(is_loopback_bili_host("127.0.0.1"));
        assert!(is_loopback_bili_host("localhost"));
        assert!(is_loopback_bili_host("LOCALHOST"));
        assert!(is_loopback_bili_host("::1"));
        assert!(is_loopback_bili_host("[::1]"));
        assert_eq!(
            validate_bili_endpoint("127.0.0.1:8787/").unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            validate_bili_endpoint("http://LOCALHOST:18787").unwrap(),
            "http://localhost:18787"
        );
        assert_eq!(
            validate_bili_endpoint("http://[::1]:8787/").unwrap(),
            "http://[::1]:8787"
        );

        // Non-loopback, remote IP, wildcard, lookalike domains, and non-http schemes MUST be rejected.
        for bad in [
            "http://evil.example.com:8787",
            "http://192.168.1.10:8787",
            "http://10.0.0.5:8787",
            "http://0.0.0.0:8787",
            "http://127.0.0.2:8787",
            "http://localhost.evil.com:8787",
            "http://127.0.0.1.nip.io:8787",
            "http://[2001:db8::1]:8787",
            "https://127.0.0.1:8787",
            "http://user:pass@127.0.0.1:8787",
            "http://127.0.0.1:8787/extra",
        ] {
            assert!(
                validate_bili_endpoint(bad).is_err(),
                "expected endpoint `{bad}` to be rejected"
            );
        }

        // 2. HTTP observation layer rejects non-loopback immediately without connecting.
        let health_err =
            fetch_bili_health("http://192.168.1.99:8787", DEFAULT_BILI_HTTP_TIMEOUT).unwrap_err();
        assert!(health_err.message.contains("回环"));
        let status_err =
            fetch_bili_status("http://evil.example:8787", DEFAULT_BILI_HTTP_TIMEOUT).unwrap_err();
        assert!(status_err.message.contains("回环"));
        let session_err = fetch_bili_session_offload(
            "http://10.0.0.8:8787",
            "native-1",
            "12:00:00".into(),
            DEFAULT_BILI_HTTP_TIMEOUT,
        )
        .unwrap_err();
        assert!(session_err.message.contains("回环"));
        let probe = probe_bili_endpoint("http://evil.example:8787", DEFAULT_BILI_HTTP_TIMEOUT);
        assert!(matches!(probe.status, BiliServiceStatus::Unreachable(ref m) if m.contains("回环")));

        // 3. Env injection layer NEVER injects a non-loopback endpoint for ANY harness.
        let root = unique_temp_dir("loopback-inject");
        let ca_dir = root.join("ca");
        std::fs::create_dir_all(&ca_dir).unwrap();
        let combined_ca = ca_dir.join("combined-ca.pem");
        std::fs::write(&combined_ca, "CERT-COMBINED").unwrap();

        let mut cfg = BiliConfig::default();
        cfg.enabled = true;
        cfg.mode = BiliRunMode::External {
            endpoint: "http://evil.example:8787".to_string(),
        };
        cfg.set_harness_enabled(HarnessKind::Pi, true);
        cfg.set_harness_enabled(HarnessKind::Agy, true);
        cfg.set_harness_enabled(HarnessKind::Codex, true);

        let ctx = BiliLaunchContext {
            config: cfg,
            // Even if a stale Running status were present, non-loopback config MUST block injection.
            service_status: BiliServiceStatus::Running {
                port: 8787,
                version: "0.5.0".to_string(),
            },
            pi_plugin_installed: true,
            codex_combined_ca_path: Some(combined_ca),
        };
        for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
            let inj = build_bili_launch_injection(harness, &ctx, &[], None);
            assert!(
                inj.env.is_empty(),
                "non-loopback endpoint must never inject env into {harness:?}"
            );
            assert_eq!(inj.fingerprint, BiliEnvFingerprint::inactive());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn p1_managed_port_change_while_running_flags_drift_and_never_injects_stale_port() {
        let root = unique_temp_dir("port-drift");
        let ca_dir = root.join("ca");
        std::fs::create_dir_all(&ca_dir).unwrap();
        let combined_ca = ca_dir.join("combined-ca.pem");
        std::fs::write(&combined_ca, "CERT-COMBINED").unwrap();

        let mut cfg = BiliConfig::default();
        cfg.enabled = true;
        cfg.mode = BiliRunMode::Managed;
        cfg.managed_port = 18787;
        cfg.set_harness_enabled(HarnessKind::Pi, true);
        cfg.set_harness_enabled(HarnessKind::Agy, true);
        cfg.set_harness_enabled(HarnessKind::Codex, true);

        let running_ctx = BiliLaunchContext {
            config: cfg.clone(),
            service_status: BiliServiceStatus::Running {
                port: 18787,
                version: "0.5.0".to_string(),
            },
            pi_plugin_installed: true,
            codex_combined_ca_path: Some(combined_ca.clone()),
        };

        let spawned_codex =
            build_bili_launch_injection(HarnessKind::Codex, &running_ctx, &[], None).fingerprint;
        let spawned_agy =
            build_bili_launch_injection(HarnessKind::Agy, &running_ctx, &[], None).fingerprint;
        let spawned_pi =
            build_bili_launch_injection(HarnessKind::Pi, &running_ctx, &[], None).fingerprint;
        assert_eq!(spawned_codex.port, Some(18787));
        assert_eq!(spawned_agy.port, Some(18787));
        assert_eq!(spawned_pi.port, Some(18787));

        // User changes target `managed_port` to 18900 while actual service is still Running on 18787.
        let mut updated_ctx = running_ctx;
        updated_ctx.config.managed_port = 18900;

        let next_codex = build_bili_launch_injection(HarnessKind::Codex, &updated_ctx, &[], None);
        assert!(
            next_codex.env.is_empty(),
            "Codex must not inject stale port 18787 when target port is 18900"
        );
        assert_ne!(next_codex.fingerprint, spawned_codex);

        let next_agy = build_bili_launch_injection(HarnessKind::Agy, &updated_ctx, &[], None);
        assert!(
            next_agy.env.is_empty(),
            "agy must not inject stale port 18787 when target port is 18900"
        );
        assert_ne!(next_agy.fingerprint, spawned_agy);

        let next_pi = build_bili_launch_injection(HarnessKind::Pi, &updated_ctx, &[], None);
        assert_eq!(
            next_pi.env,
            vec![(
                "BILI_PROXY_URL".to_string(),
                "http://127.0.0.1:18900".to_string()
            )]
        );
        assert_eq!(next_pi.fingerprint.port, Some(18900));
        assert_ne!(next_pi.fingerprint, spawned_pi);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn p1_managed_root_exit_with_grandchild_holding_stderr_never_deadlocks() {
        let root = unique_temp_dir("grandchild-stderr");
        let gc_pid_file = root.join("grandchild.pid");
        let fake_bili = root.join("bili");
        // Root writes an error to stderr, spawns a grandchild that inherits stderr and sleeps 30s,
        // then exits immediately with code 1.
        let script = format!(
            "#!/bin/sh\n\
             echo 'fatal: bind failed' >&2\n\
             sleep 30 &\n\
             echo $! > \"{}\"\n\
             exit 1\n",
            gc_pid_file.display()
        );
        write_executable_stub(&fake_bili, &script);

        let mut cfg = BiliConfig::default();
        cfg.enabled = true;
        cfg.managed_port = 18895;
        cfg.binary_override = Some(fake_bili);

        let mut mgr = BiliManager::new();
        mgr.start_managed(&cfg).expect("start managed bili");

        // Wait until grandchild PID file is written so we know the grandchild actually inherited stderr.
        let mut grandchild_pid: Option<u32> = None;
        for _ in 0..80 {
            if let Ok(raw) = std::fs::read_to_string(&gc_pid_file)
                && let Ok(pid) = raw.trim().parse::<u32>()
            {
                grandchild_pid = Some(pid);
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let gc_pid = grandchild_pid.expect("grandchild pid should be recorded");

        // Poll `check_managed_state`: must detect root exit, terminate grandchild, and return
        // promptly without ever deadlocking on stderr join.
        let started = Instant::now();
        let mut exited_detail: Option<String> = None;
        for _ in 0..80 {
            match mgr.check_managed_state() {
                ManagedBiliProcessState::Exited { detail, .. } => {
                    exited_detail = Some(detail);
                    break;
                }
                ManagedBiliProcessState::Alive { .. } => {
                    thread::sleep(Duration::from_millis(25));
                }
                ManagedBiliProcessState::NotRunning => break,
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "check_managed_state must not deadlock when grandchild holds stderr"
        );
        let detail = exited_detail.expect("expected Exited state");
        assert!(
            detail.contains("fatal: bind failed"),
            "expected stderr line preserved, got: {detail}"
        );
        assert_eq!(mgr.check_managed_state(), ManagedBiliProcessState::NotRunning);

        // Confirm the grandchild was actually killed when the residual process tree was torn down.
        let mut gc_dead = false;
        for _ in 0..40 {
            if !crate::process::is_process_alive(gc_pid) {
                gc_dead = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(gc_dead, "grandchild pid {gc_pid} must be terminated on root exit");

        let _ = std::fs::remove_dir_all(&root);
    }
}
