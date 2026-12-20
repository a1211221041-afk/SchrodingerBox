//! Pure, GPUI-free domain models for `billion-context` (`bili`) context offloading (`WO-022`).
//!
//! All types implement `Debug + Clone + PartialEq + Eq` (using fixed-point `u16` permille ratios
//! instead of floats) so they compose cleanly with `CoreEvent`, `WorkbenchStore`, and GPUI usage
//! metric snapshots while preserving strict honesty invariants: unmeasured fields remain `None`
//! and are never fabricated as `0` or `0%`.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::HarnessKind;

/// Default local loopback port used when Workbench manages the `bili` child process
/// (avoids colliding with manual `bili start` on `8787`).
pub const DEFAULT_BILI_MANAGED_PORT: u16 = 18787;

/// Default endpoint used when connecting to an externally managed `bili` service.
pub const DEFAULT_BILI_EXTERNAL_ENDPOINT: &str = "http://127.0.0.1:8787";

/// Default upstream Google Cloud Code API endpoint wrapped by `bili` for `agy`.
pub const DEFAULT_CLOUD_CODE_UPSTREAM_URL: &str = "https://daily-cloudcode-pa.googleapis.com";

/// Required combined CA bundle filename for Codex MITM (`SSL_CERT_FILE`).
/// Must NEVER fall back to [`BILI_ROOT_CA_FILENAME`].
pub const BILI_COMBINED_CA_FILENAME: &str = "combined-ca.pem";

/// Bili's standalone root CA filename, explicitly forbidden for Codex `SSL_CERT_FILE`.
pub const BILI_ROOT_CA_FILENAME: &str = "root-ca.pem";

/// Recommended CLI install command on Unix/macOS when `bili` is not detected locally.
pub const BILI_INSTALL_COMMAND_UNIX: &str = "npm install -g billion-context --prefix=~/.local";

/// Recommended CLI install command on Windows when `bili` is not detected locally.
pub const BILI_INSTALL_COMMAND_WINDOWS: &str = "npm install -g billion-context";

/// Returns the platform-appropriate recommended install command for `bili`.
pub const fn recommended_bili_install_command() -> &'static str {
    if cfg!(windows) {
        BILI_INSTALL_COMMAND_WINDOWS
    } else {
        BILI_INSTALL_COMMAND_UNIX
    }
}

/// Default per-harness opt-in policy for `bili` context offloading.
///
/// Only `Pi` (in-process native plugin, no MITM/CA) follows the global switch by default.
/// `Agy` (unofficial `CLOUD_CODE_URL` hook) and `Codex` (local MITM proxy) MUST default to `false`.
pub const fn default_bili_harness_enabled(harness: HarnessKind) -> bool {
    match harness {
        HarnessKind::Pi => true,
        HarnessKind::Agy | HarnessKind::Codex => false,
    }
}

/// Returns the canonical default per-harness opt-in map (`Pi = true`, `Agy = false`, `Codex = false`).
pub fn default_bili_harness_enabled_map() -> BTreeMap<HarnessKind, bool> {
    BTreeMap::from([
        (HarnessKind::Codex, false),
        (HarnessKind::Pi, true),
        (HarnessKind::Agy, false),
    ])
}

/// Returns `true` iff `host` strictly refers to the local loopback interface
/// (`127.0.0.1`, `localhost`, or `[::1]` / `::1`).
///
/// Any remote host, LAN IP, wildcard (`0.0.0.0`), or lookalike domain (`localhost.evil.com`,
/// `127.0.0.1.nip.io`) is strictly rejected to prevent exfiltrating session traffic off-box.
pub fn is_loopback_bili_host(host: &str) -> bool {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
        .trim();
    if unbracketed.is_empty() {
        return false;
    }
    if unbracketed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match unbracketed.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4 == Ipv4Addr::LOCALHOST,
        Ok(IpAddr::V6(v6)) => v6 == Ipv6Addr::LOCALHOST,
        Err(_) => false,
    }
}

/// Validates and normalizes a `bili` HTTP endpoint into `http://<loopback_host>:<port>`.
///
/// Strictly enforces:
/// - `http://` scheme (or bare `host:port`, implicitly `http://`); rejects `https://` or other schemes.
/// - No credentials (`@`), path, query, fragment, or whitespace.
/// - Non-zero valid TCP port.
/// - Host MUST be local loopback (`127.0.0.1`, `localhost`, or `[::1]`).
pub fn validate_bili_endpoint(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err("bili 服务地址不能为空且不能包含空白字符".to_string());
    }
    let without_scheme = if let Some(rest) = trimmed.strip_prefix("http://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("HTTP://") {
        rest
    } else if trimmed.contains("://") {
        return Err(format!("bili 服务地址仅支持 http:// 协议：{raw}"));
    } else {
        trimmed
    };
    if without_scheme.is_empty()
        || without_scheme.contains('/')
        || without_scheme.contains('?')
        || without_scheme.contains('#')
        || without_scheme.contains('@')
    {
        return Err(format!(
            "bili 服务地址只能包含本机主机与端口（不得含路径、查询串或凭据）：{raw}"
        ));
    }
    let (host, port) = split_host_and_port(without_scheme)
        .ok_or_else(|| format!("bili 服务地址格式或端口无效：{raw}"))?;
    if host.is_empty() || port == 0 {
        return Err(format!("bili 服务地址主机或端口无效：{raw}"));
    }
    if !is_loopback_bili_host(&host) {
        return Err(format!(
            "安全策略拒绝非本机回环 bili 服务地址「{host}」：仅允许 127.0.0.1、localhost 或 [::1]"
        ));
    }
    let canonical_host = if host.eq_ignore_ascii_case("localhost") {
        "localhost".to_string()
    } else if host.contains(':') {
        "[::1]".to_string()
    } else {
        "127.0.0.1".to_string()
    };
    Ok(format!("http://{canonical_host}:{port}"))
}

/// Normalizes a `bili` HTTP endpoint into `http://<loopback_host>:<port>` without trailing slash.
///
/// Returns `None` for invalid or non-loopback endpoints (see [`validate_bili_endpoint`]).
pub fn normalize_bili_endpoint(raw: &str) -> Option<String> {
    validate_bili_endpoint(raw).ok()
}

/// Parses a normalized or raw local loopback `bili` HTTP endpoint into `(host, port)`.
pub fn parse_bili_endpoint_host_port(raw: &str) -> Option<(String, u16)> {
    let normalized = validate_bili_endpoint(raw).ok()?;
    let authority = normalized.strip_prefix("http://")?;
    split_host_and_port(authority)
}

fn split_host_and_port(authority: &str) -> Option<(String, u16)> {
    let authority = authority.trim();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let host = host.trim();
        if host.is_empty() {
            return None;
        }
        let port = match after {
            "" => 80,
            s => s.strip_prefix(':')?.parse::<u16>().ok()?,
        };
        if port == 0 {
            return None;
        }
        return Some((host.to_string(), port));
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        let host = host.trim();
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        Some((host.to_string(), port))
    } else {
        Some((authority.to_string(), 80))
    }
}

/// How Workbench interacts with the `bili` local proxy service.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BiliRunMode {
    /// Workbench spawns and tears down a dedicated `bili` subprocess inside `ManagedProcessTree`.
    #[default]
    Managed,
    /// Workbench connects to an externally managed `bili` server without owning its lifecycle.
    External { endpoint: String },
}

impl BiliRunMode {
    /// External mode pre-populated with the standard `bili` endpoint (`http://127.0.0.1:8787`).
    pub fn external_default() -> Self {
        Self::External {
            endpoint: DEFAULT_BILI_EXTERNAL_ENDPOINT.to_string(),
        }
    }

    pub const fn key(&self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::External { .. } => "external",
        }
    }

    /// Resolves the normalized HTTP endpoint (`http://<host>:<port>`) for this run mode.
    pub fn resolved_endpoint(&self, managed_port: u16) -> Option<String> {
        match self {
            Self::Managed => {
                let port = if managed_port == 0 {
                    DEFAULT_BILI_MANAGED_PORT
                } else {
                    managed_port
                };
                Some(format!("http://127.0.0.1:{port}"))
            }
            Self::External { endpoint } => normalize_bili_endpoint(endpoint),
        }
    }
}

/// Live health and readiness state of the `bili` proxy service.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BiliServiceStatus {
    #[default]
    Stopped,
    Starting,
    Running {
        port: u16,
        version: String,
    },
    Unreachable(String),
    Degraded(String),
}

impl BiliServiceStatus {
    pub const fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    pub const fn port(&self) -> Option<u16> {
        match self {
            Self::Running { port, .. } => Some(*port),
            _ => None,
        }
    }

    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Running { version, .. } => Some(version.as_str()),
            _ => None,
        }
    }
}

/// Fixed integration strategy used by each Harness to route through `bili`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BiliHarnessStrategy {
    /// Pi native plugin (`~/.pi/agent/settings.json`) + optional `BILI_PROXY_URL`.
    PiPlugin,
    /// `agy` per-process `CLOUD_CODE_URL` env hook (unofficial gray area, opt-in with cooldown).
    AgyEnvHook,
    /// Codex per-process `HTTPS_PROXY` + `SSL_CERT_FILE=<data_dir>/ca/combined-ca.pem` MITM proxy.
    CodexMitm,
}

impl BiliHarnessStrategy {
    pub const fn for_harness(harness: HarnessKind) -> Self {
        match harness {
            HarnessKind::Pi => Self::PiPlugin,
            HarnessKind::Agy => Self::AgyEnvHook,
            HarnessKind::Codex => Self::CodexMitm,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::PiPlugin => "原生插件",
            Self::AgyEnvHook => "非官方钩子",
            Self::CodexMitm => "本地 MITM",
        }
    }

    pub const fn requires_risk_confirmation(self) -> bool {
        match self {
            Self::PiPlugin => false,
            Self::AgyEnvHook | Self::CodexMitm => true,
        }
    }
}

/// Whether a specific conversation's requests are routed through `bili`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BiliRouteState {
    Routed,
    NotRouted,
    ToolsOnly,
    RemoteUnsupported,
}

/// Measured per-session context compression and prefix-cache telemetry from `bili`.
///
/// Honest invariant: every field is `Option<...>` and remains `None` when not reported by `bili`.
/// Ratios are stored in `u16` permille (`0..=1000`, e.g. `974` = `97.4%`) to satisfy `Eq`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BiliOffloadStats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_after: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folded_ranges: Option<u32>,
    /// Prefix cache hit ratio in permille (`0..=1000`, e.g. `974` = `97.4%`). `None` when unmeasured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_cache_hit_permille: Option<u16>,
}

impl BiliOffloadStats {
    pub const fn is_empty(&self) -> bool {
        self.tokens_before.is_none()
            && self.tokens_after.is_none()
            && self.folded_ranges.is_none()
            && self.prefix_cache_hit_permille.is_none()
    }

    /// Computes signed token savings in permille: `round((before - after) * 1000 / before)`.
    ///
    /// - Positive values indicate net token reduction (e.g. `621` → `−62.1%`).
    /// - Negative values indicate net expansion (`after > before`, e.g. `-50` → `+5.0%`), never clamped to 0.
    /// - Returns `None` when either `tokens_before` or `tokens_after` is missing, or `tokens_before == 0`.
    pub fn saved_permille_signed(&self) -> Option<i32> {
        let before = self.tokens_before.filter(|&b| b > 0)? as i128;
        let after = self.tokens_after? as i128;
        let diff = before - after;
        let scaled = diff * 1000;
        let rounded = if scaled >= 0 {
            (scaled + before / 2) / before
        } else {
            (scaled - before / 2) / before
        };
        i32::try_from(rounded).ok()
    }

    /// Computes unsigned `after / before` ratio in permille (`0..=1000`) for progress-bar fill.
    /// Returns `None` when either value is missing or `tokens_before == 0`.
    pub fn after_ratio_permille(&self) -> Option<u16> {
        let before = self.tokens_before.filter(|&b| b > 0)? as u128;
        let after = self.tokens_after? as u128;
        let rounded = (after.saturating_mul(1000) + before / 2) / before;
        Some(rounded.min(1000) as u16)
    }

    /// Converts a finite `[0.0, 1.0]` fraction into `0..=1000` permille (`None` if out of range / NaN).
    pub fn fraction_to_permille(fraction: f64) -> Option<u16> {
        if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
            return None;
        }
        Some((fraction * 1000.0).round().clamp(0.0, 1000.0) as u16)
    }

    /// Converts a finite `[0.0, 100.0]` percentage into `0..=1000` permille (`None` if out of range / NaN).
    pub fn percent_to_permille(percent: f64) -> Option<u16> {
        if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
            return None;
        }
        Some((percent * 10.0).round().clamp(0.0, 1000.0) as u16)
    }
}

/// Per-thread context offloading observation fetched on demand from `/__bili/plugin/status`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BiliSessionOffload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<BiliRouteState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<BiliOffloadStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_endpoint: Option<String>,
}

const fn default_bili_managed_port() -> u16 {
    DEFAULT_BILI_MANAGED_PORT
}

/// User configuration for `billion-context` (`bili`) context offloading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiliConfig {
    pub enabled: bool,
    pub mode: BiliRunMode,
    #[serde(default = "default_bili_managed_port")]
    pub managed_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_override: Option<PathBuf>,
    pub harness_enabled: BTreeMap<HarnessKind, bool>,
}

impl Default for BiliConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: BiliRunMode::Managed,
            managed_port: DEFAULT_BILI_MANAGED_PORT,
            binary_override: None,
            harness_enabled: default_bili_harness_enabled_map(),
        }
    }
}

impl BiliConfig {
    /// Returns whether `harness` is opted into `bili` offloading (independent of global `enabled`).
    /// Defaults to `true` only for `Pi`, and `false` for `Agy` and `Codex`.
    pub fn is_harness_enabled(&self, harness: HarnessKind) -> bool {
        self.harness_enabled
            .get(&harness)
            .copied()
            .unwrap_or(default_bili_harness_enabled(harness))
    }

    pub fn set_harness_enabled(&mut self, harness: HarnessKind, enabled: bool) {
        self.harness_enabled.insert(harness, enabled);
    }

    pub const fn effective_managed_port(&self) -> u16 {
        if self.managed_port == 0 {
            DEFAULT_BILI_MANAGED_PORT
        } else {
            self.managed_port
        }
    }

    /// Resolves the configured HTTP base URL (`http://<host>:<port>`) for the active run mode.
    pub fn configured_endpoint(&self) -> Option<String> {
        self.mode.resolved_endpoint(self.effective_managed_port())
    }

    /// Canonicalizes port, binary path, endpoint formatting, and explicit per-harness defaults.
    pub fn normalized(mut self) -> Self {
        if self.managed_port == 0 {
            self.managed_port = DEFAULT_BILI_MANAGED_PORT;
        }
        self.binary_override = self
            .binary_override
            .and_then(|p| {
                let s = p.to_string_lossy().replace(['\r', '\n'], "");
                let trimmed = s.trim().trim_matches('"').trim();
                (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
            });
        if let BiliRunMode::External { ref mut endpoint } = self.mode {
            let trimmed = endpoint.replace(['\r', '\n'], "");
            let trimmed = trimmed.trim();
            if trimmed.is_empty() {
                *endpoint = DEFAULT_BILI_EXTERNAL_ENDPOINT.to_string();
            } else if let Some(norm) = normalize_bili_endpoint(trimmed) {
                *endpoint = norm;
            } else {
                *endpoint = trimmed.to_string();
            }
        }
        for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
            self.harness_enabled
                .entry(harness)
                .or_insert_with(|| default_bili_harness_enabled(harness));
        }
        self
    }
}

/// Effective environment-injection fingerprint captured when a Harness subprocess is spawned.
///
/// Comparing a running engine's spawn-time fingerprint against the current target fingerprint
/// determines `needs_engine_restart` accurately without UI-side guesswork.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BiliEnvFingerprint {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub strategy_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combined_ca_path: Option<PathBuf>,
}

impl BiliEnvFingerprint {
    /// Canonical fingerprint representing no `bili` env injection at process spawn time.
    pub const fn inactive() -> Self {
        Self {
            enabled: false,
            port: None,
            endpoint: None,
            strategy_enabled: false,
            combined_ca_path: None,
        }
    }

    pub const fn is_active(&self) -> bool {
        self.enabled && self.strategy_enabled
    }
}

/// Resolution source describing how the local `bili` executable was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BiliBinarySource {
    ExplicitOverride,
    EnvOverride,
    PathLookup,
    UserLocalBin,
    AppDataNpm,
}

impl BiliBinarySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitOverride => "override",
            Self::EnvOverride => "WORKBENCH_BILI_PATH",
            Self::PathLookup => "PATH",
            Self::UserLocalBin => {
                if cfg!(windows) {
                    r"%USERPROFILE%\.local\bin"
                } else {
                    "~/.local/bin"
                }
            }
            Self::AppDataNpm => r"%APPDATA%\npm",
        }
    }
}

/// Discovered `bili` executable path paired with its discovery source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredBiliBinary {
    pub path: PathBuf,
    pub source: BiliBinarySource,
}

/// Read-only inspection result for Pi's native `billion-context` plugin in `~/.pi/agent/settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BiliPiPluginStatus {
    /// `Some(true)` = present in `packages`/`extensions`; `Some(false)` = confirmed absent;
    /// `None` = not yet inspected or settings file unreadable/malformed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Authoritative runtime snapshot broadcast from Core to GPUI via `CoreEvent::BiliServiceStatusUpdated`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiliRuntimeSnapshot {
    pub config: BiliConfig,
    pub service_status: BiliServiceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovered_binary: Option<DiscoveredBiliBinary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard_url: Option<String>,
    pub pi_plugin: BiliPiPluginStatus,
    /// Validated `<bili_data_dir>/ca/combined-ca.pem` path for Codex MITM (`None` when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_combined_ca_path: Option<PathBuf>,
    /// Truthful explanation when Codex `combined-ca.pem` is missing or rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_ca_missing_reason: Option<String>,
    /// Per-harness flag indicating whether any active process has a stale spawn fingerprint.
    pub harness_needs_restart: BTreeMap<HarnessKind, bool>,
    /// Current effective target fingerprint per harness (for diagnostics and UI parity).
    pub target_fingerprints: BTreeMap<HarnessKind, BiliEnvFingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl Default for BiliRuntimeSnapshot {
    fn default() -> Self {
        Self {
            config: BiliConfig::default(),
            service_status: BiliServiceStatus::Stopped,
            discovered_binary: None,
            endpoint: Some(format!("http://127.0.0.1:{DEFAULT_BILI_MANAGED_PORT}")),
            dashboard_url: None,
            pi_plugin: BiliPiPluginStatus::default(),
            codex_combined_ca_path: None,
            codex_ca_missing_reason: None,
            harness_needs_restart: BTreeMap::from([
                (HarnessKind::Codex, false),
                (HarnessKind::Pi, false),
                (HarnessKind::Agy, false),
            ]),
            target_fingerprints: BTreeMap::from([
                (HarnessKind::Codex, BiliEnvFingerprint::inactive()),
                (HarnessKind::Pi, BiliEnvFingerprint::inactive()),
                (HarnessKind::Agy, BiliEnvFingerprint::inactive()),
            ]),
            last_checked_at: None,
            last_error: None,
        }
    }
}

/// Identifies a user-initiated `bili` action that produced a [`BiliActionFeedback`] event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BiliActionKind {
    StartService,
    StopService,
    RestartService,
    TestEndpoint,
    InstallPiPlugin,
    RefreshStatus,
    RefreshSession,
}

/// Structured result feedback emitted via `CoreEvent::BiliActionFeedback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiliActionFeedback {
    pub action: BiliActionKind,
    pub ok: bool,
    pub message: String,
}
